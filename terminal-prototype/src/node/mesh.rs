//! Domain membership with one signing identity per installation and an OpenSSH
//! login key per enrollment. Public checkpoints can travel over any member;
//! local signing keys, SSH keys and application state never enter the wire proof.
mod ledger;
use self::ledger::{Change, Checkpoint, Consent, Instance, Proof, Signed, View};
use super::{private_directory, transport, update};
use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::{rand::SystemRandom, signature::{self, Ed25519KeyPair, KeyPair}};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet}, fs::{self, File}, io::Write,
    path::{Path, PathBuf}, process::Command, sync::{Arc, Mutex},
    time::SystemTime,
};

const NORMAL_PROOF_BYTES: usize = 4 << 20;
// The gateway frame is 8 MiB. Reserve room for removals, including their
// causal parents, without exhausting the frame used by existing peers.
const PROOF_LIMIT: usize = 7 << 20;
const MIGRATION_CONTEXT: &[u8] = b"Weviar/legacy-domain-union/v1\0";
const AUTH_CONTEXT: &[u8] = b"Weviar/member-session/v1\0";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub endpoint: String,
    pub member: String,
    pub incarnation: String,
    pub ssh_user: String,
    #[serde(default = "default_control_port", skip_serializing_if = "is_default_port")]
    pub control_port: u16,
    pub public_key: String,
    pub host_keys: Vec<String>,
    pub name: String,
}

fn default_control_port() -> u16 { 18769 }
fn is_default_port(port:&u16) -> bool { *port == default_control_port() }

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn hex_id(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn member_bytes(s: &str) -> Result<[u8; 32]> {
    ensure!(hex_id(s, 64), "成员公钥无效。");
    let mut out = [0u8; 32];
    for (i,b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i*2..i*2+2], 16)?;
    }
    Ok(out)
}
fn hash(bytes: &[u8]) -> String { hex(&Sha256::digest(bytes)) }

fn key_line(s: &str, login: bool) -> bool {
    if s.len() > 8192 { return false; }
    let Some((kind, data)) = s.split_once(' ') else { return false; };
    if kind != "ssh-ed25519" && (login || !matches!(kind, "ssh-rsa" | "ecdsa-sha2-nistp256"
        | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521")) { return false; }
    let Ok(raw) = STANDARD.decode(data) else { return false; };
    let b = kind.as_bytes();
    raw.len() > b.len() + 4 && raw[..4] == (b.len() as u32).to_be_bytes()
        && &raw[4..4+b.len()] == b && (kind != "ssh-ed25519"
            || (raw.len() == 51 && raw[15..19] == 32u32.to_be_bytes()))
}

impl Profile {
    pub fn same_enrollment(&self, other: &Self) -> bool {
        self.member == other.member && self.incarnation == other.incarnation && self.endpoint == other.endpoint
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(hex_id(&self.endpoint, 64) && hex_id(&self.member, 64)
            && hex_id(&self.incarnation, 32), "成员身份无效。");
        ensure!(self.control_port != 0, "成员控制端口无效。");
        ensure!(!self.ssh_user.is_empty() && self.ssh_user.len() <= 64
            && self.ssh_user.bytes().enumerate().all(|(i,b)| b.is_ascii_alphanumeric()
                || b == b'_' || i > 0 && matches!(b,b'-'|b'.')), "成员 SSH 账户无效。");
        ensure!(self.name.chars().count() <= 80 && !self.name.chars().any(char::is_control), "成员名称无效。");
        ensure!(key_line(&self.public_key,true) && !self.host_keys.is_empty()
            && self.host_keys.len() <= 16 && self.host_keys.iter().all(|s| key_line(s,false)),
            "成员 SSH 公钥或主机密钥无效。");
        Ok(())
    }
}

fn directory(state: &Path) -> PathBuf { state.join("mesh") }

fn lock(state: &Path) -> Result<File> {
    let dir = directory(state);
    private_directory(&dir)?;
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).read(true)
        .open(dir.join("writer.lock"))?;
    f.lock()?;
    Ok(f)
}

fn keys(state: &Path) -> Result<Ed25519KeyPair> {
    let dir = directory(state);
    let path = dir.join("member.pk8");
    if !path.try_exists()? {
        ensure!(!dir.join("ledger.json").try_exists()? && !dir.join("profile.json").try_exists()?,
            "本机成员签名密钥缺失，无法使用原入域身份。");
        private_directory(&dir)?;
        let generated = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_| anyhow!("无法生成本机成员签名密钥。"))?;
        let mut tmp = tempfile::NamedTempFile::new_in(&dir)?;
        tmp.write_all(generated.as_ref())?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&path) {
            Ok(_) => (),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.error.into()),
        }
    }
    Ed25519KeyPair::from_pkcs8(&fs::read(path)?).map_err(|_| anyhow!("本机成员私钥无效。"))
}

pub fn local_member(state: &Path) -> Result<String> { Ok(hex(keys(state)?.public_key().as_ref())) }

fn payload(context: &[u8], message: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(context.len() + message.len());
    out.extend_from_slice(context);
    out.extend_from_slice(message);
    out
}
fn sign_prefixed(state: &Path, context: &[u8], message: &[u8]) -> Result<String> {
    Ok(STANDARD.encode(keys(state)?.sign(&payload(context,message)).as_ref()))
}
fn verify_prefixed(member: &str, context: &[u8], message: &[u8], sig: &str) -> Result<()> {
    ensure!(sig.len() == 88, "成员签名长度无效。");
    signature::UnparsedPublicKey::new(&signature::ED25519, member_bytes(member)?)
        .verify(&payload(context,message), &STANDARD.decode(sig)?)
        .map_err(|_| anyhow!("成员签名校验失败。"))
}
pub fn sign(state: &Path, data: &[u8]) -> Result<String> { sign_prefixed(state, AUTH_CONTEXT, data) }
pub fn verify(member: &str, data: &[u8], signature: &str) -> Result<()> {
    verify_prefixed(member, AUTH_CONTEXT, data, signature)
}

pub fn identity_path(state: &Path, incarnation: &str) -> Result<PathBuf> {
    ensure!(hex_id(incarnation,32), "入域代次无效。");
    Ok(directory(state).join(format!("login-{incarnation}")))
}

fn host_keys(port: u16) -> Result<Vec<String>> {
    ensure!(port != 0, "SSH 端口无效。");
    let out = update::output(Command::new(transport::ssh_program("ssh-keyscan"))
        .args(["-T","3","-p",&port.to_string(),"127.0.0.1"]), 7, 256 << 10)
        .context("无法取得本机 SSH 主机公钥，请检查 SSH 接入端口。")?;
    let found: BTreeSet<_> = String::from_utf8(out)?.lines().filter_map(|row| {
        let mut fields = row.split_ascii_whitespace();
        let host = fields.next()?;
        if host.starts_with('#') { return None; }
        let key = format!("{} {}",fields.next()?,fields.next()?);
        (fields.next().is_none() && key_line(&key,false)).then_some(key)
    }).collect();
    ensure!(!found.is_empty(), "本机 SSH 服务没有返回可用的主机公钥。");
    Ok(found.into_iter().collect())
}

pub fn current_profile(state: &Path) -> Result<Option<Profile>> {
    let path = directory(state).join("profile.json");
    if !path.try_exists()? { return Ok(None); }
    let p: Profile = serde_json::from_reader(File::open(path)?)?;
    p.validate()?;
    let saved = load(state)?;
    let effective = saved.as_ref().and_then(|s| s.view.members.get(&Instance::from(&p)));
    Ok(Some(effective.filter(|current| current.same_enrollment(&p)).cloned().unwrap_or(p)))
}

pub fn profile(state: &Path, endpoint: &str, account: &str, name: &str, ssh_port: u16, control_port:u16) -> Result<Profile> {
    ensure!(hex_id(endpoint,64), "请先启动本机接入以取得设备 ID。");
    let _lock = lock(state)?;
    let prior = current_profile(state)?;
    let ledger = load(state)?;
    if let Some(p) = &prior {
        if !ledger.as_ref().is_some_and(|s| s.view.removed.contains(&Instance::from(p))) {
            ensure!(p.endpoint == endpoint && p.ssh_user == account,
                "本机连接身份已变化，请先退出旧入域身份。");
            return Ok(p.clone());
        }
    }
    let member = local_member(state)?;
    let host_keys = host_keys(ssh_port)?;
    let mut random = [0u8;16];
    getrandom::getrandom(&mut random).map_err(|e|anyhow!("{e}"))?;
    let incarnation = hex(&random);
    let dest = identity_path(state,&incarnation)?;
    // Generate and validate the key before publishing the new incarnation.
    // Temporary keypairs self-clean if ssh-keygen or the final write fails.
    let temp = tempfile::tempdir_in(directory(state))?;
    let key = temp.path().join("login");
    update::output(Command::new(transport::ssh_program("ssh-keygen"))
        .args(["-q","-t","ed25519","-N","","-C","weviar-member","-f"]).arg(&key), 10, 65536)?;
    let text = fs::read_to_string(temp.path().join("login.pub"))?;
    let public_key = text.split_ascii_whitespace().take(2).collect::<Vec<_>>().join(" ");
    let profile = Profile { endpoint:endpoint.into(), member, incarnation, ssh_user:account.into(),control_port,
        public_key, host_keys, name:name.into() };
    profile.validate()?;
    fs::rename(key, &dest)?;
    if let Err(e) = super::write_json(&directory(state).join("profile.json"), &serde_json::to_value(&profile)?) {
        let _ = fs::remove_file(&dest);
        return Err(e);
    }
    if let Some(p) = prior { let _ = fs::remove_file(identity_path(state,&p.incarnation)?); }
    Ok(profile)
}

struct Snapshot { proof: Proof, view: View }
struct Cached { path: PathBuf, file:same_file::Handle, stamp: SystemTime, len:u64, data:Arc<Snapshot> }
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);

fn checked(proof: Proof) -> Result<Snapshot> {
    let view = proof.verify()?;
    Ok(Snapshot {proof,view})
}

fn load(state:&Path) -> Result<Option<Arc<Snapshot>>> {
    let path = directory(state).join("ledger.json");
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    ensure!(meta.len() <= PROOF_LIMIT as u64, "织域名册过大。");
    let stamp = meta.modified()?;
    let handle = same_file::Handle::from_file(file.try_clone()?)?;
    let cached = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(c) = cached.as_ref().filter(|c| c.path==path && c.file==handle && c.len==meta.len() && c.stamp==stamp) {
        return Ok(Some(Arc::clone(&c.data)));
    }
    drop(cached);
    let data = Arc::new(checked(serde_json::from_reader(file)?)?);
    *CACHE.lock().unwrap_or_else(|e|e.into_inner()) = Some(Cached {path,file:handle,stamp,len:meta.len(),data:Arc::clone(&data)});
    Ok(Some(data))
}

fn save(state:&Path, proof: &Proof) -> Result<()> {
    let bytes = serde_json::to_vec(proof)?;
    ensure!(bytes.len() <= PROOF_LIMIT, "织域名册过大。");
    transport::atomic(&directory(state).join("ledger.json"),&bytes,false)?;
    *CACHE.lock().unwrap_or_else(|e|e.into_inner()) = None;
    Ok(())
}
fn decode(value:&Value) -> Result<Proof> {
    ensure!(value.get("entries").and_then(Value::as_object).is_some_and(|e| !e.is_empty() && e.len() <= ledger::LIMIT),
        "织域名册格式无效。");
    let bytes=serde_json::to_vec(value)?;
    ensure!(bytes.len() <= PROOF_LIMIT,"织域名册过大。");
    Ok(serde_json::from_slice(&bytes)?)
}
pub fn domain(state:&Path) -> Result<Option<String>> {
    Ok(load(state)?.map(|s|s.proof.domain.clone()))
}
pub fn active(state:&Path) -> Result<Vec<Profile>> {
    Ok(load(state)?.map_or_else(Vec::new,|s|s.view.active()))
}
pub fn enrollments_active(state:&Path, local:&Profile, remote:&Profile)->Result<bool> {
    let Some(s)=load(state)? else {return Ok(false);};
    Ok([local, remote].iter().all(|p| {
        let id=Instance::from(*p);
        s.view.permits(&id) && s.view.members.get(&id).is_some_and(|m|m.same_enrollment(p))
    }))
}
pub fn export(state:&Path) -> Result<Value> {
    Ok(serde_json::to_value(&load(state)?.context("本机尚未加入织域。")?.proof)?)
}
pub fn history(state:&Path) -> Result<Vec<Profile>> {
    Ok(load(state)?.map_or_else(Vec::new, |s| history_of(&s)))
}

pub fn roster(state:&Path)->Result<Option<(String, Vec<Profile>, Vec<Profile>)>> {
    Ok(load(state)?.map(|s| (s.proof.domain.clone(),s.view.active(),history_of(&s))))
}

fn history_of(s:&Snapshot)->Vec<Profile> {
    let mut known=BTreeMap::new();
    for entry in s.proof.entries.values() {
        if let Change::Create(p)|Change::Migrate(p)|Change::Include(p)=&entry.checkpoint.change {
            known.insert(Instance::from(p),p.clone());
        }
    }
    for (id, profile) in &s.view.members {
        known.insert(id.clone(),profile.clone());
    }
    known.into_values().collect()
}
pub fn known(state:&Path,endpoint:&str)->Result<bool>{
    Ok(history(state)?.iter().any(|p|p.endpoint==endpoint))
}
pub fn last_profile(state:&Path,endpoint:&str)->Result<Option<Profile>>{
    if let Some(p)=active(state)?.into_iter().find(|p|p.endpoint==endpoint){return Ok(Some(p));}
    Ok(load(state)?.and_then(|s|s.view.latest.get(endpoint).cloned()))
}

fn signed(state:&Path, c: Checkpoint) -> Result<Signed> {
    ensure!(c.actor.member == local_member(state)?, "本机不是签名设备。");
    let signature=sign_prefixed(state,ledger::CONTEXT,&serde_json::to_vec(&c)?)?;
    Ok(Signed {checkpoint:c, signature})
}

pub fn create(state:&Path, local:&Profile)->Result<()> { create_inner(state,local,false) }
pub fn seed(state:&Path, local:&Profile)->Result<()> { create_inner(state,local,true) }
fn create_inner(state:&Path, local:&Profile, automatic:bool)->Result<()> {
    local.validate()?;
    let _lock=lock(state)?;
    ensure!(current_profile(state)?.as_ref()==Some(local),"入域资料与本机不匹配。");
    if let Some(old)=load(state)? {
        if old.view.active().iter().any(|p|p==local){return Ok(());}
        ensure!(!automatic,"旧网络不能自动重新加入已退出的织域。");
        ensure!(!old.view.active().iter().any(|p|p.member==local.member),"本机已加入织域。");
        ensure!(!old.view.removed.contains(&Instance::from(local)), "请为重新入域生成新的身份。");
    }
    let event=signed(state,Checkpoint{domain:String::new(),parents:BTreeSet::new(),actor:Instance::from(local),
        change:if automatic {Change::Migrate(local.clone())} else {Change::Create(local.clone())}})?;
    let domain=event.id()?;
    let proof=Proof{version:1,domain:domain.clone(),entries:BTreeMap::from([(domain,event)])};
    proof.verify()?;
    save(state,&proof)
}

fn with_change(state:&Path, s:&Snapshot, change:Change)->Result<Proof> {
    let normal = !matches!(change,Change::Remove(_));
    let actor=local_member(state)?;
    let p=s.view.active().into_iter().find(|p|p.member==actor).context("本机已退出或不属于该织域。")?;
    let event=signed(state,Checkpoint{domain:s.proof.domain.clone(),parents:s.proof.heads(),actor:Instance::from(&p),change})?;
    let mut proof=s.proof.clone();
    proof.entries.insert(event.id()?,event);
    if normal {
        ensure!(ordinary_write_fits(&proof)?, "织域普通变更历史已满，保留空间只用于撤权。");
    }
    proof.verify()?;
    Ok(proof)
}

fn ordinary_write_fits(proof:&Proof)->Result<bool> {
    Ok(proof.entries.len() <= ledger::CHANGE_LIMIT && serde_json::to_vec(proof)?.len() <= NORMAL_PROOF_BYTES)
}

fn append(state:&Path, s:&Snapshot, change:Change)->Result<()> {
    let proof=with_change(state,s,change)?;
    save(state,&proof)
}

/// The applicant must durably accept the prospective roster before the
/// admitting device installs its grants. A failed handshake leaves no entry.
pub fn admission_offer(state:&Path, local:&Profile, applicant:&Profile)->Result<Value> {
    applicant.validate()?;
    let _lock=lock(state)?;
    let data=load(state)?.context("本机尚未加入织域。")?;
    let active=data.view.active();
    ensure!(local.member==local_member(state)? && active.iter().any(|p|p.same_enrollment(local)),
        "接纳期间本机入域身份已变化。");
    if active.iter().any(|p|p.same_enrollment(applicant)) {
        ensure!(active.iter().any(|p|p==applicant),"入域资料与已有成员不一致。");
        return Ok(serde_json::to_value(&data.proof)?);
    }
    Ok(serde_json::to_value(with_change(state,&data,Change::Include(applicant.clone()))?)?)
}

#[cfg(test)]
pub fn admit(state:&Path, applicant:&Profile)->Result<()> {
    let _lock=lock(state)?;
    let data=load(state)?.context("本机尚未加入织域。")?;
    append(state,&data,Change::Include(applicant.clone()))
}

/// Port changes are signed by the affected installation. Existing SSH login
/// and host-key pins keep their enrollment identity.
pub fn update_control_port(state:&Path, port:u16)->Result<bool> {
    ensure!(port!=0, "成员控制端口无效。");
    if load(state)?.is_none() { return Ok(false); }
    let _guard=lock(state)?;
    let data=load(state)?.context("织域名册已变化。")?;
    let local=local_member(state)?;
    let Some(p)=data.view.active().into_iter().find(|p|p.member==local) else {return Ok(false);};
    if p.control_port==port {return Ok(false);}
    append(state,&data,Change::ControlPort(port))?;
    Ok(true)
}

pub fn retire(state:&Path,endpoint:&str,incarnation:&str)->Result<()>{
    let _lock=lock(state)?;
    let data=load(state)?.context("本机尚未加入织域。")?;
    let p = data.view.members.values().find(|p|p.endpoint==endpoint && p.incarnation==incarnation)
        .context("入域身份已变化，请刷新成员列表。")?;
    let key=Instance::from(p);
    if data.view.removed.contains(&key){return Ok(());}
    append(state,&data,Change::Remove(key))
}

fn combined(local:&Snapshot, remote:Proof)->Result<(Snapshot,bool)>{
    ensure!(remote.canonical()? == remote.domain, "远端织域标识无效。");
    let mut proof=local.proof.clone();
    let changed=proof.union(&remote)?;
    let mut merged=checked(proof)?;
    let mut allowed=local.proof.roots();
    let roots=merged.proof.roots();
    while allowed.len()<roots.len() {
        let before=allowed.len();
        for (a,b) in &merged.view.witnessed_unions {
            if allowed.contains(a) || allowed.contains(b) {
                allowed.insert(a.clone());
                allowed.insert(b.clone());
            }
        }
        if allowed.len()==before {break;}
    }
    let mut changed=changed;
    if allowed.len()!=roots.len() {
        // Already committed domain unions are permanent. A late proposal from
        // a retired migration signer cannot bring in an unfamiliar root until
        // a prior member confirms it. Independent withdrawals still converge.
        merged.proof.retain_roots(&allowed)?;
        changed=merged.proof.entries.len()!=local.proof.entries.len();
        merged=checked(merged.proof)?;
    }
    ensure!(local.view.removed.is_subset(&merged.view.removed),"名册更新试图恢复已退役身份。");
    Ok((merged,changed))
}
fn save_confirmed(state:&Path, snapshot:Snapshot)->Result<()> {
    let local=local_member(state)?;
    let Some(actor)=snapshot.view.active().iter().find(|p|p.member==local).map(Instance::from) else {
        return save(state,&snapshot.proof);
    };
    let members:BTreeSet<_>=snapshot.view.active().iter().map(Instance::from).collect();
    let mut proof=snapshot.proof;
    let already=proof.entries.values().any(|e|e.checkpoint.actor==actor &&
        matches!(&e.checkpoint.change,Change::Confirm{members:m} if *m==members));
    if !already {
        let event=signed(state,Checkpoint{domain:proof.domain.clone(),parents:proof.heads(),actor,
            change:Change::Confirm{members}})?;
        let id=event.id()?;
        proof.entries.insert(id.clone(),event);
        if ordinary_write_fits(&proof)? {
            proof.verify()?;
        } else {
            // This receipt is optional. A nearly full roster still accepts
            // the mandatory signed changes, particularly withdrawals.
            proof.entries.remove(&id);
        }
    }
    save(state,&proof)
}

pub fn preview(state:&Path, remote:&Value)->Result<Vec<Profile>> {
    let local=load(state)?.context("本机尚未加入织域。")?;
    Ok(combined(&local,decode(remote)?)?.0.view.active())
}
pub fn merge(state:&Path, remote:&Value)->Result<bool> {
    let remote=decode(remote)?;
    let _lock=lock(state)?;
    let local=load(state)?.context("本机尚未加入织域。")?;
    let (next,changed)=combined(&local,remote)?;
    if changed {save_confirmed(state,next)?;}
    Ok(changed)
}
/// Only call after authenticating an explicit local enrollment request, or an
/// existing management-account migration channel. Ordinary sync uses merge.
pub fn adopt(state:&Path, remote:&Value, local:&Profile)->Result<()> {
    let remote=decode(remote)?;
    let _lock=lock(state)?;
    ensure!(local.member==local_member(state)? && current_profile(state)?.as_ref()==Some(local),
        "名册与待接纳的本机资料不匹配。");
    let next=match load(state)? {
        Some(old) if old.proof.domain==remote.domain => combined(&old,remote)?.0,
        Some(old) => {
            ensure!(!old.view.active().iter().any(|p|p.member==local.member),"本机已加入其他织域。");
            checked(remote)?
        }
        None=>checked(remote)?,
    };
    ensure!(next.view.active().iter().any(|p|p==local),"织域名册没有包含本次入域身份。");
    save_confirmed(state,next)
}

/// Supply only the causal history needed for this specific departure. Never
/// disclose the current roster or later admissions to a revoked session.
pub fn removal_proof(state:&Path, profile:&Profile)->Result<Option<Value>> {
    let Some(s)=load(state)? else {return Ok(None);};
    let instance=Instance::from(profile);
    if !s.view.removed.contains(&instance){return Ok(None);}
    let Some((id,_))=s.proof.entries.iter().find(|(_,e)|matches!(&e.checkpoint.change,Change::Remove(key) if key==&instance)) else{return Ok(None);};
    let mut pending=vec![id.as_str()];
    let mut entries=BTreeMap::new();
    while let Some(h)=pending.pop(){
        if entries.contains_key(h){continue;}
        let entry=&s.proof.entries[h];
        pending.extend(entry.checkpoint.parents.iter().map(String::as_str));
        entries.insert(h.to_owned(),entry.clone());
    }
    let mut result=Proof{version:1,domain:String::new(),entries};
    result.domain=result.canonical()?;
    Ok(Some(serde_json::to_value(result)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(seed:u8)->String {
        let mut bytes=b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        bytes.extend([seed;32]);
        format!("ssh-ed25519 {}",STANDARD.encode(bytes))
    }
    fn participant(state:&Path, endpoint:u8, generation:u8)->Profile {
        let member=local_member(state).unwrap();
        let p=Profile{
            endpoint:hex(&[endpoint;32]),member,incarnation:hex(&[generation;16]),
            ssh_user:"fixture".into(),control_port:18769, public_key:key(endpoint.wrapping_add(generation)),
            host_keys:vec![key(endpoint)], name:format!("fixture-{endpoint}"),
        };
        super::super::write_json(&directory(state).join("profile.json"),&json!(p)).unwrap();
        p
    }

    #[test]
    fn offline_roster_is_portable_and_old_retirement_does_not_revoke_rejoin() {
        let a=tempfile::tempdir().unwrap();
        let b=tempfile::tempdir().unwrap();
        let c=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),10,1);
        let pb=participant(b.path(),20,1);
        let pc=participant(c.path(),30,1);
        create(a.path(),&pa).unwrap();
        admit(a.path(),&pb).unwrap();
        adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
        admit(a.path(),&pc).unwrap();
        let admission=export(a.path()).unwrap();
        adopt(c.path(),&admission,&pc).unwrap();
        // Only B and C are available. No direct SSH trust or original issuer
        // is needed to validate the transferable state.
        assert_eq!(preview(b.path(),&export(c.path()).unwrap()).unwrap().len(),3);
        merge(b.path(),&export(c.path()).unwrap()).unwrap();
        retire(b.path(),&pc.endpoint,&pc.incarnation).unwrap();
        let withdrawal=removal_proof(b.path(),&pc).unwrap().unwrap();
        merge(c.path(),&withdrawal).unwrap();
        assert!(!active(c.path()).unwrap().contains(&pc));
        merge(c.path(),&admission).unwrap();
        let new_pc=participant(c.path(),30,2);
        admit(b.path(),&new_pc).unwrap();
        adopt(c.path(),&export(b.path()).unwrap(),&new_pc).unwrap();
        merge(c.path(),&withdrawal).unwrap();
        assert!(active(c.path()).unwrap().contains(&new_pc));
        assert!(!active(c.path()).unwrap().contains(&pc));
        assert!(retire(b.path(),&new_pc.endpoint,&pc.incarnation).is_ok());
        assert!(active(b.path()).unwrap().contains(&new_pc));
        retire(b.path(),&pa.endpoint,&pa.incarnation).unwrap();
        merge(c.path(),&export(b.path()).unwrap()).unwrap();
        assert!(active(c.path()).unwrap().contains(&new_pc));
        assert!(!active(c.path()).unwrap().contains(&pa));
    }

    #[test]
    fn provisional_admission_does_not_grant_access_until_committed() {
        let a=tempfile::tempdir().unwrap();
        let b=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),1,1);
        let pb=participant(b.path(),2,1);
        create(a.path(),&pa).unwrap();
        let before=export(a.path()).unwrap();
        let offer=admission_offer(a.path(),&pa,&pb).unwrap();
        assert_eq!(export(a.path()).unwrap(),before);
        assert!(!active(a.path()).unwrap().contains(&pb));
        adopt(b.path(),&offer,&pb).unwrap();
        merge(a.path(),&export(b.path()).unwrap()).unwrap();
        assert!(active(a.path()).unwrap().contains(&pb));
        retire(b.path(),&pa.endpoint,&pa.incarnation).unwrap();
        merge(a.path(),&export(b.path()).unwrap()).unwrap();
        assert!(admission_offer(a.path(),&pa,&pb).is_err());
    }

    #[test]
    fn changed_control_port_reaches_offline_member_and_keeps_key_identity() {
        let a=tempfile::tempdir().unwrap();
        let b=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),1,1);
        let pb=participant(b.path(),2,1);
        create(a.path(),&pa).unwrap();
        admit(a.path(),&pb).unwrap();
        adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
        let previous=export(b.path()).unwrap();
        assert!(update_control_port(a.path(),19876).unwrap());
        assert!(!update_control_port(a.path(),19876).unwrap());
        let local=current_profile(a.path()).unwrap().unwrap();
        assert!(local.same_enrollment(&pa));
        assert_eq!(local.control_port,19876);
        merge(b.path(),&export(a.path()).unwrap()).unwrap();
        merge(a.path(),&previous).unwrap();
        for state in [a.path(),b.path()] {
            let changed=last_profile(state,&pa.endpoint).unwrap().unwrap();
            assert_eq!(changed.control_port,19876);
            assert_eq!(changed.public_key,pa.public_key);
            assert_eq!(changed.host_keys,pa.host_keys);
        }
    }

    #[test]
    fn independent_withdrawals_survive_offline_merge_and_remain_portable() {
        let a=tempfile::tempdir().unwrap();
        let b=tempfile::tempdir().unwrap();
        let c=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),1,1);
        let pb=participant(b.path(),2,1);
        let pc=participant(c.path(),3,1);
        create(a.path(),&pa).unwrap();
        admit(a.path(),&pb).unwrap();
        admit(a.path(),&pc).unwrap();
        adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
        adopt(c.path(),&export(a.path()).unwrap(),&pc).unwrap();
        retire(b.path(),&pc.endpoint,&pc.incarnation).unwrap();
        retire(a.path(),&pb.endpoint,&pb.incarnation).unwrap();
        let left=export(b.path()).unwrap();
        let right=export(a.path()).unwrap();
        merge(b.path(),&right).unwrap();
        merge(a.path(),&left).unwrap();
        for state in [a.path(),b.path()] {
            assert_eq!(active(state).unwrap(),vec![pa.clone()]);
            let removal=removal_proof(state,&pc).unwrap().unwrap();
            assert!(verify_removal(&removal,&pc).unwrap());
            merge(c.path(),&removal).unwrap();
            assert!(!active(c.path()).unwrap().contains(&pc));
        }
    }

    #[test]
    fn ordinary_capacity_preserves_retirement_and_offline_delivery() {
        let a=tempfile::tempdir().unwrap();
        let b=tempfile::tempdir().unwrap();
        let c=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),1,1);
        let pb=participant(b.path(),2,1);
        let pc=participant(c.path(),3,1);
        create(a.path(),&pa).unwrap();
        admit(a.path(),&pb).unwrap();
        let mut full=decode(&export(a.path()).unwrap()).unwrap();
        let mut parents=full.heads();
        let members=BTreeSet::from([Instance::from(&pa),Instance::from(&pb)]);
        while full.entries.len()<ledger::CHANGE_LIMIT {
            let receipt=signed(a.path(),Checkpoint {domain:full.domain.clone(),
                parents,actor:Instance::from(&pa),change:Change::Confirm {members:members.clone()}}).unwrap();
            let id=receipt.id().unwrap();
            full.entries.insert(id.clone(),receipt);
            parents=BTreeSet::from([id]);
        }
        save(a.path(),&full).unwrap();
        let published=export(a.path()).unwrap();
        adopt(b.path(),&published,&pb).unwrap();
        assert_eq!(export(b.path()).unwrap(),published);
        assert!(admission_offer(a.path(),&pa,&pc).is_err());
        retire(a.path(),&pb.endpoint,&pb.incarnation).unwrap();
        let proof=removal_proof(a.path(),&pb).unwrap().unwrap();
        assert!(verify_removal(&proof,&pb).unwrap());
        merge(b.path(),&proof).unwrap();
        assert_eq!(active(b.path()).unwrap(),vec![pa]);
    }

    #[test]
    fn missing_signing_key_does_not_silently_replace_an_enrolled_identity() {
        let node=tempfile::tempdir().unwrap();
        let local=participant(node.path(),1,1);
        create(node.path(),&local).unwrap();
        fs::remove_file(directory(node.path()).join("member.pk8")).unwrap();
        assert!(local_member(node.path()).is_err());
        assert!(sign(node.path(),b"member-session").is_err());
        assert!(!directory(node.path()).join("member.pk8").exists());
        assert!(active(node.path()).unwrap().contains(&local));
    }

    #[test]
    fn independent_additions_merge_and_unauthorized_state_is_rejected(){
        let a=tempfile::tempdir().unwrap();let b=tempfile::tempdir().unwrap();
        let c=tempfile::tempdir().unwrap();let d=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),1,1);let pb=participant(b.path(),2,1);
        let pc=participant(c.path(),3,1);let pd=participant(d.path(),4,1);
        create(a.path(),&pa).unwrap();admit(a.path(),&pb).unwrap();
        adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
        admit(a.path(),&pc).unwrap();admit(b.path(),&pd).unwrap();
        let a_branch=export(a.path()).unwrap();let b_branch=export(b.path()).unwrap();
        merge(a.path(),&b_branch).unwrap();merge(b.path(),&a_branch).unwrap();
        // Different nodes may attest the same roster independently. A final
        // anti-entropy exchange carries those receipts without creating more.
        merge(a.path(),&export(b.path()).unwrap()).unwrap();
        merge(b.path(),&export(a.path()).unwrap()).unwrap();
        assert_eq!(export(a.path()).unwrap(),export(b.path()).unwrap());
        assert_eq!(active(b.path()).unwrap().len(),4);
        let mut bad=a_branch;
        let changes=bad["entries"].as_object_mut().unwrap();
        changes.values_mut().next().unwrap()["signature"]="invalid".into();
        assert!(adopt(c.path(),&bad,&pc).is_err());
        assert!(adopt(c.path(),&b_branch,&pc).is_err());
        create(c.path(),&pc).unwrap();
        assert!(merge(b.path(),&export(c.path()).unwrap()).is_err());
        let sig=sign(b.path(),b"challenge").unwrap();
        assert!(verify(&pb.member,b"challenge",&sig).is_ok());
        assert!(verify(&pa.member,b"challenge",&sig).is_err());
        assert!(verify_prefixed(&pb.member,ledger::CONTEXT,b"challenge",&sig).is_err());
    }

    #[test]
    fn independent_roster_confirmation_survives_retirement_of_the_original_terminal() {
        let a=tempfile::tempdir().unwrap(); let b=tempfile::tempdir().unwrap();
        let c=tempfile::tempdir().unwrap(); let d=tempfile::tempdir().unwrap();
        let e=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),10,1); let pb=participant(b.path(),20,1);
        let pc=participant(c.path(),30,1); let pd=participant(d.path(),40,1);
        let pe=participant(e.path(),50,1);
        create(a.path(),&pa).unwrap();
        admit(a.path(),&pb).unwrap(); admit(a.path(),&pd).unwrap();
        let old_roster=export(a.path()).unwrap();
        adopt(b.path(),&old_roster,&pb).unwrap(); adopt(d.path(),&old_roster,&pd).unwrap();

        admit(a.path(),&pc).unwrap();
        let c_joined=export(a.path()).unwrap();
        adopt(c.path(),&c_joined,&pc).unwrap();
        admit(c.path(),&pe).unwrap();
        // D independently verified the complete roster with C and E. A can
        // now disappear permanently. B has not yet seen either enrollment.
        merge(d.path(),&export(c.path()).unwrap()).unwrap();
        let seen_by_d=export(d.path()).unwrap();
        retire(b.path(),&pa.endpoint,&pa.incarnation).unwrap();
        let withdrawal=export(b.path()).unwrap();
        merge(b.path(),&c_joined).unwrap();
        merge(b.path(),&seen_by_d).unwrap();
        merge(d.path(),&withdrawal).unwrap();
        for node in [b.path(), d.path()] {
            let roster=active(node).unwrap();
            assert!(roster.contains(&pc) && roster.contains(&pe));
            assert!(!roster.contains(&pa));
        }
    }

    #[test]
    fn disconnected_migration_cohorts_converge_through_one_legacy_owner_channel() {
        let a=tempfile::tempdir().unwrap(); let b=tempfile::tempdir().unwrap();
        let c=tempfile::tempdir().unwrap(); let d=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),10,1); let pb=participant(b.path(),20,1);
        let pc=participant(c.path(),30,1); let pd=participant(d.path(),40,1);
        seed(a.path(),&pa).unwrap(); seed(b.path(),&pb).unwrap();
        admit(a.path(),&pc).unwrap(); adopt(c.path(),&export(a.path()).unwrap(),&pc).unwrap();
        admit(b.path(),&pd).unwrap(); adopt(d.path(),&export(b.path()).unwrap(),&pd).unwrap();
        // A alone can SSH to B. B returns consent; no SSH from B to A.
        let offer=migration_consent(b.path(),&domain(a.path()).unwrap().unwrap()).unwrap();
        assert!(unify_migration(a.path(),&offer,&pc.endpoint).is_err());
        unify_migration(a.path(),&offer,&pb.endpoint).unwrap();
        let merged=export(a.path()).unwrap();
        // The bridge endpoints need not be online when C and D meet later.
        merge(b.path(),&merged).unwrap();
        merge(d.path(),&export(b.path()).unwrap()).unwrap();
        merge(c.path(),&export(d.path()).unwrap()).unwrap();
        assert_eq!(active(c.path()).unwrap().len(),4);
        assert_eq!(domain(c.path()).unwrap(),domain(d.path()).unwrap());
        retire(d.path(),&pb.endpoint,&pb.incarnation).unwrap();
        let later=export(d.path()).unwrap();
        merge(c.path(),&later).unwrap();
        assert!(active(c.path()).unwrap().contains(&pa));
        assert!(active(c.path()).unwrap().contains(&pd));
        assert!(!active(c.path()).unwrap().contains(&pb));
        assert!(verify_removal(&removal_proof(c.path(),&pb).unwrap().unwrap(),&pb).unwrap());
        assert!(admit(c.path(),&pb).is_err());
    }

    #[test]
    fn unrelated_roots_are_not_authority_and_explicit_domains_do_not_coalesce() {
        let a=tempfile::tempdir().unwrap(); let b=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),10,1); let pb=participant(b.path(),20,1);
        create(a.path(),&pa).unwrap(); seed(b.path(),&pb).unwrap();
        assert!(merge(a.path(),&export(b.path()).unwrap()).is_err());
        assert!(merge(b.path(),&export(a.path()).unwrap()).is_err());
        let original=domain(a.path()).unwrap().unwrap();
        let offer=migration_consent(a.path(),&domain(b.path()).unwrap().unwrap()).unwrap();
        unify_migration(b.path(),&offer,&pa.endpoint).unwrap();
        assert_eq!(domain(b.path()).unwrap().unwrap(),original);
        let c=tempfile::tempdir().unwrap(); let pc=participant(c.path(),30,1);
        create(c.path(),&pc).unwrap();
        let offer=migration_consent(c.path(),&original).unwrap();
        assert!(unify_migration(b.path(),&offer,&pc.endpoint).is_err());
    }

    #[test]
    fn stale_signer_cannot_authorize_after_withdrawal_and_departure_proof_is_scoped(){
        let a=tempfile::tempdir().unwrap(); let b=tempfile::tempdir().unwrap();
        let c=tempfile::tempdir().unwrap(); let d=tempfile::tempdir().unwrap();
        let pa=participant(a.path(),10,1); let pb=participant(b.path(),20,1);
        let pc=participant(c.path(),30,1); let pd=participant(d.path(),40,1);
        create(a.path(),&pa).unwrap();admit(a.path(),&pb).unwrap();
        adopt(b.path(),&export(a.path()).unwrap(),&pb).unwrap();
        retire(a.path(),&pb.endpoint,&pb.incarnation).unwrap();
        admit(b.path(),&pd).unwrap();
        merge(a.path(),&export(b.path()).unwrap()).unwrap();
        assert!(!active(a.path()).unwrap().contains(&pd));
        admit(a.path(),&pc).unwrap();
        let proof=removal_proof(a.path(),&pb).unwrap().unwrap();
        assert!(!serde_json::to_string(&proof).unwrap().contains(&pc.member));
        assert_eq!(checked(decode(&proof).unwrap()).unwrap().view.active(), vec![pa]);
    }
}

pub fn standalone_active(remote:&Value)->Result<Vec<Profile>> {
    Ok(checked(decode(remote)?)?.view.active())
}

pub fn verify_removal(remote:&Value, profile:&Profile)->Result<bool> {
    let p=decode(remote)?;
    let view=p.verify()?;
    let key=Instance::from(profile);
    let heads=p.heads();
    Ok(view.removed.contains(&key) && heads.len()==1 && heads.first().is_some_and(|id|
        matches!(&p.entries[id].checkpoint.change,Change::Remove(t) if t==&key)))
}

// Invoked only over the old verified owner-account management transport.
// The two domain decisions bind both roots and their observed causal frontiers.
pub fn migration_consent(state:&Path, target:&str)->Result<Value>{
    ensure!(hex_id(target,64),"迁入目标织域无效。");
    let data=load(state)?.context("尚未建立织域。")?;
    let local=local_member(state)?;
    let p=data.view.active().into_iter().find(|p|p.member==local).context("本机已退役。")?;
    ensure!(data.proof.domain!=target,"织域已经一致。");
    let mut c=Consent{domain:data.proof.domain.clone(),target:target.into(),actor:Instance::from(&p),
        heads:data.proof.heads(),signature:String::new()};
    c.signature=sign_prefixed(state,MIGRATION_CONTEXT,&c.message()?)?;
    Ok(serde_json::json!({"proof":data.proof,"consent":c}))
}

pub fn unify_migration(state:&Path, remote:&Value, expected_endpoint:&str)->Result<()>{
    let _guard=lock(state)?;
    let local=load(state)?.context("尚未建立织域。")?;
    let other=checked(decode(&remote["proof"])?)?;
    let consent:Consent=serde_json::from_value(remote["consent"].clone())?;
    let peer=other.view.active().into_iter().find(|p|p.endpoint==expected_endpoint &&
        Instance::from(p)==consent.actor).context("迁入签名设备与原连接不一致。")?;
    let has_identity = |snapshot:&Snapshot, profile:&Profile| {
        snapshot.proof.entries.values().any(|entry| match &entry.checkpoint.change {
            Change::Create(p) | Change::Migrate(p) | Change::Include(p) =>
                p.endpoint==profile.endpoint || p.member==profile.member,
            _=>false,
        })
    };
    ensure!(!has_identity(&local,&peer) || local.view.active().contains(&peer),
        "旧连接不能替换或恢复已退役的成员。");
    let member=local_member(state)?;
    let own=local.view.active().into_iter().find(|p|p.member==member).context("本机已退役。")?;
    ensure!(!has_identity(&other,&own) || other.view.active().contains(&own), "本机已在对端织域退役或更换身份。");
    ensure!(consent.target==local.proof.domain && consent.domain==other.proof.domain
        && consent.heads==other.proof.heads(),"迁入签名与织域版本不匹配。");
    let lh=local.proof.heads();
    let parents=lh.union(&consent.heads).cloned().collect();
    let event=signed(state,Checkpoint {domain:local.proof.domain.clone(), parents, actor:Instance::from(&own),
        change:Change::Unify {local_heads:lh, remote:consent}})?;
    let mut proof=local.proof.clone();
    proof.union(&other.proof)?;
    proof.entries.insert(event.id()?,event);
    ensure!(ordinary_write_fits(&proof)?, "织域普通变更历史已满，保留空间只用于撤权。");
    proof.verify()?;
    save(state,&proof)
}
