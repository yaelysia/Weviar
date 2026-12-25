use super::text;
use anyhow::{ensure, Result};
use serde_json::{json, Map, Value};

// Token estimate for context sizing, including framing. Do not conflate with billed usage.
pub fn estimate(v: &Value) -> usize {
    let raw = v.to_string();
    let ascii = raw.bytes().filter(u8::is_ascii).count();
    let other = raw.chars().count() - ascii;
    (ascii * 3 + other * 7 + 9) / 10 + 8
}

fn fit(ms: &[Value]) -> usize {
    ms.iter().map(estimate).sum()
}

// Strip private history fields and attach each user message's situation snapshot
// once. Parts already sent with the previous snapshot are not repeated. This is
// the single place that prepares messages for a model request, delegated or not.
pub(super) fn model_messages(messages: &[Value], worker: &str, reasoning: &str) -> Vec<Value> {
    let mut result = Vec::with_capacity(messages.len());
    let mut last_context: Option<Map<String, Value>> = None;
    for original in messages {
        let mut msg = original.clone();
        let source = text(&original["_worker"]).to_owned();
        if original["role"] == "user" {
            if let Some(context) = original.get("context").and_then(Value::as_object) {
                let mut delta = Map::new();
                for (key, value) in context {
                    if last_context.as_ref().and_then(|previous| previous.get(key)) != Some(value) {
                        delta.insert(key.clone(), value.clone());
                    }
                }
                last_context = Some(context.clone());
                if !delta.is_empty() {
                    let suffix = format!(
                        "\n\n【当前情况】{}",
                        Value::Object(delta).to_string()
                    );
                    if !append_text(&mut msg, &suffix) {
                        // Unusual content shape: keep the snapshot as an extra text message.
                        result.push(json!({"role":"user","content":suffix.trim_start_matches('\n')}));
                    }
                }
            }
        }
        if original["role"] == "assistant" {
            match reasoning {
                "omit" => {
                    if let Some(fields) = msg.as_object_mut() {
                        fields.remove("reasoning_content");
                    }
                }
                "empty" => {
                    let has_tools = msg["tool_calls"]
                        .as_array()
                        .is_some_and(|calls| !calls.is_empty());
                    let keep = source == worker
                        && msg.get("reasoning_content").is_some_and(Value::is_string);
                    if !keep {
                        if let Some(fields) = msg.as_object_mut() {
                            fields.remove("reasoning_content");
                        }
                    }
                    if has_tools && !msg.get("reasoning_content").is_some_and(Value::is_string) {
                        if let Some(fields) = msg.as_object_mut() {
                            fields.insert("reasoning_content".into(), json!(""));
                        }
                    }
                }
                _ => {
                    if source != worker {
                        if let Some(fields) = msg.as_object_mut() {
                            fields.remove("reasoning_content");
                        }
                    }
                }
            }
        }
        if let Some(fields) = msg.as_object_mut() {
            fields.retain(|key, _| !key.starts_with('_') && key != "context" && key != "notice");
        }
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

fn groups(ms: &[Value]) -> Result<Vec<Vec<Value>>> {
    let mut groups = vec![];
    let mut i = 0;
    while i < ms.len() {
        let first = &ms[i];
        i += 1;
        if first["role"] == "tool" {
            continue;
        }
        let mut group = vec![first.clone()];
        if let Some(calls) = first["tool_calls"].as_array() {
            let start = i;
            while i < ms.len() && ms[i]["role"] == "tool" {
                i += 1
            }
            for c in calls {
                let result = ms[start..i].iter().find(|m| m["tool_call_id"] == c["id"]);
                ensure!(result.is_some(), "工具结果缺失，需要恢复后再继续");
                group.push(result.unwrap().clone())
            }
        }
        groups.push(group);
    }
    Ok(groups)
}
pub fn prepare(history: &[Value], budget: usize) -> Result<Value> {
    let mut gs = groups(history)?;
    let initial: usize = gs.iter().map(|g| fit(g)).sum();
    if initial <= budget {
        return Ok(json!({"messages":history.to_vec(),"compacted":false,"estimate":initial}));
    }
    // Repeated catalog pages are bulky. Over budget, keep the discovered IDs
    // and cursor; keep retrievable references for older snapshots. Never trim
    // task receipts.
    let earlier = gs.len().saturating_sub(2);
    for group in &mut gs[..earlier] {
        let (request, replies) = group.split_first_mut().unwrap();
        let Some(calls) = request["tool_calls"].as_array() else {
            continue;
        };
        for (call, reply) in calls.iter().zip(replies) {
            let name = text(&call["function"]["name"]);
            let Ok(mut page) = serde_json::from_str::<Value>(text(&reply["content"])) else {
                continue;
            };
            if name == "read_result" && page["text"].is_string() {
                if let Ok(args) =
                    serde_json::from_str::<Value>(text(&call["function"]["arguments"]))
                {
                    page["ref"] = args["ref"].clone();
                    page["text"] = json!(text(&page["text"]).chars().take(240).collect::<String>());
                    page["excerpt"] = json!(true);
                    reply["content"] = json!(page.to_string());
                }
                continue;
            }
            if page["result_ref"].is_string()
                && page["task"].is_null()
                && !page["operations"].is_array()
            {
                if let Some(rows) = page["devices"].as_array_mut() {
                    for row in rows {
                        if let Some(fields) = row.as_object_mut() {
                            fields.retain(|k, _| {
                                matches!(
                                    k.as_str(),
                                    "id" | "name"
                                        | "local"
                                        | "reachable"
                                        | "connection_state"
                                        | "connection"
                                )
                            });
                        }
                    }
                }
                if let Some(fields) = page.as_object_mut() {
                    fields.retain(|k, _| {
                        matches!(
                            k.as_str(),
                            "result_ref"
                                | "id"
                                | "device"
                                | "name"
                                | "devices"
                                | "reachable"
                                | "connection_state"
                                | "connection"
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
                }
                page["excerpt"] = json!(true);
                reply["content"] = json!(page.to_string());
                continue;
            }
            if name != "list_capabilities" {
                continue;
            }
            let Some(rows) = page["matches"].as_array() else {
                continue;
            };
            if rows.iter().all(|r| r["id"].is_string()) {
                page["matches"] = Value::Array(rows.iter().map(|r| r["id"].clone()).collect());
                reply["content"] = json!(page.to_string());
            }
        }
    }
    let mut cost: usize = gs.iter().map(|g| fit(g)).sum();
    let compacted = true;
    if cost > budget {
        let n = gs.len();
        for (i, g) in gs.iter_mut().enumerate() {
            if cost <= budget {
                break;
            }
            for m in g.iter_mut().skip(1) {
                let body = text(&m["content"]);
                if body.len() > 1200 && i + 1 < n {
                    if serde_json::from_str::<Value>(body).is_ok_and(|v| {
                        v["task"].is_object()
                            || v["operations"].is_array()
                            || v["summary"].is_object()
                    }) {
                        continue;
                    }
                    let before = estimate(m);
                    m["content"] = json!(format!(
                        "历史结果节选，完整内容保存在会话记录。{}",
                        body.chars().take(240).collect::<String>()
                    ));
                    cost = cost.saturating_sub(before).saturating_add(estimate(m));
                }
            }
        }
    }
    let mut messages = vec![];
    if cost <= budget {
        messages.extend(gs.into_iter().flatten())
    } else {
        let mut tail = vec![];
        let mut used = 0;
        let mut middle = vec![];
        for (i, g) in gs.iter().enumerate() {
            if matches!(text(&g[0]["role"]), "system" | "user") || i + 1 == gs.len() {
                used += fit(g)
            }
        }
        ensure!(
            used <= budget,
            "用户约束或当前工具组超出模型窗口，未删除原始记录"
        );
        let room = budget - used;
        let mut cut = false;
        for (i, g) in gs.iter().enumerate().rev() {
            let keep = matches!(text(&g[0]["role"]), "system" | "user") || i + 1 == gs.len();
            if !keep && (cut || used + fit(g) > budget - room / 4) {
                cut = true;
                let line = if g.len() > 1 {
                    format!(
                        "历史工具 {}：{}",
                        text(&g[0]["tool_calls"][0]["function"]["name"]),
                        text(&g[1]["content"])
                    )
                } else {
                    text(&g[0]["content"]).to_owned()
                };
                middle.push(line.chars().take(180).collect::<String>());
            } else {
                if !keep {
                    used += fit(g)
                }
                tail.push((i, g))
            }
        }
        let mut summary = String::from("历史节选（仅作参考，旧状态需要复核）");
        for line in middle.iter().take(24).rev() {
            let candidate = format!("{summary}\n{line}");
            if estimate(&json!({"role":"assistant","content":candidate})) + used <= budget {
                summary = candidate
            }
        }
        let mut summary = summary
            .contains('\n')
            .then(|| json!({"role":"assistant","content":summary}));
        let mut last = 0;
        for (idx, g) in tail.into_iter().rev() {
            if idx > last + 1 {
                messages.extend(summary.take())
            }
            messages.extend(g.iter().cloned());
            last = idx;
        }
    }
    let size = fit(&messages);
    ensure!(size <= budget, "上下文仍超限");
    Ok(json!({"messages":messages,"compacted":compacted,"estimate":size}))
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
    let view = prepare(&history, 3000).unwrap();
    assert_eq!(view["messages"], json!(history));
    // Over budget the older discovery page is still reduced to IDs and cursor.
    let initial: usize = history.iter().map(estimate).sum();
    let view = prepare(&history, initial - 8).unwrap();
    assert_eq!(view["compacted"], true);
    assert_eq!(
        serde_json::from_str::<Value>(text(&view["messages"][1]["content"])).unwrap(),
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
    assert_eq!(view["compacted"], true);
    assert!(view["estimate"].as_u64().unwrap() <= 700);
    assert_eq!(
        view["messages"].as_array().unwrap().last().unwrap()["content"],
        "stop"
    );
    assert!(prepare(&ms[..3], 700).is_err());
}
