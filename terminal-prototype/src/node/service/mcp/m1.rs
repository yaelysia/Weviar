//! M1 exposes existing node operations without creating a second runtime.
//! The adapters preserve the distinction between the access node, a managed
//! target, and the actual owner of a storage transfer.
use super::{identity, manage_read, manage_write, Node};
use crate::node::service::{copies, dispatch, notices};
use anyhow::{bail, ensure, Result};
use serde_json::{json, Value};

fn access(node: &Node, action: &str, mut params: Value) -> Result<Value> {
    let local = identity(node, &node.local()?);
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
        ensure!(args[field].as_str().is_some_and(|s| s.len() == length
            && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))),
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

pub(super) fn invoke(node: &Node, id: &str, a: &Value) -> Result<Value> {
    let read = |op, params: Value| manage_read(node, a, op, &params);
    let write = |op, params: Value| manage_write(node, a, op, &params);
    match id {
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
            manage_read(node,&json!({"device":a["provider_device"],"connection":a["provider_connection"]}),"update-provider-catalog",&json!({})),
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
        "device.component.agent_cli" => super::m2::managed_job(node,a,"agent-cli", &json!({"agent":a["agent"],"mode":a["mode"]}),a["agent"].as_str().unwrap_or("")),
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
            super::m2::managed_job(node,a,"power-action",&json!({"action":action}),"power")
        }
        "system.power.wake" => write("power-wake",json!({"mac":a["mac"],"broadcast":a["broadcast"]})),
        "storage.transfer.start" => {
            for location in [&a["source"],&a["destination"]] {
                if location["source"].as_str().is_some_and(|s|s.starts_with("peer/")||s.starts_with("cloud/")) {
                    ensure!(location["connection"].as_str().is_some_and(|s|!s.is_empty()),
                        "跨设备或跨节点云盘复制必须保留选定来源的 connection");
                }
            }
            let owner=identity(node,&node.local()?);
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
            super::m2::transfer(node,a,match id{
                "storage.transfer.results"=>"transfer-results",
                "storage.transfer.cancel"=>"transfer-cancel",
                _=>"transfer-log"
            }),
        "storage.cloud.summary" => read("cloud-summary",json!({})),
        "storage.cloud.set_policy" if a["remote"].as_str().is_some_and(|s|s.starts_with("cloud/")) =>
            super::cloud_source_operation(node,a,"storage-cloud-policy"),
        "storage.cloud.set_policy" => write("cloud-policy",json!({"remote":a["remote"],"policy":a["policy"]})),
        _ => bail!("未知原生能力操作"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{mesh, projects, write_json};
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::path::Path;

    fn member(state: &Path, seed: u8) -> mesh::Profile {
        let mut bytes = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        bytes.extend([seed; 32]);
        let key = format!("ssh-ed25519 {}", STANDARD.encode(bytes));
        let profile = mesh::Profile {
            endpoint: format!("{seed:02x}").repeat(32), member: mesh::local_member(state).unwrap(),
            incarnation: format!("{seed:02x}").repeat(16),
            ssh_access:Some(mesh::SshAccess {user: "fixture".into(), control_port: 18769,
                public_key: key.clone(), host_keys: vec![key]}), native_access:None, name: "fixture".into(),
        };
        write_json(&state.join("mesh/profile.json"), &json!(profile)).unwrap();
        profile
    }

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
