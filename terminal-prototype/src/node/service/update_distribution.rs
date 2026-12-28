//! Provider-owned update delivery. Control messages contain only metadata;
 //! ZIP bytes use the authenticated SFTP subsystem and a receiver-created
 //! scratch location. No storage-copy job or cloud accounting is involved.
use super::*;
use crate::agent::transport::ChildGroup;
use crate::storage::{rclone,reservation::MemberRef};
use crate::node::update::staged::{self,Request};
use std::collections::HashMap;
use std::io::{Read,Seek};
use std::process::{Command,Stdio};

#[derive(Default)]
pub(super) struct Jobs{
    active:Mutex<HashMap<String,MemberRef>>,
    reaped:Mutex<Option<Instant>>,
}
impl Jobs{
    pub(super) fn busy(&self)->bool{!self.active.lock().unwrap().is_empty()}
    pub(super) fn reap(&self,state:&Path){
        let mut last=self.reaped.lock().unwrap();
        if last.is_some_and(|t|t.elapsed()<Duration::from_secs(60)){return;}
        *last=Some(Instant::now());
        drop(last);
        let _=staged::reap(state);
    }
}
fn folder(state:&Path)->PathBuf{state.join("updates/distributions")}
fn record_path(state:&Path,id:&str)->Result<PathBuf>{
    ensure!(staged::valid_id(id),"更新分发任务编号无效。");
    Ok(folder(state).join(format!("{id}.json")))
}
fn phase_active(phase:&Value)->bool{
    matches!(phase.as_str(),Some("queued"|"downloading"|"transferring"|"verifying"|"installing"))
}
fn record(state:&Path,row:&Value)->Result<()>{
    let path=record_path(state,str_field(row,"request_id")?)?;
    crate::node::replace_json(&path, row)?.sync_all()?;
    Ok(())
}
fn member(state:&Path,id:&str)->Result<MemberRef>{
    mesh::active(state)?.iter().find(|p|p.endpoint==id).map(MemberRef::from).context("目标不是当前织域成员。")
}
fn supports(row:&Value,cap:&str)->bool{
    row["capabilities"].as_array().is_some_and(|caps|caps.iter().any(|c|c==cap))
}

// Match the lifetime of a prepared receiver slot. Shorter deadlines are
// measured from the most recent *byte advance*, never from a log heartbeat.
const UPLOAD_IDLE: Duration = Duration::from_secs(180);
const MAX_ATTEMPTS: u32 = 3;

struct Progress {
    last: Instant,
    bytes: u64,
    offset: u64,
}

impl Progress {
    fn new(now: Instant) -> Self { Self {last:now,bytes:0,offset:0} }

    fn stalled(&self, now: Instant, idle: Duration) -> bool {
        now.duration_since(self.last) >= idle
    }

    fn read(&mut self, log: &mut fs::File, now: Instant) -> Result<bool> {
        let delta=crate::storage::traffic::scan(log,self.offset,Some(self.bytes),0.,0.,false)?;
        self.offset=delta.offset;
        if let Some(bytes)=delta.count.filter(|n| *n>self.bytes) {
            self.bytes=bytes;
            self.last=now;
            return Ok(true);
        }
        Ok(false)
    }
}

#[derive(Debug)]
struct InterruptedUpload(String);
impl std::fmt::Display for InterruptedUpload {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result { f.write_str(&self.0) }
}
impl std::error::Error for InterruptedUpload {}

impl Node{
    // Entry from the access panel/MCP. Bind the selected recipient and an
    // optional distinct provider to their current controller-side pairings.
    pub(super) fn distribute_request(&self,v:&Value)->Result<Value>{
        let id=str_field(v,"endpoint")?;
        let local=MemberRef::local(&self.state)?;
        let recipient=if id=="local"||id==local.device{
            ensure!(v["connection"].is_null(),"本机安装不应提供远端连接代次。");
            local.clone()
        }else{
            let recipient=member(&self.state,id)?;
            let (generation,peer)=self.peers.pairing(id)?;
            ensure!(v["connection"]==generation&&peer["ssh_user"]==recipient.account,"目标连接已变化，请重新选择。");
            ensure!(self.dispatch_cap(id,"node.update-staged.v1"),"目标节点不支持代下载，请使用原在线更新或首次手动升级。");
            recipient
        };
        let request_id=match v.get("request_id").filter(|v|!v.is_null()){
            Some(v)=>v.as_str().filter(|s|staged::valid_id(s)).context("更新分发任务编号无效。")?.to_owned(),
            None=>rclone::token()?,
        };
        let version=str_field(v,"version")?;
        update::version_key(version)?;
        let provider=v["provider"].as_str().unwrap_or("local");
        let params=json!({"recipient":recipient,"version":version,"request_id":request_id});
        if provider=="local"||provider==local.device{
            self.distribute_submit(&params)
        }else{
            let provider=member(&self.state,provider)?;
            ensure!(provider!=recipient,"提供节点不能同时是远端安装目标。");
            let (generation,peer)=self.peers.pairing(&provider.device)?;
            ensure!(v["provider_connection"]==generation&&peer["ssh_user"]==provider.account,"安装包提供节点连接已变化。");
            ensure!(self.dispatch_cap(&provider.device,"node.update-provider.v1"),"提供节点尚不支持安装包分发。");
            manage::invoke(self,&provider.device,"update-provider-submit",&params,&json!(generation))
        }
    }

    pub(super) fn distribute_submit(&self,p:&Value)->Result<Value>{
        let recipient:MemberRef=serde_json::from_value(p["recipient"].clone())?;
        let provider=MemberRef::local(&self.state)?;
        recipient.check(&self.state)?;
        ensure!(recipient!=provider,"提供节点不能同时是安装目标。");
        let id=str_field(p,"request_id")?;
        let version=str_field(p,"version")?;
        update::version_key(version)?;
        let path=record_path(&self.state,id)?;
        // Admission and provider lifetime use the existing node lifecycle
        // lock; no network calls are made while it is held.
        let mut life=self.lifecycle.lock().unwrap();
        let mut row=if path.is_file(){
            let row=super::super::json_file(&path)?;
            ensure!(row["recipient"]==serde_json::to_value(&recipient)?&&row["provider"]==serde_json::to_value(&provider)?
                &&row["version"]==version,"更新分发编号已经用于其他任务。");
            return self.distribution_record(id);
        }else{
            json!({"request_id":id,"recipient":recipient,"provider":provider,"version":version,"phase":"queued","accepted":true})
        };
        ensure!(!life.busy&&!self.exit.load(Ordering::Acquire)&&!self.transition(&mut life,true)?,"提供节点正在退出或安装更新。");
        ensure!(self.dispatch_cap(&recipient.device,"node.update-staged.v1"),"目标节点尚不支持代下载。");
        ensure!(rclone::program(&self.app).is_some(),"提供节点缺少 Rclone。");
        let mut active=self.distribution_jobs.active.lock().unwrap();
        ensure!(active.len()<3,"提供节点已有三个安装包分发任务。");
        ensure!(!active.values().any(|target|target==&recipient),"此目标已有分发任务在进行。");
        let node=self.this.upgrade().context("节点正在退出。")?;
        super::super::private_directory(path.parent().unwrap())?;
        record(&self.state,&row)?;
        active.insert(id.into(),recipient.clone());
        let initial=row.clone();
        let id=id.to_owned();
        drop(active);
        drop(life);
        thread::spawn(move||{
            let result=node.perform_distribution(&mut row,&provider,&recipient);
            if let Err(error)=result{
                row["phase"]=json!("error");
                row["message"]=json!(error.to_string());
                let _=record(&node.state,&row);
            }
            node.distribution_jobs.active.lock().unwrap().remove(&id);
        });
        Ok(initial)
    }

    fn distribution_record(&self,id:&str)->Result<Value>{
        let mut row=super::super::json_file(&record_path(&self.state,id)?)?;
        if phase_active(&row["phase"])&&!self.distribution_jobs.active.lock().unwrap().contains_key(id){
            // A worker publishes its terminal receipt before removing its
            // active entry. Re-read across that boundary instead of showing
            // an invented interruption for a just-completed job.
            row=super::super::json_file(&record_path(&self.state,id)?)?;
            if phase_active(&row["phase"]){
                row["phase"]=json!("unknown");
                row["message"]=json!("提供节点已中断，请核对目标版本与原安装回执。");
            }
        }
        Ok(row)
    }
    // Explicit receipt queries may reconcile an interrupted provider. The
    // periodic management snapshot remains local-only. No replay or transfer
    // is started while checking a possibly accepted install.
    pub(super) fn distribution_status(&self,id:&str)->Result<Value>{
        let mut row=self.distribution_record(id)?;
        ensure!(serde_json::from_value::<MemberRef>(row["provider"].clone())?==MemberRef::local(&self.state)?,"分发任务所属成员已变化。");
        if row["phase"]!="unknown"||!row["package"].is_object()
            ||self.distribution_jobs.active.lock().unwrap().contains_key(id){return Ok(row);}
        let request:Request=serde_json::from_value(json!({"id":id,"provider":row["provider"],
            "recipient":row["recipient"],"package":row["package"]}))?;
        ensure!(request.provider==MemberRef::local(&self.state)?,"分发任务所属成员已变化。");
        let Ok(receipt)=self.dispatch_rpc(&request.recipient,"update-stage-status",&json!({"request":request}))else{return Ok(row);};
        ensure!(receipt["request_id"]==id&&receipt["version"]==request.package.version,"目标安装回执身份不匹配。");
        let outcome=match receipt["phase"].as_str(){
            Some("complete")=>{
                let Ok(status)=self.dispatch_rpc(&request.recipient,"status",&json!({}))else{return Ok(row);};
                let version=status["version"].as_str().context("目标版本无效。")?;
                if update::version_key(version)?<update::version_key(&request.package.version)?{return Ok(row);}
                Some(("complete",format!("已核实原安装回执；目标当前运行 {version}。")))
            }
            Some("error"|"expired")=>Some(("error",receipt["message"].as_str().unwrap_or("原安装请求已失败或过期。").to_owned())),
            _=>None,
        };
        if let Some((phase,message))=outcome{
            let latest=self.distribution_record(id)?;
            if latest["phase"]!="unknown"{return Ok(latest);}
            row=latest;
            if receipt["not_admitted"]==true {row["not_admitted"]=json!(true);}
            self.distribution_phase(&mut row,phase,&message)?;
        }
        Ok(row)
    }
    pub(super) fn distributions_snapshot(&self)->Value{
        let Ok(rows)=fs::read_dir(folder(&self.state))else{return json!([]);};
        let mut rows=rows.flatten().filter_map(|entry|{
            let name=entry.file_name().into_string().ok()?;
            let id=name.strip_suffix(".json")?;
            let modified=entry.metadata().ok()?.modified().ok()?;
            Some((modified,id.to_owned()))
        }).collect::<Vec<_>>();
        rows.sort_by(|a,b|b.0.cmp(&a.0));
        json!(rows.into_iter().take(12).filter_map(|(_,id)|self.distribution_record(&id).ok()).collect::<Vec<_>>())
    }
    fn distribution_phase(&self,row:&mut Value,phase:&str,message:&str)->Result<()>{
        row["phase"]=json!(phase);row["message"]=json!(message);
        record(&self.state,row)
    }

    fn perform_distribution(&self,row:&mut Value,provider:&MemberRef,recipient:&MemberRef)->Result<()>{
        let version=str_field(row,"version")?.to_owned();
        let id=str_field(row,"request_id")?.to_owned();
        let target=self.dispatch_rpc(recipient,"status",&json!({}))?;
        ensure!(supports(&target,"node.update-staged.v1"),"目标不支持代下载安装。");
        let current=str_field(&target,"version")?;
        ensure!(update::version_key(&version)?>update::version_key(current)?,"目标已经是所选版本或更新版本。");
        let arch=str_field(&target,"arch")?;
        self.distribution_phase(row,"downloading","正在获取并校验正式发行包。")?;
        let cached=staged::acquire(&self.app,&self.state,&version,arch)?;
        let request=Request{id:id.clone(),provider:provider.clone(),recipient:recipient.clone(),package:cached.package.clone()};
        row["package"]=serde_json::to_value(&request.package)?;
        let p=json!({"request":request});
        let prepared=self.dispatch_rpc(recipient,"update-stage-prepare",&p)?;
        ensure!(prepared["phase"]=="prepared"&&prepared["request"]==serde_json::to_value(&request)?,"目标未返回有效安装包暂存回执。");
        let directory=str_field(&prepared,"directory")?;
        let witness=str_field(&prepared,"witness")?;
        ensure!(directory.starts_with('/')&&directory.ends_with(&format!("/updates/incoming/{id}"))&&!directory.bytes().any(|b|b<32)
            &&staged::valid_id(witness),"目标安装包暂存位置无效。");
        self.distribution_phase(row,"transferring","正在经成员连接传输安装包。")?;
        let size=cached.package.size;
        let upload=self.upload_update(recipient,&cached.path,directory,witness,|attempt,bytes|{
            row["attempt"]=json!(attempt);
            row["transferred"]=json!(bytes.min(size));
            row["message"]=json!(format!("第 {attempt} 次传输，已发送 {} / {} KiB。",bytes.min(size)/1024,size.div_ceil(1024)));
            record(&self.state,row)
        });
        if let Err(error)=upload {
            // Never abandon or replay after update-stage-install has been sent.
            if prepared["can_discard"]==true && !self.stopping.load(Ordering::Acquire) {
                let _=self.dispatch_rpc(recipient,"update-stage-discard",&p);
            }
            return Err(error);
        }
        drop(cached); // The source archive is no longer needed by the data path.
        self.distribution_phase(row,"verifying","正在等待目标复核安装包。")?;
        let admitted=self.dispatch_rpc(recipient,"update-stage-install",&p);
        // A lost response is not a refusal, and must never cause another
        // install or a fallback to target-side GitHub downloading.
        self.distribution_phase(row,"installing","等待目标安装、试运行及回滚结果。")?;
        let deadline=Instant::now()+Duration::from_secs(180);
        let mut prepared_reads=0;
        loop{
            if Instant::now()>=deadline||self.stopping.load(Ordering::Acquire){
                self.distribution_phase(row,"unknown","安装结果尚未确认，请读取目标节点状态。")?;
                return Ok(());
            }
            if let Ok(receipt)=self.dispatch_rpc(recipient,"update-stage-status",&p){
                ensure!(receipt["request_id"]==id&&receipt["version"]==version,"目标安装回执身份不匹配。");
                match receipt["phase"].as_str(){
                    Some("complete")=>{
                        if let Ok(status)=self.dispatch_rpc(recipient,"status",&json!({})){
                            if status["version"]==version{
                                return self.distribution_phase(row,"complete","目标已完成新版试运行并确认安装。");
                            }
                        }
                    }
                    Some("error"|"expired")=>{
                        if receipt["not_admitted"]==true {row["not_admitted"]=json!(true);}
                        bail!("{}",receipt["message"].as_str().unwrap_or("目标安装失败。"));
                    }
                    Some("prepared") if admitted.is_err()=>{
                        prepared_reads+=1;
                        if prepared_reads>=3{
                            self.distribution_phase(row,"unknown",&format!("目标尚未确认受理：{}",admitted.as_ref().unwrap_err()))?;
                            return Ok(());
                        }
                    }
                    _=>{prepared_reads=0;}
                }
            }
            thread::sleep(Duration::from_secs(2));
        }
    }

    fn upload_update(&self,recipient:&MemberRef,archive:&Path,directory:&str,witness:&str,
        mut progress:impl FnMut(u32,u64)->Result<()>)->Result<()>{
        recipient.check(&self.state)?;
        let (generation,peer)=self.peers.pairing(&recipient.device)?;
        ensure!(peer["ssh_user"]==recipient.account,"目标安装账户已变化。");
        let ssh=rclone::sftp_command(self.peers.ssh(&recipient.device,&recipient.account,&generation)?)?;
        let exe=rclone::program(&self.app).context("缺少 Rclone。")?;
        let temp=tempfile::tempdir()?;
        let config=temp.path().join("rclone.conf");
        fs::File::create(&config)?;
        let config=config.to_str().context("Rclone 暂存配置路径无效。")?;
        let cat=format!("wevia_stage:{directory}/witness");
        let target=format!("wevia_stage:{directory}/upload.zip");
        let check_binding = || -> Result<()> {
            recipient.check(&self.state)?;
            ensure!(self.peers.pairing(&recipient.device).is_ok_and(|(g,p)|g==generation&&p["ssh_user"]==recipient.account),"安装包传输期间连接已变化。");
            Ok(())
        };
        let started=Instant::now();
        let mut attempt=|op:&str,paths:&[&str],flags:&[&str],number:u32|->Result<Vec<u8>>{
            ensure!(!self.stopping.load(Ordering::Acquire),"节点正在退出。");
            check_binding()?;
            let mut out=tempfile::tempfile()?;
            // try_clone shares the writer's file position. Read progress with
            // an independent handle so seeking cannot clobber the next record.
            let log=tempfile::NamedTempFile::new_in(temp.path())?;
            let mut err=log.reopen()?;
            let mut opts=vec!["--config",config,"--retries=1","--low-level-retries=1","--local-encoding=None"];
            opts.extend_from_slice(flags);
            let args=rclone::cli(&exe,op,paths,&opts);
            let mut cmd=Command::new(&exe);
            // This private data channel must never read or change the
            // provider's configured cloud accounts or global Rclone flags.
            for (key,_) in std::env::vars_os(){
                if key.to_string_lossy().to_ascii_uppercase().starts_with("RCLONE_"){cmd.env_remove(key);}
            }
            cmd.args(&args[1..]).env("RCLONE_CONFIG_WEVIA_STAGE_TYPE","sftp")
                .env("RCLONE_CONFIG_WEVIA_STAGE_SSH",&ssh)
                .env("RCLONE_CONFIG_WEVIA_STAGE_SHELL_TYPE","none")
                .env("RCLONE_CONFIG_WEVIA_STAGE_DISABLE_HASHCHECK","true")
                .env("RCLONE_CONFIG_WEVIA_STAGE_ENCODING","None")
                .stdin(Stdio::null()).stdout(out.try_clone()?).stderr(log.as_file().try_clone()?);
            let mut process=ChildGroup::spawn(&mut cmd)?;
            let mut stats=Progress::new(Instant::now());
            let sending=op=="copyto";
            let idle=if sending {UPLOAD_IDLE} else {Duration::from_secs(crate::node::mesh_gateway::SSH_PROBE_TIMEOUT_SECS)};
            loop{
                if let Some(status)=process.wait_for(Duration::from_millis(250))?{
                    if !status.success(){
                        let len=err.metadata()?.len();
                        err.seek(std::io::SeekFrom::Start(len.saturating_sub(4096)))?;
                        let mut bytes=Vec::new();err.take(4096).read_to_end(&mut bytes)?;
                        let raw=String::from_utf8_lossy(&bytes);
                        let detail=raw.lines().rev().find_map(|line|{
                            let Ok(event)=serde_json::from_str::<Value>(line) else {return Some(line.to_owned())};
                            event.get("stats").is_none().then(||event["msg"].as_str().map(str::to_owned)).flatten()
                        }).unwrap_or_else(||status.to_string());
                        let message=format!("安装包 SFTP 传输失败：{detail}");
                        if crate::storage::link_failure(&raw) {return Err(InterruptedUpload(message).into());}
                        bail!(message);
                    }
                    break;
                }
                ensure!(!self.stopping.load(Ordering::Acquire),"节点正在退出。");
                ensure!(started.elapsed()<Duration::from_secs(86400),"安装包暂存已过期。");
                check_binding()?;
                let len=err.metadata()?.len();
                ensure!(out.metadata()?.len()<=4096&&len<=32*1024*1024,"安装包传输响应过大。");
                if sending && len>stats.offset && stats.read(&mut err,Instant::now())? {
                    progress(number,stats.bytes)?;
                }
                if stats.stalled(Instant::now(),idle) {
                    let reason=if sending {"安装包传输连续 3 分钟没有进展。"}else{"读取安装包暂存凭据超时。"};
                    return Err(InterruptedUpload(reason.into()).into());
                }
            }
            check_binding()?;
            ensure!(out.metadata()?.len()<=4096,"安装包传输响应过大。");
            out.rewind()?;
            let mut bytes=Vec::new();out.read_to_end(&mut bytes)?;Ok(bytes)
        };
        let source=archive.to_str().context("安装包缓存路径无效。")?;
        // Each retry must prove the same receiver and slot. Rclone publishes
        // by rename. If its final reply was lost, never overwrite upload.zip:
        // the receiver will validate the complete file before installing.
        for number in 1..=MAX_ATTEMPTS {
            let result=(||->Result<()>{
                ensure!(attempt("cat",&[&cat],&["--count=33","--log-level=ERROR"],number)?==witness.as_bytes(),
                    "SFTP 暂存位置与目标节点不一致。");
                attempt("copyto",&[source,&target],&["--immutable","--ignore-existing","--inplace=false",
                    "--transfers=1","--use-json-log","--stats=5s","--stats-log-level=NOTICE","--log-level=NOTICE"],number)?;
                Ok(())
            })();
            match result {
                Err(error) if error.is::<InterruptedUpload>() && number<MAX_ATTEMPTS =>
                    thread::sleep(Duration::from_secs(u64::from(number))),
                result=>return result,
            }
        }
        unreachable!()
    }

    pub(super) fn receive_update_stage(&self,op:&str,p:&Value)->Result<Value>{
        let request:Request=serde_json::from_value(p["request"].clone())?;
        ensure!(request.recipient==MemberRef::local(&self.state)?,"目标成员身份不匹配。");
        request.provider.check(&self.state)?;
        match op{
            "update-stage-prepare"=>staged::prepare(&self.app,&self.state,&request),
            "update-stage-discard"=>staged::discard_upload(&self.state,&request),
            "update-stage-status"=>staged::status(&self.state,&request),
            "update-stage-install"=>{
                let status=staged::status(&self.state,&request)?;
                if matches!(status["phase"].as_str(),Some("installing"|"complete")){return Ok(json!({"accepted":true,"request_id":request.id}));}
                staged::seal_request(&self.app,&self.state,&request)?;
                let mut life=self.lifecycle.lock().unwrap();
                let status=staged::status(&self.state,&request)?;
                if matches!(status["phase"].as_str(),Some("installing"|"complete")){return Ok(json!({"accepted":true,"request_id":request.id}));}
                if let Err(error)=self.idle(&mut life) {
                    drop(life);
                    staged::reject_unadmitted(&self.state,&request,&error.to_string())?;
                    return Err(error);
                }
                if let Some(child)=staged::admit(&self.app,&self.state,&request,self.workbench)?{
                    life.updater=Some(("install-staged".into(),child));
                }
                Ok(json!({"accepted":true,"request_id":request.id}))
            }
            _=>bail!("未知安装包操作。"),
        }
    }
}

#[test]
fn slow_update_renews_only_on_new_bytes_not_repeated_statistics() -> Result<()> {
    use std::io::Write;
    let mut log = tempfile::NamedTempFile::new()?;
    let mut reader = log.reopen()?;
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let mut progress = Progress::new(start);
    for n in 1..=10 {
        writeln!(log, "{}", json!({"stats":{"bytes":n*1024}}))?;
        assert!(progress.read(&mut reader, at(n*100))?);
        assert!(!progress.stalled(at(n*100+99), UPLOAD_IDLE));
    }
    // 1000 seconds of valid progress, followed by heartbeats without progress.
    for n in [10, 9, 10] {
        writeln!(log, "{}", json!({"stats":{"bytes":n*1024}}))?;
        assert!(!progress.read(&mut reader, at(1179))?);
    }
    assert!(progress.stalled(at(1180), UPLOAD_IDLE));
    Ok(())
}
