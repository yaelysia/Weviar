//! Preserve the small typed part of an observation before paging its raw payload.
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

fn compact(op: &str, r: &Value) -> Option<Value> {
    if progress::failed(r) {
        return None;
    }
    let (key, names): (&str, &[&str]) = match op {
        "list_projects" | "project.workspace.list" => ("projects", &["id", "name"]),
        "project.agent.sessions" => (
            "sessions",
            &[
                "session_ref",
                "task",
                "phase",
                "id",
                "native_project_id",
                "updated_at",
            ],
        ),
        "agent.claude.sessions" => ("sessions", &["session_id", "phase", "last_modified"]),
        "list_capabilities" => ("matches", &["id", "group", "inputSchema"]),
        "task.record.list" => ("tasks", &["phase", "task"]),
        "describe_capability" => ("operations", &["id", "inputSchema"]),
        "task.record.get" => return Some(fields(r, &["phase", "task"])),
        "agent.claude.state" if r["state"].is_object() => {
            let mut brief = fields(
                &r["state"],
                &[
                    "phase",
                    "session_id",
                    "connected",
                    "cli_alive",
                    "updated_at",
                ],
            );
            if let Some(msg) = r["messages"]
                .as_array()
                .and_then(|a| a.iter().rev().find(|m| m["kind"] == "assistant"))
            {
                brief["last_reply"] =
                    json!(text(&msg["text"]).chars().take(400).collect::<String>());
            }
            return Some(brief);
        }
        _ => return None,
    };
    let rows = r[key].as_array()?;
    let mut items = Vec::new();
    let mut size = 0;
    for row in rows.iter().take(32) {
        let mut item = fields(row, names);
        if key == "projects" {
            item["project_id"] = item["id"].take();
            item.as_object_mut()?.remove("id");
            item["directories"]=json!(row["directories"].as_array().into_iter().flatten().take(8)
                .map(|d|json!({"directory_id":d["id"],"device":d["device_name"],"online":d["device_online"]})).collect::<Vec<_>>());
        }
        size += context::json_bytes(&item);
        if size > 4800 {
            break;
        }
        items.push(item)
    }
    let mut out = fields(r, &["total", "next_cursor"]);
    out["omitted"] = json!(rows.len() - items.len());
    out[key] = json!(items);
    Some(out)
}

pub(super) fn observe(s: &mut Value, op: &str, r: &mut Value, seq: usize) -> Option<Value> {
    if op == "find_sessions" && !progress::failed(r) {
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
                row.as_object_mut()?.remove("identity");
            }
        }
        if !targets.is_empty()
            && s["skills"]
                .as_array()
                .is_some_and(|v| v.iter().any(|k| k == "持续跟踪"))
        {
            s["tracking"] = json!("located");
        }
        if targets.is_empty() && s["tracking"] == "located" {
            s["tracking"] = Value::Null
        }
        if targets.len() > 12 {
            targets.drain(..targets.len() - 12);
        }
        s["targets"] = json!(targets);
    }
    let brief = compact(op, r)?;
    if !matches!(op, "list_capabilities" | "describe_capability")
        && context::json_bytes(&brief) <= 3000
    {
        if !s["facts"].is_object() {
            s["facts"] = json!({})
        }
        s["facts"][op] = brief.clone();
    }
    Some(brief)
}

// Interval union for immutable snapshots. Different offsets can still be the same evidence.
pub(super) fn cover(s: &mut Value, key: &str, start: u64, end: u64) -> bool {
    if end <= start {
        return false;
    }
    if !s["coverage"].is_object() {
        s["coverage"] = json!({})
    }
    let mut spans: Vec<(u64, u64)> =
        serde_json::from_value(s["coverage"][key].take()).unwrap_or_default();
    let fresh = !spans.iter().any(|(a, b)| *a <= start && *b >= end);
    spans.push((start, end));
    spans.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (a, b) in spans {
        if let Some(last) = merged.last_mut().filter(|last| last.1 >= a) {
            last.1 = last.1.max(b)
        } else {
            merged.push((a, b))
        }
    }
    s["coverage"][key] = json!(merged);
    fresh
}

#[test]
fn offset_changes_do_not_make_old_evidence_new() {
    let mut s = json!({});
    assert!(cover(&mut s, "a", 0, 2000));
    assert!(cover(&mut s, "a", 2000, 4000));
    assert!(!cover(&mut s, "a", 1000, 3000));
    assert!(cover(&mut s, "a", 3000, 5000));
    assert!(cover(&mut s, "b", 1000, 3000));
}
