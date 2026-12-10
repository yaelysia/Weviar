//! Domain membership with a signing identity and an OpenSSH login key per
//! enrollment. The Pigeons endpoint identifies the installation. Public checkpoints can travel over any member;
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
    collections::{BTreeMap, BTreeSet}, fs::{self, File}, io::{BufReader, Write},
    path::{Path, PathBuf}, process::Command, sync::{Arc, Mutex, OnceLock},
};

const NORMAL_PROOF_BYTES: usize = 4 << 20;
// The gateway frame is 8 MiB. Reserve room for removals, including their
// causal parents, without exhausting the frame used by existing peers.
const PROOF_LIMIT: usize = 7 << 20;
const MIGRATION_CONTEXT: &[u8] = b"Weviar/legacy-domain-union/v1\0";
const AUTH_CONTEXT: &[u8] = b"Weviar/member-session/v1\0";
const ENDED_CONTEXT: &[u8] = b"Weviar/admission-ended/v1\0";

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

fn ssh_field<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, remaining) = input.split_at_checked(4)?;
    let size = u32::from_be_bytes(length.try_into().ok()?) as usize;
    let (field, rest) = remaining.split_at_checked(size)?;
    *input=rest;
    Some(field)
}

fn key_line(s: &str, login: bool) -> bool {
    if s.len()>8192 {return false;}
    let Some((kind,data))=s.split_once(' ') else {return false;};
    let Ok(raw)=STANDARD.decode(data) else {return false;};
    let mut fields=raw.as_slice();
    if ssh_field(&mut fields)!=Some(kind.as_bytes()) {return false;}
    let valid=match kind {
        "ssh-ed25519"=>ssh_field(&mut fields).is_some_and(|v|v.len()==32),
        "ssh-rsa" if !login=>{
            // RFC 4251 positive mpints: leading zero is present only to
            // prevent a negative sign. OpenSSH verifies key strength at use.
            let positive=|v:&[u8]| match v {
                [0, b, ..]=>b & 0x80 != 0,
                [b, ..]=>*b != 0 && b & 0x80 == 0,
                []=>false,
            };
            ssh_field(&mut fields).is_some_and(positive) && ssh_field(&mut fields).is_some_and(positive)
        }
        "ecdsa-sha2-nistp256" | "ecdsa-sha2-nistp384" | "ecdsa-sha2-nistp521" if !login=>{
            let curve=&kind["ecdsa-sha2-".len()..];
            let bytes=match curve {"nistp256"=>65,"nistp384"=>97,_=>133};
            ssh_field(&mut fields)==Some(curve.as_bytes()) &&
                ssh_field(&mut fields).is_some_and(|v|v.len()==bytes && v.first()==Some(&4))
        }
        _=>false,
    };
    valid && fields.is_empty()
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

pub fn has_history(state:&Path)->Result<bool> {
    let dir=directory(state);
    Ok(dir.join("ledger.json").try_exists()? || dir.join("enrolled").try_exists()? ||
        // These persisted effects also identify installations of earlier
        // builds, before the independent committed-ledger marker existed.
        dir.join("ssh-projected").try_exists()? || dir.join("departures").try_exists()?)
}

pub(super) fn lock(state: &Path) -> Result<File> {
    let dir = directory(state);
    private_directory(&dir)?;
    let f = fs::OpenOptions::new().create(true).truncate(false).write(true).read(true)
        .open(dir.join("writer.lock"))?;
    f.lock()?;
    Ok(f)
}

fn signing_path(state:&Path, member:&str)->Result<PathBuf> {
    ensure!(hex_id(member,64),"成员签名公钥无效。");
    Ok(directory(state).join(format!("sign-{member}.pk8")))
}

// Called with the writer lock. A crash between publishing the descriptor and
// unlinking old credentials is recovered at startup or on the next join.
fn cleanup_rotated_keys(state:&Path, current:&Profile)->Result<()> {
    if !signing_path(state,&current.member)?.is_file() {return Ok(());}
    for entry in fs::read_dir(directory(state))? {
        let entry=entry?;
        let name=entry.file_name();
        let Some(name)=name.to_str() else {continue;};
        let old_signer=name.strip_prefix("sign-").and_then(|s|s.strip_suffix(".pk8"))
            .is_some_and(|id|hex_id(id,64) && id!=current.member);
        let old_login=name.strip_prefix("login-")
            .is_some_and(|id|hex_id(id,32) && id!=current.incarnation);
        if name=="member.pk8" || old_signer || old_login {
            match fs::remove_file(entry.path()) {
                Err(e) if e.kind()==std::io::ErrorKind::NotFound=>(),
                other=>other?,
            }
        }
    }
    Ok(())
}

fn read_signer(path:&Path)->Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_pkcs8(&fs::read(path)?).map_err(|_|anyhow!("本机成员私钥无效。"))
}

fn keys(state: &Path) -> Result<Ed25519KeyPair> {
    let dir=directory(state);
    let bootstrap=dir.join("member.pk8");
    let descriptor=dir.join("profile.json");
    if descriptor.try_exists()? {
        let saved:Profile=serde_json::from_reader(File::open(descriptor)?)?;
        let keyed=signing_path(state,&saved.member)?;
        let path=if keyed.try_exists()? {keyed} else {bootstrap};
        let key=read_signer(&path).context("本机成员签名密钥缺失或损坏。")?;
        ensure!(saved.member==hex(key.public_key().as_ref()),"成员签名私钥与已保存的入域身份不匹配。");
        return Ok(key);
    }
    ensure!(!has_history(state)?, "本机已登记的入域身份资料缺失，请恢复原状态目录。");
    if !bootstrap.try_exists()? {
        private_directory(&dir)?;
        let generated=Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .map_err(|_|anyhow!("无法生成本机成员签名密钥。"))?;
        let mut tmp=tempfile::NamedTempFile::new_in(&dir)?;
        tmp.write_all(generated.as_ref())?;
        tmp.as_file().sync_all()?;
        match tmp.persist_noclobber(&bootstrap) {
            Ok(_) => (),
            Err(e) if e.error.kind()==std::io::ErrorKind::AlreadyExists => (),
            Err(e) =>return Err(e.error.into()),
        }
    }
    read_signer(&bootstrap)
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

fn end_path(state:&Path,endpoint:&str,member:&str,incarnation:&str)->Result<PathBuf> {
    ensure!(hex_id(endpoint,64) && hex_id(member,64) && hex_id(incarnation,32), "退域回执身份无效。");
    Ok(directory(state).join("ended").join(format!("{member}-{incarnation}.sig")))
}

fn verify_ended(endpoint:&str,member:&str,incarnation:&str,sig:&str)->Result<()> {
    verify_prefixed(member,ENDED_CONTEXT,&serde_json::to_vec(&(endpoint,member,incarnation))?,sig)
}

pub fn verify_ended_receipt(profile:&Profile,sig:&str)->Result<()> {
    verify_ended(&profile.endpoint,&profile.member,&profile.incarnation,sig)
}

fn saved_end(path:&Path,endpoint:&str,member:&str,incarnation:&str)->Result<Option<String>> {
    let signature=match fs::read_to_string(path) {
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(None),
        result=>result?,
    };
    verify_ended(endpoint,member,incarnation,&signature)?;
    Ok(Some(signature))
}

// The caller has verified a retirement for this exact locally installed
// profile and holds the writer lock. The receipt authorizes no other action.
fn record_end(state:&Path,p:&Profile)->Result<Option<String>> {
    let path=end_path(state,&p.endpoint,&p.member,&p.incarnation)?;
    if let Some(sig)=saved_end(&path,&p.endpoint,&p.member,&p.incarnation)? {return Ok(Some(sig));}
    let named=signing_path(state,&p.member)?;
    let bootstrap=directory(state).join("member.pk8");
    let source=if named.try_exists()? {named} else {bootstrap};
    // Losing a previous private key cannot prevent a fresh, explicit entry.
    if !source.try_exists()? {return Ok(None);}
    let bytes=fs::read(source)?;
    let Ok(key)=Ed25519KeyPair::from_pkcs8(&bytes) else {return Ok(None);};
    if hex(key.public_key().as_ref())!=p.member {return Ok(None);}
    let message=serde_json::to_vec(&(&p.endpoint,&p.member,&p.incarnation))?;
    let signature=STANDARD.encode(key.sign(&payload(ENDED_CONTEXT,&message)).as_ref());
    private_directory(path.parent().unwrap())?;
    durable_replace(&path,signature.as_bytes())?;
    Ok(Some(signature))
}

pub fn ended_receipt(state:&Path,endpoint:&str,member:&str,incarnation:&str)->Result<Option<String>> {
    let path=end_path(state,endpoint,member,incarnation)?;
    if let Some(sig)=saved_end(&path,endpoint,member,incarnation)? {return Ok(Some(sig));}
    let _guard=lock(state)?;
    // The descriptor may have already rotated while this request waited.
    if let Some(sig)=saved_end(&path,endpoint,member,incarnation)? {return Ok(Some(sig));}
    let Some(local)=current_profile(state)? else {return Ok(None);};
    if local.endpoint!=endpoint || local.member!=member || local.incarnation!=incarnation {return Ok(None);}
    let Some(data)=load(state)? else {return Ok(None);};
    if !data.view.removed.contains(&Instance::from(&local)) {return Ok(None);}
    record_end(state,&local)
}

pub fn identity_path(state: &Path, incarnation: &str) -> Result<PathBuf> {
    ensure!(hex_id(incarnation,32), "入域代次无效。");
    Ok(directory(state).join(format!("login-{incarnation}")))
}

pub(super) fn host_keys(port: u16) -> Result<Vec<String>> {
    ensure!(port != 0, "SSH 端口无效。");
    let out = transport::scan_local_host_keys(port, 7)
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
            ensure!(local_member(state)? == p.member, "本机签名身份与入域资料不匹配。");
            ensure!(identity_path(state,&p.incarnation)?.is_file(), "本次入域的 SSH 私钥缺失，请退出后重新加入。");
            cleanup_rotated_keys(state,p)?;
            return Ok(p.clone());
        }
    }
    // A stored copy of a retired control credential cannot sign for the
    // next enrollment, even when the Pigeons endpoint is unchanged.
    if let Some(retired)=&prior {record_end(state,retired)?;}
    let fresh=prior.as_ref().map(|_|Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_|anyhow!("无法生成新代次的成员签名私钥。"))).transpose()?;
    let member=if let Some(pk8)=&fresh {
        let signing=Ed25519KeyPair::from_pkcs8(pk8.as_ref()).map_err(|_|anyhow!("新签名私钥无效。"))?;
        hex(signing.public_key().as_ref())
    } else {local_member(state)?};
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
    fs::OpenOptions::new().write(true).open(&key)?.sync_all()?;
    fs::rename(key, &dest)?;
    if let Some(pk8)=fresh {
        if let Err(error)=durable_replace(&signing_path(state,&profile.member)?,pk8.as_ref()) {
            let _=fs::remove_file(&dest);
            return Err(error);
        }
    }
    if let Err(e) = durable_replace(&directory(state).join("profile.json"), &serde_json::to_vec(&profile)?) {
        // A directory flush can fail after the profile has already been renamed.
        // Preserve the login key whenever the new identity is visible on disk.
        let persisted=fs::read(directory(state).join("profile.json")).ok()
            .and_then(|v|serde_json::from_slice::<Profile>(&v).ok()).is_some_and(|p|p==profile);
        if !persisted {
            let _=fs::remove_file(&dest);
            if prior.is_some() {let _=fs::remove_file(signing_path(state,&profile.member)?);}
        }
        return Err(e);
    }
    if prior.is_some() {cleanup_rotated_keys(state,&profile)?;}
    Ok(profile)
}

struct Snapshot {
    proof: Proof,
    view: View,
    wire: OnceLock<Result<WireSnapshot, String>>,
    history: OnceLock<Vec<Profile>>,
}
#[derive(Clone)]
pub(super) struct WireSnapshot {
    pub value: Arc<Value>,
    pub digest: String,
}
impl Snapshot {
    fn wire(&self) -> Result<WireSnapshot> {
        self.wire.get_or_init(|| {
            // Serialize and hash exactly once, including simultaneous first
            // handshakes. Preserve the original v1 JSON Value wire format.
            let value = serde_json::to_value(&self.proof).map_err(|e| e.to_string())?;
            let mut hasher = Sha256::new();
            serde_json::to_writer(&mut hasher, &value).map_err(|e| e.to_string())?;
            Ok(WireSnapshot {value: Arc::new(value), digest:hex(&hasher.finalize())})
        }).as_ref().cloned().map_err(|error| anyhow!("{error}"))
    }
}
struct Cached { path: PathBuf, stamp: super::FileStamp, data:Arc<Snapshot> }
static CACHE: Mutex<Option<Cached>> = Mutex::new(None);


fn verified_view(proof:&Proof)->Result<View> {
    let view=proof.verify()?;
    let bytes=serde_json::to_vec(proof)?.len();
    if bytes>NORMAL_PROOF_BYTES || proof.entries.len()>ledger::CHANGE_LIMIT {
        // Independently generated branches cannot consume the reserve by
        // arriving in separate packets or by retiring the same identity twice.
        // A withdrawal entry has at most 558 fixed bytes plus 67 per parent.
        // The first local retirement may span every head, each next has one.
        let remaining=view.members.keys().filter(|k|!view.removed.contains(*k)).count();
        let reserve=if remaining==0 {0} else {768*remaining + 67*proof.heads().len()};
        ensure!(proof.entries.len()+remaining<=ledger::LIMIT && bytes+reserve<=PROOF_LIMIT,
            "织域没有足够空间保存所有现有身份的撤权记录。");
    }
    Ok(view)
}

fn checked(proof: Proof) -> Result<Snapshot> {
    let view=verified_view(&proof)?;
    Ok(Snapshot {proof,view,wire:OnceLock::new(),history:OnceLock::new()})
}

// The privileged Windows helper must never persist anything through the
// user-owned mesh directory. Verify its inputs without the node's state cache.
#[cfg(windows)]
pub(super) fn readonly_grant_roster(
    proof: impl std::io::Read,
    profile: impl std::io::Read,
) -> Result<(String, Profile, Vec<Profile>, BTreeSet<String>, bool)> {
    let saved = checked(serde_json::from_reader(proof.take(PROOF_LIMIT as u64 + 1))?)?;
    let local: Profile = serde_json::from_reader(profile.take(65536))?;
    local.validate()?;
    let retired = saved.view.removed.contains(&Instance::from(&local)) &&
        saved.view.members.get(&Instance::from(&local)).is_some_and(|p| p.same_enrollment(&local));
    Ok((saved.proof.domain, local, saved.view.active(), saved.proof.entries.into_keys().collect(), retired))
}

fn load(state:&Path) -> Result<Option<Arc<Snapshot>>> {
    let path = directory(state).join("ledger.json");
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let file = match File::open(&path) {
        Ok(f) => f,
        Err(e) => {
            if cache.as_ref().is_some_and(|c| c.path == path) { *cache = None; }
            if e.kind()==std::io::ErrorKind::NotFound {
                ensure!(!has_history(state)?, "本机已登记的织域名册缺失，请恢复原状态目录。");
                return Ok(None);
            }
            return Err(e.into());
        }
    };
    ensure!(file.metadata()?.len() <= PROOF_LIMIT as u64, "织域名册过大。");
    // Share cold verification as well as the derived wire snapshot. Never
    // retain a read handle after this load (Windows atomic replacement).
    let stamp = super::snapshot_stamp(&file);
    if let Some(c) = cache.as_ref().filter(|c| c.path == path && Some(c.stamp) == stamp) {
        return Ok(Some(Arc::clone(&c.data)));
    }
    if cache.as_ref().is_some_and(|c| c.path == path) { *cache = None; }
    let proof = serde_json::from_reader(BufReader::new(file))?;
    let data = Arc::new(checked(proof)?);
    mark_enrolled(state)?;
    if let Some(stamp) = stamp {
        *cache = Some(Cached {path,stamp,data:Arc::clone(&data)});
    }
    Ok(Some(data))
}

/// An acknowledged membership change must survive a power loss. Ordinary
/// caches can use transport::atomic; roster writes also flush the file and
/// directory entry before the network layer sends its acknowledgement.
pub(super) fn durable_replace(path:&Path, bytes:&[u8])->Result<()> {
    let parent=path.parent().context("名册路径缺少目录。")?;
    let mut tmp=tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        tmp.persist(path)?;
        File::open(parent)?.sync_all()?;
    }
    #[cfg(windows)]
    {
        use std::{os::windows::ffi::OsStrExt,thread,time::{Duration,Instant}};
        use windows_sys::Win32::Storage::FileSystem::{MoveFileExW,MOVEFILE_REPLACE_EXISTING,MOVEFILE_WRITE_THROUGH};
        let src:Vec<_>=tmp.path().as_os_str().encode_wide().chain([0]).collect();
        let dst:Vec<_>=path.as_os_str().encode_wide().chain([0]).collect();
        let end=Instant::now()+Duration::from_secs(1);
        loop {
            if unsafe{MoveFileExW(src.as_ptr(),dst.as_ptr(),MOVEFILE_REPLACE_EXISTING|MOVEFILE_WRITE_THROUGH)}!=0 {break;}
            let e=std::io::Error::last_os_error();
            if !matches!(e.raw_os_error(),Some(5 | 32 | 33)) || Instant::now()>=end {return Err(e.into());}
            thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(())
}

fn mark_enrolled(state:&Path)->Result<()> {
    // Pending applications already have a profile and gateway. Only an
    // installation that has committed a valid ledger gets this marker.
    let path=directory(state).join("enrolled");
    if !path.try_exists()? { durable_replace(&path,b"1\n")?; }
    Ok(())
}

fn save(state:&Path, proof: &Proof) -> Result<()> {
    let bytes = serde_json::to_vec(proof)?;
    ensure!(bytes.len() <= PROOF_LIMIT, "织域名册过大。");
    durable_replace(&directory(state).join("ledger.json"),&bytes)?;
    mark_enrolled(state)?;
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
fn permits(view:&View,endpoint:&str,member:&str,incarnation:&str)->bool {
    let id=Instance{member:member.to_owned(),incarnation:incarnation.to_owned()};
    view.permits(&id) && view.members.get(&id).is_some_and(|p|p.endpoint==endpoint)
}
pub fn enrollments_active(state:&Path, local:&Profile, remote:&Profile)->Result<bool> {
    let Some(s)=load(state)? else {return Ok(false);};
    Ok([local,remote].iter().all(|p|permits(&s.view,&p.endpoint,&p.member,&p.incarnation)))
}
pub(super) fn export_for_snapshot(state:&Path,local:&Profile,endpoint:&str,member:&str,incarnation:&str)->Result<WireSnapshot> {
    let s=load(state)?.context("本机尚未加入织域。")?;
    ensure!(permits(&s.view,&local.endpoint,&local.member,&local.incarnation) &&
        permits(&s.view,endpoint,member,incarnation),"成员身份已变化，无法提供现役名册。");
    s.wire()
}
pub fn export_for(state:&Path,local:&Profile,endpoint:&str,member:&str,incarnation:&str)->Result<Value> {
    Ok((*export_for_snapshot(state,local,endpoint,member,incarnation)?.value).clone())
}
pub(super) fn export_snapshot(state:&Path) -> Result<WireSnapshot> {
    load(state)?.context("本机尚未加入织域。")?.wire()
}
pub fn export(state:&Path) -> Result<Value> {
    Ok((*export_snapshot(state)?.value).clone())
}
pub(super) fn roster_revision(state:&Path) -> Result<Option<(String, Vec<Profile>, Vec<Profile>, Vec<Profile>, String)>> {
    let Some(s) = load(state)? else { return Ok(None); };
    Ok(Some((s.proof.domain.clone(),s.view.active(),history_of(&s).to_vec(),s.view.conflicted(),s.wire()?.digest)))
}
pub fn history(state:&Path) -> Result<Vec<Profile>> {
    Ok(load(state)?.map_or_else(Vec::new, |s| history_of(&s).to_vec()))
}

pub fn roster(state:&Path)->Result<Option<(String, Vec<Profile>, Vec<Profile>, Vec<Profile>)>> {
    Ok(load(state)?.map(|s| (s.proof.domain.clone(),s.view.active(),history_of(&s).to_vec(),s.view.conflicted())))
}

fn history_of(s:&Snapshot)->&[Profile] {
    s.history.get_or_init(|| {
        // Historical enrollments are an immutable derivative of this proof.
        // Repeated handshakes and project list requests need not rebuild it.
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
    })
}
pub fn known(state:&Path,endpoint:&str)->Result<bool>{
    Ok(load(state)?.is_some_and(|s|history_of(&s).iter().any(|p|p.endpoint==endpoint)))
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
    verified_view(&proof)?;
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
    verified_view(&proof)?;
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
    ensure!(!history_of(&data).iter().any(|p|!p.same_enrollment(applicant) &&
        (p.member==applicant.member || p.public_key==applicant.public_key)),
        "重新入域需要新的成员签名公钥和 SSH 登录公钥。");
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
    if let Some(current)=current_profile(state)? {cleanup_rotated_keys(state,&current)?;}
    let local=local_member(state)?;
    let Some(p)=data.view.active().into_iter().find(|p|p.member==local) else {return Ok(false);};
    if p.control_port==port {return Ok(false);}
    append(state,&data,Change::ControlPort(port))?;
    Ok(true)
}

pub fn retire(state:&Path,endpoint:&str,incarnation:&str)->Result<()>{
    retire_with_member(state,endpoint,incarnation,None)
}

pub fn retire_with_member(state:&Path,endpoint:&str,incarnation:&str,member:Option<&str>)->Result<()>{
    let _lock=lock(state)?;
    let data=load(state)?.context("本机尚未加入织域。")?;
    let mut candidates=data.view.members.values().filter(|p|p.endpoint==endpoint && p.incarnation==incarnation
        && member.is_none_or(|m|p.member==m));
    let p=candidates.next().context("入域身份已变化，请刷新成员列表。")?;
    ensure!(candidates.next().is_none(),"存在重名的入域身份，请在冲突列表中选择签名身份。");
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
    let mut seen=BTreeSet::new();
    let mut pending:Vec<_>=proof.entries.iter().filter_map(|(id,e)| {
        (e.checkpoint.actor==actor && matches!(&e.checkpoint.change,Change::Confirm{members:m} if *m==members))
            .then_some(id.as_str())
    }).collect();
    while let Some(id)=pending.pop() {
        if seen.insert(id) {
            pending.extend(proof.entries[id].checkpoint.parents.iter().map(String::as_str));
        }
    }
    // Another confirmation or a changed port needs no receipt. An actual
    // membership/union event needs one even when the visible list is unchanged.
    let already=proof.entries.iter().all(|(id,e)|seen.contains(id.as_str()) ||
        matches!(e.checkpoint.change,Change::Confirm{..}|Change::ControlPort(_)));
    if !already {
        let event=signed(state,Checkpoint{domain:proof.domain.clone(),parents:proof.heads(),actor,
            change:Change::Confirm{members}})?;
        let id=event.id()?;
        proof.entries.insert(id.clone(),event);
        if ordinary_write_fits(&proof)? {
            verified_view(&proof)?;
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
    merge_bound(state,remote,None)
}
pub fn merge_from_active(state:&Path,remote:&Value,endpoint:&str,member:&str,incarnation:&str)->Result<bool> {
    merge_bound(state,remote,Some((endpoint,member,incarnation)))
}
fn merge_bound(state:&Path,remote:&Value,sender:Option<(&str,&str,&str)>)->Result<bool> {
    let remote=decode(remote)?;
    let _lock=lock(state)?;
    let local=load(state)?.context("本机尚未加入织域。")?;
    let (next,changed)=combined(&local,remote)?;
    if let Some((endpoint,member,incarnation))=sender {
        ensure!(permits(&next.view,endpoint,member,incarnation),"发送此名册的成员授权已经失效。");
    }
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
    departure_proof(state,profile,false)
}

pub fn self_departure_proof(state:&Path, profile:&Profile)->Result<Option<Value>> {
    departure_proof(state,profile,true)
}

fn departure_proof(state:&Path, profile:&Profile, self_only:bool)->Result<Option<Value>> {
    let Some(s)=load(state)? else {return Ok(None);};
    let instance=Instance::from(profile);
    if !s.view.removed.contains(&instance){return Ok(None);}
    let Some((id,_))=s.proof.entries.iter().find(|(_,e)|
        (!self_only || e.checkpoint.actor==instance) && matches!(&e.checkpoint.change,Change::Remove(key) if key==&instance))
        else{return Ok(None);};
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
mod tests;

pub fn standalone_active(remote:&Value)->Result<Vec<Profile>> {
    Ok(checked(decode(remote)?)?.view.active())
}

pub fn verify_removal(remote:&Value, profile:&Profile)->Result<bool> {
    verify_departure(remote,profile,false)
}

pub fn verify_self_departure(remote:&Value,profile:&Profile)->Result<bool> {
    verify_departure(remote,profile,true)
}

fn verify_departure(remote:&Value, profile:&Profile,self_only:bool)->Result<bool> {
    let p=decode(remote)?;
    let view=verified_view(&p)?;
    let key=Instance::from(profile);
    let heads=p.heads();
    Ok(view.members.get(&key).is_some_and(|p|p.same_enrollment(profile)) &&
        view.removed.contains(&key) && heads.len()==1 && heads.first().is_some_and(|id| {
            let event=&p.entries[id].checkpoint;
            (!self_only || event.actor==key) && matches!(&event.change,Change::Remove(t) if t==&key)
        }))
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
    verified_view(&proof)?;
    save(state,&proof)
}
