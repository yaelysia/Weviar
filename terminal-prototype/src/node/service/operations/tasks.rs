//! Command execution, task results and notifications use the owner's original
//! receipt, including for an older node reached through its management RPC.
use super::{target::{select, Target, payload}, Node};
use crate::node::{peers::Lost, service::notices};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

pub(super) fn wrap(target:&Target,kind:&str,row:Value,category:Option<&str>)->Value {
    let ops: &[&str] = match kind {
        "management" => &["get","output"],
        "transfer" if !target.task_access => &["get","output"],
        "command" if row["short"]==true => &["get","output"],
        "codex" => &["get","output","cancel","respond"],
        _ => &["get","output","cancel"],
    };
    let streams: &[&str] = match kind {
        "command" => &["stdout","stderr"],
        "codex" => &["result","events","stderr"],
        "github" => &["events"],
        "transfer" if target.task_access => &["results","log"],
        _ => &["log"],
    };
    let mut task=target.reference(kind,&row["id"],category);
    if kind=="transfer"&&row["task_owner"].is_object(){
        let owner=&row["task_owner"];
        task["owner_device"]=owner["device"].clone();
        task["owner_account"]=owner["account"].clone();
        task["owner_member"]=owner["member"].clone();
        task["owner_incarnation"]=owner["incarnation"].clone();
    }
    let mut result=json!({"phase":row["phase"],"operations":ops,"streams":streams});
    result["task"]=task;
    result["record"]=row;
    result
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
    let notice=op=="background-start" && notices::requested(node,a)?;
    ensure!(!notice || target.command_v2,"目标设备需要更新后才能在任务结束时通知会话");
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
            target.management(node, "terminal-list",&json!({}))?,
        "session-close" if !target.structured_terminal =>
            target.management(node, "terminal-close",&json!({"session_id":a["session_id"]}))?,
        _=>target.terminal(node,op,a)?,
    };
    target.stamp(&mut result);
    if op=="background-start" {
        result["task"]=target.reference("command",&result["id"],None);
        result["operations"]=json!(["get","output","cancel"]);
        // A short job can finish before the start reply arrives. Its final
        // record is still readable and the session queue deduplicates retries.
        if notice {
            let command=notices::excerpt(a["command"].as_str().unwrap_or(""));
            node.notices.register(node,&mut result,a,json!({"command":command}));
        }
    }
    Ok(result)
}
/// A reply that got lost leaves a task reference, not a guess.
fn run(node:&Node,target:&Target,a:&Value)->Result<Value> {
    let mut body=a.clone();
    let receipt=target.command_v2 && !target.local() && a["shell"]!="ssh";
    if receipt {
        body["receipt"] = weviar_core::identity::random_hex::<16>()?.into();
    }
    let mut result=match target.terminal(node,"run",&body) {
        Err(error) if receipt && error.is::<Lost>()=>{
            let received=error.downcast_ref::<Lost>().is_some_and(|lost|lost.received);
            json!({"phase":"unknown","exit_code":null,"success":null,"remote_may_continue":true,"message":if received
                {"目标设备已收到命令，尚未收到结果。用 get_task 查询此任务，不要重新执行。"}
                else {"未确认目标设备收到命令。用 get_task 查询此任务。暂时找不到记录也不能排除命令仍在途中，请勿重复执行。"}})
        }
        other=>other?,
    };
    // A repeated request finds the recorded reason instead of the first error.
    if let (true,Some(message))=(result["phase"]=="error" && result["exit_code"].is_null(),result["message"].as_str()) {bail!("{message}");}
    if receipt && matches!(result["phase"].as_str(),Some("unknown"|"running")) {
        result["task"]=target.reference("command",&body["receipt"],None);
    }
    if a["detail"]!="full" {return Ok(brief(&result));}
    target.stamp(&mut result);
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
    target.management(node, "task-management-get",&json!({"category":category,"job":id}))
}
fn task_list(node:&Node,a:&Value)->Result<Value> {
    let target=select(node,a,"owner_device",false)?;
    let kind=a["kind"].as_str().context("缺少任务类型")?;
    let cursor=a["cursor"].as_u64().unwrap_or(0);
    let limit=a["limit"].as_u64().unwrap_or(50);
    // The owner has already paged command, Codex and GitHub records.
    if matches!(kind,"command"|"codex"|"github") {
        let params=json!({"limit":limit,"cursor":cursor});
        let github=kind=="github";
        let mut page=match kind {
            "github"=>target.owner_management(node,"list",&params)?,
            "codex"=>target.terminal(node,"codex-list",&params)?,
            _=>target.terminal(node,"background-list",&params)?,
        };
        let fields=page.as_object_mut().context(if github {"监听任务列表无效"} else {"任务列表响应无效"})?;
        let jobs=fields.remove("jobs").context(if github {"缺少监听任务列表"} else {"任务列表缺少 jobs"})?;
        let Value::Array(rows)=jobs else {bail!(if github {"监听任务列表无效"} else {"后台命令列表无效"})};
        page["tasks"]=Value::Array(rows.into_iter().map(|row|wrap(&target,kind,row,None)).collect());
        return Ok(page);
    }
    let op=match kind {
        "transfer"=>"transfer-list",
        "management"=>"task-management-list",
        _=>bail!("未知任务类型"),
    };
    let mut all=target.management(node, op,&json!({}))?;
    let rows=all.get_mut("jobs").and_then(Value::as_array_mut).context("任务列表无效")?;
    let (mut page, rows)=crate::node::offset_page(std::mem::take(rows),cursor,limit as usize);
    page["tasks"]=Value::Array(rows.map(|row| {
        let category=row["category"].as_str().map(str::to_owned);
        wrap(&target,kind,row,category.as_deref())
    }).collect());
    Ok(page)
}
fn task_access(node:&Node,id:&str,a:&Value)->Result<Value> {
    let task=&a["task"];
    let kind=task["kind"].as_str().context("缺少任务类型")?;
    let job=if kind=="github" {
        ensure!(task["owner_account"].is_string() && task["category"].is_null(),"请选择原 GitHub 监听任务及执行账户");
        let id=task["id"].as_str().context("缺少监听 ID")?;
        ensure!(id.strip_prefix("github_").is_some_and(|v|weviar_core::identity::hex_id(v,32)),"监听 ID 无效");
        id
    } else {
        let id=task["id"].as_str().context("缺少任务 ID")?;
        let raw=if kind=="codex"{id.strip_prefix("codex_").context("Codex 任务 ID 无效")?}else{id};
        ensure!(weviar_core::identity::hex_id(raw, if kind=="codex" {24} else {32}), "任务 ID 无效");
        id
    };
    let cancel=id=="task.record.cancel";
    let mut selected=task.clone();
    if cancel {selected["connection"]=a["connection"].clone();}
    let target=select(node,&selected,"owner_device",cancel)?;
    ensure!(task["owner_account"].is_string(),"任务须保留原执行账户");
    let category=task["category"].as_str();
    if kind=="management" {ensure!(category.is_some(),"管理任务须携带类别");}
    else {ensure!(category.is_none(),"此任务不应携带管理类别");}
    let mut reference=target.reference(kind,&task["id"],category);
    let mut transfer_params=json!({"job":job});
    if kind=="transfer"{
        transfer_binding(&target,task,&mut reference,&mut transfer_params)?;
    }
    if cancel {
        let result=match kind {
            "command"=>target.terminal(node,"background-cancel",&json!({"id":job}))?,
            "codex"=>target.terminal(node,"codex-cancel",&json!({"id":job}))?,
            "transfer"=>target.management(node, "transfer-cancel",&transfer_params)?,
            "github"=>target.owner_management(node,"cancel",&json!({"task_id":job}))?,
            _=>bail!("此类型任务没有取消接口"),
        };
        let mut response=json!({"task":reference,"accepted":result["accepted"]});
        response["record"]=if kind=="github" {result["record"].clone()} else {result};
        return Ok(response);
    }
    if id=="task.record.get" {
        let row=match kind {
            "command"=>target.terminal(node,"background-get",&json!({"id":job}))?,
            "codex"=>target.terminal(node,"codex-get",&json!({"id":job}))?,
            "github"=>target.owner_management(node,"get",&json!({"task_id":job}))?,
            "transfer" if target.transfer_ref=>target.management(node, "transfer-get",&transfer_params)?,
            "transfer"=>{
                let r=target.management(node, "transfer-list",&json!({}))?;
                r["jobs"].as_array().context("复制任务列表无效")?.iter().find(|v|v["id"]==job).cloned().context("找不到复制任务")?
            }
            "management"=>management_row(node,&target,&json!(job),category.unwrap())?,
            _=>bail!("未知任务类型"),
        };
        return Ok(wrap(&target,kind,row,category));
    }
    if id!="task.record.output" {bail!("未知任务操作");}
    let stream=a["stream"].as_str().unwrap_or(match kind {"command"=>"stdout","codex"=>"result","github"=>"events","transfer" if target.task_access=>"results",_=>"log"});
    let offset=a["offset"].as_u64().unwrap_or(0);
    let mut result=match kind {
        "command"|"codex"=>target.terminal(node,if kind=="command"{"background-output"}else{"codex-output"},&json!({"id":job,"stream":stream,"offset":offset,
            "limit":a["limit"].as_u64().unwrap_or(if kind=="codex"{16000}else{65536}),"format":a["format"].as_str().unwrap_or("text")}))?,
        "github"=>{
            ensure!(a.get("format").is_none() && stream=="events",
                "GitHub 监听输出为结构化 events，不使用文本或 Base64");
            let limit=a["limit"].as_u64().unwrap_or(50);
            ensure!((1..=100).contains(&limit),"每页 GitHub 事件数量必须为 1—100");
            target.owner_management(node,"events",&json!({"task_id":job,"offset":offset,"limit":limit}))?
        }
        "transfer"=>{
            ensure!(a.get("format").is_none()&&a.get("limit").is_none(),"复制结果沿用原有分页大小和格式");
            match stream {
                "results"=>{transfer_params["offset"]=json!(offset);target.management(node, "transfer-results",&transfer_params)?},
                "log" if offset==0=>target.management(node, "transfer-log",&transfer_params)?,
                _=>bail!("复制输出只支持 results 游标或 log 尾部"),
            }
        }
        "management"=>{
            ensure!(stream=="log" && offset==0 && a.get("format").is_none() && a.get("limit").is_none(),"管理任务仅支持当前日志尾部");
            target.management(node, "task-management-log",&json!({"category":category.unwrap(),"job":job}))?
        }
        _=>bail!("未知任务类型"),
    };
    result["task"]=reference;
    result["stream"]=json!(stream);
    Ok(result)
}
pub(super) fn invoke(node: &Node, id: &str, a: &Value) -> Result<Value> {
    match id {
        _ if id.starts_with("terminal.") => terminal(node, id, a),
        "task.record.list" => task_list(node, a),
        "task.record.respond" if a["task"]["kind"] == "github" => bail!("未知 GitHub 监听操作"),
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
        "event.github.receiver_status"|"event.github.receiver_start"=>{
            let write=id=="event.github.receiver_start";
            let target=select(node,a,"device",write)?;
            target.owner_management(node,if write{"receiver_start"}else{"receiver_status"},&json!({}))
        }
        "event.github.watch"=>{
            let target=select(node,a,"device",true)?;
            let request=a["request_id"].as_str().context("缺少监听提交 ID")?;
            ensure!(weviar_core::identity::hex_id(request, 32),
                "request_id 必须为 32 位小写十六进制");
            let params = payload(a);
            let row=target.owner_management(node,"watch",&params)?;
            ensure!(row["id"]==format!("github_{request}"),"执行节点返回的监听 ID 不匹配");
            Ok(wrap(&target,"github",row,None))
        }
        _ if id.starts_with("event.github.") => bail!("未知 GitHub 监听操作"),
        _ => task_access(node, id, a),
    }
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
    let mut result = target.management(node, op, &params)?;
    result["owner_device"]=json!(target.id);
    result["job"]=a["job"].clone();
    result["task"]=reference;
    if target.local(){result["access_device"]=json!(target.id);}
    Ok(result)
}

pub(super) fn managed_job(node:&Node,a:&Value,op:&str,params:&Value,category:&str)->Result<Value> {
    let target=select(node,a,"device",true)?;
    let mut result=target.management(node, op,params)?;
    if result["job"].is_string() {
        result["task"]=target.reference("management",&result["job"],Some(category));
    }
    Ok(result)
}

/// Wait on the owner of a background command. The local owner is asked in short
/// steps, so that a stopping node does not have to wait for the command.
pub(in crate::node::service) fn wait_command(node:&Node, task:&Value, seconds:u64) -> Result<Value> {
    ensure!(task["kind"]=="command" && task["owner_account"].is_string(),"任务引用无效");
    let target = select(node, task, "owner_device", false)?;
    target.terminal(node, "background-wait", &json!({"id":task["id"],
        "seconds":if target.local() {1} else {seconds}}))
}
