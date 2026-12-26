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
            target.owner_management(node,if write{"receiver_start"}else{"receiver_status"},&json!({}))
        }
        "event.github.watch"=>{
            let target=select(node,a,"device",true)?;
            let request=a["request_id"].as_str().context("缺少监听提交 ID")?;
            ensure!(weviar_core::identity::hex_id(request, 32),
                "request_id 必须为 32 位小写十六进制");
            let mut params=a.clone();
            for field in ["device","connection","owner_account"] {
                params.as_object_mut().unwrap().remove(field);
            }
            let row=target.owner_management(node,"watch",&params)?;
            ensure!(row["id"]==format!("github_{request}"),"执行节点返回的监听 ID 不匹配");
            Ok(wrap(&target,"github",row,None))
        }
        _=>bail!("未知 GitHub 监听操作"),
    }
}
