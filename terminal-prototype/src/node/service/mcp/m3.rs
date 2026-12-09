//! Native Codex access uses the same selected account and transport as
//! structured commands. The owning Worker and original task records live
//! entirely on the execution device.
use super::{m2::{select,wrap},snapshot,Node};
use anyhow::{bail,ensure,Context,Result};
use serde_json::{json,Value};

pub(super) fn invoke(node:&Node,id:&str,a:&Value)->Result<Value> {
    match id {
        "agent.codex.devices"=>{
            let devices:Vec<_>=snapshot(node)?.into_iter().filter(|row|
                (row["local"]==true||row["paired"]==true) &&
                row["capabilities"].as_array().is_some_and(|caps|
                    ["agent.codex.delegate","agent.codex.owned.v1","terminal.background.v1"]
                        .iter().all(|cap|caps.iter().any(|v|v==*cap)))).collect();
            Ok(json!({"devices":devices}))
        }
        "agent.codex.models"=>{
            let target=select(node,a,"device",false)?;
            target.terminal(node,"codex-models",a)
        }
        "agent.codex.submit"=>{
            let target=select(node,a,"device",true)?;
            let row=if a.get("weviar_project").is_some() {
                let params=project_submission(a)?;
                target.project_management(node,"project-codex-submit",&params)?["record"].clone()
            } else {
                target.terminal(node,"codex-submit",a)?
            };
            Ok(wrap(&target,"codex",row,None))
        }
        "project.agent.sessions"=>{
            let target=select(node,a,"device",false)?;
            let mut result=target.project_management(node,"project-agent-sessions",
                &json!({"project_id":a["project_id"],"agent":a["agent"]}))?;
            let rows=result["sessions"].as_array_mut().context("执行节点未返回项目会话列表")?;
            for row in rows {
                if a["agent"]=="codex" {
                    row["task"]=target.reference("codex",&row["id"],None);
                } else {
                    row["session_ref"]=target.component_reference(&row["native_project_id"],&row["id"]);
                }
            }
            Ok(result)
        }
        "agent.claude.project_open"=>{
            let target=select(node,a,"device",true)?;
            let params=json!({"project":{"project_id":a["project_id"],"directory_id":a["main_directory"],
                "working_directory":a["working_directory"],"member":a["member"],"incarnation":a["incarnation"]},
                "session":a["session"].as_str().unwrap_or(""),"request_id":a["request_id"]});
            let row=target.project_management(node,"project-claude-open",&params)?;
            let reference=target.component_reference(&row["id"],&row["session"]);
            Ok(json!({"device":reference["device"],"owner_account":reference["owner_account"],
                "id":reference["id"],"session":reference["session"],"session_ref":reference,
                "draft":row["draft"],"phase":row["phase"],"model_turn_enqueued":false}))
        }
        "task.record.respond"=>{
            let task=&a["task"];
            ensure!(task["kind"]=="codex" && task["owner_account"].is_string(),"请选择原 Codex 任务及执行账户");
            let mut selected=task.clone();
            selected["connection"]=a["connection"].clone();
            let target=select(node,&selected,"owner_device",true)?;
            let job=task["id"].as_str().context("缺少 Codex 任务 ID")?;
            let result=target.terminal(node,"codex-respond",&json!({"id":job,"request_id":a["request_id"],"answers":a["answers"]}))?;
            Ok(json!({"task":target.reference("codex",&task["id"],None),"accepted":result["accepted"]}))
        }
        _=>bail!("未知 Agent 能力"),
    }
}

fn project_submission(a:&Value)->Result<Value> {
    let mut arguments=a.as_object().context("派单参数必须是对象")?.clone();
    let project=arguments.remove("weviar_project").context("缺少织域项目选择")?;
    for key in ["device","connection","owner_account"] { arguments.remove(key); }
    ensure!(["workspace","worktree","cwd"].iter().all(|key| !arguments.contains_key(*key)),
        "织域项目派单使用所选主目录，不能另选 workspace、worktree 或 cwd");
    Ok(json!({"project":project,"arguments":arguments}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_dispatch_strips_only_transport_and_preserves_submission_intent() {
        let selected=json!({"project_id":"p","directory_id":"d","working_directory":"/fixture",
            "member":"member","incarnation":"first"});
        let args=json!({"device":"remote","connection":"current","owner_account":"owner","weviar_project":selected,
            "request_id":"a".repeat(24),"task":"inspect","write":false,"model":"fixture","reasoning_effort":"high",
            "session":{"action":"fork","thread_id":"00000000-0000-4000-8000-000000000001"},"ephemeral":true});
        let dispatched=project_submission(&args).unwrap();
        assert_eq!(dispatched["project"],selected);
        for key in ["request_id","task","write","model","reasoning_effort","session","ephemeral"] {
            assert_eq!(dispatched["arguments"][key],args[key],"{key}");
        }
        for key in ["device","connection","owner_account","weviar_project"] {
            assert!(dispatched["arguments"].get(key).is_none(),"{key}");
        }
        for key in ["workspace","worktree","cwd"] {
            let mut changed=args.clone();changed[key]=json!("/fixture");
            assert!(project_submission(&changed).is_err(),"{key}");
        }
    }
}
