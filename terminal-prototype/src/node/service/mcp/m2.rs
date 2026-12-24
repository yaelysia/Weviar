//! M2 keeps terminal execution under the selected OS/SSH account. Task
//! references point to existing command workers, storage jobs and management
//! receipts. There is no second scheduler or copy of their state.
use super::{identity,manage_read,manage_write,Node};
use crate::node::peers::{Lost,Plan};
use crate::terminal_agent;
use anyhow::{bail,ensure,Context,Result};
use serde_json::{json,Value};
use std::time::Duration;

/// Repeatable short commands with a receipt, WSL and bash scripts, and waiting
/// for a background command to end.
pub(in crate::node::service) const COMMAND_V2: &str = "terminal.command.v2";

pub(super) struct Target {
    pub(super) id:String,
    pub(super) account:String,
    connection:Option<String>,
    platform:String,
    task_access:bool,
    transfer_ref:bool,
    structured_terminal:bool,
    command_v2:bool,
    wsl_terminal:bool,
    project_agent_mcp:bool,
    codex_control:bool,
}
impl Target {
    fn require_project_protocol(&self) -> Result<()> {
        ensure!(self.local() || self.project_agent_mcp,
            "目标节点尚不支持项目 MCP 协议，请更新目标节点并重新探测后再使用项目 Agent 功能");
        Ok(())
    }

    pub(super) fn project_management(&self, node: &Node, operation: &str, arguments: &Value) -> Result<Value> {
        ensure!(matches!(operation,"project-codex-submit"|"project-claude-open"|"project-agent-sessions"),
            "未知项目 Agent 操作");
        self.require_project_protocol()?;
        let device = if self.local() { "local" } else { &self.id };
        let result = super::manage::invoke(node, device, operation, arguments, &json!(self.connection))?;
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
        let device = if self.local() { "local" } else { &self.id };
        super::manage::invoke(node, device, "github-owner", &json!({ "operation": operation, "arguments": arguments }),
            &json!(self.connection))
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
    fn args(&self)->Value {json!({"device":self.id,"connection":self.connection})}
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
        let mut body=args.clone();
        let map=body.as_object_mut().context("终端参数无效")?;
        for field in ["device","connection","owner_account","detail","notify_session","notify_note"] {map.remove(field);}
        body["op"]=json!(op);
        if self.local() && matches!(op,"codex-sessions"|"codex-history") {
            crate::agent::node_read(&body,op=="codex-history")
        } else if self.local() {
            let worker=super::super::super::components::bin(&node.app,"workbench").ok();
            terminal_agent::execute(&body,worker.as_deref())
        } else if self.codex_control && matches!(op,"codex-sessions"|"codex-history"|"codex-models"|"codex-submit") {
            // Reuse the verified management stream. Older peers keep terminal RPC.
            let result=super::manage::invoke(node,&self.id,op,&json!({"arguments":body}),&json!(self.connection))?;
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
    let local=node.local()?;
    let own=identity(node,&local);
    let id=args[key].as_str().context("缺少目标设备")?;
    let target=if id=="local" || id==own {
        ensure!(args["connection"].is_null(),"本机目标不应携带远端连接代次");
        Target{id:own,account:node.owner.clone(),connection:None,platform:local["platform"].as_str().unwrap_or("").into(),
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
            command_v2:advertises(COMMAND_V2),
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
pub(super) fn wrap(target:&Target,kind:&str,row:Value,category:Option<&str>)->Value {
    let ops=if kind=="management" || (kind=="transfer" && !target.task_access) {json!(["get","output"])}
        else if kind=="codex" {json!(["get","output","cancel","respond"])}
        else{json!(["get","output","cancel"])};
    let streams=match kind {"command"=>json!(["stdout","stderr"]),"codex"=>json!(["result","events","stderr"]),"github"=>json!(["events"]),"transfer" if target.task_access=>json!(["results","log"]),_=>json!(["log"])};
    let mut task=target.reference(kind,&row["id"],category);
    if kind=="transfer"&&row["task_owner"].is_object(){
        let owner=&row["task_owner"];
        task["owner_device"]=owner["device"].clone();
        task["owner_account"]=owner["account"].clone();
        task["owner_member"]=owner["member"].clone();
        task["owner_incarnation"]=owner["incarnation"].clone();
    }
    json!({"task":task,"phase":row["phase"],"record":row,"operations":ops,"streams":streams})
}
fn terminal(node:&Node,id:&str,a:&Value)->Result<Value> {
    let (op,write)=match id {
        "terminal.command.run"=>("run",true),
        "terminal.shells.list"=>("session-shells",false),
        "terminal.session.list"=>("session-list",false),
        "terminal.session.create"=>("session-create",true),
        "terminal.session.read"=>("session-read",false),
        "terminal.session.write"=>("session-write",true),
        "terminal.session.resize"=>("session-resize",true),
        "terminal.session.close"=>("session-close",true),
        "terminal.background.start"=>("background-start",true),
        _=>bail!("未知终端能力"),
    };
    let target=select(node,a,"device",write)?;
    if op=="session-create" && a.get("wsl_distribution").is_some() {
        ensure!(target.wsl_terminal,"目标设备尚未提供 WSL 终端选择。");
    }
    if matches!(op,"run"|"background-start") && (a.get("wsl_distribution").is_some() || a["shell"]=="bash") {
        ensure!(a["shell"]!="ssh","原生 SSH 模式不支持 wsl_distribution");
        ensure!(target.command_v2,"目标设备需要更新后才能直接用 bash 或在 WSL 发行版中执行命令");
    }
    let notice=op=="background-start" && a.get("notify_session").is_some();
    if notice {
        ensure!(target.command_v2,"目标设备需要更新后才能在任务结束时通知会话");
        ensure!(a["notify_note"].as_str().unwrap_or("").chars().count()<=500,"notify_note 过长，请控制在 500 字内");
        // An unknown session must fail before the command starts.
        node.notice_session(&a["notify_session"])?;
    }
    if op=="run" {return run(node,&target,a);}
    if !target.local() && a.get("session_id").is_some() {
        ensure!(a["owner_account"].is_string(),"远端已存在的终端须携带原执行账户");
    }
    // A pre-M2 node can advertise sessions without installing terminal-rpc.
    // Select its existing account-bound management path before issuing a write.
    let mut result=match op {
        "session-shells" if !target.wsl_terminal =>
            json!({"native":true,"wsl_distributions":[],"persistent_wsl":false}),
        "session-list" if !target.structured_terminal =>
            manage_read(node,&target.args(),"terminal-list",&json!({}))?,
        "session-close" if !target.structured_terminal =>
            manage_write(node,&target.args(),"terminal-close",&json!({"session_id":a["session_id"]}))?,
        _=>target.terminal(node,op,a)?,
    };
    result["device"]=json!(target.id);
    result["owner_account"]=json!(target.account);
    if let Some(c)=&target.connection {result["connection"]=json!(c);}
    if op=="background-start" {
        result["task"]=target.reference("command",&result["id"],None);
        result["operations"]=json!(["get","output","cancel"]);
        if notice && matches!(result["phase"].as_str(),Some("queued"|"running"|"unknown")) {
            // The command is running either way. Report a lost notice as such.
            match node.notices.add(node,&result["task"],a) {
                Ok(())=>result["notify"]="registered".into(),
                Err(e)=>result["notify_error"]=format!("任务已启动，未能登记完成通知：{e}").into(),
            }
        }
    }
    Ok(result)
}
/// A reply that got lost leaves a task reference, not a guess.
fn run(node:&Node,target:&Target,a:&Value)->Result<Value> {
    let mut body=a.clone();
    let receipt=target.command_v2 && !target.local() && a["shell"]!="ssh";
    if receipt {
        let mut id=[0u8;16];
        getrandom::getrandom(&mut id).map_err(|e|anyhow::anyhow!("{e}"))?;
        body["receipt"]=id.iter().map(|b|format!("{b:02x}")).collect::<String>().into();
    }
    let mut result=match target.terminal(node,"run",&body) {
        Err(error) if receipt && error.is::<Lost>()=>{
            let received=error.downcast_ref::<Lost>().is_some_and(|lost|lost.received);
            json!({"phase":"unknown","exit_code":null,"success":null,"remote_may_continue":true,"message":if received
                {"目标设备已收到命令，尚未收到结果。用 get_task 查询此任务，不要重新执行。"}
                else {"未确认目标设备收到命令。用 get_task 查询此任务，提示找不到任务时命令没有执行，可以重新提交。"}})
        }
        other=>other?,
    };
    // A repeated request finds the recorded reason instead of the first error.
    if let (true,Some(message))=(result["phase"]=="error" && result["exit_code"].is_null(),result["message"].as_str()) {bail!("{message}");}
    if receipt && matches!(result["phase"].as_str(),Some("unknown"|"running")) {
        result["task"]=target.reference("command",&body["receipt"],None);
    }
    if a["detail"]!="full" {return Ok(brief(&result));}
    result["device"]=json!(target.id);
    result["owner_account"]=json!(target.account);
    if let Some(c)=&target.connection {result["connection"]=json!(c);}
    Ok(result)
}
/// Absent fields mean: no exit code, empty output, nothing truncated.
fn brief(full:&Value)->Value {
    let mut result=json!({"phase":full["phase"]});
    for key in ["exit_code","message","task","remote_may_continue"] {
        if !full[key].is_null() {result[key]=full[key].clone();}
    }
    for stream in ["stdout","stderr"] {
        if full[stream].as_str().is_some_and(|text|!text.is_empty()) {result[stream]=full[stream].clone();}
        let truncated=format!("{stream}_truncated");
        if full[&truncated]==true {
            let bytes=format!("{stream}_bytes");
            result[&bytes]=full[&bytes].clone();
            result[truncated]=true.into();
        }
    }
    result
}
fn management_row(node:&Node,target:&Target,id:&Value,category:&str)->Result<Value> {
    ensure!(matches!(category,"codex"|"claude-code"|"power"),"未知管理任务类别");
    manage_read(node,&target.args(),"task-management-get",&json!({"category":category,"job":id}))
}
fn task_list(node:&Node,a:&Value)->Result<Value> {
    let target=select(node,a,"owner_device",false)?;
    let kind=a["kind"].as_str().context("缺少任务类型")?;
    if matches!(kind,"command"|"codex") {
        let mut r=target.terminal(node,if kind=="command"{"background-list"}else{"codex-list"},&json!({
            "limit":a["limit"].as_u64().unwrap_or(50),"cursor":a["cursor"].as_u64().unwrap_or(0)}))?;
        let rows=r.as_object_mut().context("任务列表响应无效")?.remove("jobs").context("任务列表缺少 jobs")?;
        r["tasks"]=json!(rows.as_array().context("后台命令列表无效")?.iter().cloned().map(|row|wrap(&target,kind,row,None)).collect::<Vec<_>>());
        return Ok(r);
    }
    let r=match kind {
        "transfer"=>manage_read(node,&target.args(),"transfer-list",&json!({}))?,
        "management"=>manage_read(node,&target.args(),"task-management-list",&json!({}))?,
        _=>bail!("未知任务类型"),
    };
    let rows=r["jobs"].as_array().context("任务列表无效")?;
    let total=rows.len();
    let cursor=a["cursor"].as_u64().unwrap_or(0).min(total as u64) as usize;
    let limit=a["limit"].as_u64().unwrap_or(50) as usize;
    let tasks:Vec<_>=rows.iter().skip(cursor).take(limit).map(|row|
        wrap(&target,kind,row.clone(),row["category"].as_str())).collect();
    Ok(json!({"tasks":tasks,"total":total,"next_cursor":(cursor+limit<total).then_some(cursor+limit)}))
}
fn task_access(node:&Node,id:&str,a:&Value)->Result<Value> {
    let task=&a["task"];
    let kind=task["kind"].as_str().context("缺少任务类型")?;
    let job=task["id"].as_str().context("缺少任务 ID")?;
    let raw=if kind=="codex"{job.strip_prefix("codex_").context("Codex 任务 ID 无效")?}else{job};
    ensure!(raw.len()==if kind=="codex"{24}else{32} && raw.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)),"任务 ID 无效");
    let cancel=id=="task.record.cancel";
    let mut selected=task.clone();
    if cancel {selected["connection"]=a["connection"].clone();}
    let target=select(node,&selected,"owner_device",cancel)?;
    ensure!(task["owner_account"].is_string(),"任务须保留原执行账户");
    let category=task["category"].as_str();
    if kind=="management" {ensure!(category.is_some(),"管理任务须携带类别");}
    else {ensure!(category.is_none(),"此任务不应携带管理类别");}
    let mut reference=target.reference(kind,&json!(job),category);
    let mut transfer_params=json!({"job":job});
    if kind=="transfer"{
        transfer_binding(&target,task,&mut reference,&mut transfer_params)?;
    }
    if cancel {
        let result=match kind {
            "command"=>target.terminal(node,"background-cancel",&json!({"id":job}))?,
            "codex"=>target.terminal(node,"codex-cancel",&json!({"id":job}))?,
            "transfer"=>manage_write(node,&target.args(),"transfer-cancel",&transfer_params)?,
            _=>bail!("此类型任务没有取消接口"),
        };
        return Ok(json!({"task":reference,"accepted":result["accepted"],"record":result}));
    }
    if id=="task.record.get" {
        let row=match kind {
            "command"=>target.terminal(node,"background-get",&json!({"id":job}))?,
            "codex"=>target.terminal(node,"codex-get",&json!({"id":job}))?,
            "transfer" if target.transfer_ref=>manage_read(node,&target.args(),"transfer-get",&transfer_params)?,
            "transfer"=>{
                let r=manage_read(node,&target.args(),"transfer-list",&json!({}))?;
                r["jobs"].as_array().context("复制任务列表无效")?.iter().find(|v|v["id"]==job).cloned().context("找不到复制任务")?
            }
            "management"=>management_row(node,&target,&json!(job),category.unwrap())?,
            _=>bail!("未知任务类型"),
        };
        return Ok(wrap(&target,kind,row,category));
    }
    if id!="task.record.output" {bail!("未知任务操作");}
    let stream=a["stream"].as_str().unwrap_or(match kind {"command"=>"stdout","codex"=>"result","transfer" if target.task_access=>"results",_=>"log"});
    let offset=a["offset"].as_u64().unwrap_or(0);
    let mut result=match kind {
        "command"|"codex"=>target.terminal(node,if kind=="command"{"background-output"}else{"codex-output"},&json!({"id":job,"stream":stream,"offset":offset,
            "limit":a["limit"].as_u64().unwrap_or(if kind=="codex"{16000}else{65536}),"format":a["format"].as_str().unwrap_or("text")}))?,
        "transfer"=>{
            ensure!(a.get("format").is_none()&&a.get("limit").is_none(),"复制结果沿用原有分页大小和格式");
            match stream {
                "results"=>{transfer_params["offset"]=json!(offset);manage_read(node,&target.args(),"transfer-results",&transfer_params)?},
                "log" if offset==0=>manage_read(node,&target.args(),"transfer-log",&transfer_params)?,
                _=>bail!("复制输出只支持 results 游标或 log 尾部"),
            }
        }
        "management"=>{
            ensure!(stream=="log" && offset==0 && a.get("format").is_none() && a.get("limit").is_none(),"管理任务仅支持当前日志尾部");
            manage_read(node,&target.args(),"task-management-log",&json!({"category":category.unwrap(),"job":job}))?
        }
        _=>bail!("未知任务类型"),
    };
    result["task"]=reference;
    result["stream"]=json!(stream);
    Ok(result)
}
pub(super) fn invoke(node:&Node,id:&str,a:&Value)->Result<Value> {
    if id.starts_with("terminal.") {return terminal(node,id,a);}
    if id=="task.record.list" {return task_list(node,a);}
    task_access(node,id,a)
}
// Both generic task operations and the legacy convenience tools carry the
// original enrollment when supplied. Never silently strip a bound reference.
fn transfer_binding(target:&Target,a:&Value,reference:&mut Value,params:&mut Value)->Result<()>{
    if a["owner_member"].is_string(){
        ensure!(target.transfer_ref,"目标节点尚不支持新版复制任务引用，请升级后查询原任务。");
        reference["owner_member"]=a["owner_member"].clone();
        reference["owner_incarnation"]=a["owner_incarnation"].clone();
        params["owner"]=json!({"device":target.id,"account":target.account,"member":a["owner_member"],"incarnation":a["owner_incarnation"]});
    }
    Ok(())
}
pub(super) fn transfer(node:&Node,a:&Value,op:&str)->Result<Value> {
    let cancel=op=="transfer-cancel";
    let target=select(node,a,if op=="transfer-log"{"device"}else{"owner_device"},cancel)?;
    let mut reference=target.reference("transfer",&a["job"],None);
    let mut params=json!({"job":a["job"]});
    transfer_binding(&target,a,&mut reference,&mut params)?;
    if op=="transfer-results"{params["offset"]=json!(a["offset"].as_u64().unwrap_or(0));}
    let mut result=if cancel{
        manage_write(node,&target.args(),op,&params)?
    }else{
        manage_read(node,&target.args(),op,&params)?
    };
    result["owner_device"]=json!(target.id);
    result["job"]=a["job"].clone();
    result["task"]=reference;
    if target.local(){result["access_device"]=json!(target.id);}
    Ok(result)
}

pub(super) fn managed_job(node:&Node,a:&Value,op:&str,params:&Value,category:&str)->Result<Value> {
    let target=select(node,a,"device",true)?;
    let mut result=manage_write(node,&target.args(),op,params)?;
    if result["job"].is_string() {
        result["task"]=target.reference("management",&result["job"],Some(category));
    }
    Ok(result)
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
