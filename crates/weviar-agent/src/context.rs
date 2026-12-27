use super::text;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Map, Value};

// Token estimate for context sizing, including framing. Do not conflate with billed usage.
pub fn estimate(v: &Value) -> usize {
    tokens(weight(v))
}

// Tenths of a token are additive. Round and charge framing only once
// for the complete JSON value, even when building an array incrementally.
pub(super) fn tokens(weight: usize) -> usize {
    weight.div_ceil(10) + 8
}

pub(super) fn weight(v: &Value) -> usize {
    encoded_weight(&v.to_string())
}

pub(super) fn encoded_weight(raw: &str) -> usize {
    if raw.is_ascii() {
        return 3 * raw.len();
    }
    let ascii = raw.bytes().filter(u8::is_ascii).count();
    3 * ascii + 7 * (raw.chars().count() - ascii)
}

// The default JSON formatter uses two bytes for short escapes and six-byte Unicode escapes for the other C0 control characters.
pub(super) fn escaped_weight(ch: char) -> usize {
    match ch {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 6,
        '\0'..='\u{1f}' => 18,
        _ if ch.is_ascii() => 3,
        _ => 7,
    }
}

pub(super) fn text_weight(text: &str) -> usize {
    text.chars().map(escaped_weight).sum()
}

pub(super) fn preview(body: &str, total: usize, cap: usize, overhead: usize) -> String {
    let build = |keep: usize| {
        let head = keep * 7 / 10;
        let tail = keep - head;
        let start = body.char_indices().nth(head).map_or(body.len(), |(i, _)| i);
        let end = body.char_indices().rev().nth(tail).map_or(0, |(i, ch)| i + ch.len_utf8());
        format!("{}…已省略 {} 字符…{}", &body[..start], total - keep, &body[end..])
    };
    let mut lo = 0;
    let mut hi = total.min(cap.saturating_mul(10) / 3);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if tokens(overhead + text_weight(&build(mid))) <= cap {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    build(lo)
}

pub(super) fn fit(ms: &[Value]) -> usize {
    ms.iter().map(estimate).sum()
}

// A model can only receive its own reasoning. Some providers require an
// empty field on tool calls even when there is no reasoning to replay.
pub(super) fn apply_reasoning(msg: &mut Value, same_worker: bool, mode: &str) -> bool {
    if msg["role"] != "assistant" {
        return false;
    }
    if same_worker && mode != "omit" && (mode != "empty" || msg["reasoning_content"].is_string()) {
        return false;
    }
    if mode == "empty" && msg["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty()) {
        msg["reasoning_content"] = json!("");
        return true;
    }
    msg.as_object_mut().unwrap().remove("reasoning_content").is_some()
}

// Strip private history fields and attach each user message's situation snapshot
// once. Parts already sent with the previous snapshot are not repeated. This is
// the single place that prepares messages for a model request, delegated or not.
pub(super) fn model_messages(messages: &[Value], worker: &str, reasoning: &str) -> Vec<Value> {
    let mut result = Vec::with_capacity(messages.len());
    let mut last_context: Option<&Map<String, Value>> = None;
    for original in messages {
        let Some(fields) = original.as_object() else {
            result.push(original.clone());
            continue;
        };
        let mut msg = Value::Object(fields.iter()
            .filter(|(key, _)| !key.starts_with('_') && *key != "context" && *key != "notice")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect());
        if original["role"] == "user" {
            if let Some(context) = original.get("context").and_then(Value::as_object) {
                let mut delta = Map::new();
                if let Some(previous) = last_context {
                    for (key, value) in previous {
                        if !context.contains_key(key) && !value.is_null() {
                            delta.insert(key.clone(), Value::Null);
                        }
                    }
                }
                for (key, value) in context {
                    if last_context.and_then(|previous| previous.get(key)) != Some(value) {
                        delta.insert(key.clone(), value.clone());
                    }
                }
                last_context = Some(context);
                if !delta.is_empty() {
                    let suffix = format!("\n\n【当前情况】{}", Value::Object(delta));
                    if !append_text(&mut msg, &suffix) {
                        // Unusual content shape: keep the snapshot as an extra text message.
                        result.push(json!({"role":"user","content":suffix.trim_start_matches('\n')}));
                    }
                }
            }
        }
        apply_reasoning(&mut msg, text(&original["_worker"]) == worker, reasoning);
        result.push(msg);
    }
    result
}

fn append_text(msg: &mut Value, suffix: &str) -> bool {
    match msg.get_mut("content") {
        Some(Value::String(content)) => {
            content.push_str(suffix);
            true
        }
        Some(Value::Array(parts)) => {
            for part in parts.iter_mut() {
                if part["type"] == "text" {
                    if let Some(text) = part["text"].as_str() {
                        part["text"] = json!(format!("{text}{suffix}"));
                        return true;
                    }
                }
            }
            parts.insert(0, json!({"type":"text","text":suffix.trim_start_matches('\n')}));
            true
        }
        _ => false,
    }
}

#[derive(Debug, Default)]
pub(super) struct Usage {
    pub compacted: bool,
    pub estimate: usize,
}

// A call can only be sent together with all of its answers. Validate even
// when the whole history fits. Only rebuild groups when we need to compact.
fn groups(history: &[Value], compact: bool) -> Result<Vec<Vec<Value>>> {
    let mut groups = Vec::new();
    for chunk in history.chunk_by(|_, next| next["role"] == "tool") {
        let (first, replies) = chunk.split_first().unwrap();
        if first["role"] == "tool" {
            continue;
        }
        let mut group = compact.then(|| vec![first.clone()]);
        if let Some(calls) = first["tool_calls"].as_array() {
            for call in calls {
                let reply = replies.iter().find(|v| v["tool_call_id"] == call["id"])
                    .context("工具结果缺失，需要恢复后再继续")?;
                if let Some(rows) = &mut group {
                    rows.push(reply.clone());
                }
            }
        }
        groups.extend(group);
    }
    Ok(groups)
}

fn short_page(call: &Value, body: &str) -> Option<String> {
    let name = text(&call["function"]["name"]);
    if !matches!(name, "read_result" | "list_capabilities") {
        return None;
    }
    let mut page: Value = serde_json::from_str(body).ok()?;
    if name == "read_result" {
        let args: Value = serde_json::from_str(text(&call["function"]["arguments"])).ok()?;
        page["text"] = Value::String(page["text"].as_str()?.chars().take(240).collect());
        page["ref"] = args["ref"].clone();
        page["excerpt"] = Value::Bool(true);
    } else {
        let rows = page["matches"].as_array()?;
        if !rows.iter().all(|row| row["id"].is_string()) {
            return None;
        }
        page["matches"] = Value::Array(rows.iter().map(|row| row["id"].clone()).collect());
    }
    Some(page.to_string())
}

fn excerpt(body: &str) -> Option<String> {
    if body.len() <= 1200 {
        return None;
    }
    let data = serde_json::from_str::<Value>(body).unwrap_or_default();
    if data["task"].is_object() || data["operations"].is_array() || data["summary"].is_object() {
        return None;
    }
    let preview: String = body.chars().take(240).collect();
    Some(match data["ref"].as_str() {
        Some(reference) => json!({"ref":reference,"excerpt":true,"preview":preview}).to_string(),
        None => format!("历史结果节选，完整内容保存在会话记录。{preview}"),
    })
}

pub(super) fn prepare(history: Vec<Value>, budget: usize) -> Result<(Vec<Value>, Usage)> {
    let initial = fit(&history);
    let mut groups = groups(&history, initial > budget)?;
    if initial <= budget {
        return Ok((history, Usage { compacted: false, estimate: initial }));
    }

    let n = groups.len();
    for group in groups.iter_mut().take(n.saturating_sub(2)) {
        let (request, replies) = group.split_first_mut().unwrap();
        if let Some(calls) = request["tool_calls"].as_array() {
            for (call, reply) in calls.iter().zip(replies) {
                if let Some(short) = short_page(call, text(&reply["content"])) {
                    reply["content"] = Value::String(short);
                }
            }
        }
    }
    let mut cost: usize = groups.iter().map(|group| fit(group)).sum();
    for group in groups.iter_mut().take(n.saturating_sub(1)) {
        if cost <= budget {
            break;
        }
        for reply in &mut group[1..] {
            if let Some(short) = excerpt(text(&reply["content"])) {
                cost -= estimate(reply);
                reply["content"] = Value::String(short);
                cost += estimate(reply);
            }
        }
    }
    let messages = if cost <= budget {
        groups.into_iter().flatten().collect()
    } else {
        let messages = trim(groups, budget)?;
        cost = fit(&messages);
        ensure!(cost <= budget, "上下文仍超限");
        messages
    };
    Ok((messages, Usage { compacted: true, estimate: cost }))
}

fn trim(groups: Vec<Vec<Value>>, budget: usize) -> Result<Vec<Value>> {
    let n = groups.len();
    let mandatory = |i: usize, group: &[Value]| {
        let role = text(&group[0]["role"]);
        i + 1 == n || role == "system" || (role == "user" && group[0]["notice"] != true)
    };
    let mut used = 0;
    let mut tail = Vec::new();
    let mut middle = Vec::new();
    for (i, group) in groups.iter().enumerate() {
        if mandatory(i, group) {
            used += fit(group);
        }
    }
    ensure!(used <= budget, "用户约束或当前工具组超出模型窗口，未删除原始记录");
    let tail_limit = budget - (budget - used) / 4;
    let mut cut = false;
    for (i, group) in groups.into_iter().enumerate().rev() {
        if !mandatory(i, &group) {
            let cost = if cut { 0 } else { fit(&group) };
            if cut || used + cost > tail_limit {
                cut = true;
                if middle.len() < 24 {
                    let line = if let Some(result) = group.get(1) {
                        format!("历史工具 {}：{}", text(&group[0]["tool_calls"][0]["function"]["name"]),
                            text(&result["content"]))
                    } else {
                        text(&group[0]["content"]).to_owned()
                    };
                    middle.push(line.chars().take(180).collect::<String>());
                }
                continue;
            }
            used += cost;
        }
        tail.push((i, group));
    }
    let mut summary = String::from("历史节选（仅作参考，旧状态需要复核）");
    let mut size = weight(&json!({"role":"assistant","content":summary}));
    for line in middle.into_iter().rev() {
        let next = size + escaped_weight('\n') + text_weight(&line);
        if tokens(next) + used <= budget {
            size = next;
            summary.push('\n');
            summary.push_str(&line);
        }
    }
    let mut summary = summary.contains('\n').then(|| json!({"role":"assistant","content":summary}));
    let mut messages = Vec::new();
    let mut last = 0;
    for (i, group) in tail.into_iter().rev() {
        if i > last + 1 {
            messages.extend(summary.take());
        }
        messages.extend(group);
        last = i;
    }
    Ok(messages)
}

#[test]
fn text_budget_matches_serialized_controls_and_multibyte_content() {
    for ch in ('\0'..='\u{80}').chain("中文İ🧶\u{2028}".chars()) {
        assert_eq!(weight(&json!(ch)), weight(&json!("")) + escaped_weight(ch));
    }
}

#[test]
fn older_discovery_is_untouched_within_budget() {
    let page =
        json!({"matches":[{"id":"device.directory.get","description":"details"}],"next_cursor":16});
    let history = vec![
        json!({"role":"assistant","tool_calls":[{"id":"a","function":{"name":"list_capabilities"}}]}),
        json!({"role":"tool","tool_call_id":"a","content":page.to_string()}),
        json!({"role":"assistant","content":"ok"}),
        json!({"role":"user","content":"next"}),
    ];
    let (messages, usage) = prepare(history.clone(), 3000).unwrap();
    assert_eq!(messages, history);
    assert!(!usage.compacted);
    // Over budget the older discovery page is still reduced to IDs and cursor.
    let initial: usize = history.iter().map(estimate).sum();
    let (messages, usage) = prepare(history.clone(), initial - 8).unwrap();
    assert!(usage.compacted);
    assert_eq!(
        serde_json::from_str::<Value>(text(&messages[1]["content"])).unwrap(),
        json!({"matches":["device.directory.get"],"next_cursor":16})
    );
    assert_eq!(history[1]["content"], page.to_string());
}

#[test]
fn unpaired_legacy_results_cannot_bypass_the_window() {
    let ms = vec![json!({"role":"user","content":"继续"}), json!({"role":"tool","content":"a".repeat(1000)})];
    let (full, usage) = prepare(ms.clone(), 2000).unwrap();
    assert_eq!(full, ms);
    assert_eq!(usage.estimate, fit(&full));
    let (limited, usage) = prepare(ms, 200).unwrap();
    assert_eq!(limited, full[..1]);
    assert!(usage.compacted && usage.estimate == fit(&limited));
}

#[test]
fn pressure_preserves_corrections_and_tool_pairs() {
    let ms = vec![
        json!({"role":"system","content":"rule"}),
        json!({"role":"user","content":"first"}),
        json!({"role":"assistant","tool_calls":[{"id":"1"}]}),
        json!({"role":"tool","tool_call_id":"1","content":"x".repeat(10000)}),
        json!({"role":"user","content":"stop"}),
    ];
    assert!(prepare(ms[..3].to_vec(), 700).is_err());
    let (messages, usage) = prepare(ms, 700).unwrap();
    assert!(usage.compacted && usage.estimate <= 700);
    assert_eq!(usage.estimate, fit(&messages));
    assert_eq!(messages.last().unwrap()["content"], "stop");
}
