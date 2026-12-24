//! Turn-local evidence for the next decision. These fingerprints are only for
//! comparing observations. They never authorize, cancel or replay a write.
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
    let (code, next) = if reason.contains("未公布") {
        (
            "capability_not_reported",
            "先解释目标设备未公布所需能力，核对服务状态，勿直接重试同一接口。",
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
        for k in [
            "checked_at",
            "last_seen",
            "confirmed_at",
            "elapsed_ms",
            "result_ref",
            "ref",
        ] {
            fields.remove(k);
        }
        if f["name"] == "get_device_status" {
            fields.remove("resources");
        }
    }
    (fingerprint(&json!([f["name"], args])), fingerprint(&stable))
}

// Observe a complete result group, including approvals and durable wakeups.
// A new user instruction starts a fresh comparison window.
pub(super) fn complete(s: &mut Value, answers: &[Value]) {
    let Some(calls) = actions::pending(s) else {
        return;
    };
    if calls.len() != answers.len() || answers.is_empty() {
        return;
    }
    let mut p = s["progress"].take();
    if !p.is_object() {
        p = json!({})
    }
    let mut recent = p["recent"].as_array().cloned().unwrap_or_default();
    let mut changed = false;
    let mut discovered = true;
    let mut failures = true;
    let mut verify = false;
    let mut waiting = false;
    let mut verified = false;
    let mut diagnostic = false;
    let mut off_target = false;
    for (call, response) in calls.iter().zip(answers) {
        let Ok(out) = serde_json::from_str::<Value>(text(&response["content"])) else {
            continue;
        };
        let name = text(&call["function"]["name"]);
        discovered &= matches!(name, "list_capabilities" | "describe_capability");
        failures &= failed(&out);
        verify |= out["accepted"] == true || out["task"].is_object();
        verified |=
            out["observation"]["phase"].is_string() || out["finding"] == "session_list_read";
        diagnostic |= out["finding"].is_string() || out["error_code"] == "capability_not_reported";
        waiting |= name == "wait_for_event" || name == "refresh_agent";
        if let (Some(focus), Some(device)) = (
            s["focus"].as_str(),
            out["device"]
                .as_str()
                .or_else(|| out["id"].as_str().filter(|_| name == "get_device_status")),
        ) {
            off_target |= focus != device
        }
        let (key, value) = observation(call, &out);
        let previous = recent.iter().rev().find(|item| item[0] == key);
        changed |= previous.is_none_or(|v| v[1] != value);
        recent.push(json!([key, value]));
    }
    if recent.len() > 16 {
        recent.drain(..recent.len() - 16);
    }
    let streak = |k: &str, yes: bool| if yes { count(&p, k) + 1 } else { 0 };
    let stagnant = streak("stagnant", !changed && !waiting && !verify);
    let errors = streak("errors", failures);
    let catalog = streak("catalog", discovered);
    let phase = if verified {
        "verified"
    } else if verify {
        "verify"
    } else if diagnostic {
        "diagnosis"
    } else if failures {
        "blocked"
    } else if discovered {
        "discovery"
    } else {
        "observed"
    };
    let close = stagnant >= 3 || (errors >= 3 && !changed);
    s["progress"] = json!({"phase":phase,"recent":recent,"stagnant":stagnant,"errors":errors,
        "catalog":catalog,"off_target":off_target,"close":close});
}

pub(super) fn guide(s: &Value, messages: &mut [Value]) {
    let Some(header) = messages.first_mut().filter(|m| m["role"] == "system") else {
        return;
    };
    let p = &s["progress"];
    let mut guide = String::new();
    if let Some(id) = s["focus"].as_str() {
        guide.push_str(&format!("用户提到的设备 ID 为 {id}。"));
    }
    if p["off_target"] == true {
        guide.push_str("上次读取涉及其他设备，请检查是否偏离指定目标。")
    }
    if count(p, "catalog") >= 2 {
        guide.push_str("已连续查询目录。优先直接使用已知操作或一次获取所需参数，不要遍历无关工具。")
    }
    if count(p, "stagnant") > 0 || count(p, "errors") > 0 {
        guide.push_str(
            "上轮没有取得新结果或遇到错误。按已有证据先回答，只有新方法能改变结论时才继续。",
        )
    }
    guide.push_str(match text(&p["phase"]) {
        "verify" => "上一步仅受理。核实原回执或等待结果，不能重复提交，也不能宣称已完成。",
        "verified" => "已取得验证结果，先回答用户，说明验证的范围和仍未确认的部分。",
        "diagnosis" => "已有诊断证据，先说明直接原因和不确定之处，再决定是否需要进一步检查。",
        _ => "",
    });
    if !guide.is_empty() {
        header["content"] = json!(format!("{}\n{guide}", text(&header["content"])))
    }
}
