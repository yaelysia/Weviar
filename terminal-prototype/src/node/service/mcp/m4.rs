//! GitHub watches remain in the selected Claude execution account's
//! existing signed webhook receiver and SQLite database. No forwarding
//! of raw webhook data or duplicate event scheduler is introduced.
use super::{m2::{select,wrap},Node};
use anyhow::{bail,ensure,Context,Result};
use serde_json::{json,Value};

pub(super) fn invoke(node:&Node,id:&str,a:&Value)->Result<Value> {
    match id {
        "event.github.receiver_status"|"event.github.receiver_start"=>{
            let write=id=="event.github.receiver_start";
            let target=select(node,a,"device",write)?;
            target.component(node,if write{"POST"}else{"GET"},
                if write{"/api/github-receiver-start"}else{"/api/github-receiver"},&json!({}))
        }
        "event.github.watch"=>{
            let target=select(node,a,"device",true)?;
            let request=a["request_id"].as_str().context("缺少监听提交 ID")?;
            ensure!(request.len()==32 && request.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)),
                "request_id 必须为 32 位小写十六进制");
            let mut params=a.clone();
            for field in ["device","connection","owner_account"] {
                params.as_object_mut().unwrap().remove(field);
            }
            let row=target.component(node,"POST","/api/github-watch",&params)?;
            ensure!(row["id"]==format!("github_{request}"),"执行节点返回的监听 ID 不匹配");
            Ok(wrap(&target,"github",row,None))
        }
        "task.record.list"=>{
            let target=select(node,a,"owner_device",false)?;
            let mut result=target.component(node,"GET","/api/github-watches",&json!({
                "cursor":a["cursor"].as_u64().unwrap_or(0),"limit":a["limit"].as_u64().unwrap_or(50)}))?;
            let rows=result.as_object_mut().context("监听任务列表无效")?.remove("jobs").context("缺少监听任务列表")?;
            result["tasks"]=json!(rows.as_array().context("监听任务列表无效")?.iter().cloned()
                .map(|row|wrap(&target,"github",row,None)).collect::<Vec<_>>());
            Ok(result)
        }
        "task.record.get"|"task.record.output"|"task.record.cancel"=>{
            let task=&a["task"];
            ensure!(task["kind"]=="github" && task["owner_account"].is_string() && task["category"].is_null(),
                "请选择原 GitHub 监听任务及执行账户");
            let job=task["id"].as_str().context("缺少监听 ID")?;
            let raw=job.strip_prefix("github_").context("监听 ID 无效")?;
            ensure!(raw.len()==32 && raw.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)),"监听 ID 无效");
            let cancel=id=="task.record.cancel";
            let mut selected=task.clone();
            if cancel {selected["connection"]=a["connection"].clone();}
            let target=select(node,&selected,"owner_device",cancel)?;
            let reference=target.reference("github",&json!(job),None);
            if cancel {
                let row=target.component(node,"POST","/api/github-watch-owner-cancel",&json!({"task_id":job}))?;
                return Ok(json!({"task":reference,"accepted":row["accepted"],"record":row["record"]}));
            }
            if id=="task.record.get" {
                let row=target.component(node,"GET","/api/github-watch",&json!({"task_id":job}))?;
                return Ok(wrap(&target,"github",row,None));
            }
            ensure!(a.get("format").is_none() && a["stream"].as_str().unwrap_or("events")=="events",
                "GitHub 监听输出为结构化 events，不使用文本或 Base64");
            let limit=a["limit"].as_u64().unwrap_or(50);
            ensure!((1..=100).contains(&limit),"每页 GitHub 事件数量必须为 1—100");
            let mut result=target.component(node,"GET","/api/github-watch-events",&json!({
                "task_id":job,"offset":a["offset"].as_u64().unwrap_or(0),"limit":limit}))?;
            result["task"]=reference;
            result["stream"]="events".into();
            Ok(result)
        }
        _=>bail!("未知 GitHub 监听操作"),
    }
}
