//! Inline user images live only until the first accepted reply. Keep bytes out of
//! the event log, summarizer, memory and ordinary text history.
use super::*;

pub(super) fn validate<'a>(req: &'a Value, cfg: &Value, host: &dyn Host) -> Result<&'a [Value]> {
    let Some(value) = req.get("inline_images") else {
        return Ok(&[]);
    };
    ensure!(
        matches!(text(&req["op"]), "start" | "append" | "correct"),
        "只有用户消息可以附图"
    );
    let images = value.as_array().context("图片列表格式无效")?;
    if images.is_empty() {
        return Ok(&[]);
    }
    ensure!(
        cfg["vision"] == true,
        "请先在「设置 → 中控 AI」开启「把图片交给模型」"
    );
    ensure!(images.len() <= 2, "一条消息最多附两张图片");
    let mut size = 0;
    for image in images {
        let url = image.as_str().context("图片格式无效")?;
        size += url.len();
        ensure!(size <= 1_400_000, "图片过大，请缩小图片或分开发送");
        host.validate_image(url)?;
    }
    Ok(images)
}

pub(super) fn message(s: &mut Value, input: &str, images: &[Value]) -> Result<Value> {
    let mut m = json!({"role":"user","content":input});
    if images.is_empty() {
        return Ok(m);
    }
    let idx = event_count(s).to_string();
    let events = s["events"].as_array_mut().unwrap();
    events.last_mut().unwrap()["image_count"] = json!(images.len());
    if !s["uploads"].is_object() {
        s["uploads"] = json!({})
    }
    let waiting = s["uploads"]
        .as_object()
        .unwrap()
        .values()
        .flat_map(|v| v.as_array().into_iter().flatten());
    ensure!(
        waiting.chain(images).map(|v| text(v).len()).sum::<usize>() <= 1_400_000,
        "上一条图片还在处理，请等回复后再发送更多图片"
    );
    s["uploads"][&idx] = json!(images);
    m["upload"] = json!(idx);
    Ok(m)
}

pub(super) fn count_images(s: &Value) -> usize {
    s["uploads"]
        .as_object()
        .into_iter()
        .flat_map(|o| o.values())
        .filter_map(Value::as_array)
        .map(Vec::len)
        .sum()
}

pub(super) fn attach(messages: &mut [Value], s: &Value) -> Result<()> {
    let mut used = 0;
    for m in messages.iter_mut().filter(|m| m["role"] == "user") {
        let Some(id) = m.as_object_mut().unwrap().remove("upload") else {
            continue;
        };
        let images = s["uploads"][text(&id)]
            .as_array()
            .context("待发送的图片已失效，请重新粘贴")?;
        let mut parts = vec![json!({"type":"text","text":m["content"]})];
        for url in images {
            parts.push(json!({"type":"image_url","image_url":{"url":url}}));
            used += 1;
        }
        m["content"] = json!(parts);
    }
    ensure!(
        used == count_images(s),
        "图片与用户消息不匹配，请停止后重新发送"
    );
    Ok(())
}

// New appends can arrive while a provider request is in flight. Retire only
// those already in messages, leaving pending uploads for the following request.
pub(super) fn retire(s: &mut Value, cancel: bool) {
    if !s["uploads"].is_object() {
        return;
    }
    let mut uploads = s["uploads"].take();
    for key in if cancel {
        &["messages", "pending"][..]
    } else {
        &["messages"][..]
    } {
        for m in s[*key].as_array_mut().into_iter().flatten() {
            let Some(id) = m.as_object_mut().and_then(|row| row.remove("upload")) else {
                continue;
            };
            if let Some(images) = uploads.as_object_mut().unwrap().remove(text(&id)) {
                let note = if cancel {
                    "附件已撤回"
                } else {
                    "图片仅在该次请求中提供"
                };
                m["content"] = json!(format!(
                    "{}\n[{} 张{}]",
                    text(&m["content"]),
                    images.as_array().map_or(0, Vec::len),
                    note
                ));
            }
        }
    }
    if !cancel && uploads != json!({}) {
        s["uploads"] = uploads
    }
}
