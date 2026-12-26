//! M0 adapters for existing node services. Never route based on shared
//! metadata alone. Storage locations and remote management keep their
//! distinct SSH-account semantics.
use super::{manage, storage, Node};
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::collections::BTreeMap;
mod m1;
mod m2;
pub(super) use m2::COMMAND_V2;
mod m3;
mod m4;

fn identity(node: &Node, local: &Value) -> String {
    let device = node.device();
    local["endpoint"].as_str().filter(|s| !s.is_empty())
        .or_else(|| device["endpoint"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("local").to_owned()
}

fn membership(mesh: &Value) -> &'static str {
    if mesh["unavailable"] == true { "unavailable" }
    else if mesh["conflicted"] == true { "conflicted" }
    else if mesh["left"] == true { "left" }
    else if mesh["members"].as_array().is_some_and(|rows|
        rows.iter().any(|row| row["local"] == true && row["status"] == "active")) { "active" }
    else { "none" }
}

// Keep public diagnostics independent of future additions to the internal view.
// In particular, no enrollment tickets, signatures or private keys are exposed.
fn mesh_status(mesh: &Value) -> Value {
    let rows = |field: &str| -> Vec<Value> {
        mesh[field].as_array().into_iter().flatten().map(|row| {
            let mut public = json!({"endpoint":row["endpoint"],"member":row["member"],
                "incarnation":row["incarnation"],"name":row["name"],"ssh_user":row["ssh_user"],"local":row["local"]});
            if field == "members" {
                public["status"] = row["status"].clone();
                public["applied"] = row["applied"].clone();
            }
            public
        }).collect()
    };
    let strings = |field: &str| -> Vec<&str> {
        mesh[field].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
    };
    let migration_errors: BTreeMap<_, _> = mesh["migration_errors"].as_object().into_iter().flatten()
        .filter_map(|(id, error)| error.as_str().map(|error| (id, error))).collect();
    json!({"membership":membership(mesh),"domain":mesh["domain"],"left":mesh["left"],
        "unavailable":mesh["unavailable"],"conflicted":mesh["conflicted"],
        "revocations_applied":mesh["revocations_applied"],"requires_shared_admin":mesh["requires_shared_admin"],
        "error":mesh["error"],"members":rows("members"),"conflicts":rows("conflicts"),
        "migration_pending":strings("migration_pending"),"migration_errors":migration_errors,
        "pending_sync":strings("pending_sync"),"projects_revision":mesh["projects_revision"]})
}

pub(super) fn snapshot(node: &Node) -> Result<Vec<Value>> {
    let local = node.local()?;
    let local_id = identity(node,&local);
    let directory: BTreeMap<String,Value> = node.peers.directory(&local,None)?.0
        .into_iter().filter_map(|v| {
            let id = v["id"].as_str()?.to_owned();
            (id != local_id).then_some((id,v))
        }).collect();
    let mesh = mesh_status(&node.mesh_panel());
    let local_conflicts: Vec<_> = mesh["conflicts"].as_array().into_iter().flatten()
        .filter(|m| m["endpoint"] == local_id).collect();
    let local_member = mesh["members"].as_array().into_iter().flatten()
        .chain(local_conflicts.iter().copied()).find(|m| m["local"] == true).unwrap_or(&Value::Null);
    let mut rows = vec![json!({"id":local_id,"name":local["name"],"platform":local["platform"],
        "version":local["version"],"membership":mesh["membership"],"member":local_member["member"],"incarnation":local_member["incarnation"],
        "access_applied":local_member["applied"],"conflicts":local_conflicts,"membership_error":mesh["error"],
        "local":true,"paired":false,"connection_state":"local","reachable":true,"ssh_enabled":local["ssh_enabled"],
        "capabilities":local["capabilities"],"capability_source":"local","ssh_account":local["ssh_account"],
        "resources":node.resources.value(),"rclone_present":storage::rclone::program(&node.app).is_some()})];
    rows.extend(peer_rows(&local_id, &mesh, node.peers.panel(), directory));
    Ok(rows)
}

fn peer_rows(local_id: &str, mesh: &Value, peers: Vec<Value>, mut directory: BTreeMap<String, Value>) -> Vec<Value> {
    let mut members: BTreeMap<&str, &Value> = mesh["members"].as_array().into_iter().flatten()
        .filter(|m| m["local"] != true).filter_map(|m| Some((m["endpoint"].as_str()?, m))).collect();
    members.remove(local_id);
    let mut conflicts: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for row in mesh["conflicts"].as_array().into_iter().flatten() {
        if let Some(id) = row["endpoint"].as_str().filter(|id| *id != local_id) {
            conflicts.entry(id).or_default().push(row);
        }
    }
    for id in conflicts.keys() { members.remove(id); }
    let pending = mesh["migration_pending"].as_array();
    let mut rows = Vec::new();
    let now: DateTime<Utc> = std::time::SystemTime::now().into();
    for peer in peers {
        let Some(id) = peer["endpoint"].as_str() else { continue };
        if id == local_id { continue; }
        // An endpoint conflict has no single accepted identity or connection.
        if conflicts.contains_key(id) { members.remove(id); continue; }
        // Membership and probe projections are sampled separately. A replaced
        // enrollment/account must not inherit the old connection's online state
        // or capabilities; leave its current member below as an unknown device.
        if members.get(id).is_some_and(|m| peer["mesh_member"] != m["member"]
            || peer["mesh_incarnation"] != m["incarnation"] || peer["ssh_user"] != m["ssh_user"]) {
            continue;
        }
        let member = members.remove(id);
        if member.is_none() && !pending.is_some_and(|ids| ids.iter().any(|v| v == id)) { continue; }
        let shared = directory.remove(id).unwrap_or_default();
        let current = &peer["result"]["node"];
        let reported = if current.is_object() { current } else { &peer["last_node"] };
        let checked = peer["last_checked"].as_str().and_then(|s| DateTime::parse_from_rfc3339(s).ok());
        let fresh = checked.is_some_and(|t| (0..120).contains(&now.signed_duration_since(t).num_seconds()));
        let unavailable = peer["result"]["unavailable"] == "local_native_disabled";
        let state = if peer["confirmed_via"].is_string() { "online" }
            else if !fresh || unavailable { "unknown" } else if current.is_object() { "online" }
            else if peer["result"]["ssh_connected"] == true { "ssh_only" }
            else if peer["probe_state"]=="suspect" { "suspect" } else { "offline" };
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
        let mut row = json!({"id":id,"name":name,
            "membership":member.and_then(|m| m["status"].as_str()).unwrap_or("migration_pending"),
            "member":member.map(|m| &m["member"]),"incarnation":member.map(|m| &m["incarnation"]),
            "access_applied":member.map(|m| &m["applied"]), "local":false,"paired":true,
            "ssh_account":peer["ssh_user"],"ssh_enabled":reported["ssh_enabled"],"platform":reported["platform"].as_str().or_else(||shared["platform"].as_str()),
            "version":reported["version"],"connection_state":state,
            "connection":peer["connection"],
            "reachable":match state { "online"|"ssh_only"=>json!(true),"offline"=>json!(false),_=>Value::Null },
            "checked_at":peer["last_checked"],"last_seen":peer["last_seen"],"checking":peer["checking"],
            "error":peer["error"],"message":peer["result"]["message"],
            "route":peer["result"]["route"],"elapsed_ms":peer["result"]["elapsed_ms"],
            "capabilities":if caps.is_array(){caps.clone()}else{json!([])},
            "capability_source":source,
            "resources":resources});
        for field in ["channels", "confirmed_at", "confirmed_via", "last_native_attempt"] {
            if !peer[field].is_null() { row[field] = peer[field].clone(); }
        }
        if unavailable { row["probe_unavailable"] = "local_native_disabled".into(); }
        // Native device samples remain tied to this accepted enrollment and
        // the existing last-probe timestamps. Never expose arbitrary RPC data.
        for field in ["device", "battery", "network", "screen", "unsupported", "sampled_at_ms"] {
            if let Some(value) = reported.get(field) {
                row[field] = value.clone();
            }
        }
        rows.push(row);
    }
    for (id, member) in members {
        rows.push(json!({"id":id, "name":member["name"], "local":false, "paired":false,
            "membership":member["status"],"member":member["member"],"incarnation":member["incarnation"],
            "access_applied":member["applied"],"ssh_account":member["ssh_user"],"ssh_enabled":null,
            "connection_state":"unknown", "reachable":null, "connection":null, "capabilities":[],
            "capability_source":"membership","resources":null}));
    }
    for (id, conflicts) in conflicts {
        rows.push(json!({"id":id,"name":conflicts[0]["name"],"local":false,"paired":false,
            "membership":"conflicted","member":null,"incarnation":null,"access_applied":false,"conflicts":conflicts,
            "ssh_enabled":null,"connection_state":"unknown","reachable":null,"connection":null,
            "capabilities":[],"capability_source":"membership","resources":null}));
    }
    rows.sort_by(|a,b| a["id"].as_str().cmp(&b["id"].as_str()));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_selection_filters_before_projection_and_keeps_requested_resources() {
        let row = |id:&str, caps:Value| json!({"id":id,"connection":"selected","paired":true,
            "membership":"active","capabilities":caps,"resources":{"sampled_at":1},
            "last_native_attempt":{"failed_at":"tls"}});
        let rows=vec![row("skip",json!([])),row("a",json!(["cap"])),row("b",json!(["cap"]))];
        let page=device_page(rows.clone(),&json!({"detail":"brief","requires":["cap"],"limit":1}));
        assert_eq!(page["total"],2);
        assert_eq!(page["next_cursor"],1);
        assert_eq!(page["devices"][0],json!({"id":"a","connection":"selected","paired":true,"membership":"active"}));
        let next=device_page(rows.clone(),&json!({"detail":"brief","requires":["cap"],"include":["resources"],"cursor":1}));
        assert_eq!(next["devices"][0]["id"],"b");
        assert_eq!(next["devices"][0]["resources"]["sampled_at"],1);
        let full=device_page(rows,&json!({}));
        assert_eq!(full["devices"][0]["last_native_attempt"]["failed_at"],"tls");
        assert!(full["devices"][0].get("resources").is_none());
    }

    #[test]
    fn short_handles_expand_to_one_identity_or_are_refused() {
        let (a,b,c) = ("a1".repeat(32),format!("a1a1a1a1{}","b".repeat(56)),"c".repeat(64));
        let rows = [json!({"id":a,"name":"Desk","connection":"d".repeat(32)}),
            json!({"id":b,"name":"Server","connection":format!("dddddddddddd{}","e".repeat(20))}),
            json!({"id":c,"name":"server","connection":"f".repeat(32)})];
        let expanded = |args:Value| { assert!(shortened(&args),"{args}"); let mut args=args; expand(&mut args,&rows).map(|_|args) };
        assert_eq!(expanded(json!({"device":"desk","connection":"ffffffffffff","command":"device"})).unwrap(),
            json!({"device":a,"connection":"ffffffffffff","command":"device"}));
        assert_eq!(expanded(json!({"provider_device":"server","provider_connection":"ffffffffffff"})).unwrap(),
            json!({"provider_device":c,"provider_connection":"f".repeat(32)}));
        assert_eq!(expanded(json!({"device":"Desk","connection":"d".repeat(32),
            "provider_device":"cccccccc","provider_connection":"ffffffffffff"})).unwrap(),
            json!({"device":a,"connection":"d".repeat(32),"provider_device":c,"provider_connection":"f".repeat(32)}));
        let distinct=[rows[0].clone(),rows[2].clone()];
        let page=device_page(distinct.to_vec(),&json!({"detail":"brief"}));
        let mut install=json!({"device":"Desk","connection":page["devices"][0]["connection"],
            "provider_device":"server","provider_connection":page["devices"][1]["connection"]});
        expand(&mut install,&distinct).unwrap();
        assert_eq!(install,json!({"device":a,"connection":"d".repeat(32),
            "provider_device":c,"provider_connection":"f".repeat(32)}));
        for stale in ["0123456789ab","dddddddddddd","ffffffffffff"] {
            assert_eq!(expanded(json!({"provider_device":a,"provider_connection":stale})).unwrap()["provider_connection"],stale);
        }
        assert!(expanded(json!({"provider_device":"SERVER"})).is_err());
        assert_eq!(expanded(json!({"task":{"owner_device":"cccccccc"},"source":{"source":"peer/Server","path":"peer/Desk"}})).unwrap(),
            json!({"task":{"owner_device":c},"source":{"source":format!("peer/{b}"),"path":"peer/Desk"}}));
        // An exact name wins over spelling; otherwise two matches are an error.
        assert_eq!(expanded(json!({"device":"server"})).unwrap()["device"],c);
        for unclear in ["SERVER","a1a1a1a1","missing"] {
            assert!(expanded(json!({"device":unclear})).is_err(),"{unclear}");
        }
        // Old or unclear generations never become a current one.
        for stale in ["0123456789ab","dddddddddddd"] {
            assert_eq!(expanded(json!({"device":"Desk","connection":stale})).unwrap()["connection"],stale);
        }
        for whole in [json!({"device":"local"}),json!({"device":a,"connection":"d".repeat(32)}),
            json!({"device":a,"connection":"stale"}),json!({"location":{"source":"local","path":"/"}})] {
            assert!(!shortened(&whole),"{whole}");
        }
        let page = device_page(rows.to_vec(),&json!({"detail":"brief"}));
        assert_eq!(page["devices"][0]["connection"],"dddddddddddd");
        assert_eq!(page["devices"][0]["id"],a);
    }

    #[test]
    fn brief_directory_keeps_ambiguous_paths_native_references_and_cursor() {
        let mut page = json!({"next":{"native":"opaque"},"connection":"current","entries":[
            {"name":"same","directory":false,"object_id":"one","path_error":"ambiguous","path":"x","size":12},
            {"name":"same","directory":true,"location":{"object":{"grant_version":2}},"version":"v1","modified":10}
        ]});
        let mut expected=page.clone();
        expected["entries"][0].as_object_mut().unwrap().remove("size");
        expected["entries"][1].as_object_mut().unwrap().remove("modified");
        brief_directory(&mut page);
        assert_eq!(page,expected);
    }

    #[test]
    fn device_diagnostics_do_not_attach_a_previous_enrollment_or_account_probe() {
        let member = json!({"endpoint":"peer","member":"current-member","incarnation":"current-incarnation",
            "ssh_user":"current-account","status":"active","name":"Current device","applied":true});
        let mesh = json!({"members":[member],"migration_pending":[]});
        let peer = json!({"endpoint":"peer","mesh_member":"current-member","mesh_incarnation":"current-incarnation",
            "ssh_user":"current-account","last_checked":Utc::now().to_rfc3339(),"connection":"current-connection",
            "result":{"node":{"name":"Verified device","capabilities":["fixture.capability"],"ssh_enabled":true}}});
        let current = peer_rows("local", &mesh, vec![peer.clone()], BTreeMap::new());
        assert_eq!(current.len(), 1);
        assert_eq!(current[0]["connection_state"], "online");
        assert_eq!(current[0]["connection"], "current-connection");
        for field in ["mesh_member", "mesh_incarnation", "ssh_user"] {
            let mut stale = peer.clone();
            stale[field] = "previous-identity".into();
            let rows = peer_rows("local", &mesh, vec![stale], BTreeMap::new());
            assert_eq!(rows.len(), 1, "{field}");
            assert_eq!(rows[0]["member"], "current-member");
            assert_eq!(rows[0]["ssh_account"], "current-account");
            assert_eq!(rows[0]["membership"], "active");
            assert_eq!(rows[0]["connection_state"], "unknown", "{field}");
            assert_eq!(rows[0]["paired"], false);
            assert!(rows[0]["connection"].is_null());
            assert_eq!(rows[0]["capabilities"], json!([]));
        }
        // Legacy pairs still appear during migration without a mesh identity.
        let mut legacy = peer;
        legacy.as_object_mut().unwrap().remove("mesh_member");
        legacy.as_object_mut().unwrap().remove("mesh_incarnation");
        let rows = peer_rows("local", &json!({"members":[],"migration_pending":["peer"]}),
            vec![legacy], BTreeMap::new());
        assert_eq!(rows[0]["membership"], "migration_pending");
        assert_eq!(rows[0]["paired"], true);
        assert_eq!(rows[0]["connection_state"], "online");
    }

    #[test]
    fn native_device_status_uses_existing_projection_without_ssh() {
        let mesh = json!({"members":[{"endpoint":"phone","member":"member","incarnation":"incarnation",
            "ssh_user":null,"status":"active","name":"Phone","applied":true}]});
        let sampled = json!({"name":"Phone","platform":"android","capabilities":["device.status"],
            "device":{"model":"Synthetic emulator"},"battery":{"percent":75},
            "screen":{"locked":false},"sampled_at_ms":1000,"unsupported":["cpu.percent"],
            "private_key":"must not be projected"});
        let mut peer = json!({"endpoint":"phone","mesh_member":"member","mesh_incarnation":"incarnation",
            "ssh_user":null,"last_checked":Utc::now().to_rfc3339(),"connection":"generation",
            "last_node":sampled,"result":{"node":sampled,"resources":{"sampled_at":1}}});
        let rows = peer_rows("local", &mesh, vec![peer.clone()], BTreeMap::new());
        assert_eq!(rows[0]["platform"], "android");
        assert_eq!(rows[0]["connection_state"], "online");
        assert!(rows[0]["ssh_account"].is_null());
        assert_eq!(rows[0]["battery"]["percent"],75);
        assert_eq!(rows[0]["sampled_at_ms"],1000);
        assert!(rows[0].get("private_key").is_none());
        peer["result"] = Value::Null;
        let rows = peer_rows("local", &mesh, vec![peer.clone()], BTreeMap::new());
        assert_eq!(rows[0]["membership"],"active");
        assert_eq!(rows[0]["connection_state"],"offline");
        assert_eq!(rows[0]["sampled_at_ms"],1000);
        peer["confirmed_via"] = json!("control");
        peer["confirmed_at"] = json!(Utc::now().to_rfc3339());
        let verified = peer_rows("local", &mesh, vec![peer.clone()], BTreeMap::new());
        assert_eq!(verified[0]["connection_state"],"online");
        assert_eq!(verified[0]["confirmed_via"],"control");
        assert_eq!(verified[0]["capability_source"],"last_probe");
        assert_eq!(verified[0]["sampled_at_ms"],1000);
        peer["confirmed_via"] = Value::Null;
        peer["confirmed_at"] = Value::Null;
        peer["result"] = json!({"unavailable":"local_native_disabled","message":"Native access is not enabled locally"});
        let rows = peer_rows("local", &mesh, vec![peer.clone()], BTreeMap::new());
        assert_eq!(rows[0]["connection_state"],"unknown");
        assert!(rows[0]["reachable"].is_null());
        assert_eq!(rows[0]["probe_unavailable"],"local_native_disabled");
        peer["mesh_incarnation"] = "previous".into();
        let rows = peer_rows("local", &mesh, vec![peer], BTreeMap::new());
        assert_eq!(rows[0]["connection_state"],"unknown");
        assert!(rows[0].get("battery").is_none());
    }

    #[test]
    fn mesh_diagnostics_use_actual_membership_and_a_public_projection() {
        let mut mesh = json!({"domain":"fixture-domain","members":[],"join_code":"private",
            "signing_key":"private","error":"SSH grant unavailable","pending_sync":["peer"],
            "migration_errors":{"peer":"offline"},"projects_revision":4});
        assert_eq!(mesh_status(&mesh)["membership"], "none");
        mesh["members"] = json!([{"endpoint":"fixture","member":"member","incarnation":"incarnation",
            "local":true,"status":"active","applied":false,"private_key":"private","join_code":"private"}]);
        let public = mesh_status(&mesh);
        assert_eq!(public["membership"], "active");
        assert_eq!(public["members"][0]["applied"], false);
        assert_eq!(public["members"][0]["incarnation"], "incarnation");
        assert_eq!(public["error"], "SSH grant unavailable");
        assert_eq!(public["pending_sync"], json!(["peer"]));
        assert_eq!(public["projects_revision"], 4);
        assert!(!public.to_string().contains("private"));
        mesh["conflicted"] = true.into();
        mesh["conflicts"] = mesh["members"].clone();
        let conflicted = mesh_status(&mesh);
        assert_eq!(conflicted["membership"], "conflicted");
        assert!(!conflicted.to_string().contains("private"));
        mesh["unavailable"] = true.into();
        assert_eq!(mesh_status(&mesh)["membership"], "unavailable");
        mesh["unavailable"] = false.into();
        mesh["conflicted"] = false.into();
        mesh["members"] = json!([]);
        mesh["left"] = true.into();
        assert_eq!(mesh_status(&mesh)["membership"], "left");
    }
}
fn devices(node:&Node,args:&Value) -> Result<Value> {
    Ok(device_page(snapshot(node)?,args))
}

fn device_page(mut rows:Vec<Value>, args:&Value) -> Value {
    let paired = args["paired_only"] == true;
    let with_resources = args["include"].as_array().is_some_and(|v|v.iter().any(|v|v=="resources"));
    rows.retain(|row| (!paired || row["paired"] == true || row["local"] == true)
        && args["requires"].as_array().is_none_or(|requires| requires.iter().all(|cap|
            row["capabilities"].as_array().is_some_and(|caps| caps.contains(cap)))));
    let total = rows.len();
    let cursor = args["cursor"].as_u64().unwrap_or(0).min(total as u64) as usize;
    let limit = args["limit"].as_u64().unwrap_or(50) as usize;
    let next = cursor.saturating_add(limit);
    let brief = args["detail"] == "brief";
    let page = rows.into_iter().skip(cursor).take(limit).map(|mut row| {
        if let Some(fields) = row.as_object_mut() {
            if brief {
                fields.retain(|field,_| matches!(field.as_str(),
                    "id"|"name"|"platform"|"version"|"membership"|"local"|"paired"|
                    "connection"|"connection_state"|"reachable"|"ssh_account"|"checked_at"|"confirmed_at")
                    || (with_resources && field == "resources"));
                // Every operation accepts this prefix of the same generation.
                if let Some(short) = fields.get("connection").and_then(Value::as_str)
                    .filter(|c| c.len()==32 && hex(c)).map(|c| c[..SHORT_CONNECTION].to_owned()) {
                    fields.insert("connection".into(), short.into());
                }
            } else if !with_resources {
                fields.remove("resources");
            }
        }
        row
    }).collect::<Vec<_>>();
    let mut result = json!({"total":total,"next_cursor":(next < total).then_some(next)});
    result["devices"] = Value::Array(page);
    result
}

fn brief_directory(result:&mut Value) {
    // Preserve paths, ambiguity markers, ObjectRefs, versions and continuation
    // cursors exactly. Never reconstruct a path from a display name.
    if let Some(entries) = result["entries"].as_array_mut() {
        for row in entries {
            if let Some(fields) = row.as_object_mut() {
                fields.retain(|k,_| !matches!(k.as_str(), "size"|"modified"|"modified_ms"|"type"|"mime_type"));
            }
        }
    }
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
    let mut result = manage_operation(node,args,op,params,false)?;
    if matches!(op, "status" | "config") && result.get("ssh_enabled").is_none() {
        // Older targets report gateway liveness without reporting SSH ingress.
        result["ssh_enabled"] = Value::Null;
    }
    Ok(result)
}
fn manage_write(node:&Node,args:&Value,op:&str,params:&Value) -> Result<Value> {
    manage_operation(node,args,op,params,true)
}
fn cloud_source_operation(node:&Node,args:&Value,op:&str)->Result<Value>{
    let reference=crate::storage::remote_cloud::CloudRef::parse(args["remote"].as_str().context("云盘来源无效。")?)?;
    anyhow::ensure!(args["device"]==reference.device,"device 必须等于云盘所属节点。");
    let mut request=json!({"action":op,"remote":args["remote"],"connection":args["connection"]});
    if op=="storage-cloud-policy"{request["policy"]=args["policy"].clone();}
    else{request["refresh"]=json!(args["refresh"].as_bool().unwrap_or(false));}
    let mut result=node.operate(&request)?;
    result["device"]=json!(reference.device);
    Ok(result)
}
pub(super) fn panel_claude(node:&Node,id:&str,args:&Value) -> Result<Value> {
    let action = crate::capabilities::panel_claude_action(id,args).map_err(anyhow::Error::msg)?;
    let target = m2::select(node,args,"device",action["method"]!="GET")?;
    let mut params = args.as_object().context("组件参数无效")?.clone();
    for key in ["device","connection","owner_account"] { params.remove(key); }
    let result = target.component_action(node,&action,&Value::Object(params))?;
    let mut page = claude_page(id,result);
    page["owner_account"] = target.account.into();
    page["device"] = target.id.into();
    Ok(page)
}

// Do not copy component configuration, tool payloads or inline media into
// the device panel's short-lived conversation cache.
fn claude_page(id:&str, mut data:Value) -> Value {
    match id {
        "agent.claude.options" | "agent.claude.live" | "agent.claude.tool" | "agent.claude.configure" => data,
        "agent.claude.limits" => json!({"usage":data["usage"].take(),"checked_at":data["checked_at"]}),
        "agent.claude.projects" => json!({"projects":data["projects"].take(),"selected":data["selected"]}),
        "agent.claude.sessions" => json!({"sessions":data["sessions"].take(),"warning":data["warning"]}),
        "agent.claude.messages" | "agent.claude.state" => {
            let messages:Vec<_> = data["messages"].as_array().into_iter().flatten()
                .filter(|m| matches!(m["kind"].as_str(),Some("user"|"assistant")))
                .map(|m| json!({"role":m["kind"],"text":if m["native_images"].is_array() {
                    "[图片]" } else { m["text"].as_str().unwrap_or("") }})).collect();
            json!({"messages":messages,"before":data["before"],"after":data["after"],"source":data["source"],"reset":data["reset"],
                "session_id":data["state"]["session_id"],"phase":data["state"]["phase"]})
        }
        // Server entries carry launch settings and skills carry their full text.
        "agent.claude.extensions" | "agent.claude.mcp_reconnect" => {
            let servers:Vec<_> = data["runtime"]["mcp_servers"].as_array().into_iter().flatten()
                .map(|row| json!({"name":row["name"],"status":row["status"]})).collect();
            json!({"servers":servers})
        }
        _ => json!({"id":data["id"], "session_id":data["session_id"], "delivery":data["delivery"]}),
    }
}

#[test]
fn claude_panel_lists_connected_tools_without_their_settings() {
    let page=claude_page("agent.claude.extensions",json!({"runtime":{"skills":[{"name":"private"}],
        "mcp_servers":[{"name":"wevia","status":"connected","config":{"env":{"TOKEN":"private"}}},{"name":"docs","status":"failed"}]}}));
    assert_eq!(page,json!({"servers":[{"name":"wevia","status":"connected"},{"name":"docs","status":"failed"}]}));
    assert_eq!(claude_page("agent.claude.extensions",json!({})),json!({"servers":[]}));
}

#[test]
fn claude_panel_projects_chat_without_inline_media_or_component_settings() {
    let page=claude_page("agent.claude.messages",json!({"config":"private","source":"s","before":15,"after":123,
        "messages":[{"kind":"assistant","text":"answer"},{"kind":"tool","text":"private"},
                    {"kind":"user","native_images":[{"data":"private"}]}]}));
    assert_eq!(page["before"],15);
    assert_eq!(page["after"],123);
    assert_eq!(page["messages"],json!([{"role":"assistant","text":"answer"},{"role":"user","text":"[图片]"}]));
    assert!(!page.to_string().contains("private"));
}

/// Wait on the owner of a background command. The local owner is asked in short
/// steps, so that a stopping node does not have to wait for the command.
pub(super) fn wait_command(node:&Node, task:&Value, seconds:u64) -> Result<Value> {
    ensure!(task["kind"]=="command" && task["owner_account"].is_string(),"任务引用无效");
    let target = m2::select(node, task, "owner_device", false)?;
    target.terminal(node, "background-wait", &json!({"id":task["id"],
        "seconds":if target.local() {1} else {seconds}}))
}

/// Agents may name a device, or shorten its ID and connection. Everything below
/// this point sees complete identities. An unclear handle is refused here.
pub(super) fn resolve<'a>(node:&Node, args:&'a Value) -> Result<std::borrow::Cow<'a,Value>> {
    if !shortened(args) { return Ok(std::borrow::Cow::Borrowed(args)); }
    let rows = snapshot(node)?;
    let mut args = args.clone();
    expand(&mut args, &rows)?;
    Ok(std::borrow::Cow::Owned(args))
}
const DEVICE_KEYS: [&str;5] = ["device","owner_device","executor_device","execution_device","provider_device"];
const CONNECTION_ROLES: [(&str,&str);3] = [
    ("connection","device"),("executor_connection","executor_device"),("provider_connection","provider_device")
];
const NESTED_KEYS: [&str;4] = ["task","source","destination","location"];
const SHORT_CONNECTION: usize = 12;
fn hex(text:&str) -> bool { !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) }
fn whole_device(text:&str) -> bool { text.is_empty() || text=="local" || (text.len()==64 && hex(text)) }
fn part_connection(text:&str) -> bool { (8..32).contains(&text.len()) && hex(text) }
fn shortened(args:&Value) -> bool {
    args.as_object().is_some_and(|fields| fields.iter().any(|(key,value)| match (key.as_str(),value.as_str()) {
        (key,Some(text)) if DEVICE_KEYS.contains(&key) => !whole_device(text),
        (key,Some(text)) if CONNECTION_ROLES.iter().any(|(field,_)|key==*field) => part_connection(text),
        ("source",Some(text)) => text.strip_prefix("peer/").is_some_and(|id| !whole_device(id)),
        (key,None) if NESTED_KEYS.contains(&key) => shortened(value),
        _ => false,
    }))
}
fn expand(args:&mut Value, rows:&[Value]) -> Result<()> {
    for (key,value) in args.as_object_mut().into_iter().flatten() {
        let Some(text) = value.as_str().map(str::to_owned) else {
            if NESTED_KEYS.contains(&key.as_str()) { expand(value,rows)?; }
            continue;
        };
        if DEVICE_KEYS.contains(&key.as_str()) {
            if !whole_device(&text) { *value = device_id(&text,rows)?.into(); }
        } else if key=="source" {
            if let Some(name) = text.strip_prefix("peer/").filter(|id| !whole_device(id)) {
                *value = format!("peer/{}",device_id(name,rows)?).into();
            }
        }
    }
    // Resolve names first so a generation prefix can never silently select
    // another device. Ambiguous or stale values fail normal admission checks.
    for (key,role) in CONNECTION_ROLES {
        let Some(text)=args[key].as_str().filter(|s|part_connection(s)) else {continue};
        let mut found=rows.iter().filter(|r|r["connection"].as_str().is_some_and(|c|c.starts_with(text)));
        if let (Some(row),None)=(found.next(),found.next()) {
            if args[role].is_null() || args[role]==row["id"] {
                args[key]=row["connection"].clone();
            }
        }
    }
    Ok(())
}
fn device_id<'a>(handle:&str, rows:&'a [Value]) -> Result<&'a str> {
    let folded = handle.trim().to_lowercase();
    let select = |test:&dyn Fn(&str,&str)->bool| rows.iter().filter(|row|
        test(row["name"].as_str().unwrap_or(""),row["id"].as_str().unwrap_or(""))).collect::<Vec<_>>();
    let mut found = select(&|name,_| name==handle);
    if found.is_empty() { found = select(&|name,_| name.to_lowercase()==folded); }
    if handle.len()>=8 && hex(handle) {
        for row in select(&|_,id| id.starts_with(handle)) {
            if !found.iter().any(|other| other["id"]==row["id"]) { found.push(row); }
        }
    }
    match found.as_slice() {
        [row] => row["id"].as_str().context("设备缺少 ID"),
        [] => bail!("找不到设备 {handle}，请用 list_devices 核对名称或 ID"),
        rows => bail!("{handle} 对应多台设备，请改用设备 ID：{}", rows.iter().map(|row|
            format!("{}（{}）",row["id"].as_str().unwrap_or("").chars().take(12).collect::<String>(),
                row["name"].as_str().unwrap_or(""))).collect::<Vec<_>>().join("、")),
    }
}

pub(super) fn invoke(node:&Node,id:&str,args:&Value) -> Result<Value> {
    let args = &*resolve(node,args)?;
    if let Some((action, write)) = crate::capabilities::component_action(id) {
        let target = m2::select(node, args, "device", write)?;
        let mut params = args.as_object().context("组件参数无效")?.clone();
        params.remove("device");
        params.remove("connection");
        params.remove("owner_account");
        return target.component_action(node, action, &Value::Object(params));
    }
    match id {
        _ if id.starts_with("android.") => node.android_control(id, args),
        "project.workspace.get" => {
            node.project_context(args["project_id"].as_str().context("缺少项目 ID")?,
                args["execution_device"].as_str().unwrap_or("local"), args["directory_id"].as_str().unwrap_or(""),
                args["allow_missing"].as_bool().unwrap_or(false))
        }
        "device.directory.list" => devices(node,args),
        "device.mesh.status" => {
            let mut result = mesh_status(&node.mesh_panel());
            result["access_device"] = identity(node, &node.local()?).into();
            Ok(result)
        }
        "device.directory.get" => {
            let id = args["device"].as_str().context("缺少目标设备")?;
            snapshot(node)?.into_iter().find(|row| row["id"] == id || (id=="local" && row["local"]==true))
                .context("未找到设备")
        }
        "system.resources.get" => manage_read(node,args,"resources",&json!({})),
        "storage.cloud.capacity" if args["remote"].as_str().is_some_and(|s|s.starts_with("cloud/")) =>
            cloud_source_operation(node,args,"storage-cloud-capacity"),
        "storage.cloud.capacity" => manage_read(node,args,"cloud-capacity",
            &json!({"remote":args["remote"],"refresh":args["refresh"].as_bool().unwrap_or(false)})),
        "storage.source.list" | "storage.directory.browse" => {
            let mut req = args.clone();
            if let Some(fields) = req.as_object_mut() { fields.remove("detail"); }
            req["action"] = json!(if id == "storage.source.list" {"storage-sources"}else{"storage-browse"});
            let mut result = node.operate(&req)?;
            result["access_device"] = json!(identity(node,&node.local()?));
            if id == "storage.directory.browse" {
                result["source"] = args["location"]["source"].clone();
                if args["detail"] == "brief" { brief_directory(&mut result); }
            }
            Ok(result)
        }
        "storage.file.info" | "storage.file.read" => {
            let mut request = args.clone();
            request["action"] = json!(if id == "storage.file.info" { "storage-file-info" } else { "storage-file-read" });
            node.operate(&request)
        }
        _ if id.starts_with("event.github.") ||
            (id.starts_with("task.record.") && (args["kind"]=="github" || args["task"]["kind"]=="github")) => m4::invoke(node,id,args),
        _ if id.starts_with("agent.codex.") || matches!(id,"task.record.respond"|"project.agent.sessions"|"agent.claude.project_open") => m3::invoke(node,id,args),
        _ if id.starts_with("terminal.") || id.starts_with("task.") => m2::invoke(node,id,args),
        _ => m1::invoke(node,id,args),
    }
}
