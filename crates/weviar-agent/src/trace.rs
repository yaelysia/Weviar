//! Panel-only activity. Resolve call/result pairs on demand from the local journal.
//! Never expose the provider request, private model fields, or the session store.
use super::*;

pub(super) fn ongoing(host: &dyn Host, s: &Value) -> Value {
    if !matches!(text(&s["state"]), "Running" | "WaitingTool") {
        return Value::Null;
    }
    let Some(calls) = actions::pending(s) else {
        return Value::Null;
    };
    let n = s["answers"].as_array().map_or(0, Vec::len);
    json!(calls
        .iter()
        .skip(n)
        .map(|call| {
            let mut args = serde_json::from_str::<Value>(text(&call["function"]["arguments"]))
                .unwrap_or_default();
            sanitize(&mut args);
            let mut p = serde_json::to_string_pretty(&args).unwrap_or_default();
            if p.chars().count() > 1600 {
                p = format!("{}…", p.chars().take(1600).collect::<String>())
            }
            json!({"name":actions::label(host, call),"arguments":p})
        })
        .collect::<Vec<_>>())
}

pub(super) fn mark(s: &mut Value, slot: usize, elapsed: u64, note: String) {
    let at = s["messages"].as_array().unwrap().len() - 1;
    let e = s["events"].as_array_mut().unwrap().last_mut().unwrap();
    e["trace"] = json!([at, slot]);
    e["elapsed_ms"] = json!(elapsed);
    if !note.is_empty() {
        e["note"] = json!(note)
    }
}

pub(super) fn note(op: &str, r: &Value) -> String {
    if progress::failed(r) {
        return text(&r["next_action"]).chars().take(150).collect();
    }
    if op == "find_sessions" && r["active"].is_array() {
        let count = r["active"].as_array().unwrap().len();
        let extra = if ["claude", "codex"]
            .iter()
            .any(|k| r["coverage"][*k]["complete"] != true)
        {
            "，部分范围未核实"
        } else {
            ""
        };
        return format!("找到 {count} 个活跃对象{extra}");
    }
    if op == "read_result" {
        if let Some(matches) = r["matches"].as_array() {
            let total = r["total"].as_u64().unwrap_or(matches.len() as u64);
            return if total as usize > matches.len() {
                format!("按关键字查找，命中 {total} 处，返回 {} 处", matches.len())
            } else {
                format!("按关键字查找，命中 {total} 处")
            };
        }
        let offset = count(r, "offset");
        let end = offset + text(&r["text"]).chars().count() as u64;
        return format!(
            "读取第 {offset} 至 {end} 字符，共 {} 字符",
            count(r, "chars")
        );
    }
    if r["accepted"] == true {
        return "已受理，尚未确认完成".into();
    }
    if let Some(code) = r["exit_code"].as_i64() {
        return format!("命令退出码 {code}");
    }
    if let Some(phase) = r["phase"].as_str() {
        return format!("当前状态 {}", phase.chars().take(60).collect::<String>());
    }
    for (key, label) in [
        ("devices", "台设备"),
        ("projects", "个项目"),
        ("sessions", "个会话"),
        ("tasks", "条任务"),
        ("matches", "个匹配操作"),
        ("operations", "项操作说明"),
        ("entries", "个条目"),
    ] {
        if let Some(rows) = r[key].as_array() {
            return format!("本次返回 {} {label}", rows.len());
        }
    }
    String::new()
}

fn prefixed_token(text: &str, prefix: &str, allowed: impl Fn(u8) -> bool, min: usize) -> bool {
    text.match_indices(prefix).any(|(at, _)| {
        if text[..at]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return false;
        }
        text[at + prefix.len()..]
            .bytes()
            .take_while(|b| allowed(*b))
            .count()
            >= min
    })
}

fn has_private_key_header(lower: &str) -> bool {
    let mut rest = lower;
    while let Some(at) = rest.find("-----begin ") {
        let after = &rest[at + 11..];
        let line = after.split('\n').next().unwrap_or(after);
        if line.contains("private key-----") {
            return true;
        }
        rest = after;
    }
    false
}

pub(super) fn sensitive_text(val: &str) -> bool {
    let lower = val.to_ascii_lowercase();
    let provider_prefix = ["ghp_", "gho_", "ghs_", "github_pat_", "glpat-", "xoxb-", "xoxp-"]
        .iter()
        .any(|prefix| prefixed_token(&lower, prefix, |_| true, 0));
    provider_prefix
        || prefixed_token(&lower, "sk-", |b| b.is_ascii_alphanumeric(), 16)
        || prefixed_token(
            val,
            "AKIA",
            |b| b.is_ascii_uppercase() || b.is_ascii_digit(),
            16,
        )
        || has_private_key_header(&lower)
        || [
            "data:image/",
            "authorization:",
            "bearer ",
            "api_key=",
            "password=",
            "sk-proj-",
            "sk-ant-",
            "api-key:",
            "api_key\":",
            "password\":",
            "access_token\":",
        ]
        .iter()
        .any(|k| lower.contains(k))
        || (val.len() > 512
            && val
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+/=_-".contains(&c)))
}

pub(super) fn sanitize(v: &mut Value) {
    match v {
        Value::Object(o) => {
            for (k, field) in o {
                let key = k.to_ascii_lowercase().replace('-', "_");
                if matches!(
                    key.as_str(),
                    "key"
                        | "sealed"
                        | "data_url"
                        | "inline_images"
                        | "image_url"
                        | "reasoning"
                        | "reasoning_content"
                        | "thinking"
                        | "credentials"
                        | "password"
                        | "token"
                        | "authorization"
                        | "cookie"
                        | "set_cookie"
                        | "apikey"
                        | "passphrase"
                        | "bearer"
                ) || [
                    "password",
                    "api_key",
                    "secret",
                    "private_key",
                    "access_token",
                    "refresh_token",
                    "auth_token",
                    "accesstoken",
                    "refreshtoken",
                    "authtoken",
                    "session_token",
                    "sessiontoken",
                    "id_token",
                    "idtoken",
                    "privatekey",
                ]
                .iter()
                .any(|s| key.contains(s))
                {
                    *field = json!("[已隐藏]");
                } else {
                    sanitize(field)
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                sanitize(item)
            }
        }
        Value::String(val) => {
            if sensitive_text(val) {
                *v = json!("[已隐藏敏感内容或媒体]")
            }
        }
        _ => {}
    }
}

// Older releases kept only the operation name on the event. Only pair a legacy
// event when the sequence of calls for that operation matches exactly.
fn locate(host: &dyn Host, s: &Value, e: &Value) -> Result<(usize, usize)> {
    if let (Some(at), Some(slot)) = (e["trace"][0].as_u64(), e["trace"][1].as_u64()) {
        return Ok((at as usize, slot as usize));
    }
    let name = text(&e["text"]).split(" · ").next().unwrap_or_default();
    let events = s["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["kind"] == "tool" && text(&v["text"]).split(" · ").next() == Some(name))
        .collect::<Vec<_>>();
    let mut pairs = vec![];
    for (at, m) in s["messages"].as_array().unwrap().iter().enumerate() {
        if let Some(calls) = m["tool_calls"].as_array() {
            for (slot, c) in calls.iter().enumerate() {
                // Older sessions labelled direct tools by their function name.
                if actions::label(host, c) == name || text(&c["function"]["name"]) == name {
                    pairs.push((at, slot))
                }
            }
        }
    }
    ensure!(pairs.len() == events.len(), "这条旧记录无法准确匹配原调用");
    let pos = events
        .iter()
        .position(|v| v["seq"] == e["seq"])
        .context("未找到调用记录")?;
    Ok(pairs[pos])
}

pub(super) fn details(host: &dyn Host, g: &Inner, s: &Value, req: &Value) -> Result<Value> {
    let seq = count(req, "seq") as usize;
    ensure!(
        seq > count(s, "retired_refs") as usize,
        "原结果的授权已变化"
    );
    let e = &s["events"][seq - 1];
    ensure!(e["kind"] == "tool" && e["seq"] == seq, "未找到工具记录");
    let (at, slot) = locate(host, s, e)?;
    let history = s["messages"].as_array().context("记录已失效")?;
    let call = &history[at]["tool_calls"][slot];
    let answer = if at + 1 == history.len() {
        &s["answers"][slot]
    } else {
        history.get(at + 1 + slot).context("尚未取得工具结果")?
    };
    ensure!(
        answer["role"] == "tool" && answer["tool_call_id"] == call["id"],
        "工具结果不匹配"
    );
    let offset = count(req, "offset") as usize;
    let name = text(&req["section"]);
    if offset > 0 {
        use rusqlite::OptionalExtension;
        // Only share an already sanitized page while the session version still matches.
        let cached: Option<String> = g.db.query_row(
            "SELECT substr(p.body,?+1,8193) FROM tool_page p JOIN session_list s ON p.version=s.version
             WHERE s.id=? AND p.seq=? AND p.section=?",
            params![offset, text(&s["id"]), seq, name], |r| r.get(0)
        ).optional()?;
        if let Some(raw) = cached {
            let mut chars = raw.chars();
            let page: String = chars.by_ref().take(8192).collect();
            let next = chars.next().map(|_| offset + 8192);
            return Ok(json!({"operation":actions::label(host, call),"text":page,"next":next}));
        }
    }
    let mut section = match req["section"].as_str() {
        Some("arguments") => serde_json::from_str::<Value>(text(&call["function"]["arguments"]))
            .unwrap_or(json!("[参数格式无效]")),
        Some("result") => {
            let mut result: Value = serde_json::from_str(text(&answer["content"]))?;
            let reference = format!("r{seq}");
            if result["ref"] == reference || result["result_ref"] == reference {
                let body: String =
                    g.db.query_row(
                        "SELECT body FROM results WHERE session=? AND ref=?",
                        params![text(&s["id"]), reference],
                        |row| row.get(0),
                    )
                    .context("原结果已失效")?;
                let observation = result["observation"].clone();
                result = serde_json::from_str(&body)?;
                if !observation.is_null() && result.is_object() {
                    result["observation"] = observation
                }
            }
            result
        }
        _ => bail!("请选择调用参数或返回结果"),
    };
    sanitize(&mut section);
    let raw = serde_json::to_string_pretty(&section)?;
    if (8193..=8 * 1024 * 1024).contains(&raw.len()) {
        g.db.execute("DELETE FROM tool_page", [])?;
        g.db.execute(
            "INSERT INTO tool_page SELECT version,?,?,? FROM session_list WHERE id=?",
            params![seq,name,&raw,text(&s["id"])],
        )?;
    }
    ensure!(offset <= raw.len(), "结果位置无效");
    let mut chars = raw.chars().skip(offset);
    let page: String = chars.by_ref().take(8192).collect();
    let next = chars.next().map(|_| offset + 8192);
    Ok(json!({"operation":actions::label(host, call),"text":page,"next":next}))
}
