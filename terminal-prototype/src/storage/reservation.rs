//! Account-local physical path claims shared by the node and native SFTP
//! helpers. The coordinator never holds a registry lock across a peer RPC.
use super::{copy, dispatch_receipt, lifetime, runtime, rclone};
use crate::node::{self, mesh};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs::{self, File, OpenOptions}, io, path::{Path, PathBuf}, process::Stdio, time::Duration};

const PREPARE_TTL: f64 = 180.0;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MemberRef {
    pub device: String,
    pub member: String,
    pub incarnation: String,
    pub account: String,
}
impl From<&mesh::Profile> for MemberRef {
    fn from(p: &mesh::Profile) -> Self {
        Self {device:p.endpoint.clone(),member:p.member.clone(),incarnation:p.incarnation.clone(),account:p.ssh_user.clone()}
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
        ensure!(mesh::active(state)?.iter().any(|p| Self::from(p) == *self), "织域成员身份或账户已变化。");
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
    pub created: f64,
    pub phase: String,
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
    pub(crate) fn reap(&self, state: &Path) -> Result<()> {
        for mut grant in self.grants()? {
            let folder = self.dir(&grant.id)?;
            let expired = grant.phase == "reserved" && runtime::now()-grant.created > PREPARE_TTL;
            let revoked = grant.owner.check(state).is_err() || grant.executor.check(state).is_err();
            if expired || revoked {
                grant.phase = "cancelled".into();
                save(&folder.join("grant.json"),&grant)?;
            }
            let sealed = matches!(grant.phase.as_str(),"sealing"|"cancelled");
            if sealed && !live_sessions(&folder, grant.phase=="cancelled")? {
                fs::remove_dir_all(folder)?;
            } else if !sealed {
                // Reap completed per-connection records without releasing the
                // whole grant. Rclone/segmented downloads may reconnect.
                let _ = live_sessions(&folder,false)?;
            }
        }
        Ok(())
    }

    pub(crate) fn busy(&self) -> Result<bool> { Ok(!self.grants()?.is_empty()) }

    pub(crate) fn check(&self, claims: &[Claim], except: Option<&str>) -> Result<()> {
        for grant in self.grants()? {
            if except==Some(grant.id.as_str()) {continue;}
            for a in &grant.claims {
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
                          claims: Vec<Claim>, jobs: &[Value]) -> Result<Grant> {
        ensure!(dispatch_receipt::valid_id(request_id),"无效的资源请求编号。");
        ensure!(!claims.is_empty() && claims.len()<=4,"无效的资源占用范围。");
        let owner=MemberRef::local(state)?;
        executor.check(state)?;
        self.reap(state)?;
        for grant in self.grants()? {
            if grant.executor==executor && grant.request_id==request_id {
                ensure!(grant.owner==owner && grant.claims==claims && matches!(grant.phase.as_str(),"reserved"|"active"),"同一资源请求已变更或结束。");
                return Ok(grant);
            }
        }
        self.check(&claims,None)?;
        Self::check_jobs(&claims,jobs)?;
        let id=rclone::token()?;
        let folder=self.dir(&id)?;
        node::private_directory(&folder)?;
        let grant=Grant {id,request_id:request_id.into(),owner,executor,claims,created:runtime::now(),phase:"reserved".into()};
        save(&folder.join("grant.json"),&grant)?;
        Ok(grant)
    }

    pub(crate) fn release(&self, state: &Path, id: &str, executor: &MemberRef, cancel: bool) -> Result<bool> {
        let Some(mut grant)=self.get(id)? else {return Ok(true)};
        ensure!(&grant.executor==executor,"资源占用所属执行节点不匹配。");
        // The current member check is also done by the caller; revoked work is
        // handled locally by reap, never re-authorized through a stale ticket.
        executor.check(state)?;
        let folder=self.dir(id)?;
        if grant.phase!="cancelled" {
            grant.phase=if cancel {"cancelled"} else {"sealing"}.into();
            save(&folder.join("grant.json"),&grant)?;
        }
        let done=!live_sessions(&folder,grant.phase=="cancelled")?;
        if done {fs::remove_dir_all(folder)?;}
        Ok(done)
    }

    /// Register a session before GO while admission is locked. The returned
    /// worker lock remains held for the entire wrapper lifetime; the actual
    /// process also holds a writer lease and a recoverable identity.
    fn session(&self, state: &Path, id: &str) -> Result<(PathBuf,File,bool)> {
        let mut grant=self.get(id)?.context("资源占用已释放或不存在。")?;
        ensure!(matches!(grant.phase.as_str(),"reserved"|"active"),"资源占用已结束。");
        ensure!(grant.phase!="reserved" || runtime::now()-grant.created<=PREPARE_TTL,"资源占用已过期。");
        grant.executor.check(state)?;
        grant.owner.check(state)?;
        ensure!(grant.owner==MemberRef::local(state)?,"资源所属节点已变化。");
        let parent=self.dir(id)?;
        let folder=parent.join("sessions").join(rclone::token()?);
        node::private_directory(&folder)?;
        let guard=lock(&folder.join("worker.lock"))?;
        grant.phase="active".into();
        save(&parent.join("grant.json"),&grant)?;
        Ok((folder,guard,grant.claims.iter().any(|c|c.write)))
    }
}

/// Only use the installed native OpenSSH server; never rclone serve sftp.
/// Windows remote-exec binary transport needs separate verification before
/// this capability is advertised there. Windows can still execute local jobs.
pub(crate) fn server() -> Option<PathBuf> {
    #[cfg(unix)]
    { ["/usr/lib/openssh/sftp-server","/usr/libexec/sftp-server","/usr/lib/ssh/sftp-server"]
        .iter().map(PathBuf::from).find(|p|p.is_file()) }
    #[cfg(not(unix))]
    { None }
}

/// Internal native CLI. The state locator comes from the owner's authenticated
/// reservation response; the grant is looked up in that account's state.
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
