//! Project this installation's SSH grants without rewriting user-owned entries.
use super::{mesh::Profile, private_directory, state_id, transport};
#[cfg(windows)]
pub(super) mod windows_grants;
// Revision 2 reads signed v2 member profiles while retaining v1 checkpoints.
#[cfg(any(windows, test))]
const PROJECTION_REVISION: u32 = 2;
#[cfg(any(windows, test))]
fn projection_reader_current(revision: u32) -> bool { revision >= PROJECTION_REVISION }
#[cfg(any(windows, test))]
fn projection_reader_guard(state: &Path, revision: u32, projects: bool) -> Result<Option<fs::File>> {
    ensure!(revision >= 1, "SSH 公钥授权助手版本过旧。");
    if projection_reader_current(revision) || !projects { return Ok(None); }
    // Revision 1 can still maintain an unchanged v1 fabric. Hold the existing
    // roster writer lock until its job finishes: a concurrent v2 publication
    // must not turn an empty projection into the old helper's corrupt-roster
    // cleanup path and remove previously authorized keys.
    let guard = super::mesh::lock(state)?;
    let snapshot = super::mesh::export_snapshot(state)?;
    ensure!(snapshot.value["version"] == 1, "SSH 公钥授权助手不支持此版本成员名册。");
    Ok(Some(guard))
}
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::{BTreeMap, BTreeSet}, fs, io::{Read, Seek, Write}, path::{Path, PathBuf}};

fn location() -> Result<(PathBuf, bool)> {
    #[cfg(windows)]
    {
        use std::process::Command;
        let groups = super::update::output(Command::new("whoami.exe").args(["/groups","/fo","csv","/nh"]),5,1<<20)?;
        if String::from_utf8_lossy(&groups).contains("S-1-5-32-544") {
            let p = windows_grants::shared_file()?;
            return Ok((p, true));
        }
    }
    Ok((std::env::home_dir().context("无法确定 SSH 主目录。")?.join(".ssh/authorized_keys"), false))
}

pub(super) type LegacyGrants = BTreeMap<String, BTreeSet<String>>;

// Authorization is an OS projection, not just a function of the ledger.
// Check the actual grant inputs and protected helper receipts before reusing
// a successful projection. Unknown metadata is never a cache hit.
pub(super) struct ProjectionStamp(Vec<(PathBuf, Option<super::FileStamp>)>);

pub(super) fn grant_file_stamp(path: &Path) -> Option<Option<super::FileStamp>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    if !meta.is_file() { return None; }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)] {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)] {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES};
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 { return None; }
        // The non-elevated node may read attributes but not the shared keys.
        options.access_mode(FILE_READ_ATTRIBUTES).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() { return None; }
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        if file.metadata().ok()?.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    super::snapshot_stamp(&file).map(Some)
}

impl ProjectionStamp {
    fn capture(paths: Vec<PathBuf>) -> Option<Self> {
        paths.into_iter().map(|path| Some((path.clone(), grant_file_stamp(&path)?)))
            .collect::<Option<Vec<_>>>().map(Self)
    }

    pub(super) fn current(&self) -> bool {
        self.0.iter().all(|(path, stamp)| grant_file_stamp(path) == Some(*stamp))
    }

    fn before_apply(state: &Path, file: &Path, shared: bool) -> Option<(Self, Vec<PathBuf>)> {
        let paths = vec![file.to_owned(), state.join("mesh/legacy-keys.json"),
            state.join("mesh-legacy-candidates.json"), state.join("mesh/legacy-unlabelled.json"),
            state.join("mesh/ssh-projected"), state.join("mesh-shared-admin")];
        #[cfg(windows)]
        let (paths, receipts) = if shared {
            let (inputs, receipts) = windows_grants::projection_files(state).ok()?;
            (paths.into_iter().chain(inputs).collect(), receipts)
        } else { (paths, vec![]) };
        #[cfg(not(windows))]
        let receipts = { let _ = shared; vec![] };
        Some((Self::capture(paths)?, receipts))
    }

    fn finish(mut self, receipts: Vec<PathBuf>) -> Option<Self> {
        // Capture only outputs written by the successful helper after the
        // projection. Input stamps must still match their *pre*-apply values:
        // a concurrent edit cannot acquire a successful receipt retroactively.
        self.0.extend(Self::capture(receipts)?.0);
        self.current().then_some(self)
    }
}

pub(super) fn load_legacy(path: &Path) -> Result<LegacyGrants> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Keys { One(String), Many(BTreeSet<String>) }
    if !path.try_exists()? { return Ok(BTreeMap::new()); }
    let saved: BTreeMap<String, Keys> = serde_json::from_reader(fs::File::open(path)?)?;
    Ok(saved.into_iter().map(|(id, keys)| {
        let keys = match keys { Keys::One(key) => BTreeSet::from([key]), Keys::Many(keys) => keys };
        (id, keys)
    }).collect())
}

fn read_keys(file: &mut fs::File) -> Result<Vec<u8>> {
    const MAX: u64 = 4 << 20;
    let mut bytes = Vec::new();
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX as usize, "SSH 授权文件过大。");
    Ok(bytes)
}

pub(super) fn legacy_grants(_state: &Path) -> Result<LegacyGrants> {
    let (path, shared) = location()?;
    #[cfg(windows)]
    if shared {
        if let Some(binding) = windows_grants::binding(_state)? { return Ok(binding.legacy); }
    }
    let _ = shared;
    if !path.try_exists()? { return Ok(LegacyGrants::new()); }
    Ok(legacy_entries(&read_keys(&mut fs::File::open(path)?)?))
}

fn legacy_entries(data: &[u8]) -> LegacyGrants {
    let mut result = LegacyGrants::new();
    for line in String::from_utf8_lossy(data).lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if let ["ssh-ed25519", key, comment] = fields.as_slice() {
            if let Some(id) = comment.strip_prefix("wevia-").filter(|id| hex64(id)) {
                result.entry(id.into()).or_default().insert(format!("ssh-ed25519 {key}"));
            }
        }
    }
    result
}

pub(super) fn unlabelled_grants(_state: &Path) -> Result<BTreeSet<String>> {
    let (path, shared) = location()?;
    #[cfg(windows)]
    if shared {
        if let Some(binding) = windows_grants::binding(_state)? { return Ok(binding.unlabelled); }
    }
    let _ = shared;
    if !path.try_exists()? { return Ok(BTreeSet::new()); }
    Ok(unlabelled_entries(&read_keys(&mut fs::File::open(path)?)?))
}

fn unlabelled_entries(data: &[u8]) -> BTreeSet<String> {
    String::from_utf8_lossy(data).lines().filter_map(|line| {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if matches!(fields.as_slice(), ["ssh-ed25519", _, tag] if tag.starts_with("weviar-mesh-") || tag.strip_prefix("wevia-").is_some_and(hex64)) {
            return None;
        }
        transport::authorized_key_blob(line).and_then(|blob| transport::invitation_key(&format!("ssh-ed25519 {blob}")).ok())
    }).collect()
}

fn hex64(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

const SHARED_ADMIN_CONFIRMATION: &str = "需要确认使用本机 Windows 管理员共享 SSH 授权文件。";

pub(super) fn needs_shared_admin(error: &str) -> bool {
    #[cfg(windows)]
    if error.contains(windows_grants::UPDATE_REQUIRED) { return true; }
    error.contains(SHARED_ADMIN_CONFIRMATION)
}

fn check_shared_admin(state: &Path, file: &Path) -> Result<()> {
    ensure!(state.join("mesh-shared-admin").is_file(), "{SHARED_ADMIN_CONFIRMATION}");
    ensure!(file.is_file(), "管理员 SSH 授权文件尚未配置，请先创建并设置 OpenSSH 要求的 ACL。");
    Ok(())
}

/// Check existing authorization before changing the transport for an old
/// connection. Opening an existing file read/write here does not change it.
pub(super) fn migration_ready(state: &Path) -> Result<()> {
    let (file, shared) = location()?;
    #[cfg(windows)]
    if shared && windows_grants::binding(state)?.is_some() {
        windows_grants::check(state)?;
        return Ok(());
    }
    if shared { check_shared_admin(state, &file)?; }
    if file.try_exists()? {
        ensure!(fs::symlink_metadata(&file)?.is_file(), "SSH 授权路径不是普通文件。");
        let mut file = fs::OpenOptions::new().read(true).write(true).open(file)
            .context("现有 SSH 授权文件不可写，请检查运行账户与权限。")?;
        let existing = read_keys(&mut file)?;
        ensure!(!existing.contains(&0) && !existing.starts_with(&[0xef, 0xbb, 0xbf]),
            "SSH 授权文件编码不受支持。");
    }
    Ok(())
}

type Grants = BTreeMap<String, String>;

#[derive(Serialize, Deserialize)]
struct Journal {
    owner: String,
    keys: Grants,
}

impl Journal {
    fn open(state: &Path, marker: &Path, bytes: &[u8]) -> Result<Self> {
        if !marker.try_exists()? { return Ok(Self { owner: state_id(state)?, keys: Grants::new() }); }
        let data = super::json_file(marker)?;
        if data.get("owner").is_some() {
            let journal: Self = serde_json::from_value(data)?;
            ensure!(hex64(&journal.owner), "织域 SSH 授权记录无效。");
            return Ok(journal);
        }
        // Earlier journals derived the owner tag from the absolute state path.
        // Recover it from an exact recorded grant even if the state has moved.
        let keys: Grants = serde_json::from_value(data)?;
        let mut owners = BTreeSet::new();
        for line in String::from_utf8_lossy(bytes).lines() {
            let fields: Vec<_> = line.split_ascii_whitespace().collect();
            if let ["ssh-ed25519", key, marker] = fields.as_slice() {
                if let Some((owner, id)) = marker.strip_prefix("weviar-mesh-").and_then(|v| v.split_once('-')) {
                    if hex64(owner) && keys.get(id) == Some(&format!("ssh-ed25519 {key}")) {
                        owners.insert(owner.to_owned());
                    }
                }
            }
        }
        let current = state_id(state)?;
        let owner = if owners.len() == 1 { owners.pop_first().unwrap() } else { current };
        Ok(Self { owner, keys })
    }

    fn save(&self, path: &Path) -> Result<()> {
        super::write_json(path, &serde_json::to_value(self)?)
    }
}

struct Projection {
    bytes: Vec<u8>,
    granted: Grants,
    blocked: BTreeSet<String>,
}

fn rewrite(old: &[u8], tag: &str, wanted: &Grants, owned: &Grants, migrated: &LegacyGrants) -> Result<Projection> {
    ensure!(!old.contains(&0) && !old.starts_with(&[0xef, 0xbb, 0xbf]), "SSH 授权文件编码不受支持。");
    let mut bytes = Vec::with_capacity(old.len());
    let mut granted = Grants::new();
    let mut external = BTreeSet::new();
    for raw in old.split_inclusive(|b| *b == b'\n') {
        // OpenSSH treats a key comment as bytes. An older locale's comment
        // must not hide a restricted grant from duplicate-key detection.
        let line = String::from_utf8_lossy(raw);
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        if let ["ssh-ed25519", key, comment] = fields.as_slice() {
            let actual = format!("ssh-ed25519 {key}");
            if let Some(id) = comment.strip_prefix(tag) {
                if wanted.get(id) == Some(&actual) {
                    if granted.insert(id.to_owned(), actual).is_none() { bytes.extend_from_slice(raw); }
                    continue;
                }
                if owned.get(id) == Some(&actual) { continue; }
            }
            if comment.strip_prefix("wevia-").and_then(|id| migrated.get(id))
                .is_some_and(|keys| keys.contains(&actual)) { continue; }
        }
        if let Some(blob) = transport::authorized_key_blob(&line) { external.insert(blob.to_owned()); }
        bytes.extend_from_slice(raw);
    }
    let mut blocked = BTreeSet::new();
    for (id, key) in wanted {
        if granted.contains_key(id) { continue; }
        let (_, blob) = key.split_once(' ').context("SSH 登录公钥无效。")?;
        if external.contains(blob) {
            blocked.insert(id.clone());
            continue;
        }
        if !bytes.is_empty() && !bytes.ends_with(b"\n") { bytes.push(b'\n'); }
        writeln!(bytes, "{key} {tag}{id}")?;
        granted.insert(id.clone(), key.clone());
    }
    Ok(Projection { bytes, granted, blocked })
}

fn apply_file(state: &Path, marker: &Path, file: &Path, shared: bool, wanted: &Grants, migrated: &LegacyGrants) -> Result<BTreeSet<String>> {
    if !file.try_exists()? && wanted.is_empty() { return Ok(BTreeSet::new()); }
    let parent = file.parent().context("授权文件缺少父目录。")?;
    if !shared { private_directory(parent)?; }
    if let Ok(meta) = fs::symlink_metadata(file) { ensure!(meta.is_file(), "SSH 授权路径不是普通文件。"); }
    let mut opt = fs::OpenOptions::new();
    opt.read(true).write(true).create(!shared);
    #[cfg(unix)] {use std::os::unix::fs::OpenOptionsExt; opt.mode(0o600);}
    #[cfg(windows)] {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        opt.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let mut original = opt.open(file)?;
    #[cfg(windows)] {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        ensure!(original.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0,
            "SSH 授权路径不是普通文件。");
    }
    original.try_lock().context("SSH 授权文件正在使用。")?;
    let old = read_keys(&mut original)?;
    let mut journal = Journal::open(state, marker, &old)?;
    let tag = format!("weviar-mesh-{}-", journal.owner);
    let plan = rewrite(&old, &tag, wanted, &journal.keys, migrated)?;
    if old != plan.bytes {
        journal.keys.extend(plan.granted.clone());
        journal.save(marker)?;
        let mut next = tempfile::NamedTempFile::new_in(parent)?;
        next.write_all(&plan.bytes)?;
        next.as_file().set_permissions(original.metadata()?.permissions())?;
        next.as_file().sync_all()?;
        // Editors and other OpenSSH tools need not take Wevia's advisory lock.
        // Retry a concurrent replacement or in-place change using its new contents.
        original.rewind()?;
        ensure!(same_file::Handle::from_file(original.try_clone()?)? == same_file::Handle::from_path(file)?
            && read_keys(&mut original)? == old, "SSH 授权文件已被其他程序更新。");
        #[cfg(unix)]
        next.persist(file)?;
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
            // ReplaceFileW opens the replacement with exclusive access. Keep
            // the original locked while releasing our handle to the new file.
            let next = next.into_temp_path();
            let dst: Vec<u16> = file.as_os_str().encode_wide().chain([0]).collect();
            let src: Vec<u16> = next.as_os_str().encode_wide().chain([0]).collect();
            // Preserve the destination DACL, including the shared administrators file.
            let ok = unsafe { ReplaceFileW(dst.as_ptr(), src.as_ptr(), std::ptr::null(), 0, std::ptr::null(), std::ptr::null()) };
            if ok == 0 { return Err(std::io::Error::last_os_error().into()); }
        }
    }
    if journal.keys != plan.granted {
        journal.keys = plan.granted;
        journal.save(marker)?;
    }
    Ok(plan.blocked)
}

fn grant_id(domain: &str, profile: &Profile) -> String {
    format!("{domain}-{}-{}", profile.member, profile.incarnation)
}

/// Returns only the endpoints whose unmanaged key would be widened by granting
/// access. Other grants and retirements are committed in the same replacement.
pub(super) fn apply(state: &Path, domain: &str, members: &[Profile], migrated: &LegacyGrants) -> Result<(BTreeSet<String>, Option<ProjectionStamp>)> {
    #[cfg(windows)]
    let broker = windows_grants::binding(state)?.is_some();
    #[cfg(not(windows))]
    let broker = false;
    if !broker && members.iter().all(|p|p.ssh_access.is_none()) && migrated.is_empty() && !state.join("mesh/ssh-projected").try_exists()? {
        return Ok((BTreeSet::new(), None));
    }
    let (file, shared) = location()?;
    let id = |p: &Profile| grant_id(domain, p);
    let wanted = members.iter().filter_map(|p| p.ssh_access.as_ref().map(|ssh| (id(p), ssh.public_key.clone()))).collect();
    let before = ProjectionStamp::before_apply(state, &file, shared);
    #[cfg(windows)]
    if shared && broker {
        let blocked = windows_grants::project(state, &wanted, migrated)?;
        return Ok((members.iter().filter(|p| blocked.contains(&id(p))).map(|p| p.endpoint.clone()).collect(),
            before.and_then(|(stamp, receipts)| stamp.finish(receipts))));
    }
    if members.iter().all(|p|p.ssh_access.is_none()) && !file.try_exists()? { return Ok((BTreeSet::new(), None)); }
    if shared { check_shared_admin(state, &file)?; }
    let blocked = apply_file(state, &state.join("mesh/ssh-projected"), &file, shared, &wanted, migrated)?;
    Ok((members.iter().filter(|p| blocked.contains(&id(p))).map(|p| p.endpoint.clone()).collect(),
        before.and_then(|(stamp, receipts)| stamp.finish(receipts))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_roster_requires_a_revision_two_projection_reader() {
        assert!(!projection_reader_current(0));
        assert!(!projection_reader_current(1));
        assert!(projection_reader_current(2));
        assert!(projection_reader_current(3));
    }

    #[test]
    fn old_helper_projects_v1_but_preserves_grants_when_the_roster_becomes_v2() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        use weviar_core::{identity::{MemberRef, SigningIdentity, SshAccess}, ledger::{Change, Proof}, tls::NativeCredentials};
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        private_directory(&state.join("mesh")).unwrap();
        let signer = SigningIdentity::from_seed(&[71; 32]).unwrap();
        let mut raw = b"\0\0\0\x0bssh-ed25519\0\0\0\x20".to_vec();
        raw.extend([72; 32]);
        let key = format!("ssh-ed25519 {}", STANDARD.encode(raw));
        let local = Profile { endpoint:"73".repeat(32), member:signer.member(), incarnation:"74".repeat(16),
            name:"projection fixture".into(), native_access:None,
            ssh_access:Some(SshAccess {user:"fixture".into(), public_key:key.clone(), host_keys:vec![key.clone()], control_port:18769}) };
        let proof = Proof::create(local.clone(), &signer).unwrap();
        let ledger = state.join("mesh/ledger.json");
        super::super::mesh::durable_replace(&ledger, &serde_json::to_vec(&proof).unwrap()).unwrap();
        let keys = state.join("keys");
        let receipt = state.join("ssh-projected");
        let manual = b"restrict ssh-ed25519 manual-fixture\n";
        fs::write(&keys, manual).unwrap();
        let project = |revision, wanted: &Grants| -> Result<_> {
            let _guard = projection_reader_guard(state, revision, true)?;
            if revision == 1 {
                let writer = fs::OpenOptions::new().read(true).write(true).open(state.join("mesh/writer.lock"))?;
                assert!(writer.try_lock().is_err(), "v1 projection must prevent concurrent roster upgrades");
            }
            apply_file(state, &receipt, &keys, false, wanted, &LegacyGrants::new())
        };
        assert!(project(0, &Grants::new()).is_err());
        project(1, &Grants::from([("fixture".into(), key)])).unwrap();
        let before_keys = fs::read(&keys).unwrap();
        let before_receipt = fs::read(&receipt).unwrap();
        assert!(before_keys.len() > manual.len());
        let access = NativeCredentials::generate().unwrap().native_access().unwrap();
        let upgraded = proof.changed(&MemberRef::from(&local), Change::NativeAccess(access), &signer).unwrap();
        super::super::mesh::durable_replace(&ledger, &serde_json::to_vec(&upgraded).unwrap()).unwrap();
        assert!(project(1, &Grants::new()).is_err());
        assert_eq!(fs::read(&keys).unwrap(), before_keys);
        assert_eq!(fs::read(&receipt).unwrap(), before_receipt);
        // A read-only file check needs no roster reader; v2 mutation still
        // requires the updated helper, even when the desired grants are empty.
        assert!(projection_reader_guard(state, 1, false).is_ok());
        assert!(projection_reader_guard(state, 2, true).is_ok());
    }

    #[test]
    fn conflicting_manual_key_does_not_block_other_grants_or_revocations() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        private_directory(&state.join("mesh")).unwrap();
        let file = tmp.path().join("keys");
        let prefix = b"restrict ssh-ed25519 blocked comment\xff\r\n";
        fs::write(&file, prefix).unwrap();
        let grant = |id: &str| (id.to_owned(), format!("ssh-ed25519 {id}"));
        let wanted = Grants::from([grant("old"), grant("blocked")]);
        let empty = LegacyGrants::new();
        assert_eq!(apply_file(&state, &state.join("mesh/ssh-projected"), &file, false, &wanted, &empty).unwrap(), BTreeSet::from(["blocked".into()]));
        let moved = tmp.path().join("moved");
        fs::rename(state, &moved).unwrap();
        let wanted = Grants::from([grant("new"), grant("blocked")]);
        assert_eq!(apply_file(&moved, &moved.join("mesh/ssh-projected"), &file, false, &wanted, &empty).unwrap(), BTreeSet::from(["blocked".into()]));
        let bytes = fs::read(&file).unwrap();
        assert!(bytes.starts_with(prefix));
        assert!(!String::from_utf8_lossy(&bytes).contains("ssh-ed25519 old"));
        assert!(String::from_utf8_lossy(&bytes).contains("ssh-ed25519 new"));
        apply_file(&moved, &moved.join("mesh/ssh-projected"), &file, false, &Grants::new(), &empty).unwrap();
        assert_eq!(fs::read(file).unwrap(), prefix);
    }

    #[test]
    fn projection_receipt_detects_external_grant_and_migration_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("authorized_keys");
        let journal = tmp.path().join("journal");
        fs::write(&file, b"first").unwrap();
        let capture = || ProjectionStamp::capture(vec![file.clone(), journal.clone()]).unwrap();
        let original = capture();
        assert!(original.current());
        fs::write(&journal, b"migration").unwrap();
        assert!(!original.current());
        let applied = capture();
        super::super::transport::atomic(&file, b"other", false).unwrap();
        assert!(!applied.current());
        let replaced = capture();
        fs::remove_file(&file).unwrap();
        assert!(!replaced.current());
    }

    #[test]
    fn a_projection_cannot_cache_a_concurrent_change_as_applied() {
        let tmp = tempfile::tempdir().unwrap();
        let keys = tmp.path().join("authorized_keys");
        let receipt = tmp.path().join("receipt");
        fs::write(&keys, b"verified").unwrap();
        let before = ProjectionStamp::capture(vec![keys.clone()]).unwrap();
        fs::write(&receipt, b"success").unwrap();
        assert!(before.finish(vec![receipt.clone()]).unwrap().current());

        // A write between validating the grant and collecting the receipt
        // must not be mistaken for the grant that was just applied.
        let before = ProjectionStamp::capture(vec![keys.clone()]).unwrap();
        super::super::transport::atomic(&keys, b"external", false).unwrap();
        assert!(before.finish(vec![receipt.clone()]).is_none());
        let stable = ProjectionStamp::capture(vec![keys.clone()]).unwrap()
            .finish(vec![receipt.clone()]).unwrap();
        fs::remove_file(receipt).unwrap();
        assert!(!stable.current());
    }

    #[test]
    fn migration_removes_all_tagged_generations_and_preserves_user_edits() {
        let old = b"# local\r\nssh-ed25519 first wevia-device\nssh-ed25519 edited weviar-mesh-X-old\nssh-ed25519 second wevia-device\nssh-ed25519 first manual\n";
        let owned = Grants::from([("old".into(),"ssh-ed25519 prior".into())]);
        let migrated = LegacyGrants::from([("device".into(),BTreeSet::from(["ssh-ed25519 first".into(),"ssh-ed25519 second".into()]))]);
        let plan = rewrite(old, "weviar-mesh-X-", &Grants::new(), &owned, &migrated).unwrap();
        assert_eq!(plan.bytes, b"# local\r\nssh-ed25519 edited weviar-mesh-X-old\nssh-ed25519 first manual\n");
    }
}
