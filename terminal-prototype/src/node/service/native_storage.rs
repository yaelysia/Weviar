//! Fixed-account native storage adapter. Only registered storage/content methods
//! reach the existing storage runtime; remote callers cannot select an account.
use super::Node;
use crate::node::{self,mesh};
use anyhow::{anyhow,bail,ensure,Context,Result};
use serde_json::{json,Value};
use sha2::{Digest,Sha256};
use std::{fs,path::{Path,PathBuf},sync::{Arc,Weak}};
use weviar_core::{identity::MemberRef,content::ContentOperation,
    rpc::{RpcError,ErrorCode},
    storage::{StorageDispatcher,StorageProvider,StorageContext,StorageOperation,StorageFuture,
        ObjectRef,ReadRequest,WriteRequest,ReadStream,WriteStream}};

pub(super) struct Provider {node:Weak<Node>}
fn failure(e:impl std::fmt::Display)->RpcError {RpcError::unknown(ErrorCode::Internal,e.to_string())}
fn control_failure(error: anyhow::Error) -> RpcError {
    if error.is::<crate::storage::SlotsFull>() {
        return RpcError::before(ErrorCode::CapabilityUnavailable, error.to_string());
    }
    for cause in error.chain() {
        if let Some(typed) = cause.downcast_ref::<RpcError>() {
            return typed.clone();
        }
    }
    failure(error)
}

fn digest(value:&Value)->Result<String>{Ok(format!("{:x}",Sha256::digest(serde_json::to_vec(value)?)))}
fn durable(path:&Path,value:&Value)->Result<()> {mesh::durable_replace(path,&serde_json::to_vec(value)?)}

// Keep the original transfer IDs with the message. Querying a receipt never
// starts a job, including after a crash between journaling and submission.
fn attachment_state(phases: &[String]) -> &'static str {
    if !phases.is_empty() && phases.iter().all(|p| p == "complete") { "complete" }
    else if phases.iter().any(|p| p == "running") { "receiving" }
    else { "interrupted" }
}

// The cursor is separate from the message, so marking it read cannot
// overwrite queue progress. Only an explicit pre-admission refusal is retried.
fn advance_attachments(
    cursor: &Path, ids: &[Value], folder: &Path,
    mut full: impl FnMut() -> Result<bool>,
    mut submit: impl FnMut(usize, &str) -> Result<()>,
) -> Result<bool> {
    let saved = node::json_file(cursor)?;
    let first = saved["next"].as_u64().context("附件队列缺少位置。")? as usize;
    ensure!(first <= ids.len(), "附件队列位置无效。");
    for (i, value) in ids.iter().enumerate().skip(first) {
        if full()? { return Ok(false); }
        let id = value.as_str().context("附件任务编号无效。")?;
        let interrupted = i == first && saved["starting"] == true;
        if !interrupted { durable(cursor, &json!({"next":i,"starting":true}))?; }
        let result = if interrupted {
            // The real task receipt, if present, takes precedence over this
            // fallback. Never submit an ambiguous start a second time.
            Err(anyhow!("上次接收尚未取得回执，请核对原任务。"))
        } else { submit(i, id) };
        match result {
            Err(e) if e.is::<crate::storage::SlotsFull>() => {
                durable(cursor,&json!({"next":i}))?;
                return Ok(false);
            }
            Err(e) => durable(&folder.join(format!("{i}.error")), &json!({
                "id":id, "name":format!("附件 {}",i+1), "phase":"error","error":e.to_string()
            }))?,
            Ok(()) => {}
        }
        durable(cursor,&json!({"next":i+1}))?;
    }
    fs::remove_file(cursor)?;
    Ok(true)
}

// Index an entire listing in one durable transaction. Existing JSON mappings
// are immutable and stay readable, including references held by older clients.
fn object_db(folder:&Path) -> Result<rusqlite::Connection> {
    let db=rusqlite::Connection::open(folder.join("locations.db"))?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS objects (
        id TEXT PRIMARY KEY, location TEXT NOT NULL
    ) WITHOUT ROWID")?;
    Ok(db)
}

fn lookup_location(folder:&Path,reference:&ObjectRef)->Result<Value>{
    let old=folder.join(format!("{}.json",reference.object_id));
    let location=if old.try_exists()? {
        let entry=node::json_file(&old)?;
        ensure!(entry["owner"]==json!(reference.owner),"对象所属成员已变化。");
        entry["location"].clone()
    } else {
        let data:String=object_db(folder)?.query_row("SELECT location FROM objects WHERE id=?1",
            [&reference.object_id],|row|row.get(0)).context("桌面存储对象映射缺失。")?;
        serde_json::from_str(&data)?
    };
    ensure!(digest(&json!([reference.owner,location]))?==reference.object_id,"桌面存储对象映射损坏。");
    Ok(location)
}

fn map_entry(db:&rusqlite::Connection,owner:&MemberRef,location:&Value,mut entry:Value)->Result<Value>{
    let version=if entry["directory"]==false{Some(digest(&json!([location,entry["size"],entry["modified"]]))?)}else{None};
    let object_id=digest(&json!([owner,location]))?;
    db.prepare_cached("INSERT OR IGNORE INTO objects (id,location) VALUES (?1,?2)")?
        .execute(rusqlite::params![object_id,serde_json::to_string(location)?])?;
    entry["object"]=json!(ObjectRef{owner:owner.clone(),root:"desktop".into(),grant_version:1,object_id,version:version.clone()});
    entry["version"]=json!(version);
    // Desktop paths already belong to the existing fixed-account storage
    // API. They let another desktop resolve a selected object into its
    // established SSH/Rclone copy route. Android URI values never enter it.
    if location["source"]=="local" {entry["copy_location"]=location.clone();}
    entry["capabilities"]=json!({"read":location["source"]=="local","write":false,"seek":location["source"]=="local",
        "size_known":entry["size"].is_u64(),"atomic_publish":false,"copy_source":true,
        "copy_destination":entry["directory"]==true&&location["source"]=="local"});
    entry.as_object_mut().context("条目格式无效。")?.remove("path");
    Ok(entry)
}

impl Node {

    pub(super) fn native_content_mcp(&self,args:&Value,operation:ContentOperation)->Result<Value>{
        operation.validate()?;
        let target=args["device"].as_str().context("缺少目标设备。")?;
        let id=args["request_id"].as_str().map(str::to_owned).unwrap_or(crate::storage::rclone::token()?);
        let profile=mesh::current_profile(&self.state)?.context("本机尚未加入织域。")?;
        let local=MemberRef::from(&profile);
        if target=="local"||target==local.endpoint {
            ensure!(args["connection"].is_null(),"本机内容操作不接受远端连接代次。");
            let context=StorageContext{member:local.clone(),owner_account:self.owner.clone(),request_id:id,
                deadline_unix_ms:std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64+30000};
            let dispatcher=self.storage_dispatcher(&local)?;
            return crate::storage::native_client::executor()?.block_on(dispatcher.content(context,operation)).map_err(Into::into)
        }
        let connection=args["connection"].as_str().context("远端内容操作需要当前连接代次。")?;
        let (_,entry)=self.peers.selected_peer(target,Some(&json!(connection)))?;
        ensure!(!entry["native_access"].is_null(),"目标尚未启用原生内容能力。");
        let member=MemberRef{endpoint:target.into(),member:entry["mesh_member"].as_str().context("缺少成员身份。")?.into(),
            incarnation:entry["mesh_incarnation"].as_str().context("缺少成员入域代次。")?.into()};
        let result=self.peers.native_request(&member,connection,&id,json!({"method":"content","operation":operation}))?;
        self.peers.selected_peer(target,Some(&json!(connection)))?;
        Ok(result)
    }
    pub(super) fn storage_dispatcher(&self,local:&MemberRef)->Result<Arc<StorageDispatcher>> {
        let mut saved=self.native_runtime.storage.lock().map_err(|_|anyhow!("原生存储状态不可用。"))?;
        if let Some((owner,dispatcher))=saved.as_ref().filter(|(owner,_)|owner==local){
            let _=owner;return Ok(dispatcher.clone());
        }
        if let Some((_,old))=saved.take(){old.changed();}
        let dispatcher=Arc::new(StorageDispatcher::new(local.clone(),&self.state,
            Arc::new(Provider{node:self.this.clone()}))?);
        *saved=Some((local.clone(),dispatcher.clone()));
        Ok(dispatcher)
    }
    fn native_object_folder(&self)->Result<PathBuf>{
        let path=self.state.join("native-storage/objects");node::private_directory(&path)?;Ok(path)
    }
    fn object_location(&self,reference:&ObjectRef)->Result<Value>{
        let profile=mesh::current_profile(&self.state)?.context("本机缺少成员身份。")?;
        reference.validate_owner(&MemberRef::from(&profile))?;
        ensure!(reference.root=="desktop"&&reference.grant_version==1
            && reference.object_id.len()==64&&reference.object_id.bytes().all(|b|b.is_ascii_hexdigit()),
            "桌面存储对象引用无效。");
        lookup_location(&self.native_object_folder()?,reference)
    }
    pub(super) fn native_entry(&self,location:&Value,entry:Value)->Result<Value>{
        let profile=mesh::current_profile(&self.state)?.context("本机缺少成员身份。")?;
        map_entry(&object_db(&self.native_object_folder()?)?,&MemberRef::from(&profile),location,entry)
    }
    fn normalize_native_location(&self,location:&Value)->Result<Value>{
        if location["object"].is_null(){return Ok(location.clone())}
        let object:ObjectRef=serde_json::from_value(location["object"].clone())?;
        object.validate()?;
        let profile=mesh::current_profile(&self.state)?.context("本机缺少成员身份。")?;
        if object.owner==MemberRef::from(&profile) {
            let location=self.object_location(&object)?;
            if let Some(version)=object.version {
                let entry=self.storage.native_stat_location(self,&location)?;
                ensure!(self.native_entry(&location,entry)?["version"]==version,"文件对象版本已变化，请重新选择。");
            }
            return Ok(location)
        }
        ensure!(mesh::active(&self.state)?.iter().any(|p|MemberRef::from(p)==object.owner),
            "来源对象的成员入域代次已失效。");
        let (connection,entry)=self.peers.pairing(&object.owner.endpoint)?;
        if !entry["ssh_user"].is_null() {
            let stat=self.peers.native_request(&object.owner,&connection,
                &crate::storage::rclone::token()?,json!({"method":"storage",
                    "operation":{"method":"storage.stat","reference":object}}))?;
            self.peers.selected_peer(&object.owner.endpoint,Some(&json!(connection)))?;
            let location=&stat["copy_location"];
            ensure!(location["source"]=="local","请由持有云盘配置的桌面发起这次复制。");
            let path=location["path"].as_str().filter(|p|!p.is_empty()).context("来源桌面没有返回可复制位置。")?;
            let mut result=json!({"source":format!("peer/{}",object.owner.endpoint),"connection":connection,"path":path});
            if !location["object_id"].is_null(){result["object_id"]=location["object_id"].clone();}
            return Ok(result)
        }
        Ok(json!({"source":format!("peer/{}",object.owner.endpoint),"connection":connection,"object":object}))
    }
    fn native_storage_control(&self,context:&StorageContext,operation:StorageOperation)->Result<Value>{
        let (_,_,local)=self.native_context()?;
        ensure!(mesh::active(&self.state)?.iter().any(|p|MemberRef::from(p)==context.member),"调用成员已撤权。");
        match operation {
            StorageOperation::AndroidRelease { download, alpha } => {
                let (mut info, path) = self.native_runtime.apk.query(&self.state, download, alpha)?;
                if let Some(path) = path {
                    let location = json!({"source":"local","path":path});
                    let meta = self.storage.native_stat_location(self, &location)?;
                    ensure!(meta["size"] == info["size"], "安装包缓存大小变化。");
                    info["object"] = self.native_entry(&location, meta)?["object"].clone();
                }
                Ok(info)
            }
            StorageOperation::Roots=>{
                let sources=self.storage.operate(self,&json!({"action":"storage-sources"}))?;
                let mut db=object_db(&self.native_object_folder()?)?;
                let tx=db.transaction()?;
                let mut roots=Vec::new();
                for source in sources["sources"].as_array().context("来源列表缺失。")? {
                    if !matches!(source["kind"].as_str(),Some("local"|"remote")){continue}
                    let paths=source["roots"].as_array().cloned().filter(|v|!v.is_empty())
                        .unwrap_or_else(||vec![source["path"].clone()]);
                    for path in paths {
                        let location=json!({"source":source["id"],"path":path});
                        roots.push(map_entry(&tx,&local,&location,json!({"name":format!("{} {}",source["name"].as_str().unwrap_or(""),path.as_str().unwrap_or("")),
                            "directory":true,"size":null,"modified_ms":null,"mime_type":"vnd.android.document/directory"}))?);
                    }
                }
                tx.commit()?;
                Ok(json!({"roots":roots,"owner":local}))
            },
            StorageOperation::List{reference,after,limit,query,sort,order}=>{
                let location=self.object_location(&reference)?;
                let after=after.map(|v|serde_json::from_str::<Value>(&v)).transpose()?;
                let mut result=self.storage.operate(self,&json!({"action":"storage-browse","location":location,
                    "after":after,"limit":limit,"query":query.unwrap_or_default(),"sort":sort.unwrap_or_else(||"name".into()),"order":order.unwrap_or_else(||"asc".into())}))?;
                let mut db=object_db(&self.native_object_folder()?)?;
                let tx=db.transaction()?;
                let mut entries=Vec::new();
                for entry in result["entries"].as_array().context("目录列表缺失。")? {
                    let child=json!({"source":location["source"],"path":entry["path"],"object_id":entry["object_id"]});
                    let mut child=child; if child["object_id"].is_null(){child.as_object_mut().unwrap().remove("object_id");}
                    entries.push(map_entry(&tx,&local,&child,entry.clone())?);
                }
                tx.commit()?;
                result["entries"]=Value::Array(entries);
                if !result["next"].is_null(){result["next"]=json!(serde_json::to_string(&result["next"])?);}
                result.as_object_mut().unwrap().remove("path");
                Ok(result)
            },
            StorageOperation::Stat{reference}=>{
                let location=self.object_location(&reference)?;
                let entry=self.storage.native_stat_location(self,&location)?;
                let result=self.native_entry(&location,entry)?;
                if let Some(version)=reference.version{ensure!(result["version"]==version,"文件对象版本已变化。");}
                Ok(result)
            },
            StorageOperation::Mkdir{parent,name}=>{
                let location=self.object_location(&parent)?;
                let result=self.storage.operate(self,&json!({"action":"storage-mkdir","location":location,"name":name}))?;
                let path=result["path"].as_str().or_else(||result["location"]["path"].as_str()).context("目录创建未返回位置。")?;
                let child=json!({"source":location["source"],"path":path});
                self.native_entry(&child,json!({"name":name,"directory":true,"size":null,"modified_ms":null,"state":"completed"}))
            },
            StorageOperation::Copy{request}=>{
                let fields=request.as_object().context("复制请求格式无效。")?;
                ensure!(fields.keys().all(|k|matches!(k.as_str(),"source"|"destination"|"directory"|"request_id"|"resume")),"复制请求包含未登记字段。");
                ensure!(context.request_id.len()==32&&context.request_id.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)),"复制request_id需为32位小写十六进制。");
                ensure!(request["request_id"].is_null()||request["request_id"]==context.request_id,"复制提交ID与外层请求不一致。");
                // A failed stat during normalization is a read error. The copy
                // has not reached the storage runtime at this point.
                let resolve = |location: &Value| self.normalize_native_location(location)
                    .map_err(|error|crate::storage::native_client::before_submit(ErrorCode::InvalidRequest,error));
                let source=resolve(&request["source"])?;
                let destination=resolve(&request["destination"])?;
                let mut result=self.storage.operate(self,&json!({"action":"storage-copy","source":source,
                    "destination":destination,"directory":request["directory"],"request_id":context.request_id,"resume":request["resume"]}))?;
                result["task"]=json!({"kind":"transfer","id":result["job"],"owner_device":local.endpoint,"owner_account":self.owner});
                Ok(result)
            },
            StorageOperation::TaskGet{id}=>{
                ensure!(id.len()==32&&id.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)),"任务编号无效。");
                let job=self.storage.task_snapshot(&id)?;
                Ok(json!({"found":job.is_some(),"job":job,"task":{"kind":"transfer","id":id,"owner_device":local.endpoint,"owner_account":self.owner}}))
            },
            StorageOperation::TaskCancel{id}=>self.storage.operate(self,&json!({"action":"storage-cancel","job":id})),
            StorageOperation::TaskResume{id}=>{
                let row=self.storage.task_snapshot(&id)?.context("找不到原复制任务。")?;
                ensure!(row["mode"]=="native","此恢复入口只用于原生文件任务。");
                let mut request=row["native_request"].clone();
                request["source"]=self.normalize_native_location(&request["source"])?;
                request["destination"]=self.normalize_native_location(&request["destination"])?;
                request["action"]=json!("storage-copy");request["request_id"]=json!(id);request["resume"]=json!(true);
                let mut result=self.storage.operate(self,&request)?;
                result["task"]=json!({"kind":"transfer","id":result["job"],"owner_device":local.endpoint,"owner_account":self.owner});
                Ok(result)
            },
            _=>bail!("桌面文件写入由所选桌面复制任务执行，此平台不提供直接文件写入流。")
        }
    }
    fn content_status(&self, row: Value) -> Result<Value> {
        self.content_with_tasks(row).map(|(row,_)|row)
    }

    // Keep local task details out of the wire receipt. The panel needs one
    // entry per original file, including preflights that never created a job.
    pub(super) fn content_with_tasks(&self, mut row:Value) -> Result<(Value,Vec<Option<Value>>)> {
        let mut tasks = Vec::new();
        if let Some(ids) = row["attachment_tasks"].as_array() {
            let mut phases = Vec::new();
            let item_id = row["item_id"].as_str().context("缺少收件编号。")?;
            ensure!(item_id.len()==64 && item_id.bytes().all(|b|b.is_ascii_hexdigit()),"收件编号无效。");
            let base = self.state.join("native-content");
            let queued = base.join("queue").join(format!("{item_id}.json")).try_exists()?;
            for (index, id) in ids.iter().enumerate() {
                let mut task = self.storage.task_snapshot(id.as_str().context("附件任务编号无效。")?)?;
                if task.is_none() {
                    let error = base.join("files").join(item_id).join(format!("{index}.error"));
                    if error.try_exists()? { task = Some(node::json_file(&error)?); }
                }
                phases.push(task.as_ref().and_then(|v| v["phase"].as_str()).unwrap_or("unknown").to_owned());
                tasks.push(task);
            }
            // The receiver journals all task IDs before launching preflights.
            // A receipt may arrive before even the first task is registered.
            let age = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?
                .as_millis().saturating_sub(row["received_at_ms"].as_u64().unwrap_or(0) as u128);
            let pending = phases.iter().any(|p| p == "unknown") && (queued || age < 60_000);
            row["attachment_state"] = json!(if pending { "pending" } else { attachment_state(&phases) });
        }
        Ok((row,tasks))
    }

    pub(super) fn pump_attachments(&self) {
        let queue = self.state.join("native-content/queue");
        if !crate::storage::dispatch_receipt::has_receipts(&queue) { return; }
        let Ok(lock) = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .open(queue.join("receive.lock")) else { return };
        if lock.try_lock().is_err() { return; }
        let Some(node) = self.this.upgrade() else { return };
        std::thread::spawn(move || {
            let _lock = lock;
            let Ok(entries)=fs::read_dir(&queue) else {return};
            for item in entries.flatten() {
                let path=item.path();
                if path.extension().is_none_or(|ext|ext!="json") { continue; }
                if node.stopping.load(std::sync::atomic::Ordering::Acquire) { break; }
                if matches!(node.receive_files(&path), Ok(false)) { break; }
            }
        });
    }

    fn receive_files(&self, cursor:&Path) -> Result<bool> {
        let file = cursor.file_name().context("缺少收件编号。")?;
        let base = self.state.join("native-content");
        let row = node::json_file(&base.join(file))?;
        let item_id = row["item_id"].as_str().context("缺少收件编号。")?;
        ensure!(cursor.file_stem()==Some(item_id.as_ref()),"收件编号无效。");
        let local = mesh::current_profile(&self.state)?.context("本机成员身份不可用。")?;
        ensure!(row["recipient"]==json!(MemberRef::from(&local)),"收件账户已变化。");
        let folder=base.join("files").join(item_id);
        node::private_directory(&folder)?;
        let ids=row["attachment_tasks"].as_array().context("缺少附件任务。")?;
        let sender:MemberRef=serde_json::from_value(row["sender"].clone())?;
        advance_attachments(cursor,ids,&folder,
            || if self.stopping.load(std::sync::atomic::Ordering::Acquire) {Ok(true)} else {self.storage.copy_slots_full()},
            |index,id| {
                let dest=folder.join(index.to_string());
                node::private_directory(&dest)?;
                let context=StorageContext{member:sender.clone(),owner_account:self.owner.clone(),
                    request_id:id.to_owned(),deadline_unix_ms:std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64+30000};
                let request=json!({"source":{"object":row["item"]["files"][index]},
                    "destination":{"source":"local","path":dest},"directory":false});
                self.native_storage_control(&context, StorageOperation::Copy{request})?;
                Ok(())
            })
    }

    fn native_content(&self,context:&StorageContext,operation:ContentOperation)->Result<Value>{
        let folder=self.state.join("native-content");node::private_directory(&folder)?;
        let item_id=|id:&str|->Result<PathBuf>{
            ensure!(!id.is_empty()&&id.len()<=128&&id.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'_'|b'-')),"内容ID无效。");
            Ok(folder.join(format!("{}.json",digest(&json!([context.member,id]))?)))
        };
        match operation {
            ContentOperation::Receive{item}=>{
                let path=item_id(&context.request_id)?;
                let body=serde_json::to_value(item)?;
                if path.exists(){
                    let existing=node::json_file(&path)?;ensure!(existing["item"]==body,"同一内容ID参数不一致。");return Ok(existing)
                }
                let local = mesh::current_profile(&self.state)?.context("本机成员身份不可用。")?;
                let recipient = MemberRef::from(&local);
                let mut row=json!({"item_id":path.file_stem().and_then(|v|v.to_str()).context("内容路径无效。")?,
                    "request_id":context.request_id,"sender":context.member,"recipient":recipient,"item":body,"received_at_ms":(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64),
                    "persisted":true,"read":false});
                if let Some(files) = body["files"].as_array() {
                    let refs: Vec<ObjectRef> = serde_json::from_value(json!(files))?;
                    if refs.iter().all(|r| r.owner == context.member && r.version.is_some())
                        && context.member != recipient {
                        let ids = (0..files.len()).map(|_| crate::storage::rclone::token()).collect::<Result<Vec<_>>>()?;
                        row["attachment_tasks"] = json!(ids);
                        row["attachment_state"] = json!("pending");
                        let queue=folder.join("queue");
                        node::private_directory(&queue)?;
                        let cursor=queue.join(path.file_name().context("缺少收件编号。")?);
                        // A cursor is eligible only once the message exists.
                        durable(&cursor,&json!({"next":0}))?;
                        if let Err(error)=durable(&path,&row) {
                            if !path.exists() {let _=fs::remove_file(cursor);}
                            return Err(error);
                        }
                        return Ok(row);
                    }
                }
                durable(&path,&row)?;Ok(row)
            },
            ContentOperation::Inbox{limit}=>{
                let rows=self.latest_inbox(limit.unwrap_or(50).min(200) as usize)?;
                let items = rows.into_iter().map(|row| self.content_status(row)).collect::<Result<Vec<_>>>()?;
                Ok(json!({"items":items}))
            },
            ContentOperation::MarkRead{item_id:id}=>{
                ensure!(id.len()==64&&id.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)),"收件项ID无效。");
                let path=folder.join(format!("{id}.json"));let mut row=node::json_file(&path)?;
                row["read"]=json!(true);durable(&path,&row)?;Ok(row)
            },
            ContentOperation::Receipt{item_id:id}=>{
                let path=item_id(&id)?;if path.exists(){self.content_status(node::json_file(&path)?)}else{Ok(json!({"item_id":id,"found":false}))}
            }
        }
    }
}
impl StorageProvider for Provider {
    fn control(&self,context:StorageContext,operation:StorageOperation)->StorageFuture {
        let node=self.node.clone();
        Box::pin(async move {tokio::task::spawn_blocking(move || {
            let node=node.upgrade().ok_or_else(||failure("节点已关闭。"))?;
            node.native_storage_control(&context,operation).map_err(control_failure)
        }).await.map_err(failure)?})
    }
    fn content(&self,context:StorageContext,operation:ContentOperation)->StorageFuture {
        let node=self.node.clone();
        Box::pin(async move {tokio::task::spawn_blocking(move || {
            let node=node.upgrade().ok_or_else(||failure("节点已关闭。"))?;
            let receive = matches!(operation, ContentOperation::Receive { .. });
            let row = node.native_content(&context,operation).map_err(failure)?;
            if receive && row["attachment_tasks"].is_array() {
                node.pump_attachments();
            }
            Ok(row)
        }).await.map_err(failure)?})
    }
    fn open_read(&self,_context:StorageContext,request:ReadRequest)->StorageFuture<ReadStream>{
        let node=self.node.clone();
        Box::pin(async move {
            let node=node.upgrade().ok_or_else(||failure("节点已关闭。"))?;
            let location=node.object_location(&request.reference).map_err(failure)?;
            if location["source"]!="local"{return Err(RpcError::before(ErrorCode::UnsupportedCapability,"云盘文件由所属桌面复制任务读取。"))}
            let path=PathBuf::from(location["path"].as_str().ok_or_else(||failure("文件路径无效。"))?);
            let meta=fs::symlink_metadata(&path).map_err(failure)?;
            if !meta.is_file(){return Err(failure("只接受普通文件。"))}
            if let Some(version)=&request.reference.version {
                let entry=node.storage.native_stat_location(node.as_ref(),&location).map_err(failure)?;
                let actual=node.native_entry(&location,entry).map_err(failure)?;
                if actual["version"]!=*version{return Err(failure("文件对象版本已变化。"))}
            }
            use tokio::io::AsyncSeekExt;
            let mut file=tokio::fs::File::open(path).await.map_err(failure)?;
            if request.offset>meta.len(){return Err(failure("读取位置超出文件。"))}
            file.seek(std::io::SeekFrom::Start(request.offset)).await.map_err(failure)?;
            let length=request.length.unwrap_or(meta.len()-request.offset).min(meta.len()-request.offset);
            use tokio::io::AsyncReadExt;
            Ok(ReadStream{reader:Box::new(file.take(length)),length:Some(length)})
        })
    }
    fn open_write(&self,_context:StorageContext,_request:WriteRequest)->StorageFuture<WriteStream>{
        Box::pin(async{Err(RpcError::before(ErrorCode::UnsupportedCapability,"请提交到实际执行桌面的复制任务。"))})
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use weviar_core::rpc::ExecutionState;

    #[test]
    fn busy_attachments_wait_across_restart_and_ambiguous_launch_is_not_replayed() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let cursor=temp.path().join("queue.json");
        let ids=[json!("a"),json!("b"),json!("c")];
        let mut launched=Vec::new();
        durable(&cursor,&json!({"next":0}))?;
        assert!(!advance_attachments(&cursor,&ids,temp.path(),||Ok(true),|_,_|panic!())?);
        assert!(!advance_attachments(&cursor,&ids,temp.path(),||Ok(false),|i,id|{
            if i==2 {return Err(crate::storage::SlotsFull.into());}
            launched.push(id.to_owned());Ok(())
        })?);
        assert_eq!(node::json_file(&cursor)?["next"],2);
        assert!(advance_attachments(&cursor,&ids,temp.path(),||Ok(false),|_,id|{
            launched.push(id.to_owned());Ok(())
        })?);
        assert_eq!(launched,["a","b","c"]);
        assert!(!cursor.exists());
        durable(&cursor,&json!({"next":1,"starting":true}))?;
        assert!(advance_attachments(&cursor,&ids,temp.path(),||Ok(false),|i,_|{
            assert_eq!(i,2);bail!("来源已变化")
        })?);
        assert_eq!(node::json_file(&temp.path().join("1.error"))?["id"],"b");
        assert_eq!(node::json_file(&temp.path().join("2.error"))?["error"],"来源已变化");
        Ok(())
    }

    #[test]
    fn control_error_preserves_typed_before_and_unknown_boundary() {
        let full=control_failure(crate::storage::SlotsFull.into());
        assert_eq!(full.execution, ExecutionState::NotStarted);
        assert_eq!(full.code, ErrorCode::CapabilityUnavailable);
        let expected = RpcError::before(ErrorCode::DeadlineExceeded, "target stat timed out");
        let wrapped = anyhow::Error::new(expected.clone()).context("copy preflight");
        let actual = control_failure(wrapped);
        assert_eq!(actual.code, expected.code);
        assert_eq!(actual.execution, ExecutionState::NotStarted);
        assert_eq!(actual.message, expected.message);

        let unknown = control_failure(anyhow!("platform response lost after execution"));
        assert_eq!(unknown.code, ErrorCode::Internal);
        assert_eq!(unknown.execution, ExecutionState::Unknown);
    }
}

#[cfg(all(test, target_os = "linux", feature = "android-fixture"))]
mod acceptance {
    use super::*;
    use serde::Deserialize;
    use std::{
        collections::{BTreeSet, HashSet},
        fs::OpenOptions,
        net::TcpListener,
        os::unix::fs::{OpenOptionsExt, PermissionsExt},
        io::{Read, Write},
        sync::atomic::Ordering,
        thread,
        time::{Duration, Instant},
    };
    use weviar_core::{ledger::Proof, network::NativeNode};

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fixture {
        project_root: PathBuf,
        state: PathBuf,
        host_state: PathBuf,
        app: PathBuf,
        released_host_pid: u32,
        duration_seconds: u64,
        fixture_directory: Option<PathBuf>,
        android_request_directory: Option<PathBuf>,
    }


    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct AndroidFixtureRequest {
        id: String,
        arguments: Value,
    }

    impl AndroidFixtureRequest {
        fn validate(&self, ticket: &str) -> Result<()> {
            ensure!(matches!(self.id.as_str(), "android.control.open" | "android.control.status"
                | "android.control.close" | "android.screen.inspect" | "android.input.execute"
                | "android.input.receipt"), "fixture only accepts the six Android operations");
            ensure!(self.arguments.is_object(), "fixture arguments must be an object");
            if matches!(self.id.as_str(), "android.control.open" | "android.control.close" | "android.input.execute") {
                ensure!(self.arguments["request_id"] == ticket,
                    "mutation request_id must equal its immutable file ticket");
            }
            Ok(())
        }
    }

    struct AndroidFixtureWorker {
        ticket: String,
        close: bool,
        handle: thread::JoinHandle<Result<()>>,
    }

    fn android_fixture_claim(directory: &Path, ticket: &str, request: &AndroidFixtureRequest) -> Result<bool> {
        let path = directory.join(format!("{ticket}.claimed.json"));
        let mut marker = match OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
            Err(error) => return Err(error.into()),
        };
        marker.write_all(&serde_json::to_vec(&json!({"ticket":ticket,"id":request.id,
            "request_id":request.arguments["request_id"],"phase":"claimed","execution":"unknown"}))?)?;
        marker.sync_all()?;
        fs::File::open(directory)?.sync_all()?;
        Ok(true)
    }

    fn android_fixture_poll(directory: &Path, desktop: &Arc<Node>, workers: &mut Vec<AndroidFixtureWorker>) -> Result<()> {
        for index in (0..workers.len()).rev() {
            if workers[index].handle.is_finished() {
                workers.remove(index).handle.join().map_err(|_|anyhow!("Android fixture worker panicked"))??;
            }
        }
        let mut paths = fs::read_dir(directory)?.map(|entry|entry.map(|v|v.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        paths.sort();
        for path in paths {
            let Some(ticket) = path.file_name().and_then(|v|v.to_str()).and_then(|v|v.strip_suffix(".request.json")) else {continue};
            if ticket.is_empty() || ticket.len() > 128
                || !ticket.bytes().all(|b|b.is_ascii_alphanumeric() || matches!(b,b'_'|b'-'))
                || workers.iter().any(|worker|worker.ticket==ticket) { continue; }
            let response_path = directory.join(format!("{ticket}.response.json"));
            if response_path.exists() { continue; }
            if directory.join(format!("{ticket}.claimed.json")).exists() {
                // A prior process may have submitted the call. Its original ID is
                // queryable; the fixture never retries a claimed side effect.
                durable(&response_path,&json!({"ticket":ticket,"phase":"unknown","execution":"unknown",
                    "error":"claimed request has no response; query the original receipt or session status"}))?;
                continue;
            }
            let request = (|| -> Result<AndroidFixtureRequest> {
                ensure!(fs::symlink_metadata(&path)?.is_file(), "fixture request must be a regular file");
                let mut bytes=Vec::new();
                fs::File::open(&path)?.take(weviar_core::rpc::MAX_REQUEST_BYTES as u64 + 1).read_to_end(&mut bytes)?;
                ensure!(bytes.len() <= weviar_core::rpc::MAX_REQUEST_BYTES, "fixture request is too large");
                let request: AndroidFixtureRequest = serde_json::from_slice(&bytes)?;
                request.validate(ticket)?;
                Ok(request)
            })();
            let request=match request {
                Ok(request)=>request,
                Err(error)=>{
                    durable(&response_path,&json!({"ticket":ticket,"phase":"completed","execution":"not_started","error":error.to_string()}))?;
                    continue;
                }
            };
            let close=request.id=="android.control.close";
            // One ordinary call plus one close call: stopping must not queue
            // behind a pending input, and this is not an unbounded job runner.
            if workers.iter().any(|worker|worker.close==close) {continue;}
            if !android_fixture_claim(directory,ticket,&request)? {continue;}
            let ticket=ticket.to_owned();
            let reply_ticket=ticket.clone();
            let desktop=desktop.clone();
            let handle=thread::Builder::new().name("android-fixture-control".into()).spawn(move || {
                let mut host=desktop.as_ref();
                let response=crate::capabilities::rpc(&mut host,&json!({"jsonrpc":"2.0","id":reply_ticket,
                    "method":"tools/call","params":{"name":"call_capability","arguments":{
                        "id":request.id,"arguments":request.arguments}}}),&desktop.version)
                    .context("fixture MCP response missing")?;
                durable(&response_path,&json!({"ticket":reply_ticket,"phase":"completed","response":response}))
            })?;
            workers.push(AndroidFixtureWorker {ticket,close,handle});
        }
        Ok(())
    }

    #[test]
    fn android_fixture_claim_is_durable_and_never_replays_an_unknown_call() -> Result<()> {
        let directory=tempfile::tempdir()?;
        let request: AndroidFixtureRequest=serde_json::from_value(json!({
            "id":"android.input.execute","arguments":{"request_id":"original"}
        }))?;
        request.validate("original")?;
        assert!(android_fixture_claim(directory.path(),"original",&request)?);
        assert!(!android_fixture_claim(directory.path(),"original",&request)?);
        let marker: Value=serde_json::from_reader(fs::File::open(directory.path().join("original.claimed.json"))?)?;
        assert_eq!(marker["request_id"],"original");
        assert_eq!(marker["execution"],"unknown");
        assert!(!directory.path().join("original.response.json").exists());
        Ok(())
    }

    #[test]
    fn android_fixture_rejects_general_management_and_changed_mutation_ids() -> Result<()> {
        for id in ["terminal.command.run","storage.copy","android.future.operation"] {
            let request: AndroidFixtureRequest=serde_json::from_value(json!({"id":id,"arguments":{}}))?;
            assert!(request.validate("ticket").is_err());
        }
        let request: AndroidFixtureRequest=serde_json::from_value(json!({
            "id":"android.control.open","arguments":{"request_id":"different"}
        }))?;
        assert!(request.validate("ticket").is_err());
        let query: AndroidFixtureRequest=serde_json::from_value(json!({
            "id":"android.input.receipt","arguments":{"original_request_id":"original"}
        }))?;
        query.validate("new-query-ticket")?;
        assert!(serde_json::from_value::<AndroidFixtureRequest>(json!({
            "id":"android.control.status","arguments":{},"owner_account":"other"
        })).is_err());
        Ok(())
    }

    struct Session {
        node: Arc<Node>,
        native: Option<Arc<NativeNode>>,
    }

    impl Session {
        fn stop(&mut self) -> Result<()> {
            let stopped = self.native.take().map(|native| native.stop()).transpose();
            self.node.shutdown();
            stopped?;
            Ok(())
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            let _ = self.stop();
        }
    }

    // Explicit fixture only: the existing signed identity stays on this machine.
    // Node supplies the actual Provider/Runtime/worker, while NativeNode supplies
    // the already admitted endpoint. No desktop tick, install or SSH projection.
    #[test]
    #[ignore = "requires an isolated Android fixture and the prior host stopped"]
    fn android_provider_fixture() -> Result<()> {
        let config = PathBuf::from(std::env::var_os("WEVIAR_ANDROID_PROVIDER_FIXTURE")
            .context("provider fixture path required")?).canonicalize()?;
        ensure!(fs::metadata(&config)?.len() <= 64 * 1024, "fixture config is too large");
        let fixture: Fixture = serde_json::from_reader(fs::File::open(&config)?)?;
        let root = fixture.project_root.canonicalize()?;
        let state = fixture.state.canonicalize()?;
        let host_state = fixture.host_state.canonicalize()?;
        let app = fixture.app.canonicalize()?;
        for path in [&config, &state, &host_state, &app] {
            ensure!(path.starts_with(&root) && path != &root,
                "fixture files must remain in the project");
        }
        let fixture_directory = fixture.fixture_directory.as_ref().map(|p| p.canonicalize()).transpose()?;
        if let Some(directory) = &fixture_directory {
            ensure!(directory.is_dir() && directory.starts_with(&root) && directory != &root,
                "fixture objects must remain in a project directory");
        }
        let android_request_directory=fixture.android_request_directory.as_ref().map(|p|p.canonicalize()).transpose()?;
        if let Some(directory)=&android_request_directory {
            ensure!(directory.is_dir() && directory.starts_with(&root) && directory != &root
                && fs::metadata(directory)?.permissions().mode() & 0o077 == 0,
                "Android requests must use a private project directory");
        }
        ensure!(state != host_state, "desktop and native state must be separate");
        ensure!((1..=1800).contains(&fixture.duration_seconds), "fixture duration must be 1..1800 seconds");
        ensure!(fixture.released_host_pid > 1
            && !Path::new("/proc").join(fixture.released_host_pid.to_string()).exists(),
            "the previous native host must be stopped before this fixture");
        ensure!(host_state.join("identity.json").is_file()
            && host_state.join("roster.json").is_file(), "existing native identity and roster required");
        ensure!(state.join("pigeons").is_file(), "the fixture must already contain Pigeons");

        // Validate trial selection before Node::open: a non-trial open installs
        // account components, so checking node.trial afterwards would be late.
        let version = node::version(&app)?;
        let versions = state.join("updates/versions");
        let relative = app.strip_prefix(&versions).context("fixture app must be in an isolated trial slot")?;
        let slot = relative.components().next().and_then(|v| v.as_os_str().to_str())
            .context("fixture trial slot missing")?;
        ensure!(node::update::valid_slot(slot, &version), "fixture trial slot is invalid");
        ensure!(node::json_file(&state.join("updates/current.json")).unwrap_or_default()["slot"] != slot,
            "fixture slot must remain uncommitted");

        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false)
            .mode(0o600).open(host_state.join("a3-provider-fixture.lock"))?;
        lock.try_lock().context("another provider fixture is running")?;
        let status_path = config.with_extension("status.json");
        let stop_path = config.with_extension("stop");
        ensure!(!stop_path.exists(), "remove the previous stop marker before a new fixture run");

        let result = (|| -> Result<()> {
            let proof: Proof = serde_json::from_reader(fs::File::open(state.join("mesh/ledger.json"))?)?;
            let native_proof: Proof = serde_json::from_reader(fs::File::open(host_state.join("roster.json"))?)?;
            let view = proof.verify()?;
            native_proof.verify()?;
            ensure!(serde_json::to_value(&proof)? == serde_json::to_value(&native_proof)?,
                "desktop fixture and native host must use the same original roster");
            let active = view.active();
            ensure!(active.len() >= 2 && active.iter().all(|p|
                p.native_access.is_some() && p.ssh_access.is_none()), "at least two native-only active fixture members required");
            let local = mesh::current_profile(&state)?.context("fixture local profile required")?;
            ensure!(active.contains(&local), "fixture local profile is not active");
            let owner = MemberRef::from(&local);
            let wanted: Vec<_> = active.into_iter().filter(|p| !p.same_enrollment(&local)).collect();
            let known: HashSet<_> = view.members.values().map(|p| p.endpoint.clone()).collect();

            // Prevent recover_device from borrowing the account's Pigeons public
            // identity. All mutable Node files stay below the fixture state.
            durable(&state.join("device.json"), &json!({"endpoint":local.endpoint,"name":local.name}))?;
            durable(&status_path, &json!({"phase":"starting","pid":std::process::id(),"owner":owner}))?;
            let reservation = TcpListener::bind(("127.0.0.1", 0))?;
            let desktop = Node::open(&app, &state, reservation.local_addr()?.port(), false)?;
            let mut session = Session {node: desktop.clone(), native: None};
            ensure!(desktop.trial.load(Ordering::Acquire), "fixture must remain a trial node");
            desktop.peers.project_members(&wanted, &known, &BTreeSet::new(), false)?;
            let mut peers = Vec::new();
            for profile in &wanted {
                let (connection, _) = desktop.peers.pairing(&profile.endpoint)?;
                peers.push(json!({"member":MemberRef::from(profile),"connection":connection}));
            }

            let mut fixture_objects = serde_json::Map::new();
            if let Some(directory) = &fixture_directory {
                for (name, relative) in [("source", "source/desktop-to-phone.bin"), ("received", "received")] {
                    let path = directory.join(relative).canonicalize()?;
                    ensure!(path.starts_with(directory), "fixture selection escaped its directory");
                    let location = json!({"source":"local","path":path});
                    let entry = desktop.storage.native_stat_location(desktop.as_ref(), &location)?;
                    ensure!(entry["directory"] == (name == "received"), "fixture selection type changed");
                    let selected = desktop.native_entry(&location, entry)?;
                    fixture_objects.insert(name.to_owned(), selected["object"].clone());
                }
            }

            let native = NativeNode::open(host_state.to_str().context("native state is not UTF-8")?, &local.name)?;
            session.native = Some(native.clone());
            let before: Value = serde_json::from_str(&native.status()?)?;
            let native_profile: mesh::Profile = serde_json::from_value(before["profile"].clone())?;
            ensure!(native_profile == local && before["membership"] == "active"
                && before["running"] == false, "original native host identity does not match the fixture");
            native.set_storage_provider(Arc::new(Provider {node: Arc::downgrade(&desktop)}))?;
            let live: Value = serde_json::from_str(&native.start("{}")?)?;
            let started = Instant::now();
            durable(&status_path, &json!({"phase":"running","pid":std::process::id(),"owner":owner,
                "peers":peers,"fixture_objects":fixture_objects,"duration_seconds":fixture.duration_seconds,"native":live}))?;

            let mut android_workers=Vec::new();
            let reason = loop {
                if stop_path.exists() {break "requested_stop";}
                if started.elapsed() >= Duration::from_secs(fixture.duration_seconds) {break "deadline";}
                if let Some(directory)=&android_request_directory {
                    android_fixture_poll(directory,&desktop,&mut android_workers)?;
                }
                thread::sleep(Duration::from_millis(200));
            };
            // Closing the listener does not replay or erase accepted transfer
            // jobs. Their normal TaskRef/cancel/receipt contract remains intact.
            for worker in android_workers {
                worker.handle.join().map_err(|_|anyhow!("Android fixture worker panicked"))??;
            }
            session.stop()?;
            let stopped: Value = serde_json::from_str(&native.status()?)?;
            durable(&status_path, &json!({"phase":"stopped","reason":reason,"pid":std::process::id(),
                "owner":owner,"peers":peers,"fixture_objects":fixture_objects,"native":stopped,"jobs":desktop.storage.status()?}))?;
            Ok(())
        })();
        if let Err(error) = &result {
            durable(&status_path, &json!({"phase":"failed","pid":std::process::id(),"error":format!("{error:#}")}))?;
        }
        result
    }
}

#[cfg(test)]
mod exchange_tests {
    use super::attachment_state;

    #[test]
    fn object_listing_survives_restart_and_keeps_old_json_references() -> anyhow::Result<()> {
        use super::*;
        let folder=tempfile::tempdir()?;
        let owner=MemberRef{endpoint:"e".repeat(64),member:"a".repeat(64),incarnation:"b".repeat(32)};
        let mut db=object_db(folder.path())?;
        let tx=db.transaction()?;
        let mut refs=Vec::<ObjectRef>::new();
        for n in 0..100 {
            let loc=json!({"source":"local","path":format!("/{n}")});
            let row=map_entry(&tx,&owner,&loc,json!({"directory":true}))?;
            refs.push(serde_json::from_value(row["object"].clone())?);
        }
        tx.commit()?;
        drop(db);
        assert_eq!(fs::read_dir(folder.path())?.count(),1);
        assert_eq!(lookup_location(folder.path(),&refs[99])?["path"],"/99");
        let old=json!({"source":"local","path":"/legacy"});
        let mut reference=refs[0].clone();
        reference.object_id=digest(&json!([owner,old]))?;
        durable(&folder.path().join(format!("{}.json",reference.object_id)),&json!({"owner":owner,"location":old}))?;
        assert_eq!(lookup_location(folder.path(),&reference)?,old);
        Ok(())
    }

    #[test]
    fn all_original_transfers_must_finish_before_claiming_delivery() {
        for phase in ["error", "cancelled", "unknown"] {
            assert_eq!(attachment_state(&["complete".into(), phase.into()]), "interrupted");
        }
        assert_eq!(attachment_state(&[]), "interrupted");
        assert_eq!(attachment_state(&["running".into(), "complete".into()]), "receiving");
        assert_eq!(attachment_state(&["complete".into(), "complete".into()]), "complete");
    }
}
