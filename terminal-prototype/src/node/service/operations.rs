//! Business operations shared by the local panel, MCP and the assistant.
//! Transport validation is done at each entry; disk state and scheduling
//! stay with Node and the selected execution account.
use super::{manage, storage, Node, copies, dispatch, notices};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

mod agents;
mod directory;
mod target;
mod tasks;
use directory::{brief_directory, devices, identity, mesh_status};
pub(super) use agents::{is_session_route, panel_claude, session_route};
pub(super) use directory::{snapshot, resolve};
pub(super) use tasks::wait_command;

fn access(node: &Node, action: &str, mut params: Value) -> Result<Value> {
    let local = identity(node);
    params["action"] = action.into();
    let mut result = node.operate(&params)?;
    result["access_device"] = local.into();
    Ok(result)
}

// The panel's older API accepts omitted identity guards for compatibility.
// MCP writes always bind the identities selected by the caller. Do not replace
// them with a newer enrollment, or require the owning device to be online.
fn project_identity(args: &Value, directory: bool, creates: bool) -> Result<()> {
    let hex = |field: &str, length: usize| -> Result<()> {
        ensure!(args[field].as_str().is_some_and(|s| weviar_core::identity::hex_id(s, length)),
            "{field} 必须是 {length} 位小写十六进制身份或请求 ID");
        Ok(())
    };
    hex("local_incarnation", 32)?;
    if directory {
        hex("device_id", 64)?;
        hex("member", 64)?;
        hex("incarnation", 32)?;
    }
    if creates { hex("request_id", 32)?; }
    Ok(())
}

fn manage_operation(node:&Node,args:&Value,op:&str,params:&Value,write:bool) -> Result<Value> {
    let local_id = identity(node);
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
    let mut result = manage::invoke(node, target, op, params, &connection)?;
    result["device"] = json!(if target == "local" { local_id.as_str() } else { id });
    if !write && matches!(op, "status" | "config") && result.get("ssh_enabled").is_none() {
        // Older targets report gateway liveness without reporting SSH ingress.
        result["ssh_enabled"] = Value::Null;
    }
    Ok(result)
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

// Names and short generation handles are expanded once per actual dispatch.
// The caller has already authenticated the entry and checked its input schema.
pub(super) fn invoke(node: &Node, id: &str, args: &Value) -> Result<Value> {
    let a = &*resolve(node, args)?;
    let read = |op, params: Value| manage_operation(node, a, op, &params, false);
    let write = |op, params: Value| manage_operation(node, a, op, &params, true);
    match id {
        _ if id.starts_with("agent.codex.") || id.starts_with("agent.claude.")
            || id == "project.agent.sessions" => agents::invoke(node, id, a),
        _ if id.starts_with("terminal.") || id.starts_with("task.")
            || id.starts_with("event.github.") => tasks::invoke(node, id, a),
        _ if id.starts_with("android.") => node.android_control(id, a),
        "project.workspace.get" => {
            node.project_context(a["project_id"].as_str().context("缺少项目 ID")?,
                a["execution_device"].as_str().unwrap_or("local"), a["directory_id"].as_str().unwrap_or(""),
                a["allow_missing"].as_bool().unwrap_or(false))
        }
        "device.directory.list" => devices(node,a),
        "device.mesh.status" => {
            let mut result = mesh_status(&node.mesh_panel());
            result["access_device"] = identity(node).into();
            Ok(result)
        }
        "device.directory.get" => {
            let id = a["device"].as_str().context("缺少目标设备")?;
            snapshot(node)?.into_iter().find(|row| row["id"] == id || (id=="local" && row["local"]==true))
                .context("未找到设备")
        }
        "system.resources.get" => read("resources", json!({})),
        "storage.cloud.capacity" if a["remote"].as_str().is_some_and(|s|s.starts_with("cloud/")) =>
            cloud_source_operation(node,a,"storage-cloud-capacity"),
        "storage.cloud.capacity" => read("cloud-capacity",
            json!({"remote":a["remote"],"refresh":a["refresh"].as_bool().unwrap_or(false)})),
        "storage.source.list" | "storage.directory.browse" => {
            let mut req = a.clone();
            if let Some(fields) = req.as_object_mut() { fields.remove("detail"); }
            req["action"] = json!(if id == "storage.source.list" {"storage-sources"}else{"storage-browse"});
            let mut result = node.operate(&req)?;
            result["access_device"] = json!(identity(node));
            if id == "storage.directory.browse" {
                result["source"] = a["location"]["source"].clone();
                if a["detail"] == "brief" { brief_directory(&mut result); }
            }
            Ok(result)
        }
        "storage.file.info" | "storage.file.read" => {
            let mut request = a.clone();
            request["action"] = json!(if id == "storage.file.info" { "storage-file-info" } else { "storage-file-read" });
            node.operate(&request)
        }
        "project.workspace.list" => access(node, "project-list", a.clone()),
        "project.workspace.create" | "project.workspace.rename" | "project.workspace.remove" |
        "project.directory.add" | "project.directory.update" | "project.directory.remove" => {
            let action = match id {
                "project.workspace.create" => "project-create",
                "project.workspace.rename" => "project-rename",
                "project.workspace.remove" => "project-remove",
                "project.directory.add" => "project-directory-add",
                "project.directory.update" => "project-directory-update",
                _ => "project-directory-remove",
            };
            project_identity(a, matches!(id, "project.workspace.create" | "project.directory.add" | "project.directory.update"),
                matches!(id, "project.workspace.create" | "project.directory.add"))?;
            // Node::operate owns persistence and scheduling member synchronization.
            access(node, action, a.clone())
        }
        "content.item.send" | "content.inbox.list" | "content.item.mark_read" | "content.item.receipt" => {
            let operation=match id {
                "content.item.send"=>json!({"method":"content.receive","item":a["item"]}),
                "content.inbox.list"=>json!({"method":"content.inbox","limit":a["limit"]}),
                "content.item.mark_read"=>json!({"method":"content.mark_read","item_id":a["item_id"]}),
                _=>json!({"method":"content.receipt","item_id":a["original_request_id"]}),
            };
            node.native_content_mcp(a,serde_json::from_value(operation)?)
        }
        "storage.directory.create" => access(node, "storage-mkdir", a.clone()),
        "device.lifecycle.status" if a["distribution_request_id"].is_string() =>
            read("update-provider-status",json!({"request_id":a["distribution_request_id"]})),
        "device.lifecycle.status" => read("status", json!({})),
        "device.connection.get" => read("config", json!({})),
        "device.connection.network" => read("network", json!({})),
        "device.connection.probe" => read("network-check", json!({"peer":a["peer"]})),
        "device.connection.refresh" => access(node, if a["force"] == true {"recheck"}else{"refresh"}, json!({})),
        "device.connection.set_port" => write("receiver-port", json!({"port":a["port"]})),
        "device.connection.enable" => access(node,"enable",json!({"ssh_port":a["ssh_port"].as_u64().unwrap_or(22)})),
        "device.connection.disable" => access(node,"disable",json!({})),
        "device.lifecycle.rename" => write("rename",json!({"name":a["name"]})),
        "device.lifecycle.exit" => access(node,"exit-node",json!({})),
        "device.update.catalog" if a["provider_device"].is_string() =>
            manage_operation(node, &json!({"device":a["provider_device"],"connection":a["provider_connection"]}),
                "update-provider-catalog", &json!({}), false),
        "device.update.catalog" => access(node,"update-catalog",json!({})),
        "device.update.check" => read("update-check",json!({})),
        "device.update.install" if a["provider_device"].is_string() =>
            access(node,"update-distribute",json!({"endpoint":a["device"],"connection":a["connection"],"version":a["version"],
                "provider":a["provider_device"],"provider_connection":a["provider_connection"],"request_id":a["request_id"]})),
        "device.update.install" => {
            ensure!(a["request_id"].is_null()&&a["provider_connection"].is_null(),"代下载参数需要 provider_device。");
            write("update-install",json!({"version":a["version"]}))
        },
        "device.update.restart" => write("restart",json!({})),
        "device.update.launcher_register" => access(node,"launcher-register",json!({"path":a["path"]})),
        "device.update.launcher_refresh" => access(node,"launcher-refresh",json!({})),
        "device.component.install_skill" => write("agent-install",json!({"agent":a["agent"]})),
        "device.component.agent_cli" => tasks::managed_job(node,a,"agent-cli", &json!({"agent":a["agent"],"mode":a["mode"]}),a["agent"].as_str().unwrap_or("")),
        "device.logs.read" => read("logs",json!({"kind":a["kind"]})),
        "agent.provider.list" => read("agent-info",json!({})),
        "agent.provider.refresh" => read("agent-refresh",json!({})),
        "device.external_tools.list" => read("external-tools-list", json!({"query":a["query"].as_str().unwrap_or(""),"cursor":a["cursor"].as_u64().unwrap_or(0),"limit":a["limit"].as_u64().unwrap_or(20)})),
        "system.environment.get" => read(if a["refresh"]==true {"environment-refresh"}else{"environment"},json!({})),
        "system.process.list" => read(if a["refresh"]==true {"process-refresh"}else{"process-list"},
            json!({"query":a["query"].as_str().unwrap_or("")})),
        "system.process.terminate" => write("process-terminate",json!({"pid":a["pid"],"identity":a["identity"]})),
        "system.power.get" => read("power-info",json!({})),
        "system.power.shutdown" | "system.power.reboot" | "system.power.suspend" => {
            let action=match id {"system.power.shutdown"=>"shutdown","system.power.reboot"=>"reboot",_=>"sleep"};
            tasks::managed_job(node,a,"power-action",&json!({"action":action}),"power")
        }
        "system.power.wake" => write("power-wake",json!({"mac":a["mac"],"broadcast":a["broadcast"]})),
        "storage.transfer.start" => {
            for location in [&a["source"],&a["destination"]] {
                if location["source"].as_str().is_some_and(|s|s.starts_with("peer/")||s.starts_with("cloud/")) {
                    ensure!(location["connection"].as_str().is_some_and(|s|!s.is_empty()),
                        "跨设备或跨节点云盘复制必须保留选定来源的 connection");
                }
            }
            let owner=identity(node);
            let mut request=json!({"source":a["source"],"destination":a["destination"],"directory":a["directory"]});
            for key in ["request_id","issued_at","executor_device","executor_connection","resume"]{if let Some(value)=a.get(key){request[key]=value.clone();}}
            let notice=notices::requested(node,a)?;
            let mut result=node.start_copy(request)?;
            result["access_device"]=owner.clone().into();
            if result.get("task").is_none(){
                result["owner_device"]=owner.clone().into();
                result["task"]=json!({"kind":"transfer","id":result["job"],"owner_device":owner,"owner_account":node.owner});
                if result["task_owner"].is_object(){
                    result["task"]["owner_member"]=result["task_owner"]["member"].clone();
                    result["task"]["owner_incarnation"]=result["task_owner"]["incarnation"].clone();
                }
            }
            // A refused or already finished copy has nothing left to report.
            if notice && result["dispatch_phase"]!="rejected" && !dispatch::terminal_record(&result) {
                let copy=format!("{} → {}",copies::name(&a["source"]),a["destination"]["path"].as_str().unwrap_or("所选目录"));
                node.notices.register(node,&mut result,a,json!({"copy":copy}));
            }
            Ok(result)
        }
        "storage.transfer.list" => {
            let mut result=read("transfer-list",json!({}))?;
            result["owner_device"]=result["device"].clone();
            Ok(result)
        }
        "storage.transfer.results" | "storage.transfer.cancel" | "storage.transfer.log" =>
            tasks::transfer(node,a,match id{
                "storage.transfer.results"=>"transfer-results",
                "storage.transfer.cancel"=>"transfer-cancel",
                _=>"transfer-log"
            }),
        "storage.cloud.summary" => read("cloud-summary",json!({})),
        "storage.cloud.set_policy" if a["remote"].as_str().is_some_and(|s|s.starts_with("cloud/")) =>
            cloud_source_operation(node,a,"storage-cloud-policy"),
        "storage.cloud.set_policy" => write("cloud-policy",json!({"remote":a["remote"],"policy":a["policy"]})),
        _ => bail!("未知原生能力操作"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{mesh::{self, fixture::member}, projects};

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a local WSL temporary directory"]
    fn wsl_storage_owner_requires_active_project_registration() -> Result<()> {
        use crate::node::service::wsl_storage::check_path;
        let state=tempfile::tempdir()?;
        let local=member(state.path(),1);
        mesh::create(state.path(),&local)?;
        let tmp=tempfile::tempdir_in(std::env::var("WEVIA_TEST_WSL_TEMP")?)?;
        let root=tmp.path().join("项目");
        std::fs::create_dir(&root)?;
        let file=root.join("source.txt");
        std::fs::write(&file,"fixture")?;
        let path=file.to_str().unwrap();
        assert!(check_path(state.path(),path).is_err());
        let (project,_)=projects::edit(state.path(),"project-create",&json!({"name":"fixture",
            "device_id":local.endpoint,"member":local.member,"incarnation":local.incarnation,"path":root}))?;
        check_path(state.path(),path)?;
        assert!(check_path(state.path(),tmp.path().to_str().unwrap()).is_err());
        projects::edit(state.path(),"project-remove",&json!({"project_id":project["project_id"]}))?;
        assert!(check_path(state.path(),path).is_err());
        Ok(())
    }

    #[test]
    fn mcp_project_guards_preserve_offline_registration_and_reject_reenrollment() {
        let (a, b, replacement) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let local = member(a.path(), 1);
        let remote = member(b.path(), 2);
        mesh::create(a.path(), &local).unwrap();
        mesh::admit(a.path(), &remote).unwrap();
        let missing = b.path().join("offline-directory");
        let request = json!({"name":"离线项目","device_id":remote.endpoint,"member":remote.member,
            "incarnation":remote.incarnation,"path":missing,"local_incarnation":local.incarnation,"request_id":"a".repeat(32)});
        project_identity(&request, true, true).unwrap();
        let (first, changed) = projects::edit(a.path(), "project-create", &request).unwrap();
        assert!(changed);
        assert_eq!(projects::edit(a.path(), "project-create", &request).unwrap(), (first.clone(), false));
        assert!(!missing.exists(), "registration must not create physical directories");
        let listed = projects::list(a.path(), &[], "fixture", None).unwrap();
        assert_eq!(listed["projects"][0]["directories"][0]["device_online"], false);

        for field in ["local_incarnation", "device_id", "member", "incarnation", "request_id"] {
            let mut bad = request.clone();
            bad.as_object_mut().unwrap().remove(field);
            assert!(project_identity(&bad, true, true).is_err(), "{field}");
            bad[field] = "A".repeat(if matches!(field, "device_id" | "member") {64} else {32}).into();
            assert!(project_identity(&bad, true, true).is_err(), "{field}");
        }
        for field in ["local_incarnation", "member", "incarnation"] {
            let mut stale = request.clone();
            stale[field] = "0".repeat(if field == "member" {64} else {32}).into();
            project_identity(&stale, true, true).unwrap();
            assert!(projects::edit(a.path(), "project-create", &stale).is_err(), "{field}");
        }
        mesh::retire(a.path(), &remote.endpoint, &remote.incarnation).unwrap();
        let mut new_remote = member(replacement.path(), 3);
        new_remote.endpoint = remote.endpoint.clone();
        mesh::admit(a.path(), &new_remote).unwrap();
        let mut add = request.clone();
        add["project_id"] = first["project_id"].clone();
        add["request_id"] = "b".repeat(32).into();
        assert!(projects::edit(a.path(), "project-directory-add", &add).is_err());
        add["member"] = new_remote.member.into();
        add["incarnation"] = new_remote.incarnation.into();
        project_identity(&add, true, true).unwrap();
        projects::edit(a.path(), "project-directory-add", &add).unwrap();
        let remove = json!({"project_id":first["project_id"],"local_incarnation":local.incarnation});
        project_identity(&remove, false, false).unwrap();
        projects::edit(a.path(), "project-remove", &remove).unwrap();
        assert_eq!(projects::list(a.path(), &[], "fixture", None).unwrap()["projects"], json!([]));
        assert!(b.path().is_dir());
        assert!(projects::edit(a.path(), "project-create", &request).is_err());
    }
}
