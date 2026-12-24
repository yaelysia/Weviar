//! Native receiver for the existing paired, SFTP-proven copy protocol.
use super::{batch, copy, rclone};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use std::{fs, io};

pub fn install(app: &Path) -> Result<()> {
    let home = crate::node::data_home()?;
    crate::node::private_directory(&home)?;
    let launcher = app
        .parent()
        .context("安装目录无效。")?
        .join(if cfg!(windows) { "Wevia.exe" } else { "wevia" });
    let launcher = if launcher.is_file() {
        launcher
    } else {
        std::env::current_exe()?
    };
    let binding = json!({"native":launcher});
    let path = home.join("storage-helper-v1.json");
    if crate::node::json_file(&path).ok().as_ref() != Some(&binding) {
        crate::node::write_json(&path, &binding)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let path = home.join("storage-helper.sh");
        let text = format!(
            "#!/bin/sh\nexec {} __storage-helper \"$@\"\n",
            shell_words::quote(&launcher.to_string_lossy())
        );
        if fs::read_to_string(&path).ok().as_deref() != Some(&text) {
            let mut file = tempfile::NamedTempFile::new_in(&home)?;
            file.write_all(text.as_bytes())?;
            file.as_file()
                .set_permissions(fs::Permissions::from_mode(0o700))?;
            file.persist(&path)?;
        }
    }
    Ok(())
}

/// `native` says that the receiving account's `workbench` starts the helper.
pub(super) fn helper_command(platform: &str, native: bool) -> String {
    if platform == "windows" && native {
        crate::peer_control::windows_helper_command("storage-helper")
    } else if platform == "windows" {
        use base64::Engine;
        let script = r#"$ErrorActionPreference='Stop';$b=Get-Content -Raw -Encoding UTF8 -LiteralPath (Join-Path $env:LOCALAPPDATA 'ClaudeWorkbench\storage-helper-v1.json')|ConvertFrom-Json;if(!$b.native){exit 1};$p=New-Object Diagnostics.ProcessStartInfo;$p.FileName=$b.native;$p.Arguments='__storage-helper';$p.UseShellExecute=$false;$c=[Diagnostics.Process]::Start($p);$c.WaitForExit();exit $c.ExitCode"#;
        format!(
            "powershell.exe -NoProfile -NonInteractive -EncodedCommand {}",
            base64::engine::general_purpose::STANDARD.encode(
                script
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>()
            )
        )
    } else {
        r#"exec "$HOME/.local/share/claude-workbench/storage-helper.sh""#.into()
    }
}

/// Run the installed node's helper on this process's streams.
pub fn run_installed() -> io::Result<i32> {
    let binding = crate::node::data_home().and_then(|home| crate::node::json_file(&home.join("storage-helper-v1.json")))
        .map_err(io::Error::other)?;
    let program = binding["native"].as_str().ok_or_else(|| io::Error::other("存储辅助程序尚未安装。"))?;
    Ok(Command::new(program).arg("__storage-helper").status()?.code().unwrap_or(1))
}

pub(super) fn native_path(raw: &str) -> Result<PathBuf> {
    ensure!(!raw.is_empty(), "unsupported path");
    #[cfg(windows)]
    let raw = {
        let b = raw.as_bytes();
        ensure!(
            b.len() >= 4
                && b[0] == b'/'
                && b[1].is_ascii_alphabetic()
                && b[2] == b':'
                && b[3] == b'/'
                && !raw[3..].contains([':', '\\']),
            "expected an SFTP drive path"
        );
        &raw[1..]
    };
    #[cfg(not(windows))]
    ensure!(
        raw.starts_with('/') && !raw.starts_with("//"),
        "expected an absolute SFTP path"
    );
    let path = PathBuf::from(raw);
    ensure!(
        path.components().all(|c| match c {
            std::path::Component::Normal(n) => n.to_str().is_some_and(batch::portable_name),
            std::path::Component::ParentDir => false,
            _ => true,
        }),
        "encoded or nonportable SFTP name"
    );
    Ok(path)
}

fn mounted(path: &Path, descendants: bool) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut target = Vec::new();
        for byte in dunce::canonicalize(path)?.as_os_str().as_bytes() {
            match *byte {
                b'\\' => target.extend_from_slice(br"\134"),
                b' ' => target.extend_from_slice(br"\040"),
                b'\n' => target.extend_from_slice(br"\012"),
                b'\t' => target.extend_from_slice(br"\011"),
                c => target.push(c),
            }
        }
        let mut prefix = target.clone();
        prefix.push(b'/');
        return Ok(fs::read("/proc/self/mountinfo")?
            .split(|c| *c == b'\n')
            .filter_map(|l| l.split(|c| *c == b' ').nth(4))
            .any(|p| p == target || (descendants && p.starts_with(&prefix))));
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        let current = path.metadata()?;
        Ok(path.parent().map_or(Ok(true), |p| {
            p.metadata()
                .map(|parent| current.dev() != parent.dev() || current.ino() == parent.ino())
        })?)
    }
    #[cfg(windows)]
    {
        let _ = descendants;
        Ok(path.parent().is_none() || !batch::ordinary(&path.symlink_metadata()?))
    }
}

fn proof(
    path: &Path,
    directory: bool,
    expected: &Value,
) -> Result<Option<(u64, BTreeMap<PathBuf, String>)>> {
    let info = path.symlink_metadata()?;
    if expected["IsDir"].as_bool() != Some(directory)
        || !batch::ordinary(&info)
        || mounted(path, directory)?
    {
        return Ok(None);
    }
    let modified = expected["ModTime"]
        .as_str()
        .and_then(|v| chrono::DateTime::parse_from_rfc3339(v).ok());
    let actual: chrono::DateTime<chrono::Utc> = info.modified()?.into();
    if modified.map(|s| s.timestamp()) != Some(actual.timestamp()) {
        return Ok(None);
    }
    let mut state = BTreeMap::new();
    state.insert(path.into(), rclone::stamp(path)?);
    if !directory {
        return Ok(
            (info.is_file() && expected["Size"].as_u64() == Some(info.len()))
                .then_some((1 + u64::from(info.len() != 0), state)),
        );
    }
    if !info.is_dir() {
        return Ok(None);
    }
    let mut dirs = vec![path.to_owned()];
    let mut bytes = 0;
    while let Some(dir) = dirs.pop() {
        let mut siblings = HashSet::new();
        for item in dir.read_dir()? {
            let item = item?;
            let path = item.path();
            let Ok(name) = item.file_name().into_string() else {
                return Ok(None);
            };
            if state.len() > 2048
                || !batch::portable_name(&name)
                || !siblings.insert(batch::name_key(&name))
            {
                return Ok(None);
            }
            let info = path.symlink_metadata()?;
            if !batch::ordinary(&info) {
                return Ok(None);
            }
            state.insert(path.clone(), rclone::stamp(&path)?);
            if info.is_dir() {
                #[cfg(not(target_os = "linux"))]
                if mounted(&path, false)? {
                    return Ok(None);
                }
                dirs.push(path);
            } else if info.is_file() {
                bytes += 1 + u64::from(info.len() != 0);
            } else {
                return Ok(None);
            }
        }
    }
    Ok(Some((bytes, state)))
}

pub(super) fn proof_dirs(plan: &Value) -> Vec<String> {
    let folder = plan["folder"].as_str().unwrap_or("");
    let mut dirs = vec![folder.into()];
    if plan["op"] == "copy" {
        let src = plan["source"].as_str().unwrap_or("");
        let mut parent = src.rsplit_once('/').map_or("", |(p, _)| p).to_owned();
        if parent.is_empty() && src.starts_with('/') {
            parent.push('/');
        }
        if parent.len() == 3 && parent.starts_with('/') && parent.ends_with(':') {
            parent.push('/');
        }
        if parent != folder {
            dirs.push(parent);
        }
    }
    dirs
}
pub(super) fn challenge(name: &str, dir: bool) -> String {
    if dir {
        format!("{name}.write/check")
    } else {
        format!("{name}.write")
    }
}
fn accepts(path: &Path, dir: bool) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(m) => Ok(!dir && m.is_file() && batch::ordinary(&m)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}
fn check_token(path: &Path, token: &str) -> bool {
    if !path
        .symlink_metadata()
        .is_ok_and(|m| m.is_file() && batch::ordinary(&m))
    {
        return false;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .and_then(|f| f.take(49).read_to_end(&mut bytes))
        .is_ok()
        && bytes == token.as_bytes()
}
struct Challenge {
    path: PathBuf,
    token: String,
    dir: bool,
}
impl Drop for Challenge {
    fn drop(&mut self) {
        if check_token(&self.path, &self.token) {
            let _ = fs::remove_file(&self.path);
        }
        if self.dir {
            if let Some(p) = self.path.parent() {
                let _ = fs::remove_dir(p);
            }
        }
    }
}
#[cfg(unix)]
fn permissions(path: &Path) -> Result<(u32, u32, u32)> {
    use std::os::unix::fs::MetadataExt;
    let info = path.metadata()?;
    Ok((info.uid(), info.gid(), info.mode() & 0o7777))
}
#[cfg(windows)]
pub(super) fn permissions(path:&Path)->Result<String>{
    use std::{os::windows::ffi::OsStrExt,ptr};
    use windows_sys::Win32::{Foundation::LocalFree,Security::{
        OWNER_SECURITY_INFORMATION,GROUP_SECURITY_INFORMATION,DACL_SECURITY_INFORMATION,
        Authorization::{GetNamedSecurityInfoW,ConvertSecurityDescriptorToStringSecurityDescriptorW,SE_FILE_OBJECT,SDDL_REVISION_1}
    }};
    let path:Vec<u16>=path.as_os_str().encode_wide().chain([0]).collect();
    let flags=OWNER_SECURITY_INFORMATION|GROUP_SECURITY_INFORMATION|DACL_SECURITY_INFORMATION;
    unsafe{
        let mut descriptor=ptr::null_mut();
        let mut owner=ptr::null_mut();
        let mut group=ptr::null_mut();
        let mut dacl=ptr::null_mut();
        let result=GetNamedSecurityInfoW(path.as_ptr(),SE_FILE_OBJECT,flags,
            &mut owner,&mut group,&mut dacl,ptr::null_mut(),&mut descriptor);
        if result!=0{return Err(io::Error::from_raw_os_error(result as i32).into());}
        let mut text=ptr::null_mut();
        let mut len=0;
        let ok=ConvertSecurityDescriptorToStringSecurityDescriptorW(descriptor,SDDL_REVISION_1,flags,&mut text,&mut len);
        let result=if ok!=0&&!text.is_null(){
            Ok(String::from_utf16_lossy(std::slice::from_raw_parts(text,len as usize)))
        }else{Err(io::Error::last_os_error().into())};
        if !text.is_null(){LocalFree(text.cast());}
        LocalFree(descriptor.cast());
        result
    }
}
fn same_permissions(check: &Path, directory: bool, parent: &Path, name: &str) -> Result<bool> {
    {
        let native = parent.join(format!("{name}.native"));
        if directory {
            fs::create_dir(&native)?;
        }
        let path = if directory {
            native.join("check")
        } else {
            native.clone()
        };
        let result = (|| -> Result<bool> {
            if directory && permissions(&native)? != permissions(check.parent().unwrap())? {
                return Ok(false);
            }
            {
                fs::File::create_new(&path)?;
            }
            let matched = permissions(&path)? == permissions(check)?;
            fs::remove_file(&path)?;
            Ok(matched)
        })();
        if directory {
            let _ = fs::remove_dir(&native);
        }
        result
    }
}
pub(super) fn send(out: &mut impl Write, value: &Value) -> Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
fn line(input: &mut impl BufRead, limit: u64) -> Result<Value> {
    let mut raw = Vec::new();
    input.take(limit).read_until(b'\n', &mut raw)?;
    Ok(serde_json::from_slice(&raw)?)
}
// SSH may send SIGHUP or SIGTERM while stdin is still open. A self-pipe
// wakes both a pending proof/ZIP read and the later Rclone disconnect watcher.
// This process runs only the helper and exits as soon as receive returns.
#[cfg(unix)]
mod session_input {
    use std::fs::File;
    use std::io::{self, Read};
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicI32, Ordering};
    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn interrupted(_: libc::c_int) {
        let fd = WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            // write is async-signal-safe and the socket is nonblocking.
            unsafe {
                libc::write(fd, [1_u8].as_ptr().cast(), 1);
            }
        }
    }

    pub struct Input {
        stdin: File,
        reader: UnixStream,
        _writer: UnixStream,
    }

    impl Input {
        pub fn open() -> io::Result<Self> {
            let stdin = File::from(io::stdin().as_fd().try_clone_to_owned()?);
            let (reader, writer) = UnixStream::pair()?;
            writer.set_nonblocking(true)?;
            WRITE_FD.store(writer.as_raw_fd(), Ordering::Relaxed);
            for signal in [libc::SIGHUP, libc::SIGTERM] {
                if unsafe { libc::signal(signal, interrupted as *const () as libc::sighandler_t) }
                    == libc::SIG_ERR
                {
                    WRITE_FD.store(-1, Ordering::Relaxed);
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(Self {
                stdin,
                reader,
                _writer: writer,
            })
        }
    }
    impl Drop for Input {
        fn drop(&mut self) {
            WRITE_FD.store(-1, Ordering::Relaxed);
        }
    }
    impl Read for Input {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let mut fds =
                [self.stdin.as_raw_fd(), self.reader.as_raw_fd()].map(|fd| libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                });
            loop {
                let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if fds[1].revents != 0 {
                    return Ok(0);
                }
                return self.stdin.read(out);
            }
        }
    }
}
struct Receipt {
    folder: PathBuf,
    row: Value,
    _lock: fs::File,
}
impl Receipt {
    fn folder(nonce: &str) -> Result<PathBuf> {
        ensure!(nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit()), "invalid lifetime nonce");
        let base = crate::node::data_home()?.join("storage-helper-jobs");
        crate::node::private_directory(&base)?;
        Ok(base.join(nonce))
    }
    fn begin(nonce: &str) -> Result<Self> {
        let folder = Self::folder(nonce)?;
        fs::create_dir(&folder)?; // a nonce can never replay an earlier operation
        crate::node::private_directory(&folder)?;
        let lock = fs::OpenOptions::new().create_new(true).read(true).write(true).open(folder.join("worker.lock"))?;
        lock.lock()?;
        let row = json!({"phase":"running","lifetime_version":1,"lifecycle":"active","created":super::runtime::now(),"started":true,"nonce":nonce,"armed":false});
        super::lifetime::persist(&folder.join("job.json"), &row)?;
        Ok(Self {folder,row,_lock:lock})
    }
    fn arm(&mut self) -> Result<()> {
        self.row["armed"] = json!(true);
        super::lifetime::persist(&self.folder.join("job.json"), &self.row)
    }
    fn finish(&mut self, phase: &str) -> Result<()> {
        self.row["phase"] = json!(phase);
        let _ = super::lifetime::recover(&self.folder, &mut self.row)?;
        super::lifetime::persist(&self.folder.join("job.json"), &self.row)
    }
}
impl Drop for Receipt {
    fn drop(&mut self) {
        if self.row["phase"] == "running" { let _ = self.finish("error"); }
    }
}
fn receipt_control(plan: &Value, out: &mut impl Write) -> Result<i32> {
    let nonce = plan["nonce"].as_str().context("invalid lifetime nonce")?;
    let folder = Receipt::folder(nonce)?;
    // Missing or unreadable evidence is unknown, never a successful cancel.
    if plan["op"] == "lifetime-ack" && !folder.exists() {
        send(out, &json!({"nonce":nonce,"terminal":true,"phase":"acknowledged"}))?;
        return Ok(0);
    }
    let mut row = crate::node::json_file(&folder.join("job.json"))?;
    if plan["op"] == "lifetime-cancel" { fs::File::create(folder.join("cancel"))?; }
    let lock = fs::OpenOptions::new().read(true).write(true).open(folder.join("worker.lock"))?;
    match lock.try_lock() {
        Ok(()) => {
            row = crate::node::json_file(&folder.join("job.json"))?;
            if !super::lifetime::recover(&folder, &mut row)? && row["phase"] == "running" {
                row["phase"] = json!(if folder.join("cancel").exists() {"cancelled"} else {"error"});
            }
            super::lifetime::persist(&folder.join("job.json"), &row)?;
        }
        Err(std::fs::TryLockError::WouldBlock) => { row["phase"] = json!("running"); }
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    let terminal = row["phase"] != "running";
    send(out, &json!({"nonce":nonce,"terminal":terminal,"phase":row["phase"]}))?;
    drop(lock);
    if plan["op"] == "lifetime-ack" && terminal { fs::remove_dir_all(folder)?; }
    Ok(0)
}

pub fn receive(app:&Path)->Result<i32>{
    receive_inner(app,None)
}
pub fn receive_bound(app:&Path,ticket:&str)->Result<i32>{
    receive_inner(app,Some(super::reservation::decode_ticket(ticket)?))
}

// Used by the owner-side grant table, including after a helper crashes.
// The independent legacy receipt remains available for the controller's
// original status/cancel/ack exchange.
pub(super) fn managed_receipt_live(nonce:&str,cancel:bool)->Result<bool>{
    let folder=Receipt::folder(nonce)?;
    if !folder.try_exists()?{return Ok(false);}
    if cancel{
        match fs::File::create(folder.join("cancel")){
            Ok(_)=>(),
            Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(false),
            Err(e)=>return Err(e.into()),
        }
    }
    let lock=match fs::OpenOptions::new().read(true).write(true).open(folder.join("worker.lock")){
        Ok(f)=>f,
        Err(e) if e.kind()==io::ErrorKind::NotFound&&!folder.exists()=>return Ok(false),
        Err(e)=>return Err(e.into()),
    };
    match lock.try_lock(){
        Ok(())=>{
            let mut row=crate::node::json_file(&folder.join("job.json"))?;
            let live=super::lifetime::recover(&folder,&mut row)?;
            if !live&&row["phase"]=="running"{
                row["phase"]=json!(if cancel{"cancelled"}else{"error"});
                super::lifetime::persist(&folder.join("job.json"),&row)?;
            }
            Ok(live)
        }
        Err(std::fs::TryLockError::WouldBlock)=>Ok(true),
        Err(std::fs::TryLockError::Error(e))=>Err(e.into()),
    }
}
struct ProofScope{state:PathBuf,id:String,nonce:String}
impl Drop for ProofScope{
    fn drop(&mut self){
        if let Ok(table)=super::reservation::Table::open(&self.state){let _=table.clear_helper_proofs(&self.id,&self.nonce);}
    }
}
fn receive_inner(app: &Path,bound:Option<(PathBuf,String)>) -> Result<i32> {
    #[cfg(unix)]
    let stdin = session_input::Input::open()?;
    #[cfg(windows)]
    let stdin = io::stdin();
    let mut input = BufReader::new(stdin);
    let mut out = io::stdout();
    let plan = line(&mut input, 16384)?;
    let op = plan["op"].as_str().context("invalid transfer request")?;
    if matches!(op, "lifetime-status" | "lifetime-cancel" | "lifetime-ack") {
        ensure!(bound.is_none(),"归档数据会话不能执行回执管理。");
        return receipt_control(&plan, &mut out);
    }
    let nonce = plan["lifetime_nonce"].as_str().map(str::to_owned).unwrap_or(rclone::token()?);
    let mut receipt = Receipt::begin(&nonce)?;
    let dir = plan["directory"]
        .as_bool()
        .context("invalid transfer request")?;
    ensure!(
        op == "copy" || (op == "upload" && dir),
        "invalid transfer request"
    );
    let folder = native_path(plan["folder"].as_str().context("invalid folder")?)?;
    let target = native_path(plan["target"].as_str().context("invalid target")?)?;
    if target.parent() != Some(&folder) || !folder.is_dir() {
        return Ok(2);
    }
    let parent = same_file::Handle::from_path(&folder)?;
    let source = if op == "copy" {
        let p = native_path(plan["source"].as_str().context("invalid source")?)?;
        if p.file_name() != target.file_name() {
            return Ok(2);
        }
        Some(p)
    } else {
        None
    };
    // Generate proof names before any temporary write. Exact names, not
    // entire parent directories, are arbitrated with the other grants/jobs.
    let marker_dirs=proof_dirs(&plan);
    let marker_names=marker_dirs.iter().map(|_|Ok(format!(".wevia-path-{}",rclone::token()?))).collect::<Result<Vec<_>>>()?;
    let proof_scope=if let Some((state,id))=&bound{
        use super::reservation::{Claim,Table};
        let mut claims=Vec::new();
        for (index,(parent,name)) in marker_dirs.iter().zip(&marker_names).enumerate(){
            let parent=native_path(parent)?;
            claims.push(Claim::new(&parent.join(name),true)?);
            if index==0{
                claims.push(Claim::new(&parent.join(format!("{name}.write")),true)?);
                claims.push(Claim::new(&parent.join(format!("{name}.native")),true)?);
            }
        }
        Table::open(state)?.attach_helper(state,id,&nonce,source.as_deref(),&target,claims)?;
        Some(ProofScope{state:state.clone(),id:id.clone(),nonce:nonce.clone()})
    }else{None};
    let overlap = source
        .as_ref()
        .map(|p| copy::overlaps(&copy::canonical(p)?, &copy::canonical(&target)?, dir))
        .transpose()?
        .unwrap_or(false);
    let exe = rclone::program(app);
    let mut sampled = None;
    if !overlap {
        if !accepts(&target, dir)? {
            return Ok(2);
        }
        if let Some(p) = &source {
            sampled = proof(p, dir, &plan["sourceStat"])?;
            if sampled.is_none() {
                return Ok(2);
            }
        }
        let Some(ref exe) = exe else {
            return Ok(2);
        };
        let ver = crate::node::update::output(Command::new(exe).arg("version"), 6, 65536)?;
        let version = String::from_utf8_lossy(&ver)
            .strip_prefix("rclone v")
            .and_then(|s| {
                let mut n = s.split('.');
                Some((
                    n.next()?.parse::<u32>().ok()?,
                    n.next()?.parse::<u32>().ok()?,
                ))
            });
        if version.is_none_or(|v| v < (1, 76)) {
            return Ok(2);
        }
        if op == "upload"
            && crate::node::update::output(
                Command::new(exe).args(["help", "backend", "archive"]),
                6,
                256 * 1024,
            )
            .is_err()
        {
            return Ok(2);
        }
    }
    let size = {
        // Dropped after Challenge and marker handles, before materialization.
        let _scope=proof_scope;
        let mut markers = Vec::new();
        let mut proofs = Vec::new();
        for (path,name) in marker_dirs.iter().zip(&marker_names) {
            let mut m = tempfile::Builder::new()
                .prefix(name)
                .rand_bytes(0)
                .tempfile_in(native_path(path)?)?;
            ensure!(m.path().file_name().and_then(|n|n.to_str())==Some(name.as_str()),"归档证明路径已变化。");
            let token = rclone::token()? + &rclone::token()?[..16];
            m.write_all(token.as_bytes())?;
            m.flush()?;
            proofs.push((
                m.path().file_name().unwrap().to_string_lossy().into_owned(),
                token,
            ));
            markers.push(m);
        }
        let (name, token) = &proofs[0];
        let path = folder.join(challenge(name, dir));
        let exists = if dir { path.parent().unwrap() } else { &path };
        if exists.symlink_metadata().is_ok() {
            return Ok(2);
        }
        let check = Challenge {
            path,
            token: token.chars().rev().collect(),
            dir,
        };
        let mut hello = json!({"protocol":2,"lifetime_receipt":1,"lifetime_nonce":nonce,"proofs":proofs,"overlap":overlap,"sourceRead":sampled.as_ref().map_or(0,|(v,_)|*v)});
        if plan["proof_notice"] == true {
            hello["proof_notice"] = json!(true);
        }
        send(&mut out, &hello)?;
        let go = line(&mut input, 4096)?;
        if go["start"] != true {
            return Ok(2);
        }
        let valid = check_token(&check.path, &check.token)
            && same_permissions(&check.path, dir, &folder, name).unwrap_or(false)
            && match &source {
                Some(p) => proof(p, dir, &plan["sourceStat"]).ok().flatten() == sampled,
                None => true,
            };
        if !valid {
            send(&mut out, &json!({"declined":true}))?;
            return Ok(2);
        }
        ensure!(!receipt.folder.join("cancel").exists(),"归档接收已取消。");
        receipt.arm()?;
        go["size"].as_u64().unwrap_or(0)
    };
    if plan["proof_notice"] == true {
        send(&mut out, &json!({"proofs_released": true}))?;
    }
    let temp = tempfile::Builder::new()
        .prefix("wevia-peer-copy-")
        .tempdir()?;
    let arg = if let Some(p) = source {
        ensure!(
            !copy::overlaps(&copy::canonical(&p)?, &copy::canonical(&target)?, dir)?,
            "源和目标重叠，请选择其他目录。"
        );
        p.to_string_lossy().into_owned()
    } else {
        ensure!(size > 0 && size <= 96 * 1024 * 1024, "小文件归档长度无效。");
        let path = temp.path().join("files.zip");
        {
            let mut out = fs::File::create_new(&path)?;
            ensure!(
                io::copy(&mut (&mut input).take(size), &mut out)? == size,
                "小文件归档传输中断。"
            );
        }
        batch::archive_manifest(fs::File::open(&path)?, Default::default())
            .map_err(anyhow::Error::msg)?;
        format!(":archive:{}", path.display())
    };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = input.read(&mut [0u8;1]);
        let _ = tx.send(());
    });
    ensure!(
        parent == same_file::Handle::from_path(&folder)? && accepts(&target, dir)?,
        "目标路径已变化，请刷新后重新选择。"
    );
    if rx.try_recv().is_ok() || receipt.folder.join("cancel").exists() {
        return Ok(1);
    }
    if dir {
        fs::create_dir(&target)?;
    }
    let exe = exe.context("找不到 Rclone。")?;
    let args = rclone::cli(
        &exe,
        if dir { "copy" } else { "copyto" },
        &[&arg, &target.to_string_lossy()],
        &copy::flags(dir),
    );
    let mut launch = super::lifetime::Launch::new(&receipt.folder, "receive", &exe, false)?;
    let cmd = launch.command();
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().starts_with("RCLONE_") {
            cmd.env_remove(k);
        }
    }
    let config = temp.path().join("rclone.conf");
    fs::File::create(&config)?;
    cmd.env("RCLONE_CONFIG", config);
    cmd.args(&args[1..]);
    let mut child = launch.spawn(super::lifetime::Lease::Stdout)?;
    loop {
        if let Some(status) = child.poll()? {
            let success = status.success() && rx.try_recv().is_err();
            drop(child);
            receipt.finish(if success { "complete" } else { "error" })?;
            if success {
                send(&mut out, &json!({"complete":true}))?;
                return Ok(0);
            }
            return Ok(1);
        }
        if rx.recv_timeout(Duration::from_millis(100)).is_ok() || receipt.folder.join("cancel").exists() {
            child.cancel()?;
            return Ok(1);
        }
    }
}
