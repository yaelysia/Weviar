//! Error classification and repeated-query detection. These never authorize,
//! cancel or replay a write.
use super::*;
use std::hash::{Hash, Hasher};

pub(super) fn failed(v: &Value) -> bool {
    match v.get("error") {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        _ => true,
    }
}

pub(super) fn normalize(mut v: Value) -> Value {
    if !failed(&v) {
        return v;
    }
    let Some(reason) = v["error"].as_str() else {
        return v;
    };
    let inner = serde_json::from_str::<Value>(reason).unwrap_or_default();
    let reason = inner["error"].as_str().unwrap_or(reason);
    let (code, next) = if reason.contains("操作不存在或未授权") {
        (
            "unavailable",
            "未找到当前可用的操作。检查规范 ID，不能据此断定权限缺失。",
        )
    } else if reason.contains("未公布") {
        (
            "capability_not_reported",
            "先解释目标设备未公布所需能力，核对服务状态，勿直接重试同一接口。",
        )
    } else if v["status"] == "not_started" && reason.contains("缺少") && reason.contains("组件") {
        (
            "component_missing",
            "操作尚未提交。请先核对执行节点的组件安装情况。",
        )
    } else if reason.contains("超时") {
        (
            "timeout",
            "读取超时并不表示数据丢失。核对服务是否仍可用，写入结果不明时只查原收据。",
        )
    } else if reason.contains("授权") || reason.contains("用户拒绝") {
        ("permission", "核对允许使用的功能。不要换入口绕过权限。")
    } else if reason.contains("身份") || reason.contains("账户") || reason.contains("代次") {
        ("binding_changed", "停止使用旧引用，重新核实原设备和账户。")
    } else if reason.contains("参数") || v["status"] == "not_started" {
        ("invalid_arguments", "按规范参数纠正后再调用。")
    } else {
        (
            "operation_failed",
            "说明未确认之处，避免在没有新证据时反复尝试。",
        )
    };
    v["error"] = json!(reason);
    v["error_code"] = json!(code);
    v["next_action"] = json!(next);
    v
}

fn fingerprint(v: &Value) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}
fn observation(call: &Value, out: &Value) -> (u64, u64) {
    let f = &call["function"];
    let args = serde_json::from_str::<Value>(text(&f["arguments"])).unwrap_or_default();
    let mut stable = out.clone();
    if let Some(fields) = stable.as_object_mut() {
        // Sampling timestamps, round-trip time and page references change even
        // when the relevant service is still in exactly the same state.
        for k in ["checked_at", "last_seen", "confirmed_at", "elapsed_ms", "ref"] {
            fields.remove(k);
        }
        if f["name"] == "find_sessions" {
            for row in fields
                .get_mut("active")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                if let Some(m) = row.as_object_mut() {
                    m.remove("target");
                }
            }
        }
        if f["name"] == "get_device_status" {
            fields.remove("resources");
        }
    }
    (fingerprint(&json!([f["name"], args])), fingerprint(&stable))
}

// A new user instruction starts a fresh comparison window. Registered waits
// do not participate: they are not repeated queries.
pub(super) fn complete(s: &mut Value, answers: &mut [Value]) {
    let Some(calls) = actions::pending(s) else {
        return;
    };
    if calls.len() != answers.len() || answers.is_empty() {
        return;
    }
    if !s["activity"].is_object() {
        s["activity"] = json!({})
    }
    s["activity"]["tools"] = json!(count(&s["activity"], "tools") + calls.len() as u64);
    let p = s["progress"].take();
    let mut recent: Vec<Value> = p["recent"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry["key"].is_string() && entry["value"].is_string())
        .collect();
    let mut close = false;
    for (call, response) in calls.iter().zip(answers.iter_mut()) {
        let name = text(&call["function"]["name"]);
        if matches!(name, "wait_for_event" | "watch_session" | "refresh_agent") {
            continue;
        }
        let Ok(mut out) = serde_json::from_str::<Value>(text(&response["content"])) else {
            continue;
        };
        let (key, value) = observation(call, &out);
        let (key, value) = (key.to_string(), value.to_string());
        let existing = recent.iter().position(|entry| text(&entry["key"]) == key);
        let streak = match existing {
            Some(index) => {
                let same = text(&recent[index]["value"]) == value;
                let mut entry = recent.remove(index);
                let n = if same {
                    super::count(&entry, "count").saturating_add(1)
                } else {
                    1
                };
                entry["value"] = json!(value);
                entry["count"] = json!(n);
                recent.push(entry);
                n
            }
            None => {
                recent.push(json!({"key":key,"value":value,"count":1}));
                1
            }
        };
        if recent.len() > 16 {
            let drop_count = recent.len() - 16;
            recent.drain(0..drop_count);
        }
        if streak >= 3 {
            if let Some(fields) = out.as_object_mut() {
                fields.insert(
                    "note".into(),
                    json!(format!("同样的查询已连续 {streak} 次返回相同结果")),
                );
                response["content"] = json!(out.to_string());
            }
        }
        close |= streak >= 6;
    }
    s["progress"] = json!({
        "recent": recent,
        "close": close,
    });
}
