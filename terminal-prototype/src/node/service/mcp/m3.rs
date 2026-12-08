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
            let row=target.terminal(node,"codex-submit",a)?;
            Ok(wrap(&target,"codex",row,None))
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
