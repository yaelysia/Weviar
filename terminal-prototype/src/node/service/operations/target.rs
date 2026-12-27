//! An execution target binds the selected account to one connection.
//! Keep transport details out of durable task references and owner payloads.
use super::{identity, manage, Node};
use crate::node::peers::Plan;
use crate::terminal_agent;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::time::Duration;

// Once selected, routing fields must never reach the target's component,
// worker or provider as business parameters.
pub(super) fn payload(args: &Value) -> Value {
    let mut value = args.clone();
    if let Some(fields) = value.as_object_mut() {
        for field in ["device", "connection", "owner_account"] { fields.remove(field); }
    }
    value
}

pub(super) struct Target {
    pub(super) id:String,
    pub(super) account:String,
    pub(super) connection:Option<String>,
    platform:String,
    pub(super) task_access:bool,
    pub(super) transfer_ref:bool,
    pub(super) structured_terminal:bool,
    pub(super) command_v2:bool,
    pub(super) wsl_terminal:bool,
    project_agent_mcp:bool,
    codex_control:bool,
}
impl Target {
    fn invoke(&self, node: &Node, op: &str, params: &Value) -> Result<Value> {
        let device = if self.local() { "local" } else { &self.id };
        manage::invoke(node, device, op, params, &json!(self.connection))
    }

    pub(super) fn management(&self, node: &Node, op: &str, params: &Value) -> Result<Value> {
        let mut result = self.invoke(node, op, params)?;
        result["device"] = json!(self.id);
        Ok(result)
    }

    pub(super) fn stamp(&self, result: &mut Value) {
        result["device"] = json!(self.id);
        result["owner_account"] = json!(self.account);
        if let Some(connection) = &self.connection { result["connection"] = json!(connection); }
    }

    fn require_project_protocol(&self) -> Result<()> {
        ensure!(self.local() || self.project_agent_mcp,
            "目标节点尚不支持项目 MCP 协议，请更新目标节点并重新探测后再使用项目 Agent 功能");
        Ok(())
    }

    pub(super) fn project_management(&self, node: &Node, operation: &str, arguments: &Value) -> Result<Value> {
        ensure!(matches!(operation,"project-codex-submit"|"project-claude-open"|"project-agent-sessions"),
            "未知项目 Agent 操作");
        self.require_project_protocol()?;
        let result = self.invoke(node, operation, arguments)?;
        self.check_connection(node)?;
        Ok(result)
    }

    pub(super) fn component_reference(&self, id: &Value, session: &Value) -> Value {
        json!({"device":self.id,"owner_account":self.account,"id":id,"session":session})
    }

    pub(super) fn check_connection(&self, node: &Node) -> Result<()> {
        if let Some(generation)=&self.connection {
            let (actual,peer)=node.peers.pairing(&self.id)?;
            ensure!(&actual==generation && peer["ssh_user"]==self.account.as_str(),
                "设备连接已变化，请查询原任务，不要重复执行写操作");
        }
        Ok(())
    }

    pub(super) fn owner_management(&self, node: &Node, operation: &str, arguments: &Value) -> Result<Value> {
        self.invoke(node, "github-owner", &json!({"operation": operation, "arguments": arguments}))
    }

    fn plan(&self,op:&str,body:&Value)->Plan {
        // MCP clients drop a call after 60 seconds and then know nothing about
        // it. Leave time to connect, but report before that.
        let seconds=match op {
            "run"=>(body["timeout_seconds"].as_u64().unwrap_or(15)+22).min(50),
            "background-wait"=>body["seconds"].as_u64().unwrap_or(0)+30,
            _ if op.starts_with("codex-")=>65,
            _=>50,
        };
        Plan {budget:Duration::from_secs(seconds),acknowledged:self.command_v2,
            repeatable:match op {
                "run"=>body["receipt"].is_string(),
                // The request ID already makes a submission idempotent.
                "background-start"|"background-get"|"background-list"|"background-output"|"background-wait"
                    |"session-shells"|"session-list"|"session-read"|"codex-get"|"codex-list"|"codex-output"=>true,
                _=>false,
            }}
    }

    pub(super) fn local(&self)->bool {self.connection.is_none()}
    pub(super) fn reference(&self,kind:&str,id:&Value,category:Option<&str>)->Value {
        let mut result=json!({"kind":kind,"id":id,"owner_device":self.id,"owner_account":self.account});
        // The pairing generation changes on node restart. A durable task
        // reference must not embed that transient credential. Writes take a
        // separate current connection; reads verify the original account.
        if let Some(c)=category {result["category"]=json!(c);}
        result
    }
    pub(super) fn component_action(&self,node:&Node,action:&Value,params:&Value)->Result<Value> {
        let resolve = || {
            let local = node.local()?;
            let expected = self.connection.as_deref().map(|generation| (generation, self.account.as_str()));
            node.peers.component_bound(
                &self.id, crate::capabilities::CLAUDE, &local,
                &node.owner, &node.app, &node.version, expected,
            )
        };
        let target = resolve()?;
        let result = crate::capabilities::invoke_component_at(
            &target, action, params.as_object().context("组件参数无效")?,
            || resolve().map_err(|error| error.to_string()),
        ).map_err(anyhow::Error::msg)?;
        self.check_connection(node)?;
        Ok(result)
    }
    pub(super) fn terminal(&self,node:&Node,op:&str,args:&Value)->Result<Value> {
        let mut body = payload(args);
        let map=body.as_object_mut().context("终端参数无效")?;
        for field in ["detail","notify_session","notify_note"] {map.remove(field);}
        body["op"]=json!(op);
        if self.local() && matches!(op,"codex-sessions"|"codex-history") {
            crate::agent::node_read(&body,op=="codex-history")
        } else if self.local() {
            let worker=super::super::super::components::bin(&node.app,"workbench").ok();
            terminal_agent::execute(&body,worker.as_deref())
        } else if self.codex_control && matches!(op,"codex-sessions"|"codex-history"|"codex-models"|"codex-submit") {
            // Reuse the verified management stream. Older peers keep terminal RPC.
            let result = self.invoke(node, op, &json!({"arguments":body}))?;
            self.check_connection(node)?;
            Ok(result)
        } else if op=="run" && body["shell"]=="ssh" {
            ensure!(body.get("cwd").is_none(),"原生 SSH 模式不接受独立 cwd，请在远端命令中显式指定目录");
            let script=body["command"].as_str().filter(|s|!s.trim().is_empty() && !s.contains('\0') && s.len()<=32768).context("命令无效")?;
            node.peers.terminal_raw(&self.id,&self.account,self.connection.as_deref().unwrap(),script,
                body["timeout_seconds"].as_u64().unwrap_or(15),body["output_limit"].as_u64().unwrap_or(32768))
        } else {
            if self.command_v2 {body["ack"]=true.into();}
            // The advertised protocol may be outdated right after a rollback.
            if op=="run" && body["receipt"].is_string() {body["op"]="run-once".into();}
            node.peers.terminal_rpc(&self.id,&self.account,self.connection.as_deref().unwrap(),&self.platform,&body,self.plan(op,&body))
        }
    }
}
pub(super) fn select(node:&Node,args:&Value,key:&str,write:bool)->Result<Target> {
    let own=identity(node);
    let id=args[key].as_str().context("缺少目标设备")?;
    let target=if id=="local" || id==own {
        ensure!(args["connection"].is_null(),"本机目标不应携带远端连接代次");
        Target{id:own,account:node.owner.clone(),connection:None,platform:super::super::platform().into(),
            task_access:true,transfer_ref:true,structured_terminal:true,command_v2:true,wsl_terminal:cfg!(windows),project_agent_mcp:true,codex_control:false}
    } else {
        let (generation,peer)=node.peers.pairing(id)?;
        if write || !args["connection"].is_null() {
            ensure!(args["connection"].as_str()==Some(generation.as_str()),"远端执行或写操作须携带当前连接代次");
        }
        let account=peer["ssh_user"].as_str().context("目标 SSH 账户无效")?.to_owned();
        let reported=peer["result"]["node"].as_object().map(|_|&peer["result"]["node"]).unwrap_or(&peer["last_node"]);
        let advertises=|name:&str| reported["capabilities"].as_array().is_some_and(|caps|caps.iter().any(|v|v==name));
        Target{id:id.into(),account,connection:Some(generation),platform:reported["platform"].as_str().unwrap_or("").into(),
            task_access:advertises("node.task-access.v1"),transfer_ref:advertises("storage.task-ref.v1"),structured_terminal:advertises("terminal.command.v1"),
            command_v2:advertises(terminal_agent::COMMAND_V2),
            wsl_terminal:advertises(crate::terminal_shell::WSL_CAPABILITY),
            codex_control:reported["control_version"]==1 && advertises("node.management.v1") &&
                advertises("agent.codex.control.v1"),
            project_agent_mcp:advertises(crate::capabilities::PROJECT_AGENT_MCP)}
    };
    if let Some(expected)=args["owner_account"].as_str() {
        ensure!(expected==target.account,"任务或终端所属账户与当前连接账户不一致");
    }
    let bound=!args["owner_member"].is_null()||!args["owner_incarnation"].is_null();
    if bound{
        ensure!(args["owner_account"].is_string(),"任务缺少原执行账户");
        let owner=crate::storage::reservation::MemberRef{
            device:target.id.clone(),account:target.account.clone(),
            member:args["owner_member"].as_str().context("任务缺少原成员身份")?.into(),
            incarnation:args["owner_incarnation"].as_str().context("任务缺少原入域代次")?.into()
        };
        owner.check(&node.state)?;
    }
    Ok(target)
}
#[cfg(test)]
mod project_protocol_tests {
    use super::*;

    #[test]
    fn project_operations_require_the_new_remote_protocol_without_affecting_task_references() {
        let mut target=Target{id:"remote".into(),account:"owner".into(),connection:Some("generation".into()),
            platform:"linux".into(),task_access:true,transfer_ref:true,structured_terminal:true,command_v2:true,wsl_terminal:false,project_agent_mcp:false,codex_control:false};
        assert!(target.require_project_protocol().unwrap_err().to_string().contains("更新目标节点"));
        // Existing owner tasks on older nodes keep their ordinary reference
        // contract; the protocol gate is only in project_management.
        assert_eq!(target.reference("codex",&json!("codex_fixture"),None)["owner_account"],"owner");
        target.project_agent_mcp=true;
        assert!(target.require_project_protocol().is_ok());
        target.project_agent_mcp=false;
        target.connection=None;
        assert!(target.require_project_protocol().is_ok());
    }
}
