//! Account-local physical path claims shared by the node and native SFTP
//! helpers. The coordinator never holds a registry lock across a peer RPC.
use super::{copy, dispatch_receipt, lifetime, runtime, rclone};
use crate::node::{self, mesh};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs::{self, File, OpenOptions}, io::{self, Read, Write}, path::{Path, PathBuf}, process::{Command, Stdio}, time::Duration};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

const PREPARE_TTL: f64 = 180.0;
// A dead executor may never deliver its release RPC. This timeout applies
// only after every actual data process has been verified stopped; sealing
// under the admission lock also prevents any later reconnect.
const QUIET_TTL: f64 = 1800.0;
fn is_false(value:&bool)->bool{!*value}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemberRef {
    pub device: String,
    pub member: String,
    pub incarnation: String,
    pub account: String,
}
impl From<&mesh::Profile> for MemberRef {
    fn from(p: &mesh::Profile) -> Self {
        Self {device:p.endpoint.clone(),member:p.member.clone(),incarnation:p.incarnation.clone(),account:p.ssh_access.as_ref().map(|ssh|ssh.user.clone()).unwrap_or_default()}
    }
}
impl MemberRef {
    pub(crate) fn local(state: &Path) -> Result<Self> {
        let p = mesh::current_profile(state)?.context("本机尚未加入织域。")?;
        let reference = Self::from(&p);
        reference.check(state)?;
        Ok(reference)
    }
    pub(crate) fn check(&self, state: &Path) -> Result<()> {
        ensure!(!self.account.is_empty() && mesh::active(state)?.iter().any(|p| p.ssh_access.is_some() && Self::from(p) == *self), "织域成员身份或账户已变化。");
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Claim {
    pub path: PathBuf,
    pub write: bool,
}

impl Claim {
    pub(crate) fn new(path: &Path, write: bool) -> Result<Self> {
        ensure!(path.is_absolute(), "资源占用要求绝对路径。");
        let path = copy::canonical(path)?;
        ensure!(path.is_absolute(), "无法确认本机资源路径。");
        Ok(Self {path,write})
    }
    fn conflict(&self, other: &Self) -> Result<bool> {
        if !self.write && !other.write { return Ok(false); }
        Ok(copy::overlaps(&self.path,&other.path,true)? || copy::overlaps(&other.path,&self.path,true)?)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Grant {
    pub id: String,
    pub request_id: String,
    pub executor: MemberRef,
    pub owner: MemberRef,
    pub claims: Vec<Claim>,
    #[serde(default,skip_serializing_if="Vec::is_empty")]
    pub read_versions: Vec<(usize,String)>,
    #[serde(default,skip_serializing_if="is_false")]
    pub proof_only: bool,
    #[serde(default)]
    pub proofs: Vec<Proof>,
    #[serde(default)]
    pub confirmed: bool,
    #[serde(default)]
    pub used: bool,
    #[serde(default)]
    pub idle_since: Option<f64>,
    #[serde(default)]
    helper_nonce: Option<String>,
    #[serde(default)]
    helper_proofs: Vec<Claim>,
    pub created: f64,
    pub phase: String,
}

// The ordinary SFTP metadata may not expose an object ID. Keep the
// owner's native file identity throughout all range opens and final stat.
fn read_versions(claims:&[Claim]) -> Result<Vec<(usize,String)>> {
    let mut versions=Vec::new();
    for (i,claim) in claims.iter().enumerate().filter(|(_,c)| !c.write) {
        let metadata=fs::metadata(&claim.path)?;
        if metadata.is_file() && metadata.len()>=super::segmented::MIN_SIZE {
            versions.push((i,rclone::stamp(&claim.path)?));
        }
    }
    Ok(versions)
}

fn check_versions(claims:&[Claim], versions:&[(usize,String)]) -> Result<()> {
    for (i,version) in versions {
        let path=&claims.get(*i).context("缺少原文件路径。")?.path;
        ensure!(rclone::stamp(path)?==*version,"分片复制期间来源版本变化。");
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Proof {
    native: PathBuf,
    pub wire: String,
    pub token: String,
    pub write: bool,
}
impl Proof {
    fn challenge(&self) -> PathBuf {
        let mut name=self.native.as_os_str().to_owned();
        name.push(".write");
        PathBuf::from(name)
    }
    fn matches_token(path:&Path,token:&str)->Result<bool>{
        let metadata=match path.symlink_metadata(){
            Ok(meta)=>meta,
            Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(false),
            Err(e)=>return Err(e.into()),
        };
        if !metadata.is_file()||!super::batch::ordinary(&metadata)||metadata.len()!=token.len() as u64{
            return Ok(false);
        }
        let mut bytes=Vec::new();
        match File::open(path){
            Ok(file)=>{file.take(65).read_to_end(&mut bytes)?;}
            Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(false),
            Err(e)=>return Err(e.into()),
        }
        Ok(bytes==token.as_bytes())
    }
    fn cleanup(&self) -> Result<()> {
        let remove=|path:&Path,token:&str|->Result<()>{
            // A witness may have been replaced outside the managed session.
            // Do not delete data merely because its name resembles a proof.
            if !Self::matches_token(path,token)?{return Ok(());}
            match fs::remove_file(path) {
                Ok(())=>Ok(()),
                Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(()),
                Err(e)=>Err(e.into()),
            }
        };
        remove(&self.native,&self.token)?;
        if self.write{
            remove(&self.challenge(),&self.token.chars().rev().collect::<String>())?;
        }
        Ok(())
    }
    fn verify(&self) -> Result<()> {
        ensure!(Self::matches_token(&self.native,&self.token)?,"资源路径证明已变化。");
        if self.write {
            ensure!(Self::matches_token(&self.challenge(),&self.token.chars().rev().collect::<String>())?,
                "无法确认 SFTP 写入路径与原生路径一致。");
            #[cfg(windows)] {
                ensure!(super::helper::permissions(&self.native)?==super::helper::permissions(&self.challenge())?,
                    "原生与 SFTP 创建的文件所有者或 ACL 不同，无法证明写入等价。");
            }
            #[cfg(unix)] {
                use std::os::unix::fs::MetadataExt;
                let permissions=|path:&Path|->Result<(u32,u32,u32)> {
                    let m=fs::metadata(path)?;
                    Ok((m.mode() & 0o7777,m.uid(),m.gid()))
                };
                let a=permissions(&self.native)?;
                let b=permissions(&self.challenge())?;
                // Do not silently convert a transfer into native writes when
                // sshd and the running node apply different creation policies.
                ensure!(a==b,
                    "原生与 SFTP 创建权限不同（原生 {:04o}, UID/GID {}/{}；SFTP {:04o}, UID/GID {}/{}），无法证明写入等价。",
                    a.0,a.1,a.2,b.0,b.1,b.2);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WireClaim {
    pub path: String,
    pub write: bool,
}

pub(crate) struct Table {
    root: PathBuf,
    _lock: File,
}

fn lock(path: &Path) -> Result<File> {
    let f = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
    f.lock()?;
    Ok(f)
}

fn read(path: &Path) -> Result<Grant> {
    Ok(serde_json::from_value(node::json_file(path)?)?)
}

fn save(path: &Path, grant: &Grant) -> Result<()> {
    lifetime::persist(path, &serde_json::to_value(grant)?)
}

// Only helper-generated, previously absent witness names are recorded.
 // Never recursively remove a directory or follow a substituted link.
fn cleanup_helper_proofs(claims:&[Claim]){
    for claim in claims{
        let path=&claim.path;
        let Some(name)=path.file_name().and_then(|n|n.to_str())else{continue;};
        let Some(suffix)=name.strip_prefix(".wevia-path-")else{continue;};
        let id=suffix.strip_suffix(".write").or_else(||suffix.strip_suffix(".native")).unwrap_or(suffix);
        if !dispatch_receipt::valid_id(id){continue;}
        if let Ok(meta)=path.symlink_metadata(){
            if !super::batch::ordinary(&meta){continue;}
            if meta.is_file(){let _=fs::remove_file(path);}
            else if meta.is_dir(){
                let check=path.join("check");
                if check.symlink_metadata().is_ok_and(|m|m.is_file()&&super::batch::ordinary(&m)){let _=fs::remove_file(check);}
                let _=fs::remove_dir(path);
            }
        }
    }
}
fn live_sessions(folder: &Path, cancel: bool) -> Result<bool> {
    let mut active = false;
    let sessions = folder.join("sessions");
    let rows = match fs::read_dir(&sessions) {
        Ok(rows) => rows,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    for row in rows {
        let folder = row?.path();
        if folder.join("helper-receipt.json").is_file(){
            let row=node::json_file(&folder.join("helper-receipt.json"))?;
            let nonce=row["nonce"].as_str().context("归档接收回执无效。")?;
            if super::helper::managed_receipt_live(nonce,cancel)?{active=true;}
            else{fs::remove_dir_all(&folder)?;}
            continue;
        }
        if cancel { File::create(folder.join("cancel"))?; }
        let f = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(folder.join("worker.lock"))?;
        match f.try_lock() {
            Ok(()) => {
                let mut status = json!({"phase":"running","lifetime_version":1});
                if lifetime::recover(&folder,&mut status)? { active = true; }
                else { drop(f); fs::remove_dir_all(&folder)?; }
            }
            Err(std::fs::TryLockError::WouldBlock) => active = true,
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
    }
    Ok(active)
}

impl Table {
    pub(crate) fn open(state: &Path) -> Result<Self> {
        let root = state.join("storage-reservations");
        node::private_directory(&root)?;
        let guard = lock(&root.join("admission.lock"))?;
        Ok(Self {root,_lock:guard})
    }
    fn dir(&self, id: &str) -> Result<PathBuf> {
        ensure!(dispatch_receipt::valid_id(id),"无效的资源占用编号。");
        Ok(self.root.join(id))
    }
    fn get(&self, id: &str) -> Result<Option<Grant>> {
        let p = self.dir(id)?.join("grant.json");
        if !p.try_exists()? { return Ok(None); }
        Ok(Some(read(&p)?))
    }
    fn grants(&self) -> Result<Vec<Grant>> {
        let mut result = Vec::new();
        for child in fs::read_dir(&self.root)? {
            let child = child?;
            let name = child.file_name();
            let Some(id) = name.to_str().filter(|s|dispatch_receipt::valid_id(s)) else {continue};
            if let Some(g) = self.get(id)? { result.push(g); }
        }
        Ok(result)
    }

    /// Seal before considering release. Never release an active process on a
    /// timeout; once sealed no late SFTP connection can enter this grant.
    pub(crate) fn reap(&self, state: &Path, released: &impl Fn(&Grant)) -> Result<()> {
        let grants=self.grants()?;
        if grants.is_empty(){return Ok(());}
        let members=mesh::active(state).ok();
        let now=runtime::now();
        for mut grant in grants {
            let folder = self.dir(&grant.id)?;
            let expired = grant.phase == "reserved" && runtime::now()-grant.created > PREPARE_TTL;
            // Unreadable membership is not evidence of retirement.
            let revoked = members.as_ref().is_some_and(|members| {
                !members.iter().any(|p|MemberRef::from(p)==grant.owner)
                    || !members.iter().any(|p|MemberRef::from(p)==grant.executor)
            });
            if (expired || revoked) && grant.phase!="cancelled" {
                grant.used |= grant.phase=="active";
                grant.phase = "cancelled".into();
                save(&folder.join("grant.json"),&grant)?;
            }
            let sealed = matches!(grant.phase.as_str(),"sealing"|"cancelled");
            if sealed && !live_sessions(&folder, grant.phase=="cancelled")? {
                for proof in &grant.proofs {proof.cleanup()?;}
                cleanup_helper_proofs(&grant.helper_proofs);
                fs::remove_dir_all(folder)?;
                released(&grant);
            } else if !sealed {
                // Keep all actual live writers, even with a missing
                // controller. A quiet active grant may reconnect during the
                // grace window, but an orphaned grant cannot block forever.
                let live=live_sessions(&folder,false)?;
                if grant.phase=="active"{
                    if live {
                        if grant.idle_since.take().is_some(){save(&folder.join("grant.json"),&grant)?;}
                    }else if let Some(since)=grant.idle_since{
                        if now-since>=QUIET_TTL{
                            grant.phase="sealing".into();
                            save(&folder.join("grant.json"),&grant)?;
                            for proof in &grant.proofs{proof.cleanup()?;}
                            cleanup_helper_proofs(&grant.helper_proofs);
                            fs::remove_dir_all(folder)?;
                            released(&grant);
                        }
                    }else{
                        grant.idle_since=Some(now);
                        save(&folder.join("grant.json"),&grant)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn busy(&self) -> Result<bool> { Ok(!self.grants()?.is_empty()) }

    pub(crate) fn check(&self, claims: &[Claim], except: Option<&str>) -> Result<()> {
        for grant in self.grants()? {
            if except==Some(grant.id.as_str()) {continue;}
            let mut occupied=if grant.proof_only{vec![]}else{grant.claims.clone()};
            occupied.extend(grant.helper_proofs.iter().cloned());
            for proof in &grant.proofs {
                occupied.push(Claim::new(&proof.native,true)?);
                if proof.write {occupied.push(Claim::new(&proof.challenge(),true)?);}
            }
            for a in &occupied {
                for b in claims {
                    ensure!(!a.conflict(b)?, "路径与其他织域传输占用重叠，请稍后重试。");
                }
            }
        }
        Ok(())
    }

    pub(crate) fn check_jobs(claims: &[Claim], jobs: &[Value]) -> Result<()> {
        for job in jobs.iter().filter(|j|j["phase"]=="running") {
            for (key,write) in [("source_identity",false),("target_identity",true)] {
                let Some(v)=job[key].as_array().filter(|a|a.len()==2) else {
                    bail!("无法确认本机运行中复制的资源身份。");
                };
                let kind=v[0].as_str().context("复制资源身份无效。")?;
                if !matches!(kind,"physical:local"|"unverified:local"|"local") {continue;}
                ensure!(kind=="physical:local","无法确认本机运行中复制的规范路径。");
                let other=Claim {path:PathBuf::from(v[1].as_str().context("复制资源路径无效。")?),write};
                for claim in claims {ensure!(!claim.conflict(&other)?,"路径与本机复制任务重叠。");}
            }
        }
        Ok(())
    }

    pub(crate) fn reserve(&self, state: &Path, executor: MemberRef, request_id: &str,
                          scopes: Vec<WireClaim>, proof_only:bool,jobs: &[Value], released:&impl Fn(&Grant)) -> Result<Grant> {
        ensure!(dispatch_receipt::valid_id(request_id),"无效的资源请求编号。");
        ensure!(!scopes.is_empty() && scopes.len()<=4,"无效的资源占用范围。");
        let mut claims=Vec::new();
        let mut proofs=Vec::new();
        for scope in &scopes {
            let native=super::helper::native_path(&scope.path)?;
            let claim=Claim::new(&native,scope.write)?;
            // Prove the selected directory itself for a destination folder,
            // otherwise its parent. Never write into a source directory.
            let (native_parent,wire_parent)=if scope.write && native.is_dir() {
                (native.as_path(),scope.path.trim_end_matches('/'))
            } else {
                (native.parent().context("资源路径缺少父目录。")?,scope.path.rsplit_once('/').context("资源路径缺少父目录。")?.0)
            };
            ensure!(native_parent.is_dir(),"资源路径父目录不存在。");
            if !scope.write {ensure!(native.exists(),"来源已不存在。");}
            claims.push(claim);
            let name=format!(".wevia-resource-{}",rclone::token()?);
            let token=rclone::token()?;
            proofs.push(Proof {native:copy::canonical(native_parent)?.join(&name),wire:format!("{wire_parent}/{name}"),token,write:scope.write});
        }
        let owner=MemberRef::local(state)?;
        executor.check(state)?;
        self.reap(state,released)?;
        for grant in self.grants()? {
            if grant.executor==executor && grant.request_id==request_id {
                ensure!(grant.owner==owner && grant.claims==claims && grant.proof_only==proof_only && matches!(grant.phase.as_str(),"reserved"|"active"),"同一资源请求已变更或结束。");
                return Ok(grant);
            }
        }
        // Path-mapping probes are not transfers: only their own witness
        // writes need arbitration. In particular, resolving a destination
        // parent must not block an independent child copy already running.
        let mut occupied=if proof_only{vec![]}else{claims.clone()};
        for proof in &proofs {
            occupied.push(Claim::new(&proof.native,true)?);
            if proof.write {occupied.push(Claim::new(&proof.challenge(),true)?);}
        }
        self.check(&occupied,None)?;
        Self::check_jobs(&occupied,jobs)?;
        let id=rclone::token()?;
        let folder=self.dir(&id)?;
        node::private_directory(&folder)?;
        let read_versions=if proof_only {vec![]} else {read_versions(&claims)?};
        let grant=Grant {id,request_id:request_id.into(),owner,executor,claims,read_versions,proof_only,proofs,confirmed:false,used:false,idle_since:None,helper_nonce:None,helper_proofs:vec![],created:runtime::now(),phase:"reserved".into()};
        save(&folder.join("grant.json"),&grant)?;
        for proof in &grant.proofs {
            let mut file=OpenOptions::new().write(true).create_new(true).open(&proof.native)?;
            file.write_all(proof.token.as_bytes())?;
            file.sync_all()?;
        }
        Ok(grant)
    }

    pub(crate) fn confirm(&self,state:&Path,id:&str,executor:&MemberRef)->Result<Grant> {
        let mut grant=self.get(id)?.context("资源占用不存在。")?;
        ensure!(&grant.executor==executor && grant.phase=="reserved","资源证明请求已变化。");
        executor.check(state)?;
        grant.owner.check(state)?;
        ensure!(runtime::now()-grant.created<=PREPARE_TTL,"资源证明已过期。");
        if !grant.confirmed {
            for proof in &grant.proofs {proof.verify()?;}
            grant.confirmed=true;
            save(&self.dir(id)?.join("grant.json"),&grant)?;
        }
        for proof in &grant.proofs {proof.cleanup()?;}
        grant.proofs.clear();
        save(&self.dir(id)?.join("grant.json"),&grant)?;
        Ok(grant)
    }

    pub(crate) fn release(&self, state: &Path, id: &str, executor: &MemberRef, cancel: bool, released:&impl Fn(&Grant)) -> Result<bool> {
        let Some(mut grant)=self.get(id)? else {return Ok(true)};
        ensure!(&grant.executor==executor,"资源占用所属执行节点不匹配。");
        // The current member check is also done by the caller; revoked work is
        // handled locally by reap, never re-authorized through a stale ticket.
        executor.check(state)?;
        let folder=self.dir(id)?;
        if grant.phase!="cancelled" {
            grant.used |= grant.phase=="active";
            grant.phase=if cancel {"cancelled"} else {"sealing"}.into();
            save(&folder.join("grant.json"),&grant)?;
        }
        let done=!live_sessions(&folder,grant.phase=="cancelled")?;
        if done {for proof in &grant.proofs {proof.cleanup()?;} cleanup_helper_proofs(&grant.helper_proofs);fs::remove_dir_all(folder)?;released(&grant);}
        Ok(done)
    }

    fn active_grant(&self,state:&Path,id:&str)->Result<Grant>{
        let grant=self.get(id)?.context("资源占用已释放或不存在。")?;
        ensure!(!grant.proof_only,"路径证明不授权数据会话。");
        ensure!(matches!(grant.phase.as_str(),"reserved"|"active") && grant.confirmed && grant.proofs.is_empty(),"资源占用未确认或已结束。");
        ensure!(grant.phase!="reserved" || runtime::now()-grant.created<=PREPARE_TTL,"资源占用已过期。");
        grant.executor.check(state)?;
        grant.owner.check(state)?;
        ensure!(grant.owner==MemberRef::local(state)?,"资源所属节点已变化。");
        Ok(grant)
    }

    pub(super) fn stream_members(&self,state:&Path,id:&str,mode:u8)->Result<(MemberRef,MemberRef)>{
        let grant=self.active_grant(state,id)?;
        ensure!(mode==b'S'||(mode==b'A'&&grant.claims.iter().any(|c|c.write)),"只读占用不能使用归档写入。");
        Ok((grant.owner,grant.executor))
    }

    /// Attach the existing receiver's real process receipt to the resource
    /// grant. The helper's own worker lock and inherited writer leases remain
    /// authoritative even if its SSH wrapper or the controller disappears.
    pub(super) fn attach_helper(&self,state:&Path,id:&str,nonce:&str,source:Option<&Path>,target:&Path,proofs:Vec<Claim>)->Result<()>{
        ensure!(dispatch_receipt::valid_id(nonce),"归档接收编号无效。");
        let mut grant=self.active_grant(state,id)?;
        ensure!(grant.helper_nonce.is_none(),"资源占用已使用归档接收器。");
        let target_claim=Claim::new(target,true)?;
        ensure!(grant.claims.contains(&target_claim),"归档目标不在原资源占用范围内。");
        if let Some(source)=source{
            ensure!(grant.claims.contains(&Claim::new(source,false)?),"归档来源不在原资源占用范围内。");
        }
        ensure!(proofs.iter().all(|p|p.write&&!p.path.exists()),"归档路径证明位置已存在。");
        self.check(&proofs,Some(id))?;
        Self::check_jobs(&proofs,&runtime::records(&state.join("storage-transfers"))?)?;
        let parent=self.dir(id)?;
        let folder=parent.join("sessions").join(nonce);
        node::private_directory(&folder)?;
        lifetime::persist(&folder.join("helper-receipt.json"),&json!({"nonce":nonce}))?;
        grant.helper_nonce=Some(nonce.into());
        grant.helper_proofs=proofs;
        grant.phase="active".into();
        grant.used=true;
        grant.idle_since=None;
        save(&parent.join("grant.json"),&grant)
    }

    pub(super) fn clear_helper_proofs(&self,id:&str,nonce:&str)->Result<()>{
        let Some(mut grant)=self.get(id)? else{return Ok(());};
        ensure!(grant.helper_nonce.as_deref()==Some(nonce),"归档接收身份已变化。");
        if !grant.helper_proofs.is_empty(){
            cleanup_helper_proofs(&grant.helper_proofs);
            grant.helper_proofs.clear();
            save(&self.dir(id)?.join("grant.json"),&grant)?;
        }
        Ok(())
    }

    /// Register a session before GO while admission is locked. The returned
    /// worker lock remains held for the entire wrapper lifetime; the actual
    /// process also holds a writer lease and a recoverable identity.
    fn session(&self, state: &Path, id: &str) -> Result<(PathBuf,File,bool)> {
        let mut grant=self.active_grant(state,id)?;
        check_versions(&grant.claims, &grant.read_versions)?;
        let parent=self.dir(id)?;
        let folder=parent.join("sessions").join(rclone::token()?);
        node::private_directory(&folder)?;
        let guard=lock(&folder.join("worker.lock"))?;
        grant.phase="active".into();
        grant.used=true;
        grant.idle_since=None;
        save(&parent.join("grant.json"),&grant)?;
        Ok((folder,guard,grant.claims.iter().any(|c|c.write)))
    }
}

/// Use the installed native OpenSSH SFTP server, including Win32-OpenSSH.
/// Windows data sessions use SSH direct-tcpip, not the defective long-lived
/// SSH exec stdin path. No sshd subsystem configuration is modified.
pub(crate) fn server() -> Option<PathBuf> {
    #[cfg(unix)]
    { ["/usr/lib/openssh/sftp-server","/usr/libexec/sftp-server","/usr/lib/ssh/sftp-server"]
        .iter().map(PathBuf::from).find(|p|p.is_file()) }
    #[cfg(windows)]
    {
        let program=PathBuf::from(node::transport::ssh_program("sftp-server"));
        program.is_file().then_some(program)
    }
    #[cfg(not(any(unix,windows)))]
    { None }
}

/// Internal native CLI. The state locator comes from the owner's authenticated
/// reservation response; the grant is looked up in that account's state.
pub(crate) fn ticket(state:&Path,id:&str)->Result<String> {
    Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"state":state,"id":id}))?))
}

fn ticket_value(ticket:&str)->Result<Value>{
    let v:Value=serde_json::from_slice(&URL_SAFE_NO_PAD.decode(ticket)?)?;
    ensure!(v["id"].as_str().is_some_and(dispatch_receipt::valid_id),"资源会话凭证无效。");
    Ok(v)
}
fn ticket_id(ticket:&str)->Result<String>{
    Ok(ticket_value(ticket)?["id"].as_str().unwrap().to_owned())
}
pub(super) fn decode_ticket(ticket:&str)->Result<(PathBuf,String)>{
    let v=ticket_value(ticket)?;
    let state=PathBuf::from(v["state"].as_str().context("资源状态目录无效。")?);
    ensure!(state.is_absolute(),"资源状态目录无效。");
    Ok((state,v["id"].as_str().unwrap().to_owned()))
}
pub fn serve_ticket(ticket:&str)->Result<()>{
    let (state,id)=decode_ticket(ticket)?;
    serve(&state,&id)
}

// Preserve Rclone's SFTP subsystem semantics; never forward shell commands.
pub fn external_ssh(config:&str,args:&[std::ffi::OsString])->Result<()> {
    ensure!(args.len()==2 && args[0]=="-s" && args[1]=="sftp","无效的受管 SFTP 请求。");
    let v:Value=serde_json::from_slice(&URL_SAFE_NO_PAD.decode(config)?)?;
    let ssh:Vec<String>=serde_json::from_value(v["ssh"].clone())?;
    let ticket=v["ticket"].as_str().filter(|t| !t.is_empty() && t.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'-'|b'_'))).context("资源会话凭证无效。")?;
    if let Some(port)=v["stream_port"].as_u64(){
        let port=u16::try_from(port).context("受管数据端口无效。")?;
        let id=ticket_id(ticket)?;
        let state=PathBuf::from(v["executor_state"].as_str().context("缺少本机执行状态目录。")?);
        ensure!(state.is_absolute(),"本机执行状态目录无效。");
        return super::resource_stream::client(&ssh,port,&id,b'S',&state,v["owner_member"].as_str().context("缺少资源所属成员身份。")?);
    }
    let (program,args)=ssh.split_first().context("缺少 SSH 程序。")?;
    let mut cmd=Command::new(program);
    cmd.args(args).arg(format!(r#"exec "$HOME/.local/share/claude-workbench/storage-helper.sh" --resource-session {ticket}"#));
    #[cfg(unix)] {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec().into())
    }
    #[cfg(not(unix))] {
        ensure!(crate::node::transport::quiet(&mut cmd).status()?.success(),"受管 SFTP 会话失败。");
        Ok(())
    }
}

pub(crate) fn ssh_override(ssh:&[String],ticket:&str,stream_port:Option<u16>,state:&Path,owner:&str)->Result<String> {
    let data=URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"ssh":ssh,"ticket":ticket,"stream_port":stream_port,"executor_state":state,"owner_member":owner}))?);
    let exe=std::env::current_exe()?;
    let args=[exe.to_string_lossy().into_owned(),"__storage-ssh".into(),data];
    Ok(args.iter().map(|s|format!("\"{}\"",s.replace('"',"\"\""))).collect::<Vec<_>>().join(" "))
}

pub(crate) fn archive_stream_config(ssh:&[String],ticket:&str,port:u16,state:&Path,owner:&str)->Result<String>{
    Ok(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"ssh":ssh,"ticket":ticket,"port":port,"executor_state":state,"owner_member":owner}))?))
}
pub fn archive_ssh(config:&str)->Result<()>{
    let v:Value=serde_json::from_slice(&URL_SAFE_NO_PAD.decode(config)?)?;
    let ssh:Vec<String>=serde_json::from_value(v["ssh"].clone())?;
    // The state path belongs to the receiving OS. Linux must not apply
    // Linux path rules to C:\ paths, and vice versa.
    let id=ticket_id(v["ticket"].as_str().context("缺少归档占用凭证。")?)?;
    let port=u16::try_from(v["port"].as_u64().context("缺少归档连接端口。")?)?;
    let state=PathBuf::from(v["executor_state"].as_str().context("缺少本机执行状态目录。")?);
    ensure!(state.is_absolute(),"本机执行状态目录无效。");
    super::resource_stream::client(&ssh,port,&id,b'A',&state,v["owner_member"].as_str().context("缺少资源所属成员身份。")?)
}

pub(super) fn serve_socket(state:&Path,id:&str,mode:u8,socket:std::net::TcpStream,stop:&std::sync::atomic::AtomicBool)->Result<()>{
    use std::{net::Shutdown,sync::atomic::Ordering,thread};
    // Register the real data process under the same admission lock used by
    // release/revocation. The inherited writer lease outlives this wrapper.
    let table=Table::open(state)?;
    let (folder,_guard,write)=table.session(state,id)?;
    let mut launch=if mode==b'A'{
        ensure!(write,"只读占用不能使用归档写入。");
        let mut launch=lifetime::Launch::new(&folder,"archive-stream",std::env::current_exe()?,true)?;
        launch.command().arg("__storage-helper").arg("--resource-archive").arg(ticket(state,id)?);
        launch
    }else{
        let server=server().context("本机未安装 OpenSSH SFTP 服务。")?;
        let mut launch=lifetime::Launch::new(&folder,"sftp-stream",server,true)?;
        if !write{launch.command().arg("-R");}
        launch
    };
    launch.command().stdout(Stdio::piped());
    let mut writer=launch.spawn(lifetime::Lease::Stderr)?;
    drop(table);
    let mut input=writer.input.take().context("缺少 SFTP 输入。")?;
    let mut output=writer.stdout().context("缺少 SFTP 输出。")?;
    let mut inbound=socket.try_clone()?;
    let mut outbound=socket.try_clone()?;
    outbound.set_write_timeout(Some(Duration::from_secs(30)))?;
    thread::scope(|scope|->Result<()>{
        let (tx,rx)=std::sync::mpsc::channel();
        let incoming=tx.clone();
        let upstream=scope.spawn(move||{
            let result=super::resource_stream::pump(&mut inbound,&mut input);
            drop(input);
            let status=match &result{
                Err(e) if matches!(e.kind(),io::ErrorKind::BrokenPipe|io::ErrorKind::ConnectionReset)=>Ok(()),
                other=>other.as_ref().map(|_|()).map_err(|e|e.to_string()),
            };
            let _=incoming.send(status);
            result
        });
        let downstream=scope.spawn(move||{
            let result=super::resource_stream::pump(&mut output,&mut outbound);
            let _=outbound.shutdown(if result.is_ok(){Shutdown::Write}else{Shutdown::Both});
            let _=tx.send(result.as_ref().map(|_|()).map_err(|e|e.to_string()));
            result
        });
        let result=(||->Result<std::process::ExitStatus>{
            let mut drain=None;
            loop{
                while let Ok(result)=rx.try_recv(){
                    result.map_err(anyhow::Error::msg)?;
                    drain.get_or_insert(std::time::Instant::now()+Duration::from_secs(10));
                }
                ensure!(!drain.is_some_and(|t|std::time::Instant::now()>=t),"资源数据会话关闭超时。");
                if folder.join("cancel").exists()||stop.load(Ordering::Acquire){
                    bail!("资源会话已取消。");
                }
                if let Some(status)=writer.poll()?{
                    // Preserve the final decline/error frame even when the
                    // archive helper returns a nonzero status.
                    return Ok(status);
                }
                thread::sleep(Duration::from_millis(30));
            }
        })();
        if result.is_err(){
            let _=socket.shutdown(Shutdown::Both);
            let _=writer.cancel();
        }else{
            // Drain the child's entire stdout, including the final SFTP
            // response, before the socket is closed.
            let _=socket.shutdown(Shutdown::Read);
        }
        let _=upstream.join();
        let out=downstream.join().map_err(|_|anyhow::anyhow!("SFTP 输出中断。"))?;
        let status=result?;
        out?;
        ensure!(status.success(),"受管数据会话失败。");
        Ok(())
    })
}

pub fn serve(state: &Path, id: &str) -> Result<()> {
    let server=server().context("本机未提供可验证的受管 SFTP 服务。")?;
    let table=Table::open(state)?;
    let (folder,_guard,write)=table.session(state,id)?;
    let mut launch=lifetime::Launch::new(&folder,"sftp",server,true)?;
    if !write {launch.command().arg("-R");}
    launch.command().stdout(Stdio::inherit());
    let mut writer=launch.spawn(lifetime::Lease::Stderr)?;
    drop(table);
    let mut input=writer.input.take().context("缺少 SFTP 输入。")?;
    // Never add a JSON frame to binary stdout. The native gate consumes only
    // its nonce, then the actual OpenSSH server sees the original SFTP stream.
    std::thread::spawn(move|| { let _=io::copy(&mut io::stdin().lock(),&mut input); });
    loop {
        if folder.join("cancel").exists() {writer.cancel()?;bail!("资源会话已取消。");}
        if let Some(code)=writer.poll()? {
            ensure!(code.success(),"SFTP 会话失败。");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn range_grant_rejects_same_length_same_time_replacement() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let path=tmp.path().join("source");
        let replacement=tmp.path().join("other");
        for (name,value) in [(&path,b'a'),(&replacement,b'b')] {
            let mut f=File::create(name)?;
            f.write_all(&[value])?;
            f.set_len(super::super::segmented::MIN_SIZE)?;
        }
        let modified=path.metadata()?.modified()?;
        File::options().write(true).open(&replacement)?
            .set_times(fs::FileTimes::new().set_modified(modified))?;
        let claims=[Claim::new(&path,false)?];
        let versions=read_versions(&claims)?;
        assert_eq!(versions.len(),1);
        check_versions(&claims,&versions)?;
        fs::remove_file(&path)?;
        fs::rename(&replacement,&path)?;
        assert_eq!(path.metadata()?.modified()?,modified);
        assert!(check_versions(&claims,&versions).is_err());
        Ok(())
    }

    #[test]
    fn forwarded_ticket_identity_is_independent_of_the_receivers_os()->Result<()>{
        let id="a".repeat(32);
        for state in ["/home/fixture/state",r"C:\Users\fixture\AppData\Local\state"]{
            let encoded=URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"state":state,"id":id}))?);
            assert_eq!(ticket_id(&encoded)?,id);
        }
        let invalid=URL_SAFE_NO_PAD.encode(br#"{"state":"/tmp","id":"../invalid"}"#);
        assert!(ticket_id(&invalid).is_err());
        Ok(())
    }
    #[cfg(windows)]
    #[test]
    fn windows_write_proof_compares_native_file_acl()->Result<()>{
        let tmp=tempfile::tempdir()?;
        let proof=Proof {native:tmp.path().join("witness"),wire:"/fixture".into(),token:"ab".repeat(16),write:true};
        fs::write(&proof.native,proof.token.as_bytes())?;
        fs::write(proof.challenge(),proof.token.chars().rev().collect::<String>())?;
        proof.verify()?;
        // Two files with identical bytes can have different inherited ACLs.
        // Disable inheritance on only the synthetic challenge, retaining the
        // copied ACEs so the test process can still read and remove it.
        let status=Command::new("icacls.exe").arg(proof.challenge()).arg("/inheritance:d").status()?;
        ensure!(status.success(),"无法设置 Windows ACL 测试夹具。");
        assert!(proof.verify().is_err());
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn write_proof_rejects_unequal_creation_permissions_even_when_tokens_match() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let tmp=tempfile::tempdir()?;
        let proof=Proof {native:tmp.path().join("witness"),wire:"/witness".into(),token:"ab".repeat(16),write:true};
        fs::write(&proof.native,proof.token.as_bytes())?;
        fs::write(proof.challenge(),proof.token.chars().rev().collect::<String>())?;
        fs::set_permissions(&proof.native,fs::Permissions::from_mode(0o644))?;
        fs::set_permissions(proof.challenge(),fs::Permissions::from_mode(0o644))?;
        proof.verify()?;
        fs::set_permissions(proof.challenge(),fs::Permissions::from_mode(0o600))?;
        let error=proof.verify().unwrap_err().to_string();
        assert!(error.contains("0644") && error.contains("0600"),"{error}");
        fs::set_permissions(proof.challenge(),fs::Permissions::from_mode(0o2644))?;
        assert!(proof.verify().is_err());
        Ok(())
    }
    #[test]
    fn proof_cleanup_only_removes_its_own_witnesses() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let mut proof=Proof{native:tmp.path().join("witness"),wire:"/fixture".into(),token:"ab".repeat(16),write:false};
        fs::write(&proof.native,proof.token.as_bytes())?;
        fs::write(proof.challenge(),b"unrelated file")?;
        proof.cleanup()?;
        assert!(!proof.native.exists());
        assert_eq!(fs::read(proof.challenge())?,b"unrelated file");
        proof.write=true;
        fs::write(&proof.native,b"replacement data")?;
        fs::write(proof.challenge(),proof.token.chars().rev().collect::<String>())?;
        assert!(proof.verify().is_err());
        proof.cleanup()?;
        assert_eq!(fs::read(&proof.native)?,b"replacement data");
        assert!(!proof.challenge().exists());
        Ok(())
    }
    #[test]
    fn physical_claims_share_reads_but_reject_overlapping_writes() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let dir=tmp.path().join("dir");fs::create_dir(&dir)?;
        let file=dir.join("file");fs::write(&file,b"x")?;
        let read=Claim::new(&dir,false)?;
        let other=Claim::new(&file,false)?;
        assert!(!read.conflict(&other)?);
        assert!(read.conflict(&Claim::new(&file,true)?)?);
        assert!(!read.conflict(&Claim::new(&tmp.path().join("separate"),true)?)?);
        let alias=tmp.path().join("hardlink");fs::hard_link(&file,&alias)?;
        assert!(other.conflict(&Claim::new(&alias,true)?)?);
        Ok(())
    }
    #[test]
    fn local_jobs_participate_in_owner_admission() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let file=tmp.path().join("a");fs::write(&file,b"x")?;
        let path=copy::canonical(&file)?;
        let jobs=vec![json!({"phase":"running","source_identity":["physical:local",path],
                            "target_identity":["sftp:peer/other","/other"]})];
        assert!(Table::check_jobs(&[Claim::new(&file,false)?],&jobs).is_ok());
        assert!(Table::check_jobs(&[Claim::new(&file,true)?],&jobs).is_err());
        Ok(())
    }
}
