//! Project launch is resolved on the execution node after management verifies
//! the account, recipient and connection. Native history stays on that node.
use super::{capabilities, components, str_field, Node};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs::File, time::Duration};

pub(super) fn dispatch(node: &Node, action: &str, params: &Value) -> Result<Value> {
    if matches!(action, "project-codex-submit" | "project-claude-open") {
        let project = &params["project"];
        validate_selection(project)?;
        return if action == "project-codex-submit" {
            codex(node, project, &params["arguments"])
        } else {
            open_claude(node, project, str_field(params,"session")?, str_field(params,"request_id")?)
        };
    }
    let project_id = str_field(params, "project_id")?;
    let agent = str_field(params, "agent")?;
    ensure!(matches!(agent, "codex" | "claude"), "未知项目 Agent");
    if action == "project-agent-sessions" {
        node.project(project_id)?;
        if agent == "codex" {
            return crate::agent::owned::project_sessions(project_id);
        }
        return claude(node, "list", params);
    }

    let mut project = json!({"project_id":project_id,"directory_id":str_field(params,"main_directory")?});
    if let Some(path) = params.get("working_directory") { project["working_directory"] = path.clone(); }
    let session = str_field(params, "session")?;
    let request = str_field(params, "request_id")?;
    if agent == "codex" {
        // Preserve the UI's existing explicit policy. Ordinary MCP submissions
        // use their own options and retain Codex's default read-only behavior.
        let mut arguments = json!({"request_id":request,"task":str_field(params,"task")?,
            "write":true,"skip_git_repo_check":true});
        if !session.is_empty() { arguments["session"] = json!({"action":"resume","task_id":session}); }
        codex(node, &project, &arguments)
    } else {
        open_claude(node, &project, session, request)
    }
}

fn request_id(request: &str) -> Result<()> {
    ensure!(request.len() == 24 && request.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "项目启动编号无效");
    Ok(())
}

fn validate_selection(project: &Value) -> Result<()> {
    let fields = ["project_id","directory_id","working_directory","member","incarnation"];
    let values = project.as_object().context("缺少织域项目主目录选择")?;
    ensure!(values.len() == fields.len(), "项目启动须携带所选主目录路径和成员身份");
    for key in fields {
        let value = str_field(project,key)?;
        ensure!(!value.trim().is_empty() && !value.contains('\0'), "项目主目录参数 {key} 无效");
    }
    Ok(())
}

fn checked_context(node: &Node, project: &Value) -> Result<Value> {
    let directory = str_field(project,"directory_id")?;
    let context = node.project_context(str_field(project,"project_id")?, "local", directory, false)?;
    let main = str_field(&context, "working_directory")?;
    if project.get("working_directory").is_some() {
        ensure!(str_field(project, "working_directory")? == main, "主目录登记已变化，请重新选择后启动");
    }
    let selected = context["directories"].as_array().and_then(|ds|ds.iter().find(|d|d["id"]==directory))
        .context("项目主目录已移除")?;
    for key in ["member","incarnation"] {
        ensure!(project.get(key).is_none_or(|expected| expected==&selected[key]),
            "项目主目录所属的成员身份已变化");
    }
    ensure!(std::path::Path::new(main).is_dir(), "执行节点上的主目录不可用");
    Ok(context)
}

fn codex(node: &Node, project: &Value, arguments: &Value) -> Result<Value> {
    request_id(str_field(arguments,"request_id")?)?;
    if let Some(record) = crate::agent::owned::project_receipt(project, arguments)? {
        return Ok(json!({"record":record}));
    }
    let context = checked_context(node, project)?;
    let worker = components::bin(&node.app, "workbench")?;
    let record = crate::agent::owned::project_submit(arguments, &context, node.port, &worker)?;
    Ok(json!({"record":record}))
}

fn open_claude(node: &Node, project: &Value, session: &str, request: &str) -> Result<Value> {
    request_id(request)?;
    let context = checked_context(node, project)?;
    let arguments = json!({"project_id":project["project_id"],"main_directory":project["directory_id"],
        "session":session,"request_id":request,"context":context});
    claude(node, "open", &arguments)
}

fn claude(node: &Node, operation: &str, params: &Value) -> Result<Value> {
    let base = node.component_target("local", capabilities::CLAUDE)?.owner_url.context("控制台缺少独立 owner 入口。")?;
    let state = components::claude_state(&node.state)?;
    let token: String = serde_json::from_reader(File::open(state.join("github-owner.json"))
        .context("Claude 控制台执行账户凭证不可用")?)?;
    capabilities::owner_component_post(&base, "/api/project-owner", "X-Wevia-Github-Owner", &token,
        &json!({"operation":operation,"arguments":params}), Duration::from_secs(35))
        .map_err(anyhow::Error::msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_selection_requires_the_path_and_current_member_identity() {
        let selected=json!({"project_id":"p","directory_id":"d","working_directory":"/fixture",
            "member":"member","incarnation":"first"});
        validate_selection(&selected).unwrap();
        for key in ["project_id","directory_id","working_directory","member","incarnation"] {
            let mut missing=selected.clone();missing.as_object_mut().unwrap().remove(key);
            assert!(validate_selection(&missing).is_err(),"missing {key}");
            let mut blank=selected.clone();blank[key]=json!("");
            assert!(validate_selection(&blank).is_err(),"empty {key}");
        }
        let mut injected=selected;injected["context"]=json!({"directories":[]});
        assert!(validate_selection(&injected).is_err());
    }
}
