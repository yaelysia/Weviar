//! Project launch is resolved on the execution node after management verifies
//! the account, recipient and connection. Native history stays on that node.
use super::{capabilities, components, str_field, Node};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs::File, time::Duration};

pub(super) fn dispatch(node: &Node, action: &str, params: &Value) -> Result<Value> {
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

    let directory = str_field(params, "main_directory")?;
    str_field(params, "session")?;
    let request = str_field(params, "request_id")?;
    ensure!(request.len() == 24 && request.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "项目启动编号无效");
    if agent == "codex" {
        if let Some(record) = crate::agent::owned::project_receipt(params)? {
            return Ok(json!({"record":record}));
        }
    }
    let context = node.project_context(project_id, "local", directory, false)?;
    let main = str_field(&context, "working_directory")?;
    if params.get("working_directory").is_some() {
        ensure!(str_field(params, "working_directory")? == main, "主目录登记已变化，请重新选择后启动");
    }
    ensure!(std::path::Path::new(main).is_dir(), "执行节点上的主目录不可用");
    if agent == "codex" {
        let worker = components::bin(&node.app, "workbench")?;
        let record = crate::agent::owned::project_submit(params, &context, node.port, &worker)?;
        return Ok(json!({"record":record}));
    }
    let mut arguments = params.clone();
    arguments["context"] = context;
    claude(node, "open", &arguments)
}

fn claude(node: &Node, operation: &str, params: &Value) -> Result<Value> {
    let base = node.component_target("local", capabilities::CLAUDE)?.url;
    let state = components::claude_state(&node.state)?;
    let token: String = serde_json::from_reader(File::open(state.join("github-owner.json"))
        .context("Claude 控制台执行账户凭证不可用")?)?;
    capabilities::owner_component_post(&base, "/api/project-owner", "X-Wevia-Github-Owner", &token,
        &json!({"operation":operation,"arguments":params}), Duration::from_secs(35))
        .map_err(anyhow::Error::msg)
}
