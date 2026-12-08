//! M1 exposes existing node operations without creating a second runtime.
//! The adapters preserve the distinction between the access node, a managed
//! target, and the actual owner of a storage transfer.
use super::{identity, manage_read, manage_write, Node};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

fn access(node: &Node, action: &str, mut params: Value) -> Result<Value> {
    let local = identity(node, &node.local()?);
    params["action"] = action.into();
    let mut result = node.operate(&params)?;
    result["access_device"] = local.into();
    Ok(result)
}

fn transfer_owner(node: &Node, args: &Value) -> Result<String> {
    let local = identity(node, &node.local()?);
    let owner = args["owner_device"].as_str().context("缺少复制任务所有者")?;
    ensure!(owner == "local" || owner == local, "此接口仅访问当前接入节点持有的复制任务；远端可查询任务列表与日志");
    Ok(local)
}

pub(super) fn invoke(node: &Node, id: &str, a: &Value) -> Result<Value> {
    let read = |op, params: Value| manage_read(node, a, op, &params);
    let write = |op, params: Value| manage_write(node, a, op, &params);
    match id {
        "device.lifecycle.status" => read("status", json!({})),
        "device.connection.get" => read("config", json!({})),
        "device.connection.network" => read("network", json!({})),
        "device.connection.probe" => read("network-check", json!({"peer":a["peer"]})),
        "device.connection.refresh" => access(node, if a["force"] == true {"recheck"}else{"refresh"}, json!({})),
        "device.connection.pair" => write("pair-save", json!({"peer":a["peer"],
            "ssh_user":a["ssh_user"],"name":a["name"].as_str().unwrap_or(""),"connection":a["peer_connection"]})),
        "device.connection.unpair" => write("pair-forget", json!({"peer":a["peer"],"connection":a["peer_connection"]})),
        "device.connection.set_port" => write("receiver-port", json!({"port":a["port"]})),
        "device.connection.enable" => access(node,"enable",json!({"ssh_port":a["ssh_port"].as_u64().unwrap_or(22)})),
        "device.connection.disable" => access(node,"disable",json!({})),
        "device.connection.authorize_key" => access(node,"authorize-peer-key",json!({"endpoint":a["peer"],"public_key":a["public_key"],
            "shared_admin":a["shared_admin"].as_bool().unwrap_or(false)})),
        "device.lifecycle.rename" => write("rename",json!({"name":a["name"]})),
        "device.lifecycle.retire" => access(node,"retire",json!({"endpoint":a["peer"],"connection":a["peer_connection"]})),
        "device.lifecycle.replace" => access(node,"replace",json!({"endpoint":a["peer"],"connection":a["peer_connection"],
            "replacement":a["replacement"],"replacement_connection":a["replacement_connection"]})),
        "device.lifecycle.invite" => {
            let local=node.local()?;
            let endpoint=identity(node,&local);
            ensure!(endpoint.len()==64 && endpoint.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "当前节点尚无可用接入身份");
            ensure!(local["ssh_account"].as_str().is_some_and(|s|!s.is_empty()) &&
                local["ssh_public_key"].as_str().is_some_and(|s|s.starts_with("ssh-ed25519 ")),
                "当前节点尚无可用 SSH 登录公钥");
            Ok(json!({"type":"wevia-invitation-v1","endpoint":endpoint,"ssh_user":local["ssh_account"],
                "name":local["name"],"public_key":local["ssh_public_key"]}))
        }
        "device.lifecycle.exit" => access(node,"exit-node",json!({})),
        "device.update.catalog" => access(node,"update-catalog",json!({})),
        "device.update.check" => read("update-check",json!({})),
        "device.update.install" => write("update-install",json!({"version":a["version"]})),
        "device.update.restart" => write("restart",json!({})),
        "device.update.launcher_register" => access(node,"launcher-register",json!({"path":a["path"]})),
        "device.update.launcher_refresh" => access(node,"launcher-refresh",json!({})),
        "device.component.install_skill" => write("agent-install",json!({"agent":a["agent"]})),
        "device.component.agent_cli" => write("agent-cli",json!({"agent":a["agent"],"mode":a["mode"]})),
        "device.logs.read" => read("logs",json!({"kind":a["kind"]})),
        "agent.provider.list" => read("agent-info",json!({})),
        "agent.provider.refresh" => read("agent-refresh",json!({})),
        "system.environment.get" => read(if a["refresh"]==true {"environment-refresh"}else{"environment"},json!({})),
        "system.process.list" => read(if a["refresh"]==true {"process-refresh"}else{"process-list"},
            json!({"query":a["query"].as_str().unwrap_or("")})),
        "system.process.terminate" => write("process-terminate",json!({"pid":a["pid"],"identity":a["identity"]})),
        "system.power.get" => read("power-info",json!({})),
        "system.power.shutdown" | "system.power.reboot" | "system.power.suspend" => {
            let action=match id {"system.power.shutdown"=>"shutdown","system.power.reboot"=>"reboot",_=>"sleep"};
            write("power-action",json!({"action":action}))
        }
        "system.power.wake" => write("power-wake",json!({"mac":a["mac"],"broadcast":a["broadcast"]})),
        "storage.transfer.start" => {
            for location in [&a["source"],&a["destination"]] {
                if location["source"].as_str().is_some_and(|s|s.starts_with("peer/")) {
                    ensure!(location["connection"].as_str().is_some_and(|s|!s.is_empty()),
                        "跨设备复制必须保留选定存储来源的 connection");
                }
            }
            let owner=identity(node,&node.local()?);
            let mut result=access(node,"storage-copy",json!({"source":a["source"],"destination":a["destination"],"directory":a["directory"]}))?;
            result["owner_device"]=owner.into();
            Ok(result)
        }
        "storage.transfer.list" | "storage.transfer.log" => {
            let mut result=if id=="storage.transfer.list" {read("transfer-list",json!({}))?}
                else {read("transfer-log",json!({"job":a["job"]}))?};
            let owner=result["device"].clone();
            result["owner_device"]=owner;
            if id=="storage.transfer.log" {result["job"]=a["job"].clone();}
            Ok(result)
        }
        "storage.transfer.results" | "storage.transfer.cancel" => {
            let owner=transfer_owner(node,a)?;
            let mut result=if id=="storage.transfer.results" {
                access(node,"storage-results",json!({"job":a["job"],"offset":a["offset"].as_u64().unwrap_or(0)}))?
            } else {access(node,"storage-cancel",json!({"job":a["job"]}))?};
            result["owner_device"]=owner.into();
            result["job"]=a["job"].clone();
            Ok(result)
        }
        "storage.cloud.summary" => read("cloud-summary",json!({})),
        "storage.cloud.set_policy" => write("cloud-policy",json!({"remote":a["remote"],"policy":a["policy"]})),
        _ => bail!("未知原生能力操作"),
    }
}
