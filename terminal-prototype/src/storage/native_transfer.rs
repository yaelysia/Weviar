//! Native sequential file worker admitted by the existing storage ledger.
//! The detached owner retains its lock across control disconnects. Per-file
//! receipts retain completed files; only an explicit resume retries unfinished work.
use super::{copy,locations,native_client,native_peer,rclone,runtime::{Host,Runtime,records,now},cloud};
use anyhow::{ensure,Context,Result};
use serde_json::{json,Value};
use sha2::{Digest,Sha256};
use std::{fs::{self,File,OpenOptions},io::{Read,Write},path::{Path,PathBuf},
    process::{Command,Stdio},sync::atomic::Ordering};
use weviar_core::identity::MemberRef;

fn token(value:&str)->bool {value.len()==32&&value.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))}
fn original(req:&Value)->Value {json!({"source":req["source"],"destination":req["destination"],"directory":req["directory"]})}
fn fingerprint(req:&Value)->Value {
    let mut value=original(req);
    // Native object references already bind the member enrollment and grant.
    // A refreshed local management connection must not change file intent.
    for field in ["source","destination"] {
        if value[field]["object"].is_object() {
            value[field].as_object_mut().unwrap().remove("connection");
        }
    }
    value
}
fn key(value:&Value)->Result<String> {Ok(format!("{:x}",Sha256::digest(serde_json::to_vec(value)?)))}
fn child_name(name:&str)->Result<()> {
    ensure!(!name.is_empty()&&!matches!(name,"."|"..")&&!name.contains(['/','\\','\0'])
        && !name.chars().any(char::is_control),"来源名称不能成为一个目标文件名。");
    if cfg!(windows) { ensure!(!name.contains(['<','>',':','"','|','?','*'])&&!name.ends_with([' ','.']),"来源名称不能直接写入 Windows。"); }
    Ok(())
}
fn native_identity(member:&MemberRef,location:&Value)->Result<(String,String)> {
    let object:weviar_core::storage::ObjectRef=serde_json::from_value(location["object"].clone())?;
    object.validate_owner(member)?;
    Ok((format!("native:{}/{}/{}/{}",member.member,member.incarnation,object.root,object.grant_version),"/".into()))
}

fn resumable(row:&Value)->bool {
    row["checkpoint_discarded"]!=true && row["discarding"]!=true
}

// Mark the intent before touching private staging. A crash during removal may
// leave some bytes to clean, but must never authorize resuming a partial tree.
pub(super) fn discard(rt:&Runtime,request:&Value)->Result<Value> {
    ensure!(request["task_scope"]=="local","只能在执行桌面放弃恢复。");
    let id=request["job"].as_str().filter(|s|token(s)).context("复制任务编号无效。")?;
    let attempt=request["attempt"].as_u64().context("缺少复制尝试编号。")?;
    let _jobs=rt.jobs.lock().unwrap();
    let mut row=rt.task_record(id)?.context("找不到复制任务。")?;
    ensure!(row["mode"]=="native" && matches!(row["phase"].as_str(),Some("cancelled"|"error"))
        && row["attempt"].as_u64().unwrap_or(0)==attempt,"任务状态已变化，请刷新后核对。");
    if row["checkpoint_discarded"]==true {return Ok(json!({"discarded":true}));}
    let folder=rt.folder().join(id);
    let worker=OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(folder.join("worker.lock"))?;
    ensure!(worker.try_lock().is_ok(),"原任务仍在退出，请稍后重试。");
    let file=folder.join("job.json");
    row["discarding"]=json!(true);
    super::lifetime::persist(&file,&row)?;
    for name in ["files","cloud-source"] {
        let path=folder.join(name);
        if path.try_exists()? {fs::remove_dir_all(path)?;}
    }
    let ready=folder.join("cloud-ready.json");
    if ready.try_exists()? {fs::remove_file(ready)?;}
    row.as_object_mut().unwrap().remove("discarding");
    row["checkpoint_discarded"]=json!(true);
    super::lifetime::persist(&file,&row)?;
    Ok(json!({"discarded":true}))
}

pub(super) fn start(rt:&Runtime,host:&impl Host,req:&Value,source_member:Option<MemberRef>,dest_member:Option<MemberRef>)->Result<Value> {
    let mut publishing = false;
    admit(rt,host,req,source_member,dest_member,&mut publishing).map_err(|error| {
        // Keep the queue's typed capacity signal. After publication a worker
        // may already own the copy, so never infer a rejection from an I/O error.
        if publishing || error.is::<copy::SlotsFull>() { error }
        else { native_client::before_submit(weviar_core::rpc::ErrorCode::Internal,error) }
    })
}

fn admit(rt:&Runtime,host:&impl Host,req:&Value,source_member:Option<MemberRef>,dest_member:Option<MemberRef>,publishing_job:&mut bool)->Result<Value> {
    ensure!(source_member.is_some()!=dest_member.is_some(),"请选择手机与实际执行桌面之间的复制。");
    let directory=req["directory"].as_bool().context("请选择文件或目录。")?;
    let id=match req["request_id"].as_str() {Some(id)=>{ensure!(token(id),"复制 request_id 必须为32位小写十六进制。");id.to_owned()},
        None=>match req["assigned_id"].as_str() {Some(id)=>{ensure!(token(id),"复制任务编号无效。");id.to_owned()},None=>rclone::token()?}};
    let stage=rt.starts.enter(&id);
    stage.at("检查手机与桌面路径");
    let folder=rt.folder(); let job=folder.join(&id); let request=original(req);let request_fingerprint=fingerprint(req);
    let existing=rt.task_record(&id)?;
    if let Some(old)=&existing {
        ensure!(fingerprint(&old["native_request"])==request_fingerprint,"同一复制请求ID不能用于不同来源或目标。");
        ensure!(req["resume"]!=true || resumable(old),"此任务已放弃恢复，请新建复制任务。");
        if req["resume"]!=true || old["phase"]=="running" || old["phase"]=="complete" {
            return Ok(json!({"job":id,"task_scope":"local","phase":old["phase"],"replayed":true}));
        }
    }
    let native_loc=if source_member.is_some(){&req["source"]}else{&req["destination"]};
    let member=source_member.as_ref().or(dest_member.as_ref()).unwrap();
    // This read-only preflight precedes creating or launching any copy job.
    let stat=native_peer::control(host,native_loc,&rclone::token()?,json!({"method":"storage.stat","reference":native_loc["object"]}))?;
    let capability=if source_member.is_some() {"copy_source"} else {"copy_destination"};
    if stat["capabilities"][capability]==false {
        let message=if source_member.is_some() {"手机来源不允许复制。"} else {"手机目标目录没有写入权限。"};
        return Err(weviar_core::rpc::RpcError::before(weviar_core::rpc::ErrorCode::PermissionDenied,message).into());
    }
    if source_member.is_some() {
        ensure!(stat["directory"].as_bool()==Some(directory),"来源类型已变化，请重新选择。");
    } else { ensure!(stat["directory"]==true,"目标必须是已授权的目录。"); }
    let regular=if source_member.is_some(){&req["destination"]}else{&req["source"]};
    let mut env=rclone::Env::new();
    let remote=regular["source"].as_str().is_some_and(|s|s.starts_with("remote/"));
    ensure!(regular["source"]=="local" || (dest_member.is_some()&&remote),
        "请在来源桌面（发送）或接收桌面（接收）提交此原生复制。");
    let exe=if remote {Some(rt.program()?)}else{None};
    let names=if let Some(exe)=&exe{rclone::remotes(exe,&env)?}else{vec![]};
    let regular_loc=locations::resolve(rt,host,regular,&mut env,&names)?;
    if !remote {ensure!(super::native::plain_local_path(Path::new(&regular_loc.path)),"此本机路径需要名称编码，请选择普通系统路径。");}
    let source_stat=if source_member.is_some(){stat.clone()}else if let Some(exe)=&exe {
        let v=rt.rclone_stat(exe,&env,&regular_loc)?;
        ensure!(regular["object_id"].is_null() || regular["object_id"]==v["ID"], "云盘对象已变化，请重新选择。");
        json!({"name":regular_loc.name,"directory":v["IsDir"],"size":v["Size"],"modified":v["ModTime"],"object_id":v["ID"]})
    } else {
        let meta=fs::symlink_metadata(&regular_loc.path)?;
        ensure!(meta.is_file()||meta.is_dir(),"来源必须是普通文件或目录。");
        json!({"name":regular_loc.name,"directory":meta.is_dir(),"size":if meta.is_file(){Some(meta.len())}else{None},"modified":modified(&meta)})
    };
    ensure!(source_stat["directory"].as_bool()==Some(directory),"来源类型发生变化。");
    let name=source_stat["name"].as_str().context("来源缺少显示名称。")?;
    child_name(name)?;
    if source_member.is_some(){ensure!(Path::new(&regular_loc.path).is_dir(),"接收桌面目标必须是已有目录。");}
    let saved_stage = if remote && existing.is_some() && job.join("cloud-ready.json").try_exists()? {
        let saved=crate::node::json_file(&job.join("cloud-ready.json"))?;
        ensure!(saved["source"]==source_stat,"云盘来源已变化，请新建复制任务。");
        Some(saved)
    } else {None};
    let native_identity=native_identity(member,native_loc)?;
    let regular_path=if source_member.is_some(){Path::new(&regular_loc.path).join(name)}else{PathBuf::from(&regular_loc.path)};
    let regular_identity=if remote {
        (regular_loc.source.clone(),regular_loc.path.clone())
    }else {("physical:local".into(),copy::canonical(&regular_path)?.to_string_lossy().into_owned())};
    let (source_identity,target_identity)=if source_member.is_some(){(native_identity,regular_identity)}else{(regular_identity,native_identity)};
    let mut local_claims=Vec::new();
    for (identity,write) in [(&source_identity,false),(&target_identity,true)] {
        if identity.0=="physical:local" {
            local_claims.push(super::reservation::Claim::new(Path::new(&identity.1),write)?);
        }
    }
    let binds=vec![(member.endpoint.clone(),native_loc["connection"].as_str().context("缺少连接代次。")?.to_owned())];
    let cloud_scopes=cloud::scope(&req["source"],&req["destination"]);
    // Admission holds the host peer/lifecycle locks; read its metadata first.
    let owner_device=host.device()["endpoint"].clone();
    host.authorize_copy(&binds,|| {
        let _guard=rt.jobs.lock().unwrap();
        ensure!(!rt.closed.load(Ordering::Acquire),"节点正在退出。");
        crate::node::private_directory(&folder)?;
        let latest=rt.task_record(&id)?;
        if let Some(current)=&latest {
            ensure!(fingerprint(&current["native_request"])==request_fingerprint,"同一请求ID参数冲突。");
            ensure!(req["resume"]!=true || resumable(current),"此任务已放弃恢复，请新建复制任务。");
            if current["phase"]=="running" || current["phase"]=="complete" || req["resume"]!=true {
                return Ok(json!({"job":id,"task_scope":"local","phase":current["phase"],"replayed":true}));
            }
        }
        ensure!(latest.as_ref().map(|r|&r["attempt"])==existing.as_ref().map(|r|&r["attempt"]),
            "另一恢复操作已启动，请重新核对任务。");
        if remote {
            if let Some(old)=&latest {
                ensure!(old["cloud_source"].is_null() || old["cloud_source"]==source_stat,
                    "恢复时云盘对象已变化，请新建复制任务。");
            }
        }
        let mut jobs=records(&folder)?;
        jobs.retain(|row|row["id"]!=id);
        copy::check_running(&jobs,&cloud_scopes,&source_identity,&target_identity)?;
        // Match ordinary copy and reserve_resource: jobs before admission.
        // Keep the shared path lock until this native job is published.
        let resource_table=if !local_claims.is_empty() && rt.state.join("storage-reservations").is_dir(){
            Some(super::reservation::Table::open(&rt.state)?)
        }else{None};
        if let Some(table)=&resource_table{
            table.reap(&rt.state,&|g|rt.resource_released(g))?;
            table.check(&local_claims,None)?;
        }
        let clock=now();
        let old=copy::history_to_remove(&jobs,false);
        let mut ledger=rt.ledger.lock().unwrap();
        ledger.retain(&old,&folder,clock)?;
        // Charge the last attempt before enforcing limits on a new one.
        // Sending an already staged snapshot incurs no cloud download.
        if let Some(old)=&latest {ledger.retain(std::slice::from_ref(old),&folder,clock)?;}
        let flags=if saved_stage.is_some() {Vec::new()} else {
            ledger.flags(&cloud_scopes,&jobs,&folder,clock,
                if directory{None}else{source_stat["size"].as_u64()},&std::env::var("RCLONE_DISABLE").unwrap_or_default(),None)?
        };
        drop(ledger);
        stage.check()?;
        rt.remove_history(&old)?;
        crate::node::private_directory(&job)?;
        let created=latest.as_ref().and_then(|v|v["created"].as_f64()).unwrap_or(clock);
        let attempt=latest.as_ref().and_then(|v|v["attempt"].as_u64()).unwrap_or(0)+1;
        let publishing=OpenOptions::new().read(true).write(true).create(true).truncate(false).open(job.join("worker.lock"))?;
        ensure!(publishing.try_lock().is_ok(),"原任务仍在退出，请稍后恢复。");
        if job.join("cancel").exists(){fs::remove_file(job.join("cancel"))?;}
        let mut row=json!({"id":id,"name":name,"phase":"running","mode":"native","lifetime_version":1,
            "lifecycle":"active","created":created,"attempt":attempt,"source":req["source"],"destination":req["destination"],
            "directory":directory,"source_identity":source_identity,"target_identity":target_identity,
            "native_request":request,"owner_device":owner_device});
        // Accounting needs the full log. Live progress only belongs to this launch.
        if latest.is_some() {
            match fs::metadata(job.join("transfer.log")) {
                Ok(meta)=>row["progress_offset"]=json!(meta.len()),
                Err(err) if err.kind()==std::io::ErrorKind::NotFound=>{},
                Err(err)=>return Err(err.into()),
            }
        }
        if remote {row["cloud_source"]=source_stat.clone();}
        if !cloud_scopes.is_empty(){row["cloud_month"]=json!(chrono::DateTime::from_timestamp(clock as i64,0).unwrap().format("%Y-%m").to_string());}
        let plan=json!({"state":rt.state,"member":member,"direction":if source_member.is_some(){"pull"}else{"push"},
            "object":native_loc["object"],"local":regular_loc.path,"argument":regular_loc.argument,
            "name":name,"directory":directory,"source_stat":source_stat,"rclone":exe,
            "cloud_flags":flags,"request_id":id,"attempt":attempt,"saved_stage":saved_stage});
        *publishing_job=true;
        publish_attempt(&job,&mut row)?;
        drop(resource_table);
        let launch=(||->Result<()> {
            let launcher=rt.app.parent().context("安装目录无效。")?.join(if cfg!(windows){"Wevia.exe"}else{"wevia"});
            let mut cmd=Command::new(if launcher.is_file(){launcher}else{std::env::current_exe()?});
            cmd.arg("__storage-transfer").arg(&job).envs(&env)
                .env("RCLONE_LOG_FILE","").env("RCLONE_SYSLOG","false").env("RCLONE_LOG_SYSTEMD","false")
                .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
            crate::node::detached(&mut cmd);
            let mut child=cmd.spawn()?;
            // The worker takes this lock before reading stdin. Release it
            // before writing a plan larger than the pipe buffer.
            drop(publishing);
            let mut input=child.stdin.take().context("复制工作进程缺少输入。")?;
            let sent=serde_json::to_writer(&mut input,&json!({"commands":[],"native":plan}));let flushed=input.flush();drop(input);
            rt.wait_for_transfer(child,row.clone());sent?;flushed?;Ok(())
        })();
        if let Err(e)=launch {row["phase"]=json!("error");row["failure"]=json!({"code":"transfer_failed","message":e.to_string()});super::lifetime::persist(&job.join("job.json"),&row)?;return Err(e);}
        rt.invalidate(&row);
        Ok(json!({"job":id,"phase":"running","resumed":latest.is_some(),"task_scope":"local","attempt":attempt}))
    })
}

fn publish_attempt(job:&Path,row:&mut Value)->Result<()> {
    // Settling previous traffic and pruning history can outlast the launch
    // grace period. Start that clock only as this attempt becomes visible.
    row["attempt_started"]=json!(now());
    super::lifetime::persist(&job.join("job.json"),row)
}

fn modified(meta:&fs::Metadata)->Value {meta.modified().ok().and_then(|v|v.duration_since(std::time::UNIX_EPOCH).ok()).map(|v|json!(v.as_nanos().to_string())).unwrap_or(Value::Null)}
fn file_meta(path:&Path)->Result<Value> {
    let meta=fs::symlink_metadata(path)?;
    ensure!(meta.is_file(),"文件目标已变化。");
    Ok(json!({"size":meta.len(),"modified":modified(&meta)}))
}
fn log_event(log:&File,object:&str,message:&str,bytes:u64)->Result<()> {
    let mut out=log;
    writeln!(out,"{}",json!({"level":"info","object":object,"msg":message,"nativeStats":{"bytes":bytes,"totalBytes":null,"speed":null}}))?;
    Ok(())
}
fn equal_files(a:&Path,b:&Path)->Result<bool> {
    if fs::metadata(a)?.len()!=fs::metadata(b)?.len(){return Ok(false)}
    let (mut a,mut b)=(File::open(a)?,File::open(b)?);let (mut ab,mut bb)=([0u8;65536],[0u8;65536]);
    loop {let n=a.read(&mut ab)?;if n==0{return Ok(true)};b.read_exact(&mut bb[..n])?;if ab[..n]!=bb[..n]{return Ok(false)}}
}
fn publish(stage:&Path,target:&Path)->Result<()> {
    if target.exists() {
        ensure!(fs::symlink_metadata(target)?.is_file()&&equal_files(stage,target)?,"目标已有不同内容，原文件已保留。");
        return Ok(());
    }
    match fs::hard_link(stage,target) {
        Ok(())=>Ok(()),
        Err(e) if e.kind()==std::io::ErrorKind::AlreadyExists=>{ensure!(equal_files(stage,target)?,"目标已有不同内容，原文件已保留。");Ok(())},
        Err(_)=>{
            let mut temp=tempfile::Builder::new().prefix(".weviar-").tempfile_in(target.parent().context("目标缺少父目录。")?)?;
            std::io::copy(&mut File::open(stage)?,temp.as_file_mut())?;temp.as_file_mut().sync_all()?;
            temp.persist_noclobber(target).map_err(|e|e.error)?;Ok(())
        }
    }
}

fn completed_target(reference:&Value,entry:&Value,bytes:u64)->Result<()> {
    use weviar_core::storage::ObjectRef;
    let expected:ObjectRef=serde_json::from_value(reference.clone())?;
    expected.validate()?;
    let current:ObjectRef=serde_json::from_value(entry["object"].clone())?;
    current.validate_owner(&expected.owner)?;
    ensure!(current.root==expected.root && current.grant_version==expected.grant_version
        && current.object_id==expected.object_id
        && expected.version.as_ref().is_none_or(|version|current.version.as_ref()==Some(version)),
        "已完成目标的对象或版本已变化，未覆盖。");
    ensure!(entry["directory"]==false
        && (entry["size"].is_null() || entry["size"].as_u64()==Some(bytes)),
        "已完成目标的类型或长度已变化，未覆盖。");
    Ok(())
}

// The staging and digest files share a task-private key derived from the
// complete ObjectRef (including enrollment, grant and version) and target.
const CHECKPOINT: usize = 8 * 1024 * 1024;
struct StagingWriter {
    file: tokio::fs::File,
    hashes: Option<File>,
    hash: Sha256,
    pending: usize,
}
impl tokio::io::AsyncWrite for StagingWriter {
    fn poll_write(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, data: &[u8])
        -> std::task::Poll<std::io::Result<usize>> {
        let writer = self.get_mut();
        let count = std::task::ready!(std::pin::Pin::new(&mut writer.file).poll_write(cx, data))?;
        if let Some(hashes) = &mut writer.hashes {
            let mut rest = &data[..count];
            while !rest.is_empty() {
                let n = rest.len().min(CHECKPOINT - writer.pending);
                writer.hash.update(&rest[..n]);
                writer.pending += n;
                rest = &rest[n..];
                if writer.pending == CHECKPOINT {
                    hashes.write_all(&writer.hash.finalize_reset())?;
                    writer.pending = 0;
                }
            }
        }
        std::task::Poll::Ready(Ok(count))
    }
    fn poll_flush(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>)
        -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().file).poll_flush(cx)
    }
    fn poll_shutdown(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>)
        -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().file).poll_shutdown(cx)
    }
}

fn staging_writer(stage: &Path, sidecar: &Path, expected: Option<u64>, cancel: &Path) -> Result<(StagingWriter,u64)> {
    use std::io::{Seek,SeekFrom};
    let open = |p: &Path| OpenOptions::new().read(true).write(true).create(true).truncate(false).open(p);
    let mut file = open(stage)?;
    let mut offset = 0;
    let width = CHECKPOINT as u64;
    let hashes = if let Some(size) = expected {
        let mut hashes = open(sidecar)?;
        let available = size.min(file.metadata()?.len());
        let mut digest = [0;32];
        // A crash may have written either file first. Trust only the common
        // verified prefix, never a length or a partial checksum by itself.
        while available - offset >= width && hashes.read_exact(&mut digest).is_ok() {
            ensure!(!cancel.exists(),"复制已请求取消。");
            let mut hash = Sha256::new();
            ensure!(std::io::copy(&mut (&mut file).take(width), &mut hash)? == width,"暂存文件读取不完整。");
            if <[u8;32]>::from(hash.finalize()) != digest { break; }
            offset += width;
        }
        hashes.set_len(offset/width*32)?;
        hashes.seek(SeekFrom::End(0))?;
        Some(hashes)
    } else { None };
    file.set_len(offset)?;
    file.seek(SeekFrom::Start(offset))?;
    Ok((StagingWriter {file:tokio::fs::File::from_std(file), hashes, hash:Sha256::new(), pending:0},offset))
}

fn resume_position<'a>(remote:&'a Value,intent:&str,meta:&Value)->Option<(&'a str,u64,u64)> {
    let stream=&remote["stream_receipt"];
    let previous=remote["resume_request"].as_str()?;
    let offset=stream["bytes_transferred"].as_u64()?;
    let size=meta["size"].as_u64()?;
    (remote["intent_id"]==intent && stream["intent_id"]==intent && stream["request_id"]==previous
        && matches!(stream["state"].as_str(),Some("unknown"|"cancelled"))
        && matches!(remote["state"].as_str(),Some("unknown"|"streaming"))
        && offset>0 && offset<size).then_some((previous,offset,size))
}

struct Worker<'a> {client:native_client::Client,folder:&'a Path,log:&'a File,id:String,bytes:u64,cancel:PathBuf}
impl Worker<'_> {
    fn check(&self)->Result<()> {ensure!(!self.cancel.exists(),"复制已请求取消。");Ok(())}
    fn receipt_path(&self,key:&str)->PathBuf {self.folder.join("files").join(format!("{key}.json"))}
    fn save(&self,key:&str,value:&Value)->Result<()> {super::lifetime::persist(&self.receipt_path(key),value)}
    fn load(&self,key:&str)->Result<Value> {let p=self.receipt_path(key);if p.exists(){crate::node::json_file(&p)}else{Ok(Value::Null)}}
    async fn control(&mut self,id:&str,operation:Value)->Result<Value> {
        self.check()?;
        let request=self.client.control(id,json!({"method":"storage","operation":operation}));
        tokio::pin!(request);
        let mut check=tokio::time::interval(std::time::Duration::from_millis(250));
        loop {tokio::select! {
            result=&mut request=>return result,
            _=check.tick()=>ensure!(!self.cancel.exists(),"复制已请求取消。")
        }}
    }
    async fn verify_completed(&mut self,reference:&Value,bytes:u64)->Result<()> {
        let current=self.control(&rclone::token()?,json!({"method":"storage.stat","reference":reference})).await?;
        completed_target(reference,&current,bytes)
    }
    async fn pull_file(&mut self,entry:&Value,target:&Path)->Result<()> {
        self.check()?;let refvalue=&entry["object"];
        let file_key=key(&json!([refvalue,target]))?;let mut receipt=self.load(&file_key)?;
        if receipt["state"]=="completed" {
            ensure!(file_meta(target)?==receipt["target"],"已完成目标被改动，未覆盖。");self.bytes+=receipt["bytes"].as_u64().unwrap_or(0);return Ok(());
        }
        let stage=self.folder.join("files").join(format!("{file_key}.data"));
        if receipt["state"]!="staged" {
            use weviar_core::rpc::{ErrorCode, ExecutionState, RpcError};
            use tokio::io::AsyncWriteExt;
            let sidecar = stage.with_extension("sha256");
            let caps = &entry["capabilities"];
            let size = entry["size"].as_u64();
            let mut resume = size.filter(|n| *n >= CHECKPOINT as u64 && refvalue["version"].is_string()
                && (caps["seek"] == true || caps["range_read"] == "if_seekable"));
            let bytes = loop {
                self.check()?;
                let (path, hashes, cancel) = (stage.clone(), sidecar.clone(), self.cancel.clone());
                let (mut output, offset) = tokio::task::spawn_blocking(move ||
                    staging_writer(&path,&hashes,resume,&cancel)).await??;
                let req=native_client::data_request(&rclone::token()?,json!({"method":"read","object":refvalue,
                    "offset":offset,"length":size.map(|n|n-offset)}))?;
                let base=self.bytes+offset;let log=self.log;let label=target.to_string_lossy().into_owned();
                let mut progress=|bytes|log_event(log,&label,"文件传输中",base+bytes);
                let data=match self.client.download(req,&mut output,Some(&self.cancel),Some(&mut progress)).await {
                    Err(e) if offset > 0 && e.downcast_ref::<RpcError>().is_some_and(|error|
                        error.code == ErrorCode::UnsupportedCapability && error.execution == ExecutionState::NotStarted) => {
                        resume = None;
                        continue;
                    }
                    other => other?,
                };
                output.flush().await?;
                output.file.sync_all().await?;
                let total = offset.checked_add(data.bytes_transferred).context("传输长度溢出。")?;
                ensure!(size.is_none_or(|n|n==total) && output.file.metadata().await?.len()==total,"来源文件长度发生变化。");
                if resume.is_some() { self.verify_completed(refvalue,total).await?; }
                break total;
            };
            receipt=json!({"state":"staged","object":refvalue,"bytes":bytes,"target_path":target});
            self.save(&file_key,&receipt)?;
        }
        self.check()?;
        publish(&stage,target)?;
        #[cfg(unix)] File::open(target.parent().context("目标缺少父目录。")?)?.sync_all()?;
        receipt["state"]=json!("completed");receipt["target"]=file_meta(target)?;self.save(&file_key,&receipt)?;
        self.bytes+=receipt["bytes"].as_u64().unwrap_or(0);log_event(self.log,target.to_string_lossy().as_ref(),"文件已确认完成",self.bytes)?;
        let _ = fs::remove_file(stage.with_extension("sha256"));
        fs::remove_file(stage)?;Ok(())
    }
    async fn pull_tree(&mut self,root:Value,target:PathBuf,directory:bool)->Result<()> {
        let mut pending=vec![(root,target,directory,0usize)];
        let mut seen=std::collections::HashSet::new();
        while let Some((entry,target,directory,depth))=pending.pop() {
            self.check()?;ensure!(depth<=64,"目录层级超过支持范围。");
            if !directory {self.pull_file(&entry,&target).await?;continue}
            if target.exists(){ensure!(fs::symlink_metadata(&target)?.is_dir(),"目标已有同名文件或链接，未覆盖。");}
            else{fs::create_dir(&target)?;}
            let identity=serde_json::to_string(&entry["object"])?;ensure!(seen.insert(identity),"目录提供方返回循环引用。");
            let mut after=Value::Null;let mut cursors=std::collections::HashSet::new();
            loop {
                let page=self.control(&rclone::token()?,json!({"method":"storage.list","reference":entry["object"],"after":after,"limit":200})).await?;
                for child in page["entries"].as_array().context("提供方未返回目录列表。")? {
                    let name=child["name"].as_str().context("子项名称缺失。")?;child_name(name)?;
                    pending.push((child.clone(),target.join(name),child["directory"].as_bool().context("子项类型缺失。")?,depth+1));
                }
                after=page["next"].clone();if after.is_null(){break}
                ensure!(cursors.insert(after.to_string()),"提供方返回重复目录游标。");
            }
        }Ok(())
    }
    async fn append_file(&mut self, path:&Path, intent:&str, previous:&str, offset:u64, size:u64, meta:&Value) -> Result<Value> {
        use tokio::io::AsyncReadExt;
        let mut file=tokio::fs::File::open(path).await?;
        let mut hash = Sha256::new();
        let mut buffer = vec![0u8;128*1024];
        let mut left=offset;
        while left>0 {
            self.check()?;
            let n=left.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..n]).await?;
            hash.update(&buffer[..n]);
            left-=n as u64;
        }
        ensure!(file_meta(path)?==*meta, "校验期间来源已变化，未续写。");
        let request=native_client::data_request(&rclone::token()?,json!({"method":"resume_write",
            "intent_id":intent,"previous":previous,"offset":offset,"length":size-offset,
            "prefix_sha256":format!("{:x}",hash.finalize())}))?;
        let base=self.bytes+offset;
        let log=self.log;
        let mut progress=|bytes|log_event(log,&path.to_string_lossy(),"正在续写文件",base+bytes);
        let result=self.client.upload(request,Box::new(file),Some(&self.cancel),Some(&mut progress)).await?;
        ensure!(result.state==weviar_core::storage::DataState::Completed && result.error.is_none()
            && result.bytes_transferred==size,"续写结果未确认，请检查原意图回执。");
        ensure!(file_meta(path)?==*meta,"续写期间来源已变化，未确认完成。");
        let done=self.control(&format!("f-{intent}"),json!({"method":"storage.finish","intent_id":intent,"bytes_written":size})).await?;
        ensure!(done["state"]=="completed","提供方没有确认文件完成。");
        Ok(done["object"].clone())
    }
    async fn push_file(&mut self,path:&Path,parent:&Value)->Result<()> {
        self.check()?;let meta=file_meta(path)?;let name=path.file_name().and_then(|v|v.to_str()).context("来源文件名无效。")?;child_name(name)?;
        let file_key=key(&json!([path,parent]))?;let mut saved=self.load(&file_key)?;
        if !saved.is_null(){ensure!(saved["source"]==meta,"恢复时来源已变化，请新建复制任务。");}
        if saved["state"]=="completed"{
            self.verify_completed(&saved["object"],meta["size"].as_u64().unwrap()).await?;
            self.bytes+=meta["size"].as_u64().unwrap();return Ok(())
        }
        let mut attempt=saved["attempt"].as_u64().unwrap_or(0);
        if let Some(intent)=saved["intent_id"].as_str().map(str::to_owned) {
            let remote=self.control(&rclone::token()?,json!({"method":"storage.receipt","intent_id":intent})).await?;
            if remote["state"]=="completed" {
                self.verify_completed(&remote["object"],meta["size"].as_u64().unwrap()).await?;
                saved["state"]=json!("completed");saved["object"]=remote["object"].clone();self.save(&file_key,&saved)?;self.bytes+=meta["size"].as_u64().unwrap_or(0);return Ok(());
            }
            if remote["stream_receipt"]["state"]=="completed" {
                ensure!(remote["stream_receipt"]["bytes_transferred"]==meta["size"],"上次写入流长度与来源不符，未确认完成。");
                let done=self.control(&rclone::token()?,json!({"method":"storage.finish","intent_id":intent,"bytes_written":remote["stream_receipt"]["bytes_transferred"]})).await?;
                ensure!(done["state"]=="completed","提供方没有确认文件完成。");
                saved["state"]=json!("completed");saved["object"]=done["object"].clone();self.save(&file_key,&saved)?;self.bytes+=meta["size"].as_u64().unwrap_or(0);return Ok(());
            }
            if let Some((previous,offset,size))=resume_position(&remote,&intent,&meta) {
                saved["object"]=self.append_file(path,&intent,previous,offset,size,&meta).await?;
                saved["state"]=json!("completed");
                self.save(&file_key,&saved)?;
                self.bytes+=size;
                return Ok(());
            }
            let aborted=self.control(&rclone::token()?,json!({"method":"storage.abort","intent_id":intent})).await?;
            ensure!(aborted["state"]=="aborted","上次写入尚未确认停止，不能重传。");attempt+=1;
        }
        let intent=format!("{}-{}-{attempt}",self.id,&file_key[..16]);
        saved=json!({"source":meta,"intent_id":intent,"attempt":attempt,"state":"creating"});
        self.save(&file_key,&saved)?;
        let created=self.control(&format!("b-{intent}"),json!({"method":"storage.begin_write","parent":parent,
            "name":name,"size":meta["size"],"intent_id":intent,"mime_type":"application/octet-stream"})).await?;
        if created["state"]!="completed" {
            ensure!(created["state"]=="ready","目标创建状态未知，先查询原文件意图。");
            let file=tokio::fs::File::open(path).await?;
            let request=native_client::data_request(&format!("w-{intent}"),json!({"method":"write","intent_id":intent,"offset":0,"length":meta["size"]}))?;
            let base=self.bytes;let log=self.log;let label=path.to_string_lossy().into_owned();
            let mut progress=|bytes|log_event(log,&label,"文件传输中",base+bytes);
            let result=self.client.upload(request,Box::new(file),Some(&self.cancel),Some(&mut progress)).await?;
            ensure!(result.state==weviar_core::storage::DataState::Completed && result.error.is_none(),"写入结果尚未确认完成，请查询原意图回执。");
            ensure!(result.bytes_transferred==meta["size"].as_u64().unwrap(),"文件传输长度不匹配。");
            ensure!(file_meta(path)?==meta,"传输期间来源已变化，未确认完成。");
            let done=self.control(&format!("f-{intent}"),json!({"method":"storage.finish","intent_id":intent,"bytes_written":result.bytes_transferred})).await?;
            ensure!(done["state"]=="completed","提供方没有确认文件完成。");
            saved["object"]=done["object"].clone();
        }else{
            self.verify_completed(&created["object"],meta["size"].as_u64().unwrap()).await?;
            saved["object"]=created["object"].clone();
        }
        saved["state"]=json!("completed");self.save(&file_key,&saved)?;
        self.bytes+=meta["size"].as_u64().unwrap_or(0);log_event(self.log,path.to_string_lossy().as_ref(),"文件已确认完成",self.bytes)?;Ok(())
    }
    async fn push_tree(&mut self,path:PathBuf,parent:Value,directory:bool)->Result<()> {
        let mut pending=vec![(path,parent,directory,0usize)];
        while let Some((path,parent,directory,depth))=pending.pop() {
            self.check()?;ensure!(depth<=64,"目录层级超过支持范围。");
            if !directory{self.push_file(&path,&parent).await?;continue}
            let name=path.file_name().and_then(|v|v.to_str()).context("来源目录名无效。")?;child_name(name)?;
            let id=format!("d-{}-{}",&self.id,&key(&json!([&path,&parent]))?[..16]);
            let made=self.control(&id,json!({"method":"storage.mkdir","parent":parent,"name":name})).await?;
            ensure!(made["object"].is_object(),"提供方未返回已创建目录。");
            for child in fs::read_dir(path)? {
                let child=child?;let info=child.file_type()?;
                ensure!(!info.is_symlink()&&(info.is_dir()||info.is_file()),"原生复制不跟随链接或特殊文件。");
                pending.push((child.path(),made["object"].clone(),info.is_dir(),depth+1));
            }
        }Ok(())
    }
}
// A completed download is a private snapshot. Its identity survives a
// phone disconnect; a missing or modified entry cannot be silently pushed.
fn stage_stamp(root:&Path, cancel:&Path)->Result<String> {
    let mut digest=Sha256::new();
    let mut paths=vec![root.to_owned()];
    while let Some(path)=paths.pop() {
        ensure!(!cancel.exists(),"复制已取消。");
        let meta=fs::symlink_metadata(&path)?;
        ensure!(meta.is_dir() || meta.is_file(),"云盘暂存中存在链接或特殊文件。");
        let relative=path.strip_prefix(root)?.to_str().context("云盘路径编码无效。")?;
        digest.update(serde_json::to_vec(&json!([relative,meta.is_dir(),rclone::stamp(&path)?]))?);
        if meta.is_dir(){
            let start=paths.len();
            for entry in fs::read_dir(path)? {paths.push(entry?.path());}
            paths[start..].sort_unstable();
        }
    }
    Ok(format!("{:x}",digest.finalize()))
}

fn prepare_cloud(plan:&Value, folder:&Path, destination:&Path, log:&File)->Result<&'static str> {
    let cancel=folder.join("cancel");
    if !plan["saved_stage"].is_null() {
        ensure!(plan["saved_stage"]["source"]==plan["source_stat"] &&
            plan["saved_stage"]["stamp"]==stage_stamp(destination,&cancel)?,
            "已下载的云盘暂存已变化，请新建复制任务。");
        return Ok("complete");
    }
    let exe=PathBuf::from(plan["rclone"].as_str().context("缺少云盘程序。")?);
    let flags=plan["cloud_flags"].as_array().context("云盘约束缺失。")?;
    let directory=plan["directory"]==true;
    let mut args=copy::flags(directory);
    // Keep --immutable, but do not force a rewrite of files already
    // materialized before a partial directory download failed.
    for arg in &mut args { if *arg=="--ignore-times" {*arg="--ignore-times=false";} }
    args.extend(flags.iter().filter_map(Value::as_str));
    // An interrupted staging tree can contain obsolete objects or rclone
    // temporary files. Reconcile only this job's private download directory.
    let operation=if !directory {"copyto"} else if destination.try_exists()? {
        let stage=folder.join("cloud-source");
        ensure!(destination.parent()==Some(stage.as_path()) && fs::symlink_metadata(&stage)?.is_dir()
            && fs::symlink_metadata(destination)?.is_dir(),"云盘暂存目录无效。");
        "sync"
    } else {"copy"};
    let command=rclone::cli(&exe,operation,
        &[plan["argument"].as_str().context("缺少云盘来源。")?,destination.to_str().context("暂存路径无效。")?],&args);
    let mut stream=log;
    writeln!(stream,"\n{}",json!({"weviaCloudAttempt":plan["attempt"]}))?;
    stream.sync_data()?;
    let phase=super::transfer::run(&[command],folder,log,None)?;
    if phase!="complete" {return Ok(phase);}
    if directory {crate::node::private_directory(destination)?;}
    else if let Some(expected)=plan["source_stat"]["size"].as_u64() {
        ensure!(fs::symlink_metadata(destination)?.len()==expected,"云盘暂存长度与来源不符。");
    }
    let stamp=stage_stamp(destination,&cancel)?;
    super::lifetime::persist(&folder.join("cloud-ready.json"),
        &json!({"source":plan["source_stat"],"stamp":stamp}))?;
    Ok("complete")
}

pub(super) fn run(plan:&Value,folder:&Path,log:&File)->Result<&'static str> {
    let state=PathBuf::from(plan["state"].as_str().context("缺少任务状态目录。")?);
    let target:MemberRef=serde_json::from_value(plan["member"].clone())?;
    let cancel=folder.join("cancel");if cancel.exists(){return Ok("cancelled")}
    crate::node::private_directory(&folder.join("files"))?;
    let mut source=PathBuf::from(plan["local"].as_str().context("缺少桌面存储位置。")?);
    if plan["rclone"].is_string() {
        let stage=folder.join("cloud-source");crate::node::private_directory(&stage)?;
        let destination=stage.join(plan["name"].as_str().context("来源名称缺失。")?);
        let phase=prepare_cloud(plan,folder,&destination,log)?;
        if phase!="complete"{return Ok(phase)}
        source=destination;
    }
    let mut worker=Worker {client:native_client::Client::new(&state,target)?,folder,log,
        id:plan["request_id"].as_str().context("缺少原请求ID。")?.into(),bytes:0,cancel};
    native_client::executor()?.block_on(async {
        let result=if plan["direction"]=="pull" {
            let root=worker.control(&rclone::token()?,json!({"method":"storage.stat","reference":plan["object"]})).await?;
            worker.pull_tree(root,source.join(plan["name"].as_str().context("缺少来源名称。")?),plan["directory"]==true).await
        }else{worker.push_tree(source,plan["object"].clone(),plan["directory"]==true).await};
        worker.client.close_control().await;result
    })?;
    Ok("complete")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires WEVIA_TEST_NODE_BINARY and WEVIA_TEST_PAIRED_RCLONE"]
    fn staged_cloud_resume_with_local_rclone() -> Result<()> {
        let exe=std::env::var("WEVIA_TEST_PAIRED_RCLONE")?;
        for directory in [false,true] {
            let tmp=tempfile::tempdir()?;
            let folder=tmp.path();
            let log=fs::OpenOptions::new().create(true).append(true).open(folder.join("transfer.log"))?;
            let source=folder.join("input");
            fs::create_dir(folder.join("cloud-source"))?;
            let destination=folder.join("cloud-source/output");
            let config=folder.join("rclone.conf");
            fs::write(&config,"[fixture]\ntype = local\n")?;
            if directory {fs::create_dir(&source)?;} else {fs::write(&source,b"abcd")?;}
            let mut plan=json!({"source_stat":{"name":"input","size":4},"directory":directory,
                "argument":format!("fixture:{}",source.display()),"rclone":exe,
                "cloud_flags":[format!("--config={}",config.display())],"attempt":1});
            assert_eq!(prepare_cloud(&plan,folder,&destination,&log)?,"complete");
            if directory {assert!(destination.is_dir());} else {assert_eq!(fs::read(&destination)?,b"abcd");}
            // Simulate interruption before the ready marker was committed.
            fs::remove_file(folder.join("cloud-ready.json"))?;
            if directory {
                fs::write(destination.join("obsolete"),b"do not deliver")?;
                fs::write(source.join("current"),b"abcd")?;
                assert!(prepare_cloud(&plan,folder,&source,&log).is_err());
            }
            plan["attempt"]=json!(2);
            assert_eq!(prepare_cloud(&plan,folder,&destination,&log)?,"complete");
            if directory {
                assert!(!destination.join("obsolete").exists());
                assert_eq!(fs::read(destination.join("current"))?,b"abcd");
            }
            plan["saved_stage"]=crate::node::json_file(&folder.join("cloud-ready.json"))?;
            plan["rclone"]=Value::Null;
            assert_eq!(prepare_cloud(&plan,folder,&destination,&log)?,"complete");
        }
        Ok(())
    }

    #[test]
    fn staged_cloud_retry_reuses_snapshot_without_starting_rclone() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let folder=tmp.path();
        let destination=folder.join("tree");
        fs::create_dir(&destination)?;
        let log=File::create(folder.join("transfer.log"))?;
        for file in [None,Some("a")] {
            if let Some(name)=file {fs::write(destination.join(name),b"data")?;}
            let stamp=stage_stamp(&destination,&folder.join("cancel"))?;
            let mut plan=json!({"saved_stage":{"source":{"name":"tree"},"stamp":stamp},
                "source_stat":{"name":"tree"}});
            assert_eq!(prepare_cloud(&plan,folder,&destination,&log)?,"complete");
            plan["source_stat"]["name"]=json!("other");
            assert!(prepare_cloud(&plan,folder,&destination,&log).is_err());
            plan["source_stat"]["name"]=json!("tree");
            fs::write(destination.join("b"),b"untracked")?;
            assert!(prepare_cloud(&plan,folder,&destination,&log).is_err());
            fs::remove_file(destination.join("b"))?;
        }
        let original=destination.join("a");
        let replacement=folder.join("replacement");
        let stamp=stage_stamp(&original,&folder.join("cancel"))?;
        fs::write(&replacement,b"diff")?;
        File::options().write(true).open(&replacement)?.set_modified(fs::metadata(&original)?.modified()?)?;
        fs::rename(&replacement,&original)?;
        assert_ne!(stamp,stage_stamp(&original,&folder.join("cancel"))?);
        Ok(())
    }

    #[test]
    fn late_cancel_cannot_stop_a_freshly_published_native_attempt() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let rt=Runtime::new(PathBuf::new(),temp.path().join("state"));
        let host=ReservationHost {stat:Value::Null};
        let id="d".repeat(32);
        let folder=rt.folder().join(&id);
        fs::create_dir_all(&folder)?;
        let old=1.0;
        let mut row=json!({"id":id,"mode":"native","phase":"running","attempt":2,
            "lifetime_version":1,"created":old,"attempt_started":old});
        publish_attempt(&folder,&mut row)?;
        let current=rt.task_record(&id)?.unwrap();
        assert_eq!(current["phase"],"running");
        assert_eq!(current["created"],old);
        assert!(current["attempt_started"].as_f64().unwrap()>old);
        let mut request=json!({"action":"storage-cancel","job":id,"task_scope":"local","attempt":1});
        assert!(rt.operate(&host,&request).is_err());
        let cancel=folder.join("cancel");
        assert!(!cancel.exists());
        request["attempt"]=json!(2);
        assert_eq!(rt.operate(&host,&request)?["accepted"],true);
        assert!(cancel.exists());
        fs::remove_file(&cancel)?;
        request.as_object_mut().unwrap().remove("attempt");
        assert_eq!(rt.operate(&host,&request)?["accepted"],true);
        assert!(cancel.exists());
        Ok(())
    }

    #[test]
    fn discard_only_removes_the_selected_inactive_private_checkpoint() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let rt=Runtime::new(PathBuf::new(),temp.path().join("state"));
        let id="c".repeat(32);
        let folder=rt.folder().join(&id);
        let target=temp.path().join("published");
        fs::write(&target,b"keep")?;
        for name in ["files","cloud-source"] {
            fs::create_dir_all(folder.join(name))?;
            fs::write(folder.join(name).join("chunk"),b"private")?;
        }
        let row=json!({"id":id,"mode":"native","phase":"cancelled","attempt":2,"target":target});
        super::super::lifetime::persist(&folder.join("job.json"),&row)?;
        let mut req=json!({"job":id,"attempt":1,"task_scope":"local"});
        assert!(discard(&rt,&req).is_err());
        req["attempt"]=json!(2);
        let worker=File::create(folder.join("worker.lock"))?;
        worker.lock()?;
        assert!(discard(&rt,&req).is_err());
        drop(worker);
        assert!(resumable(&rt.task_record(&id)?.unwrap()));
        assert!(folder.join("files/chunk").exists());
        discard(&rt,&req)?;
        assert!(!folder.join("files").exists() && !folder.join("cloud-source").exists());
        assert_eq!(fs::read(target)?,b"keep");
        let row=rt.task_record(&id)?.unwrap();
        assert!(!resumable(&row));
        rt.remove_history(&[row])?;
        assert!(!resumable(&rt.task_record(&id)?.unwrap()));
        discard(&rt,&req)?;
        Ok(())
    }

    #[test]
    fn resumed_download_checks_every_block_and_discards_an_unconfirmed_tail() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let path=tmp.path().join("file.data");
        let hashes=path.with_extension("sha256");
        let cancel=tmp.path().join("cancel");
        let total=CHECKPOINT as u64*3;
        native_client::executor()?.block_on(async {
            use tokio::io::AsyncWriteExt;
            let (mut out,offset)=staging_writer(&path,&hashes,Some(total),&cancel)?;
            assert_eq!(offset,0);
            out.write_all(&vec![7;CHECKPOINT*2+3]).await?;
            out.flush().await?;
            drop(out);
            assert_eq!(staging_writer(&path,&hashes,Some(total),&cancel)?.1,total/3*2);
            assert_eq!(fs::metadata(&path)?.len(),total/3*2);
            let mut file=OpenOptions::new().write(true).open(&path)?;
            std::io::Seek::seek(&mut file,std::io::SeekFrom::Start(CHECKPOINT as u64+1))?;
            file.write_all(&[0])?;
            assert_eq!(staging_writer(&path,&hashes,Some(total),&cancel)?.1,total/3);
            assert_eq!(staging_writer(&path,&hashes,None,&cancel)?.1,0);
            Ok(())
        })
    }
    #[test]
    fn publish_preserves_different_targets_and_recovers_identical_commit() -> Result<()> {
        let folder=tempfile::tempdir()?;let stage=folder.path().join("stage");let target=folder.path().join("target");
        fs::write(&stage,b"new")?;fs::write(&target,b"old")?;
        assert!(publish(&stage,&target).is_err());assert_eq!(fs::read(&target)?,b"old");
        fs::remove_file(&target)?;publish(&stage,&target)?;publish(&stage,&target)?;
        assert_eq!(fs::read(&target)?,b"new");Ok(())
    }
    #[test]
    fn append_requires_a_matching_settled_prefix_and_provider_opt_in() {
        let meta=json!({"size":100});
        let mut remote=json!({"intent_id":"file","state":"streaming","resume_request":"x",
            "stream_receipt":{"intent_id":"file","request_id":"x","state":"unknown","bytes_transferred":55}});
        assert_eq!(resume_position(&remote,"file",&meta),Some(("x",55,100)));
        assert!(resume_position(&remote,"other",&meta).is_none());
        remote["resume_request"]=Value::Null;
        assert!(resume_position(&remote,"file",&meta).is_none());
        remote["resume_request"]=json!("x");
        remote["stream_receipt"]["bytes_transferred"]=Value::Null;
        assert!(resume_position(&remote,"file",&meta).is_none());
    }
    #[test]
    fn resume_identity_excludes_only_resume_flag() {
        let mut request=json!({"source":{"source":"local","path":"/a"},"destination":{"object":{"object_id":"x"}},"directory":false,"resume":false});
        let before=fingerprint(&request);request["resume"]=json!(true);assert_eq!(before,fingerprint(&request));
        request["source"]["path"]=json!("/b");assert_ne!(before,fingerprint(&request));
    }

    #[test]
    fn resumed_upload_requires_the_same_completed_target() {
        let reference=json!({"owner":{"endpoint":"a".repeat(64),"member":"b".repeat(64),"incarnation":"c".repeat(32)},
            "root":"documents","grant_version":1,"object_id":"original","version":"original-version"});
        let entry=json!({"object":reference,"directory":false,"size":7});
        assert!(completed_target(&reference,&entry,7).is_ok());
        for changed in [
            json!({"object":reference,"directory":false,"size":8}),
            json!({"object":reference,"directory":true,"size":7}),
            json!({"directory":false,"size":7}),
        ] { assert!(completed_target(&reference,&changed,7).is_err()); }
        for field in ["object_id","version","root"] {
            let mut changed=entry.clone();changed["object"][field]=json!("replaced");
            assert!(completed_target(&reference,&changed,7).is_err());
        }
        let mut changed=entry;
        changed["object"]["grant_version"]=json!(2);
        assert!(completed_target(&reference,&changed,7).is_err());
    }

    #[test]
    fn copy_admission_reads_owner_before_host_lock() -> Result<()> {
        struct LockedHost { admission: std::sync::Mutex<()>, endpoint: String }
        impl Host for LockedHost {
            fn native_control(&self,_:&str,_:&str,_:&str,_:Value)->Result<Value> {
                Ok(json!({"directory":true}))
            }
            fn device(&self)->Value {
                let _guard=self.admission.try_lock()
                    .expect("device lookup re-entered copy admission");
                json!({"endpoint":self.endpoint})
            }
            fn peers(&self)->Result<Vec<super::super::runtime::Peer>> {Ok(vec![])}
            fn ssh(&self,_:&str,_:&str)->Result<Vec<String>> {unreachable!("no transport in admission test")}
            fn mkdir_on_peer(&self,_:&str,_:&str,_:&str,_:&str)->Result<()> {unreachable!("no transport in admission test")}
            fn authorize_copy(&self,_:&[(String,String)],start:impl FnOnce()->Result<Value>)->Result<Value> {
                let _guard=self.admission.lock().unwrap();
                start()
            }
        }
        let temp=tempfile::tempdir()?;
        let source=temp.path().join("source.bin");fs::write(&source,b"fixture")?;
        let target=MemberRef {endpoint:"a".repeat(64),member:"b".repeat(64),incarnation:"c".repeat(32)};
        let host=LockedHost {admission:std::sync::Mutex::new(()),endpoint:"d".repeat(64)};
        // No install directory: persist admission, then fail before spawning a worker.
        let rt=Runtime::new(PathBuf::new(),temp.path().join("state"));
        let id="1234567890abcdef1234567890abcdef";
        let request=json!({"request_id":id,"directory":false,
            "source":{"source":"local","path":source},
            "destination":{"source":format!("peer/{}",target.endpoint),"connection":"fixture",
                "object":{"owner":target,"root":"inbox","grant_version":1,"object_id":"root"}}});
        let denied=ReservationHost {stat:json!({"directory":true,"capabilities":{"copy_destination":false}})};
        let err=start(&rt,&denied,&request,None,Some(target.clone())).unwrap_err();
        let cause=err.downcast_ref::<weviar_core::rpc::RpcError>().unwrap();
        assert_eq!(cause.code,weviar_core::rpc::ErrorCode::PermissionDenied);
        assert_eq!(cause.execution,weviar_core::rpc::ExecutionState::NotStarted);
        assert!(!rt.folder().join(id).join("job.json").exists());
        let launch=start(&rt,&host,&request,None,Some(target)).unwrap_err();
        assert!(!launch.is::<weviar_core::rpc::RpcError>());
        let row:Value=serde_json::from_slice(&fs::read(rt.folder().join(id).join("job.json"))?)?;
        assert_eq!(row["owner_device"],host.endpoint);
        assert_eq!(row["phase"],"error");
        Ok(())
    }

    struct ReservationHost { stat:Value }
    impl Host for ReservationHost {
        fn native_control(&self,_:&str,_:&str,_:&str,_:Value)->Result<Value> {Ok(self.stat.clone())}
        fn device(&self)->Value {json!({"endpoint":"d".repeat(64)})}
        fn peers(&self)->Result<Vec<super::super::runtime::Peer>> {Ok(vec![])}
        fn ssh(&self,_:&str,_:&str)->Result<Vec<String>> {unreachable!("native admission does not use SSH")}
        fn mkdir_on_peer(&self,_:&str,_:&str,_:&str,_:&str)->Result<()> {unreachable!("native admission does not use SSH")}
        fn authorize_copy(&self,_:&[(String,String)],start:impl FnOnce()->Result<Value>)->Result<Value> {start()}
    }
    fn reserved_local_path(state:&Path,path:&Path,write:bool)->Result<PathBuf> {
        use base64::{Engine,engine::general_purpose::STANDARD};
        use weviar_core::{identity::{Profile,SigningIdentity,SshAccess},ledger::Proof};
        let signer=SigningIdentity::generate()?;
        let mut key=Vec::new();
        for field in [b"ssh-ed25519".as_slice(),&[1;32]] {
            key.extend_from_slice(&(field.len() as u32).to_be_bytes());key.extend_from_slice(field);
        }
        let key=format!("ssh-ed25519 {}",STANDARD.encode(key));
        let profile=Profile {endpoint:"d".repeat(64),member:signer.member(),incarnation:"a".repeat(32),
            name:"reservation fixture".into(),ssh_access:Some(SshAccess {user:"fixture".into(),
                public_key:key.clone(),host_keys:vec![key],control_port:49101}),native_access:None};
        let owner=super::super::reservation::MemberRef::from(&profile);
        let mesh=state.join("mesh");crate::node::private_directory(&mesh)?;
        super::super::lifetime::persist(&mesh.join("ledger.json"),&serde_json::to_value(Proof::create(profile,&signer)?)?)?;
        let _table=super::super::reservation::Table::open(state)?;
        let id="e".repeat(32);
        let folder=state.join("storage-reservations").join(&id);
        crate::node::private_directory(&folder)?;
        let claim=super::super::reservation::Claim::new(path,write)?;
        // The owner retains a valid grant even without an executing local job.
        let receipt=folder.join("grant.json");
        super::super::lifetime::persist(&receipt,&json!({
            "id":id,"request_id":"b".repeat(32),"executor":owner,"owner":owner,
            "claims":[claim],"created":now(),"phase":"reserved"}))?;
        Ok(receipt)
    }
    fn reserved_native_location(member:&MemberRef)->Value {
        json!({"source":format!("peer/{}",member.endpoint),"connection":"fixture",
            "object":{"owner":member,"root":"inbox","grant_version":1,"object_id":"root"}})
    }

    #[test]
    fn native_pull_admission_rejects_reserved_local_target() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let destination=temp.path().join("destination");fs::create_dir(&destination)?;
        let target=destination.join("source.bin");fs::write(&target,b"reserved")?;
        let rt=Runtime::new(PathBuf::new(),temp.path().join("state"));
        let reserved=reserved_local_path(&rt.state,&target,true)?;
        let member=MemberRef {endpoint:"a".repeat(64),member:"b".repeat(64),incarnation:"c".repeat(32)};
        let host=ReservationHost {stat:json!({"name":"source.bin","directory":false,"size":7})};
        let id="1234567890abcdef1234567890abcdef";
        let request=json!({"request_id":id,"directory":false,
            "source":reserved_native_location(&member),"destination":{"source":"local","path":destination}});
        let refusal=start(&rt,&host,&request,Some(member),None).unwrap_err();
        assert_eq!(refusal.downcast_ref::<weviar_core::rpc::RpcError>().unwrap().execution,
            weviar_core::rpc::ExecutionState::NotStarted);
        let error=refusal.to_string();
        assert!(error.contains("路径与其他织域传输占用重叠"),"{error}");
        assert!(!rt.folder().join(id).join("job.json").exists());
        assert!(reserved.is_file());
        assert_eq!(fs::read(&target)?,b"reserved");
        Ok(())
    }

    #[test]
    fn native_push_admission_allows_shared_reads_and_separate_writes() -> Result<()> {
        for shared_read in [true,false] {
            let temp=tempfile::tempdir()?;
            let source=temp.path().join("source.bin");fs::write(&source,b"fixture")?;
            let separate=temp.path().join("separate.bin");fs::write(&separate,b"other")?;
            // No install directory: admitted requests persist, then stop before spawning.
            let rt=Runtime::new(PathBuf::new(),temp.path().join("state"));
            let reserved=reserved_local_path(&rt.state,if shared_read{&source}else{&separate},!shared_read)?;
            let member=MemberRef {endpoint:"a".repeat(64),member:"b".repeat(64),incarnation:"c".repeat(32)};
            let host=ReservationHost {stat:json!({"directory":true})};
            let id="1234567890abcdef1234567890abcdef";
            let request=json!({"request_id":id,"directory":false,
                "source":{"source":"local","path":source},"destination":reserved_native_location(&member)});
            let error=start(&rt,&host,&request,None,Some(member)).unwrap_err().to_string();
            assert!(error.contains("安装目录无效"),"{error}");
            let row:Value=serde_json::from_slice(&fs::read(rt.folder().join(id).join("job.json"))?)?;
            assert_eq!(row["phase"],"error");
            assert!(reserved.is_file());
            assert_eq!(row["source_identity"],json!(["physical:local",copy::canonical(&source)?]));
        }
        Ok(())
    }

    // Opt-in emulator acceptance entry point. The fixture supplies an existing
    // admitted identity and isolated state; no identities or paths are baked in.
    #[test]
    #[ignore = "requires the Android emulator fixture and built wevia worker"]
    fn android_executor_fixture() -> Result<()> {
        use super::super::runtime::Peer;
        struct FixtureHost { state:PathBuf, target:MemberRef, connection:String, local:MemberRef }
        impl Host for FixtureHost {
            fn native_member(&self,id:&str,connection:&str)->Result<Option<MemberRef>> {
                ensure!(id==self.target.endpoint && connection==self.connection,"fixture connection changed");
                native_client::Client::new(&self.state,self.target.clone())?;
                Ok(Some(self.target.clone()))
            }
            fn native_control(&self,id:&str,connection:&str,request_id:&str,operation:Value)->Result<Value> {
                let member=self.native_member(id,connection)?.context("native member missing")?;
                native_client::request(&self.state,member,request_id,operation)
            }
            fn native_read(&self,id:&str,connection:&str,object:&Value,length:u64)->Result<Vec<u8>> {
                let member=self.native_member(id,connection)?.context("native member missing")?;
                native_peer::read_bytes(&self.state,member,object,length)
            }
            fn device(&self)->Value {json!({"endpoint":self.local.endpoint,"name":"A3 executor fixture","platform":std::env::consts::OS})}
            fn peers(&self)->Result<Vec<Peer>> {
                Ok(vec![Peer{endpoint:self.target.endpoint.clone(),name:"Android fixture".into(),
                    platform:"android".into(),status:"online".into(),connection:self.connection.clone(),can_transfer:true,native_helper:false,
                    mesh_member:Some(self.target.member.clone()),mesh_incarnation:Some(self.target.incarnation.clone())}])
            }
            fn ssh(&self,_:&str,_:&str)->Result<Vec<String>> {anyhow::bail!("native fixture does not use SSH")}
            fn mkdir_on_peer(&self,_:&str,_:&str,_:&str,_:&str)->Result<()> {anyhow::bail!("native fixture does not use SSH")}
            fn authorize_copy(&self,bindings:&[(String,String)],start:impl FnOnce()->Result<Value>)->Result<Value> {
                for (id,connection) in bindings {self.native_member(id,connection)?;}
                start()
            }
        }
        let config=PathBuf::from(std::env::var_os("WEVIAR_ANDROID_EXECUTOR_FIXTURE").context("fixture path required")?);
        let value:Value=serde_json::from_reader(File::open(&config)?)?;
        let state=PathBuf::from(value["state"].as_str().context("state required")?);
        let app=PathBuf::from(value["app"].as_str().context("app required")?);
        let local=MemberRef::from(&crate::node::mesh::current_profile(&state)?.context("admitted local profile required")?);
        let host=FixtureHost{state:state.clone(),target:serde_json::from_value(value["target"].clone())?,
            connection:value["connection"].as_str().context("connection required")?.into(),local};
        let runtime=Runtime::new(app,state);
        let result=if value["operation"].is_object() {
            host.native_control(&host.target.endpoint,&host.connection,
                value["request_id"].as_str().context("request ID required")?,value["operation"].clone())
        } else {runtime.operate(&host,&value["request"])};
        let output=config.with_extension("result.json");
        match result {
            Ok(result)=>{super::super::lifetime::persist(&output,&json!({"ok":true,"result":result}))?;Ok(())}
            Err(error)=>{super::super::lifetime::persist(&output,&json!({"ok":false,"error":format!("{error:#}")}))?;Err(error)}
        }
    }

}
