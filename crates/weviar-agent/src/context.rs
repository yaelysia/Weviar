use super::text;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

// Use the same JSON escaping as the provider, without retaining a second copy
// of long tool results just to measure their encoded size.
pub(super) fn json_bytes(value: &Value) -> usize {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).expect("counting JSON bytes cannot fail");
    counter.0
}

// A conservative byte budget, including framing. Do not conflate this with billed usage.
pub fn estimate(v: &Value) -> usize {
    json_bytes(v) + 8
}

pub(super) fn fit(messages: &[Value]) -> usize {
    messages.iter().map(estimate).sum()
}

pub(super) struct Prepared {
    pub messages: Vec<Value>,
    pub compacted: bool,
    pub estimate: usize,
}

// Keep a request and all its answers together. The first matching answer wins
// even when an older session contains duplicate or out-of-order results.
fn groups(history: &[Value]) -> Result<Vec<Vec<Value>>> {
    let mut groups = Vec::new();
    for chunk in history.chunk_by(|_, next| next["role"] == "tool") {
        let (request, replies) = chunk.split_first().unwrap();
        if request["role"] == "tool" {
            continue;
        }
        let mut group = vec![request.clone()];
        if let Some(calls) = request["tool_calls"].as_array() {
            for call in calls {
                let result = replies
                    .iter()
                    .find(|m| m["tool_call_id"] == call["id"])
                    .context("工具结果缺失，需要恢复后再继续")?;
                group.push(result.clone());
            }
        }
        groups.push(group);
    }
    Ok(groups)
}

fn device_field(name: &str) -> bool {
    matches!(
        name,
        "id" | "name" | "reachable" | "connection_state" | "connection"
    )
}

// Catalog pages can be condensed even without pressure. Keep receipts and
// operation schemas intact, and retain a reference to retrievable originals.
fn excerpt(call: &Value, body: &str, pressure: bool) -> Option<String> {
    let name = text(&call["function"]["name"]);
    if !pressure && name != "list_capabilities" {
        return None;
    }
    let mut page: Value = serde_json::from_str(body).ok()?;
    if name == "read_result" && page["text"].is_string() {
        let args: Value = serde_json::from_str(text(&call["function"]["arguments"])).ok()?;
        page["ref"] = args["ref"].clone();
        page["text"] = Value::String(text(&page["text"]).chars().take(240).collect());
        page["excerpt"] = Value::Bool(true);
    } else if page["result_ref"].is_string()
        && page["task"].is_null()
        && !page["operations"].is_array()
    {
        if let Some(rows) = page["devices"].as_array_mut() {
            for row in rows {
                if let Some(fields) = row.as_object_mut() {
                    fields.retain(|key, _| key == "local" || device_field(key));
                }
            }
        }
        page.as_object_mut()?.retain(|key, _| {
            device_field(key)
                || matches!(
                    key.as_str(),
                    "result_ref"
                        | "device"
                        | "devices"
                        | "version"
                        | "platform"
                        | "next_cursor"
                        | "total"
                        | "reported"
                        | "finding"
                        | "tasks"
                        | "error"
                        | "diagnostic"
                )
        });
        page["excerpt"] = Value::Bool(true);
    } else if name == "list_capabilities" {
        let rows = page["matches"].as_array()?;
        if !rows.iter().all(|row| row["id"].is_string()) {
            return None;
        }
        page["matches"] = Value::Array(rows.iter().map(|row| row["id"].clone()).collect());
    } else {
        return None;
    }
    Some(page.to_string())
}

// Only the serialized content field changes. Count escaped bytes exactly.
fn replace(reply: &mut Value, body: String, cost: &mut usize) {
    let old = std::mem::replace(&mut reply["content"], Value::String(body));
    *cost = *cost - json_bytes(&old) + json_bytes(&reply["content"]);
}

pub(super) fn prepare(history: &[Value], budget: usize) -> Result<Prepared> {
    let mut groups = groups(history)?;
    let mut cost: usize = groups.iter().map(|group| fit(group)).sum();
    let pressure = cost > budget;
    let n = groups.len();
    for group in groups.iter_mut().take(n.saturating_sub(2)) {
        let (request, replies) = group.split_first_mut().unwrap();
        if let Some(calls) = request["tool_calls"].as_array() {
            for (call, reply) in calls.iter().zip(replies) {
                if let Some(body) = excerpt(call, text(&reply["content"]), pressure) {
                    replace(reply, body, &mut cost);
                }
            }
        }
    }
    let compacted = cost > budget;
    for group in groups.iter_mut().take(n.saturating_sub(1)) {
        if cost <= budget {
            break;
        }
        for reply in &mut group[1..] {
            let body = text(&reply["content"]);
            if body.len() <= 1200
                || serde_json::from_str::<Value>(body).is_ok_and(|v| {
                    v["task"].is_object() || v["operations"].is_array() || v["summary"].is_object()
                })
            {
                continue;
            }
            let short: String = body.chars().take(240).collect();
            replace(
                reply,
                format!("历史结果节选，完整内容保存在会话记录。{short}"),
                &mut cost,
            );
        }
    }
    if cost <= budget {
        return Ok(Prepared {
            messages: groups.into_iter().flatten().collect(),
            compacted,
            estimate: cost,
        });
    }
    let messages = trim(groups, budget)?;
    let estimate = fit(&messages);
    ensure!(estimate <= budget, "上下文仍超限");
    Ok(Prepared {
        messages,
        compacted,
        estimate,
    })
}

fn trim(groups: Vec<Vec<Value>>, budget: usize) -> Result<Vec<Value>> {
    let n = groups.len();
    let keep = |i: usize, group: &[Value]| {
        i + 1 == n || matches!(text(&group[0]["role"]), "system" | "user")
    };
    let mut used: usize = groups
        .iter()
        .enumerate()
        .filter(|(i, g)| keep(*i, g))
        .map(|(_, g)| fit(g))
        .sum();
    ensure!(
        used <= budget,
        "用户约束或当前工具组超出模型窗口，未删除原始记录"
    );
    let limit = budget - (budget - used) / 4;
    let mut tail = Vec::new();
    let mut middle = Vec::new();
    for (i, group) in groups.into_iter().enumerate().rev() {
        if !keep(i, &group) {
            let size = if middle.is_empty() { fit(&group) } else { 0 };
            if !middle.is_empty() || used + size > limit {
                if middle.len() < 24 {
                    let line = if group.len() > 1 {
                        format!(
                            "历史工具 {}：{}",
                            text(&group[0]["tool_calls"][0]["function"]["name"]),
                            text(&group[1]["content"])
                        )
                    } else {
                        text(&group[0]["content"]).to_owned()
                    };
                    middle.push(line.chars().take(180).collect::<String>());
                }
                continue;
            }
            used += size;
        }
        tail.push((i, group));
    }
    let mut summary = String::from("历史节选（仅作参考，旧状态需要复核）");
    for line in middle.into_iter().rev() {
        let candidate = format!("{summary}\n{line}");
        if estimate(&json!({"role":"assistant","content":candidate})) + used <= budget {
            summary = candidate;
        }
    }
    let mut summary = summary
        .contains('\n')
        .then(|| json!({"role":"assistant","content":summary}));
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
fn older_discovery_keeps_ids_and_cursor_without_repeating_descriptions() {
    let page =
        json!({"matches":[{"id":"device.directory.get","description":"details"}],"next_cursor":16});
    let history = vec![
        json!({"role":"assistant","tool_calls":[{"id":"a","function":{"name":"list_capabilities"}}]}),
        json!({"role":"tool","tool_call_id":"a","content":page.to_string()}),
        json!({"role":"assistant","content":"ok"}),
        json!({"role":"user","content":"next"}),
    ];
    let view = prepare(&history, 3000).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(text(&view.messages[1]["content"])).unwrap(),
        json!({"matches":["device.directory.get"],"next_cursor":16})
    );
    assert_eq!(history[1]["content"], page.to_string());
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
    let view = prepare(&ms, 700).unwrap();
    assert!(view.compacted);
    assert!(view.estimate <= 700);
    assert_eq!(view.messages.last().unwrap()["content"], "stop");
    assert!(prepare(&ms[..3], 700).is_err());
}
