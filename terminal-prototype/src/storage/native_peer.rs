//! Adapts native object storage to the existing storage tools. Display names
//! never become SAF paths; only the provider's complete object reference travels.
use super::{runtime::{Host,Runtime},rclone,native_client};
use anyhow::{bail,ensure,Context,Result};
use serde_json::{json,Value};
use std::{path::Path,pin::Pin,task::{Context as TaskContext,Poll},io};
use weviar_core::{identity::MemberRef,storage::ObjectRef};

pub(crate) fn member(host:&impl Host,location:&Value)->Result<Option<MemberRef>> {
    let Some(id)=location["source"].as_str().and_then(|s|s.strip_prefix("peer/")) else {
        ensure!(location["object"].is_null(),"本机或云盘位置不接受其他节点的对象引用。");
        return Ok(None);
    };
    let selected = host.peers()?.into_iter().find(|p|p.endpoint==id).context("本机尚未配置此设备的访问授权。")?;
    let connection=location["connection"].as_str().unwrap_or(&selected.connection);
    let member=host.native_member(id,connection)?;
    if member.is_some(){ensure!(location["connection"].as_str()==Some(selected.connection.as_str()),"原生存储操作需要当前连接代次。");}
    Ok(member)
}
fn reference(location:&Value,target:&MemberRef)->Result<Value> {
    let object:ObjectRef=serde_json::from_value(location["object"].clone()).context("请先浏览并选择原生存储对象。")?;
    object.validate_owner(target)?;
    Ok(serde_json::to_value(object)?)
}
pub(super) fn control(host:&impl Host,location:&Value,id:&str,operation:Value)->Result<Value> {
    let endpoint=location["source"].as_str().and_then(|s|s.strip_prefix("peer/")).context("原生来源无效。")?;
    host.native_control(endpoint,location["connection"].as_str().context("缺少连接代次。")?,id,
        json!({"method":"storage","operation":operation}))
}
fn decorate(entry:&mut Value,location:&Value) {
    entry["location"]=json!({"source":location["source"],"connection":location["connection"],"object":entry["object"]});
    entry["modified"]=entry["modified_ms"].as_i64().and_then(chrono::DateTime::from_timestamp_millis)
        .map(|time|json!(time.to_rfc3339())).unwrap_or(Value::Null);
    entry["type"]=if entry["directory"]==true {json!("folder")} else {
        json!(entry["name"].as_str().and_then(|name|Path::new(name).extension())
            .and_then(|v|v.to_str()).unwrap_or("").to_lowercase())
    };
}
pub(super) fn operate(rt:&Runtime,host:&impl Host,request:&Value)->Result<Option<Value>> {
    let action=request["action"].as_str().unwrap_or("");
    if action=="storage-copy" {
        let select = |location: &Value| member(host,location)
            .map_err(|e|native_client::before_submit(weviar_core::rpc::ErrorCode::MemberRevoked,e));
        let source=select(&request["source"])?;
        let destination=select(&request["destination"])?;
        if source.is_some()||destination.is_some() {
            return super::native_transfer::start(rt,host,request,source,destination).map(Some);
        }
        return Ok(None);
    }
    if !matches!(action,"storage-browse"|"storage-file-info"|"storage-file-read"|"storage-mkdir") {
        return Ok(None);
    }
    let location=&request["location"];
    let Some(target)=member(host,location)? else { return Ok(None) };
    let id=request["request_id"].as_str().map(str::to_owned).unwrap_or(rclone::token()?);
    if action=="storage-file-read" { return rt.read_native(host,request,&target).map(Some); }
    let mut result=match action {
        "storage-browse" if location["object"].is_null()=>{
            ensure!(location["path"].as_str()==Some(""),"原生来源根目录不使用文件系统路径。");
            let mut roots=control(host,location,&id,json!({"method":"storage.roots"}))?;
            let mut entries=roots["roots"].as_array().or_else(||roots["entries"].as_array()).cloned().unwrap_or_default();
            let total=entries.len();
            let query=request["query"].as_str().unwrap_or("").to_lowercase();
            ensure!(query.chars().count()<=256 && request["after"].is_null(),"授权目录筛选参数无效。");
            let sort=request["sort"].as_str().unwrap_or("name");let order=request["order"].as_str().unwrap_or("asc");
            ensure!(matches!(sort,"name"|"type"|"size"|"modified")&&matches!(order,"asc"|"desc"),"目录排序参数无效。");
            entries.retain(|entry|entry["name"].as_str().unwrap_or("").to_lowercase().contains(&query));
            entries.sort_by(|a,b| {
                let primary=match sort {
                    "size"=>a["size"].as_u64().cmp(&b["size"].as_u64()),
                    "modified"=>a["modified_ms"].as_i64().cmp(&b["modified_ms"].as_i64()),
                    _=>std::cmp::Ordering::Equal
                };
                let compare=primary.then_with(||a["name"].as_str().unwrap_or("").to_lowercase().cmp(&b["name"].as_str().unwrap_or("").to_lowercase()));
                if order=="desc"{compare.reverse()}else{compare}
            });
            roots=json!({"matched":entries.len(),"total":total,"entries":entries,"next":null,"roots":true});
            roots
        },
        "storage-browse"=>{
            let object=reference(location,&target)?;
            let after=match &request["after"] {
                Value::Null=>Value::Null,
                Value::Object(v)=>v.get("native").cloned().unwrap_or(Value::Null),
                _=>bail!("原生目录游标无效，请重新浏览。")
            };
            control(host,location,&id,json!({"method":"storage.list","reference":object,
                "after":after,"limit":200,"query":request["query"],"sort":request["sort"],"order":request["order"]}))?
        },
        "storage-file-info"=>control(host,location,&id,json!({"method":"storage.stat","reference":reference(location,&target)?}))?,
        "storage-mkdir"=>control(host,location,&id,json!({"method":"storage.mkdir","parent":reference(location,&target)?,"name":request["name"]}))?,
        _=>unreachable!()
    };
    if action=="storage-browse" {
        if let Some(entries)=result["entries"].as_array_mut() {
            for entry in entries { decorate(entry,location); }
        }
        if result["next"].is_string() { result["next"]=json!({"native":result["next"]}); }
        result["source"]=location["source"].clone();
        result["location"]=location.clone();
        result["path"]=Value::Null;
        result["connection"]=location["connection"].clone();
        result["object_storage"]=json!(true);
    } else {
        result["location"]=location.clone();
        if result["object"].is_object() { result["location"]["object"]=result["object"].clone(); }
        result["modified"]=result["modified_ms"].clone();
    }
    Ok(Some(result))
}

struct Bounded { bytes:Vec<u8>, limit:usize }
impl tokio::io::AsyncWrite for Bounded {
    fn poll_write(mut self:Pin<&mut Self>,_:&mut TaskContext<'_>,data:&[u8])->Poll<io::Result<usize>> {
        if data.len()>self.limit.saturating_sub(self.bytes.len()) {
            return Poll::Ready(Err(io::Error::other("文件超过正文读取上限。")));
        }
        self.bytes.extend_from_slice(data);
        Poll::Ready(Ok(data.len()))
    }
    fn poll_flush(self:Pin<&mut Self>,_:&mut TaskContext<'_>)->Poll<io::Result<()>> { Poll::Ready(Ok(())) }
    fn poll_shutdown(self:Pin<&mut Self>,_:&mut TaskContext<'_>)->Poll<io::Result<()>> { Poll::Ready(Ok(())) }
}
pub(crate) fn read_bytes(state:&Path,target:MemberRef,object:&Value,length:u64)->Result<Vec<u8>> {
    ensure!(length<=1024*1024,"正文读取不超过 1 MiB。");
    let mut client=native_client::Client::new(state,target)?;
    let request=native_client::data_request(&rclone::token()?,json!({"method":"read","object":object,"offset":0,"length":length}))?;
    native_client::executor()?.block_on(async {
        let mut writer=Bounded {bytes:Vec::new(),limit:1024*1024};
        let receipt=client.download(request,&mut writer,None,None).await?;
        ensure!(receipt.bytes_transferred==length && writer.bytes.len() as u64==length,"文件读取长度发生变化。");
        Ok(writer.bytes)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_object_never_becomes_display_path() {
        let mut entry=json!({"name":"same/name","directory":false,"object":{"object_id":"opaque"},"size":null});
        let location=json!({"source":"peer/synthetic","connection":"selected"});
        decorate(&mut entry,&location);
        assert!(entry.get("path").is_none());
        assert_eq!(entry["location"]["object"],entry["object"]);
        assert_eq!(entry["location"]["connection"],"selected");
    }
}

impl Runtime {
    pub(crate) fn native_stat_location(&self,host:&impl Host,location:&Value)->Result<Value> {
        let mut env=rclone::Env::new();
        let remote=location["source"].as_str().is_some_and(|s|s.starts_with("remote/"));
        let exe=if remote{Some(self.program()?)}else{rclone::program(&self.app)};
        let names=if remote{rclone::remotes(exe.as_ref().unwrap(),&env)?}else{vec![]};
        let loc=super::locations::resolve(self,host,location,&mut env,&names)?;
        let stat=if loc.source=="local" && super::native::plain_local_path(Path::new(&loc.path))
            && exe.as_deref().map_or_else(||super::native::local_without_rclone(&env),
                |exe|super::native::standard_local(exe,&env)) {
            let meta=std::fs::symlink_metadata(&loc.path)?;
            ensure!(meta.is_file()||meta.is_dir(),"只能读取普通文件或目录。");
            let modified=meta.modified().ok().map(|t| {
                let value:chrono::DateTime<chrono::Local>=t.into();
                value.to_rfc3339_opts(chrono::SecondsFormat::Nanos,false)
            });
            json!({"name":loc.name,"directory":meta.is_dir(),"size":if meta.is_file(){Some(meta.len())}else{None},"modified":modified})
        }else{
            let exe=exe.context("此存储位置需要 Rclone。")?;
            let actual=self.rclone_stat(&exe,&env,&loc)?;
            json!({"name":loc.name,"directory":actual["IsDir"],"size":actual["Size"],"modified":actual["ModTime"]})
        };
        Ok(stat)
    }
}
