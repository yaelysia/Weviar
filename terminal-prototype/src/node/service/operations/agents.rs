//! Claude and Codex use the same owner and component endpoints for panel,
//! model and MCP calls. Only the panel receives a restricted projection.
use super::{snapshot, target::{payload, select, Target}, tasks::wrap, Node};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

fn component(node: &Node, args: &Value, action: &Value, write: bool) -> Result<(Target, Value)> {
    let target = select(node, args, "device", write)?;
    let result = target.component_action(node, action, &payload(args))?;
    Ok((target, result))
}

pub(in crate::node::service) fn panel_claude(node: &Node, id: &str, args: &Value) -> Result<Value> {
    let action = crate::capabilities::panel_claude_action(id, args).map_err(anyhow::Error::msg)?;
    let (target, result) = component(node, args, &action, action["method"] != "GET")?;
    let mut page = claude_page(id,result);
    page["owner_account"] = target.account.into();
    page["device"] = target.id.into();
    Ok(page)
}

/// Session reads and replies the panel sends straight to the owner node. They
/// are not catalogue operations, so an approved phone gets exactly this list.
const SESSION_ROUTES: &[(&str, &str, bool)] = &[
    ("agent.codex.task_progress", "codex-task-progress", false),
    ("agent.codex.task_input", "codex-task-input", true),
    ("agent.codex.task_input_status", "codex-task-input-status", false),
    ("agent.workspace.view", "agent-workspace", false),
];

pub(in crate::node::service) fn is_session_route(id: &str) -> bool {
    crate::capabilities::is_panel_claude(id) || SESSION_ROUTES.iter().any(|route| route.0 == id)
}

pub(in crate::node::service) fn session_route(node: &Node, id: &str, args: &Value) -> Result<Value> {
    let Some((_, operation, write)) = SESSION_ROUTES.iter().find(|route| route.0 == id) else {
        return panel_claude(node, id, args);
    };
    let target = select(node, args, "device", *write)?;
    let mut result = target.management(node, operation, &payload(args))?;
    target.stamp(&mut result);
    Ok(result)
}

// Do not copy component configuration, tool payloads or inline media into
// the device panel's short-lived conversation cache.
fn claude_page(id:&str, mut data:Value) -> Value {
    match id {
        "agent.claude.options" | "agent.claude.live" | "agent.claude.tool" | "agent.claude.configure" => data,
        "agent.claude.limits" => json!({"usage":data["usage"].take(),"checked_at":data["checked_at"]}),
        "agent.claude.projects" => json!({"projects":data["projects"].take(),"selected":data["selected"]}),
        "agent.claude.sessions" => json!({"sessions":data["sessions"].take(),"warning":data["warning"],"refreshing":data["refreshing"],"checked_at":data["checked_at"]}),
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

pub(super) fn invoke(node: &Node, id: &str, a: &Value) -> Result<Value> {
    if let Some((action, write)) = crate::capabilities::component_action(id) {
        return Ok(component(node, a, action, write)?.1);
    }
    match id {
        "agent.codex.devices"=>{
            let devices:Vec<_>=snapshot(node)?.into_iter().filter(|row|
                (row["local"]==true||(row["paired"]==true && row["reachable"]==true && row["capability_source"]=="verified_probe")) &&
                row["capabilities"].as_array().is_some_and(|caps|
                    ["agent.codex.delegate","agent.codex.owned.v1","terminal.background.v1"]
                        .iter().all(|cap|caps.iter().any(|v|v==*cap)))).collect();
            Ok(json!({"devices":devices}))
        }
        "agent.codex.sessions" | "agent.codex.history" => {
            let target = select(node,a,"device",false)?;
            let op = if id.ends_with(".sessions") { "codex-sessions" } else { "codex-history" };
            let mut page = target.terminal(node,op,a)?;
            target.check_connection(node)?;
            page["owner_account"] = target.account.into();
            page["device"] = target.id.into();
            Ok(page)
        }
        "agent.codex.limits"=>{
            let target=select(node,a,"device",false)?;
            let mut data = target.management(node, "codex-limits", &json!({}))?;
            target.check_connection(node)?;
            data["device"]=target.id.into();
            data["owner_account"]=target.account.into();
            Ok(data)
        }
        "agent.codex.models"=>{
            let target=select(node,a,"device",false)?;
            let catalog=target.terminal(node,"codex-models",a)?;
            target.check_connection(node)?;
            Ok(catalog)
        }
        "agent.codex.submit"=>{
            let target=select(node,a,"device",true)?;
            let request=a["request_id"].as_str().context("缺少派单编号")?;
            let row=if a.get("weviar_project").is_some() {
                let params=project_submission(a)?;
                let result=target.project_management(node,"project-codex-submit",&params)?;
                project_result_string(&result["record"],"id")?;
                result["record"].clone()
            } else {
                target.terminal(node,"codex-submit",a)?
            };
            ensure!(row["id"] == format!("codex_{request}"),"目标返回的任务编号不匹配，请查询原任务，勿重复派单");
            Ok(wrap(&target,"codex",row,None))
        }
        "project.agent.sessions"=>{
            let target=select(node,a,"device",false)?;
            let mut result=target.project_management(node,"project-agent-sessions",
                &json!({"project_id":a["project_id"],"agent":a["agent"]}))?;
            let rows=result["sessions"].as_array_mut().context("执行节点项目会话列表不兼容，请更新目标节点及 Claude 组件")?;
            for row in rows {
                project_result_string(row,"id")?;
                if a["agent"]=="codex" {
                    project_result_string(row,"native_session_id")?;
                    row["task"]=target.reference("codex",&row["id"],None);
                } else {
                    project_result_string(row,"native_project_id")?;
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
            project_result_string(&row,"id")?;
            project_result_string(&row,"session")?;
            let reference=target.component_reference(&row["id"],&row["session"]);
            Ok(json!({"device":reference["device"],"owner_account":reference["owner_account"],
                "id":reference["id"],"session":reference["session"],"session_ref":reference,
                "draft":row["draft"],"phase":row["phase"],"model_turn_enqueued":false}))
        }
        _=>bail!("未知 Agent 能力"),
    }
}

fn project_result_string<'a>(value:&'a Value,key:&str)->Result<&'a str> {
    value[key].as_str().filter(|text|!text.trim().is_empty()&&!text.contains('\0'))
        .with_context(||format!("执行节点项目 Agent 结果不兼容：缺少有效的 {key}，请更新目标节点及 Claude 组件；原操作可能已受理，勿重复派单"))
}

fn project_submission(a:&Value)->Result<Value> {
    let mut body = payload(a);
    let arguments = body.as_object_mut().context("派单参数必须是对象")?;
    let project=arguments.remove("weviar_project").context("缺少织域项目选择")?;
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

    #[test]
    fn project_results_reject_missing_or_invalid_native_ids_before_creating_references() {
        // Older Claude components named the native project ID route, not id;
        // never turn a missing native project ID into a null session_ref.
        let old=json!({"route":"project","session":"session"});
        assert!(project_result_string(&old,"id").unwrap_err().to_string().contains("更新目标节点"));
        for key in ["id","native_project_id","native_session_id","session"] {
            for bad in [Value::Null,json!(42),json!(""),json!("  "),json!("bad\0id")] {
                let mut value=json!({});value[key]=bad;
                assert!(project_result_string(&value,key).is_err(),"{key}");
            }
            let mut value=json!({});value[key]=json!("valid-id");
            assert_eq!(project_result_string(&value,key).unwrap(),"valid-id");
        }
    }
}
