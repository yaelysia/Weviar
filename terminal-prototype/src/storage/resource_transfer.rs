//! Acquire owner-side grants outside local admission locks. Persist them before
//! any guarded data session can start; reconcile independently of job history.
use super::{copy, locations::Location, reservation::{MemberRef,WireClaim}, runtime::{Host,Peer,Runtime,records,receipt}, rclone::{self,Env}, lifetime};
use anyhow::{ensure,Context,Result};
use serde_json::{json,Value};
use std::{collections::BTreeMap,fs::{self,File,OpenOptions},io::{Read,Write},path::{Path,PathBuf}};

#[derive(Clone)]
struct Held { peer:Peer, owner:MemberRef, grant:String, ticket:String, alias:String, ssh:Vec<String>, stream_port:Option<u16>, archive:bool }

pub(super) struct Grants {
    state:PathBuf,
    id:String,
    executor:Option<MemberRef>,
    held:Vec<Held>,
    pub(super) versioned_read:bool,
    arguments:BTreeMap<String,String>,
    _guard:Option<File>,
    adopted:bool,
}
impl Grants {
    fn file(&self)->PathBuf {self.state.join("storage-resource-out").join(format!("{}.json",self.id))}
    fn persist(&self)->Result<()> {
        if self.held.is_empty(){return Ok(());}
        lifetime::persist(&self.file(),&json!({"job":self.id,"executor":self.executor,
            "grants":self.held.iter().map(|h|json!({"owner":h.owner,"grant":h.grant})).collect::<Vec<_>>() }))
    }
    pub(super) fn managed(&self)->bool {!self.held.is_empty()}
    pub(super) fn argument(&self,loc:&Location)->String {self.arguments.get(&loc.argument).cloned().unwrap_or_else(||loc.argument.clone())}
    pub(super) fn configure(&self,env:&mut Env)->Result<()> {
        for h in &self.held{
            let prefix=format!("RCLONE_CONFIG_{}_",h.alias.to_ascii_uppercase());
            env.insert(format!("{prefix}SSH"),super::reservation::ssh_override(&h.ssh,&h.ticket,h.stream_port,&self.state,&h.owner.member)?);
            env.insert(format!("{prefix}SHELL_TYPE"),"none".into());
            env.insert(format!("{prefix}DISABLE_HASHCHECK"),"true".into());
        }
        Ok(())
    }
    pub(super) fn configure_archive(&self,plan:&mut Value,source_arg:&str,target_arg:&str)->Result<()>{
        if !plan.is_object(){return Ok(());}
        let Some(held)=self.held.iter().find(|h|plan["endpoint"]==h.peer.endpoint&&h.archive)else{
            *plan=Value::Null;return Ok(());
        };
        let (_,target)=target_arg.split_once(':').context("归档目标路径无效。")?;
        let (parent,_)=target.rsplit_once('/').context("归档目标缺少父目录。")?;
        let parent=if parent.is_empty()||parent.len()==3&&parent.ends_with(':'){format!("{parent}/")}else{parent.to_owned()};
        plan["target"]=json!(target);plan["folder"]=json!(parent);
        if plan["op"]=="copy"{
            let (_,source)=source_arg.split_once(':').context("归档来源路径无效。")?;
            plan["source"]=json!(source);
        }
        plan["managed_ticket"]=json!(held.ticket);
        plan["managed_stream_port"]=json!(held.stream_port);
        plan["managed_executor_state"]=json!(self.state);
        plan["managed_owner_member"]=json!(held.owner.member);
        Ok(())
    }
    pub(super) fn adopt(&mut self){self.adopted=true;}
}
impl Drop for Grants {
    fn drop(&mut self){
        // If admission failed, no worker started. The recovery pass will
        // seal these grants once this acquisition lock has been released.
        if self.adopted||self.held.is_empty(){return;}
        let _=self.persist();
    }
}

pub(crate) fn peer_owner(peer:&Peer,state:&Path)->Result<MemberRef>{
    let members=crate::node::mesh::active(state)?;
    let p=members.iter().find(|p|p.endpoint==peer.endpoint &&
        Some(p.member.as_str())==peer.mesh_member.as_deref() &&
        Some(p.incarnation.as_str())==peer.mesh_incarnation.as_deref())
        .context("资源所属成员身份已变化。")?;
    Ok(MemberRef::from(p))
}
fn sftp_argv(host:&impl Host,peer:&Peer)->Result<Vec<String>>{
    let mut argv=host.ssh(&peer.endpoint,&peer.connection)?;
    let target=argv.pop().context("缺少 SSH 目标。")?;
    ensure!(argv.pop().as_deref()==Some("-tt"),"SSH 参数无效。");
    argv.extend(["-T".into(),"-o".into(),"StrictHostKeyChecking=yes".into(),target]);
    Ok(argv)
}

pub(super) fn prove(rt:&Runtime,loc:&Location,exe:&Path,env:&Env,alias:&str,grant:&Value)->Result<()>{
    let proofs=grant["proofs"].as_array().context("资源路径证明无效。")?;
    ensure!(proofs.len()<=4,"资源路径证明无效。");
    for p in proofs{
        let wire=p["wire"].as_str().context("资源路径证明无效。")?;
        let token=p["token"].as_str().filter(|v|super::dispatch_receipt::valid_id(v)).context("资源证明编号无效。")?;
        ensure!(wire.rsplit('/').next().is_some_and(|n|n.strip_prefix(".wevia-resource-").is_some_and(super::dispatch_receipt::valid_id)),"资源证明文件无效。");
        let at=format!("{alias}:{wire}");
        // Every proof is fresh. Only the transport can be reused. A mismatched
        // witness is final and must not be retried through another backend.
        let matched = if let Some(matched) = rt.check_witness(loc,env,alias,wire,token) {
            matched
        } else if let Some(text) = rt.pooled_query(exe,env,loc,&at,"getfile")?
            .and_then(|reply| reply["result"].as_str().map(str::to_owned)) {
            text == token
        } else {
            let mut text=String::new();
            rclone::query(exe,env,"cat",&[&at],&["--count=33","--retries=1"])?
                .take(rclone::PROOF_READ_LIMIT).read_to_string(&mut text)?;
            text == token
        };
        ensure!(matched,"无法确认原 SFTP 路径与资源所属节点一致。");
        if p["write"]==true{
            let answer=token.chars().rev().collect::<String>();
            if rt.place_witness(loc,env,alias,wire,&answer){continue;}
            let mut sample=tempfile::NamedTempFile::new()?;
            sample.write_all(answer.as_bytes())?;
            sample.flush()?;
            let target=format!("{at}.write");
            rclone::query(exe,env,"copyto",&[sample.path().to_str().context("无效的证明临时文件")?,&target],
                &["--immutable","--ignore-times","--inplace","--retries=1","--use-json-log"])?;
        }
    }
    Ok(())
}

pub(super) fn acquire(rt:&Runtime,host:&impl Host,id:&str,exe:&Path,env:&Env,source:(&Location,Option<&str>),target:(&Location,Option<&str>),required:bool)->Result<Grants>{
    let executor=if source.0.peer.is_some()||target.0.peer.is_some(){host.resource_member()?}else{None};
    let mut result=Grants {state:rt.state.clone(),id:id.into(),executor,held:vec![],versioned_read:false,arguments:BTreeMap::new(),_guard:None,adopted:false};
    if result.executor.is_none(){ensure!(!required||(source.0.peer.is_none()&&target.0.peer.is_none()),"本机尚未加入织域。");return Ok(result);}
    let mut groups:BTreeMap<String,(&Location,&Peer,String,Vec<WireClaim>)>=BTreeMap::new();
    for ((loc,verified_wire),write) in [(source,false),(target,true)]{
        let Some(peer)=&loc.peer else{continue};
        if peer.mesh_incarnation.is_none()||!host.resource_supported(peer)?{
            ensure!(!required,"目标成员尚不支持受管资源占用。");
            continue
        }
        let alias=loc.argument.split(':').next().context("存储别名无效。")?.to_owned();
        // The exact (not case-folded) canonical path was already resolved
        // by copy preflight. Use that same evidence for reservation and data
        // transfer instead of opening a second SFTP session and possibly
        // locking a different path after an intervening alias change.
        let (_,ordinary)=copy::sftp_path(loc,&loc.argument,"")?;
        ensure!(ordinary,"此路径暂不支持受管资源占用。");
        let canonical=verified_wire.context("无法验证原 SFTP 路径。")?.to_owned();
        result.arguments.insert(loc.argument.clone(),format!("{alias}:{canonical}"));
        groups.entry(peer.endpoint.clone()).or_insert_with(||(loc,peer,alias,vec![])).3.push(WireClaim{path:canonical,write});
    }
    if !groups.is_empty(){
        let file=result.file();
        crate::node::private_directory(file.parent().unwrap())?;
        let guard=OpenOptions::new().create(true).truncate(false).read(true).write(true).open(file.with_extension("lock"))?;
        guard.lock()?;
        result._guard=Some(guard);
        ensure!(!file.try_exists()?,"此复制已有资源占用记录。");
    }
    for (_, (loc,peer,alias,scopes)) in groups{
        let owner=peer_owner(peer,&rt.state)?;
        let executor=result.executor.as_ref().unwrap().clone();
        let reply=host.resource_peer(peer,"resource-reserve",&json!({"executor":executor,"owner":owner,"request_id":id,"scopes":scopes}))?;
        let grant=&reply["grant"];
        if loc.argument==source.0.argument && reply["versioned_read"]==true {
            result.versioned_read=true;
        }
        let grant_id=grant["id"].as_str().filter(|s|super::dispatch_receipt::valid_id(s)).context("资源占用编号无效。")?.to_owned();
        ensure!(grant["executor"]==serde_json::to_value(&executor)? && grant["owner"]==serde_json::to_value(&owner)? && grant["request_id"]==id,"资源占用回执身份不匹配。");
        result.held.push(Held{peer:peer.clone(),owner:owner.clone(),grant:grant_id.clone(),ticket:String::new(),alias:alias.clone(),ssh:vec![],stream_port:None,archive:false});
        result.persist()?;
        prove(rt,loc,exe,env,&alias,grant)?;
        let reply=host.resource_peer(peer,"resource-confirm",&json!({"executor":executor,"owner":owner,"grant":grant_id}))?;
        let ticket=reply["ticket"].as_str().context("缺少受管资源会话凭证。")?.to_owned();
        let held=result.held.last_mut().unwrap();
        held.ticket=ticket;held.ssh=sftp_argv(host,peer)?;
        held.archive=reply["managed_archive"]==true;
        held.stream_port=(reply["stream_version"]==2).then(||reply["stream_port"].as_u64())
            .flatten().and_then(|n|u16::try_from(n).ok()).filter(|n|*n!=0);
        // Run SFTP and the archive receiver under the same owner process. On
        // Unix, an SSH login can inherit a different umask from the node.
        // The initial proof still checks equivalence with the original SFTP.
        if peer.platform=="windows"{
            ensure!(held.stream_port.is_some(),"Windows 节点未提供受管 SFTP 数据转发入口。");
        }
    }
    Ok(result)
}

impl Runtime {
    pub(crate) fn reserve_resource(&self,executor:MemberRef,id:&str,scopes:Vec<WireClaim>,proof_only:bool)->Result<Value>{
        let _jobs=self.jobs.lock().unwrap();
        let table=super::reservation::Table::open(&self.state)?;
        let grant=table.reserve(&self.state,executor,id,scopes,proof_only,&records(&self.folder())?,&|g|self.resource_released(g))?;
        Ok(json!({"grant":grant,"versioned_read":!grant.read_versions.is_empty()}))
    }

    pub(crate) fn release_finished_grants(&self,host:&impl Host)->Result<()>{
        let dir=self.state.join("storage-resource-out");
        let entries=match fs::read_dir(&dir){
            Ok(v)=>v,Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(()),Err(e)=>return Err(e.into())
        };
        let peers=host.peers()?;
        let active=crate::node::mesh::active(&self.state).ok();
        for entry in entries{
            let entry=entry?;
            if entry.path().extension().and_then(|v|v.to_str())!=Some("json"){continue;}
            let lock_path=entry.path().with_extension("lock");
            let lock=OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&lock_path)?;
            match lock.try_lock(){
                Ok(())=>(),Err(std::fs::TryLockError::WouldBlock)=>continue,
                Err(std::fs::TryLockError::Error(e))=>return Err(e.into()),
            }
            if !entry.path().try_exists()?{continue;}
            let mut row=crate::node::json_file(&entry.path())?;
            let id=row["job"].as_str().filter(|s|super::dispatch_receipt::valid_id(s)).context("无效的复制任务编号。")?;
            if receipt(&self.folder().join(id))?.is_some_and(|r|r["phase"]=="running"){continue;}
            let executor:MemberRef=serde_json::from_value(row["executor"].clone())?;
            let grants=row["grants"].as_array().context("无效的资源占用记录。")?;
            let mut remaining=Vec::new();
            for g in grants{
                let owner:MemberRef=serde_json::from_value(g["owner"].clone())?;
                let Some(peer)=peers.iter().find(|p|p.endpoint==owner.device&&p.mesh_member.as_deref()==Some(owner.member.as_str())&&p.mesh_incarnation.as_deref()==Some(owner.incarnation.as_str()))else{
                    // A removed owner will revoke the grant independently.
                    if !active.as_ref().is_some_and(|ms|!ms.iter().any(|p|MemberRef::from(p)==owner)){remaining.push(g.clone());}
                    continue
                };
                if peer.status=="offline"||!host.resource_peer(peer,"resource-release",&json!({"executor":executor,"owner":owner,"grant":g["grant"],"cancel":true}))
                    .is_ok_and(|r|r["released"]==true){
                    remaining.push(g.clone());
                }
            }
            if remaining.is_empty(){fs::remove_file(entry.path())?;drop(lock);let _=fs::remove_file(lock_path);}
            else if remaining.len()!=grants.len(){
                row["grants"]=json!(remaining);
                lifetime::persist(&entry.path(),&row)?;
            }
        }
        Ok(())
    }
}
