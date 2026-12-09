//! M0 adapters for existing node services. Never route based on shared
//! metadata alone. Storage locations and remote management keep their
//! distinct SSH-account semantics.
use super::{manage, storage, Node};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::BTreeMap;
mod m1;
mod m2;
mod m3;
mod m4;

fn identity(node: &Node, local: &Value) -> String {
    let device = node.device();
    local["endpoint"].as_str().filter(|s| !s.is_empty())
        .or_else(|| device["endpoint"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("local").to_owned()
}

pub(super) fn snapshot(node: &Node) -> Result<Vec<Value>> {
    let local = node.local()?;
    let local_id = identity(node,&local);
    let mut directory: BTreeMap<String,Value> = node.peers.directory(&local,None)?.0
        .into_iter().filter_map(|v| {
            let id = v["id"].as_str()?.to_owned();
            (id != local_id).then_some((id,v))
        }).collect();
    let mesh = node.mesh_panel();
    let mut members: BTreeMap<&str, &Value> = mesh["members"].as_array().into_iter().flatten()
        .filter(|m| m["local"] != true).filter_map(|m| Some((m["endpoint"].as_str()?, m))).collect();
    members.remove(local_id.as_str());
    let pending = mesh["migration_pending"].as_array();
    let mut rows = vec![json!({"id":local_id,"name":local["name"],"platform":local["platform"],
        "version":local["version"],"membership":if mesh["domain"].is_string() {"active"}else{"none"},"local":true,"paired":false,"connection_state":"local","reachable":true,
        "capabilities":local["capabilities"],"capability_source":"local","ssh_account":local["ssh_account"],
        "resources":node.resources.value(),"rclone_present":storage::rclone::program(&node.app).is_some()})];
    let now: DateTime<Utc> = std::time::SystemTime::now().into();
    for peer in node.peers.panel() {
        let Some(id) = peer["endpoint"].as_str() else { continue };
        if id == local_id { continue; }
        let member = members.remove(id);
        if member.is_none() && !pending.is_some_and(|ids| ids.iter().any(|v| v == id)) { continue; }
        let shared = directory.remove(id).unwrap_or_default();
        let current = &peer["result"]["node"];
        let reported = if current.is_object() { current } else { &peer["last_node"] };
        let checked = peer["last_checked"].as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok());
        let fresh = checked.is_some_and(|t| (0..120).contains(&now.signed_duration_since(t).num_seconds()));
        let state = if !fresh { "unknown" } else if current.is_object() { "online" }
            else if peer["result"]["ssh_connected"] == true { "ssh_only" } else { "offline" };
        let (caps, source) = if current["capabilities"].is_array() {
            (&current["capabilities"], if fresh {"verified_probe"} else {"last_probe"})
        } else if peer["last_node"]["capabilities"].is_array() {
            (&peer["last_node"]["capabilities"], "last_probe")
        } else {
            (&shared["capabilities"], "shared_directory")
        };
        let name = reported["name"].as_str().filter(|s| !s.is_empty())
            .or_else(|| member.and_then(|m| m["name"].as_str()))
            .or_else(|| shared["name"].as_str()).or_else(|| peer["name"].as_str().filter(|s| !s.is_empty()))
            .unwrap_or(id);
        let resources = if peer["result"]["resources"].is_object() { &peer["result"]["resources"] }
            else { &peer["last_resources"] };
        rows.push(json!({"id":id,"name":name,
            "membership":if member.is_some() {"active"}else{"migration_pending"},
            "access_applied":member.map(|m| &m["applied"]), "local":false,"paired":true,
            "ssh_account":peer["ssh_user"],"platform":reported["platform"].as_str().or_else(||shared["platform"].as_str()),
            "version":reported["version"],"connection_state":state,
            "connection":peer["connection"],
            "reachable":match state { "online"|"ssh_only"=>json!(true),"offline"=>json!(false),_=>Value::Null },
            "checked_at":peer["last_checked"],"last_seen":peer["last_seen"],"checking":peer["checking"],
            "route":peer["result"]["route"],"elapsed_ms":peer["result"]["elapsed_ms"],
            "capabilities":if caps.is_array(){caps.clone()}else{json!([])},
            "capability_source":source,
            "resources":resources}));
    }
    for (id, member) in members {
        rows.push(json!({"id":id, "name":member["name"], "local":false, "paired":false,
            "membership":"active", "access_applied":member["applied"], "ssh_account":member["ssh_user"],
            "connection_state":"unknown", "reachable":null, "connection":null, "capabilities":[],
            "capability_source":"membership","resources":null}));
    }
    rows[1..].sort_by(|a,b| a["id"].as_str().cmp(&b["id"].as_str()));
    Ok(rows)
}
fn devices(node:&Node,args:&Value) -> Result<Value> {
    let mut rows = snapshot(node)?;
    let paired = args["paired_only"] == true;
    let with_resources = args["include"].as_array().is_some_and(|v|v.iter().any(|v|v=="resources"));
    rows.retain(|row| (!paired || row["paired"] == true || row["local"] == true)
        && args["requires"].as_array().is_none_or(|requires| requires.iter().all(|cap|
            row["capabilities"].as_array().is_some_and(|caps| caps.contains(cap)))));
    if !with_resources {
        for row in &mut rows { row.as_object_mut().unwrap().remove("resources"); }
    }
    let total = rows.len();
    let cursor = args["cursor"].as_u64().unwrap_or(0).min(total as u64) as usize;
    let limit = args["limit"].as_u64().unwrap_or(50) as usize;
    let next = cursor.saturating_add(limit);
    Ok(json!({"devices":rows.into_iter().skip(cursor).take(limit).collect::<Vec<_>>(),
        "total":total,"next_cursor":(next < total).then_some(next)}))
}
fn manage_operation(node:&Node,args:&Value,op:&str,params:&Value,write:bool) -> Result<Value> {
    let local = node.local()?;
    let local_id = identity(node,&local);
    let id = args["device"].as_str().context("缺少目标设备")?;
    let (target,connection) = if id == "local" || id == local_id {
        if !args["connection"].is_null() {
            bail!("本机管理操作不应携带远端连接代次");
        }
        ("local",Value::Null)
    } else if write || !args["connection"].is_null() {
        let generation = args["connection"].as_str().filter(|s|!s.is_empty())
            .context("远端管理写操作须携带 get_device_status 返回的 connection")?;
        (id,json!(generation))
    } else {
        let (generation,_) = node.peers.pairing(id)?;
        (id,json!(generation))
    };
    let mut result = manage::invoke(node,target,op,params,&connection)?;
    result["device"] = json!(if target=="local" {local_id.as_str()}else{id});
    Ok(result)
}
fn manage_read(node:&Node,args:&Value,op:&str,params:&Value) -> Result<Value> {
    manage_operation(node,args,op,params,false)
}
fn manage_write(node:&Node,args:&Value,op:&str,params:&Value) -> Result<Value> {
    manage_operation(node,args,op,params,true)
}
pub(super) fn invoke(node:&Node,id:&str,args:&Value) -> Result<Value> {
    if let Some((action, write)) = crate::capabilities::component_action(id) {
        let target = m2::select(node, args, "device", write)?;
        let mut params = args.as_object().context("组件参数无效")?.clone();
        params.remove("device");
        params.remove("connection");
        return target.component_action(node, action, &Value::Object(params));
    }
    match id {
        "project.workspace.get" => {
            node.project_context(args["project_id"].as_str().context("缺少项目 ID")?,
                args["execution_device"].as_str().unwrap_or("local"), args["directory_id"].as_str().unwrap_or(""),
                args["allow_missing"].as_bool().unwrap_or(false))
        }
        "device.directory.list" => devices(node,args),
        "device.directory.get" => {
            let id = args["device"].as_str().context("缺少目标设备")?;
            snapshot(node)?.into_iter().find(|row| row["id"] == id || (id=="local" && row["local"]==true))
                .context("未找到设备")
        }
        "system.resources.get" => manage_read(node,args,"resources",&json!({})),
        "storage.cloud.capacity" => manage_read(node,args,"cloud-capacity",
            &json!({"remote":args["remote"],"refresh":args["refresh"].as_bool().unwrap_or(false)})),
        "storage.source.list" | "storage.directory.browse" => {
            let mut req = args.clone();
            req["action"] = json!(if id == "storage.source.list" {"storage-sources"}else{"storage-browse"});
            let mut result = node.operate(&req)?;
            result["access_device"] = json!(identity(node,&node.local()?));
            if id == "storage.directory.browse" { result["source"] = args["location"]["source"].clone(); }
            Ok(result)
        }
        "storage.file.info" | "storage.file.read" => {
            let mut request = args.clone();
            request["action"] = json!(if id == "storage.file.info" { "storage-file-info" } else { "storage-file-read" });
            node.operate(&request)
        }
        _ if id.starts_with("event.github.") ||
            (id.starts_with("task.record.") && (args["kind"]=="github" || args["task"]["kind"]=="github")) => m4::invoke(node,id,args),
        _ if id.starts_with("agent.codex.") || id=="task.record.respond" => m3::invoke(node,id,args),
        _ if id.starts_with("terminal.") || id.starts_with("task.") => m2::invoke(node,id,args),
        _ => m1::invoke(node,id,args),
    }
}
