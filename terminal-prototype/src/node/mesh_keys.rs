//! Project this installation's SSH grants without rewriting user-owned entries.
use super::{mesh::Profile, private_directory, state_id, transport};
use anyhow::{ensure, Context, Result};
use std::{collections::{BTreeMap, BTreeSet}, fs, io::{Read, Write}, path::{Path, PathBuf}};

fn location() -> Result<(PathBuf, bool)> {
    #[cfg(windows)]
    {
        use std::process::Command;
        let groups = super::update::output(Command::new("whoami.exe").args(["/groups","/fo","csv","/nh"]),5,1<<20)?;
        if String::from_utf8_lossy(&groups).contains("S-1-5-32-544") {
            let p = PathBuf::from(std::env::var_os("ProgramData").context("找不到 ProgramData。")?)
                .join("ssh/administrators_authorized_keys");
            return Ok((p, true));
        }
    }
    Ok((std::env::home_dir().context("无法确定 SSH 主目录。")?.join(".ssh/authorized_keys"), false))
}

/// Read exact grants written by the v1 importer. A descriptor found here
/// only enables authenticated legacy migration; it cannot authorize a member.
pub(super) fn legacy_grants()->Result<BTreeMap<String,String>> {
    let (file,_)=location()?;
    let mut result=BTreeMap::new();
    if !file.try_exists()? {return Ok(result);}
    let mut input=fs::File::open(file)?;
    ensure!(input.metadata()?.len()<=4<<20,"SSH 授权文件过大。");
    let mut bytes=Vec::new();
    input.read_to_end(&mut bytes)?;
    for line in String::from_utf8_lossy(&bytes).lines() {
        let fields:Vec<_>=line.split_ascii_whitespace().collect();
        if let ["ssh-ed25519",key,comment]=fields.as_slice() {
            if let Some(id)=comment.strip_prefix("wevia-").filter(|id|id.len()==64 &&
                id.bytes().all(|b|b.is_ascii_digit() || (b'a'..=b'f').contains(&b))) {
                result.insert(id.to_owned(),format!("ssh-ed25519 {key}"));
            }
        }
    }
    Ok(result)
}

fn rewrite(old: &[u8], tag: &str, wanted: &BTreeMap<String,String>, owned: &BTreeMap<String,String>, migrated: &BTreeMap<String,String>) -> Result<Vec<u8>> {
    ensure!(!old.contains(&0) && !old.starts_with(&[0xef,0xbb,0xbf]), "SSH 授权文件编码不受支持。");
    let mut result = Vec::with_capacity(old.len());
    let mut present = BTreeSet::new();
    for bytes in old.split_inclusive(|b| *b == b'\n') {
        let line = std::str::from_utf8(bytes).unwrap_or("").trim_end_matches(['\r','\n']);
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        // Only exact lines produced by Wevia are owned. Preserve every other byte,
        // including restricted keys, comments and entries written by other tools.
        if let [kind, key, comment] = fields.as_slice() {
            if *kind == "ssh-ed25519" && comment.starts_with(tag) {
                let suffix = &comment[tag.len()..];
                let actual=format!("{kind} {key}");
                if wanted.get(suffix)==Some(&actual) {
                    if present.insert(suffix.to_owned()) {result.extend_from_slice(bytes);}
                    continue;
                }
                if owned.get(suffix)==Some(&actual) {continue;}
            }
            if *kind == "ssh-ed25519" && comment.strip_prefix("wevia-").and_then(|id| migrated.get(id))
                .is_some_and(|expected| expected == &format!("{kind} {key}")) { continue; }
        }
        result.extend_from_slice(bytes);
    }
    for (id,key) in wanted {
        if present.contains(id) { continue; }
        // Never widen a pre-existing restricted key with an unrestricted duplicate.
        let key_blob = key.split_ascii_whitespace().nth(1).context("SSH 登录公钥无效。")?;
        ensure!(!result.split(|b| *b == b'\n').any(|line| std::str::from_utf8(line).is_ok_and(|line| transport::contains_authorized_key(line, key_blob))),
            "织域专用 SSH 公钥已由其他配置管理，请核对现有授权。");
        if !result.is_empty() && !result.ends_with(b"\n") { result.push(b'\n'); }
        writeln!(result, "{key} {tag}{id}")?;
    }
    Ok(result)
}

pub(super) fn apply(state:&Path, domain:&str, members:&[Profile], migrated:&BTreeMap<String,String>) -> Result<()> {
    let marker=state.join("mesh/ssh-projected");
    if members.is_empty() && migrated.is_empty() && !marker.try_exists()? {return Ok(());}
    let (file, shared) = location()?;
    if shared {
        ensure!(state.join("mesh-shared-admin").is_file(), "需要确认使用本机 Windows 管理员共享 SSH 授权文件。");
        ensure!(file.is_file(), "管理员 SSH 授权文件尚未配置，请先创建并设置 OpenSSH 要求的 ACL。");
    }
    if !file.try_exists()? && members.is_empty() && migrated.is_empty() {return Ok(());}
    let parent = file.parent().context("授权文件缺少父目录。")?;
    if !shared { private_directory(parent)?; }
    if let Ok(meta) = fs::symlink_metadata(&file) { ensure!(meta.is_file(), "SSH 授权路径不是普通文件。"); }
    let mut opt = fs::OpenOptions::new();
    opt.read(true).write(true).create(!shared);
    #[cfg(unix)] {use std::os::unix::fs::OpenOptionsExt; opt.mode(0o600);}
    let mut original = opt.open(&file)?;
    original.try_lock().context("SSH 授权文件正在使用。")?;
    ensure!(original.metadata()?.len() <= 4 << 20, "SSH 授权文件过大。");
    let mut old = Vec::new();
    original.read_to_end(&mut old)?;
    let tag = format!("weviar-mesh-{}-", state_id(state)?);
    let owned:BTreeMap<String,String>=if marker.try_exists()? {
        serde_json::from_value(super::json_file(&marker)?)?
    } else {BTreeMap::new()};
    let wanted:BTreeMap<String,String> = members.iter().map(|p|(format!("{domain}-{}",p.incarnation),p.public_key.clone())).collect();
    let new = rewrite(&old, &tag, &wanted, &owned, migrated)?;
    if old == new {
        if owned!=wanted {super::write_json(&marker,&serde_json::json!(wanted))?;}
        return Ok(());
    }
    // Journal old and new ownership before changing the system file. A restart
    // can always distinguish our previous exact lines from user modifications.
    let mut pending=owned;
    pending.extend(wanted.clone());
    super::write_json(&marker,&serde_json::json!(pending))?;
    let mut next = tempfile::NamedTempFile::new_in(parent)?;
    next.write_all(&new)?;
    next.as_file().set_permissions(original.metadata()?.permissions())?;
    next.as_file().sync_all()?;
    #[cfg(unix)]
    next.persist(&file)?;
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
        let dst:Vec<u16>=file.as_os_str().encode_wide().chain([0]).collect();
        let src:Vec<u16>=next.path().as_os_str().encode_wide().chain([0]).collect();
        // ReplaceFile preserves the destination DACL, including the shared administrators file.
        let ok=unsafe { ReplaceFileW(dst.as_ptr(),src.as_ptr(),std::ptr::null(),0,std::ptr::null(),std::ptr::null()) };
        if ok==0 { return Err(std::io::Error::last_os_error().into()); }
    }
    super::write_json(&marker,&serde_json::json!(wanted))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn removes_only_owned_grants_and_does_not_resurrect_old_incarnation() {
        let old=b"# local\r\nssh-ed25519 one weviar-mesh-X-old\nssh-ed25519 two wevia-device\nssh-ed25519 keep manual\n";
        let out=rewrite(old,"weviar-mesh-X-",&BTreeMap::from([("new".into(),"ssh-ed25519 three".into())]),
            &BTreeMap::from([("old".into(),"ssh-ed25519 one".into())]),
            &BTreeMap::from([("device".into(),"ssh-ed25519 two".into())])).unwrap();
        assert_eq!(out,b"# local\r\nssh-ed25519 keep manual\nssh-ed25519 three weviar-mesh-X-new\n");
    }
    #[test]
    fn restricted_or_user_modified_key_is_never_widened_or_deleted() {
        let owned=BTreeMap::from([("old".into(),"ssh-ed25519 prior".into())]);
        let old=b"restrict ssh-ed25519 shared manual\r\nssh-ed25519 edited weviar-mesh-X-old\n";
        assert_eq!(rewrite(old,"weviar-mesh-X-",&BTreeMap::new(),&owned,&BTreeMap::new()).unwrap(),old);
        let want=BTreeMap::from([("new".into(),"ssh-ed25519 shared".into())]);
        assert!(rewrite(old,"weviar-mesh-X-",&want,&owned,&BTreeMap::new()).is_err());
    }

}
