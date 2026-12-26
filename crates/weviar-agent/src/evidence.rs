//! Keep find_sessions candidates addressable by watch_session.
use super::*;

fn fields(row: &Value, names: &[&str]) -> Value {
    let mut v = json!({});
    for &k in names {
        if let Some(x) = row.get(k).filter(|x| !x.is_null()) {
            v[k] = x.clone()
        }
    }
    v
}

pub(super) fn observe(s: &mut Value, op: &str, r: &mut Value, seq: usize) {
    if op != "find_sessions" || progress::failed(r) {
        return;
    }
    // Calls in one parallel group can cover several devices. Replace only
    // the matching device and project, never discard a sibling's reference.
    let mut targets = s["targets"].as_array().cloned().unwrap_or_default();
    targets.retain(|row| row["device"] != r["device"] || row["project_id"] != r["project_id"]);
    if let Some(rows) = r["active"].as_array_mut() {
        for (i, row) in rows.iter_mut().enumerate() {
            row["target"] = json!(format!("s{seq}-{}", i + 1));
            targets.push(fields(
                row,
                &[
                    "target",
                    "provider",
                    "device",
                    "project_id",
                    "project",
                    "phase",
                    "identity",
                    "session_ref",
                    "task",
                    "cursor",
                    "watchable",
                ],
            ));
            if let Some(object) = row.as_object_mut() {
                object.remove("identity");
            }
        }
    }
    if targets.len() > 12 {
        targets.drain(..targets.len() - 12);
    }
    s["targets"] = json!(targets);
}
