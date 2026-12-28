//! A storage-only start gate. The writer inherits a standard-stream lease;
//! receipts remain active until that lease and the recorded process are gone.
#[cfg(unix)]
use crate::agent::transport::ChildGroup as StorageChild;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

// command-group starts Windows children suspended before assigning its Job.
// A storage launcher must run while awaiting GO so parent death during that
// assignment window delivers EOF instead of leaving a suspended orphan.
#[cfg(windows)]
struct StorageChild {
    child: std::process::Child,
    job: Option<std::os::windows::io::OwnedHandle>,
}
#[cfg(windows)]
impl StorageChild {
    fn spawn(command:&mut Command)->io::Result<Self> {
        Self::spawn_before_assign(command, |_|Ok(()))
    }
    fn spawn_before_assign(command:&mut Command, before:impl FnOnce(&mut std::process::Child)->io::Result<()>)->io::Result<Self> {
        use std::os::windows::{io::{AsRawHandle,FromRawHandle,OwnedHandle},process::CommandExt};
        use windows_sys::Win32::System::JobObjects::*;
        let job=unsafe {
            let handle=CreateJobObjectW(std::ptr::null(),std::ptr::null());
            if handle.is_null(){return Err(io::Error::last_os_error());}
            OwnedHandle::from_raw_handle(handle)
        };
        let mut limits:JOBOBJECT_EXTENDED_LIMIT_INFORMATION=unsafe{std::mem::zeroed()};
        limits.BasicLimitInformation.LimitFlags=JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        if unsafe{SetInformationJobObject(job.as_raw_handle(),JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),std::mem::size_of_val(&limits) as u32)}==0 {
            return Err(io::Error::last_os_error());
        }
        let mut child=command.creation_flags(0x08000000).spawn()?;
        let assigned=before(&mut child).and_then(|()| {
            if unsafe{AssignProcessToJobObject(job.as_raw_handle(),child.as_raw_handle())}==0 {
                Err(io::Error::last_os_error())
            } else {Ok(())}
        });
        if let Err(error)=assigned {
            child.stdin.take();
            let _=child.kill();
            let _=child.wait();
            return Err(error);
        }
        Ok(Self{child,job:Some(job)})
    }
    fn inner(&mut self)->&mut std::process::Child {&mut self.child}
    fn wait_for(&mut self, timeout:Duration)->io::Result<Option<ExitStatus>> {
        let deadline=Instant::now()+timeout;
        loop {
            if let Some(status)=self.child.try_wait()? {return Ok(Some(status));}
            if Instant::now()>=deadline {return Ok(None);}
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}
#[cfg(windows)]
impl Drop for StorageChild {
    fn drop(&mut self) {
        self.child.stdin.take();
        self.job.take(); // close the worker's last Job handle, killing descendants
        let _=self.child.wait();
    }
}

pub(super) use crate::node::sync_json as persist;

pub(super) enum Lease<'a> { Stdout, Stderr, Log(&'a File) }

pub(super) fn log_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).append(true).create(true);
    #[cfg(windows)] {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE};
        // Readers may inspect progress; another writer cannot masquerade as a
        // free lease while the actual Rclone/OpenSSH still owns this handle.
        // append(true) alone omits FILE_WRITE_DATA on Windows, so it cannot
        // truncate a declined handshake. All writers share this file object's
        // cursor through try_clone/inheritance; position it at EOF below.
        options.access_mode(GENERIC_READ | GENERIC_WRITE).share_mode(1 | 4);
    }
    let mut file = options.open(path)?;
    file.seek(SeekFrom::End(0))?;
    Ok(file)
}

pub(super) struct Launch {
    command: Command,
    folder: PathBuf,
    nonce: String,
    keep_input: bool,
    kind: String,
}
impl Launch {
    pub fn new(folder: &Path, kind: &str, program: impl AsRef<OsStr>, keep_input: bool) -> Result<Self> {
        let nonce = super::rclone::token()?;
        let executable = std::env::current_exe()?;
        // The Rust test harness has no __storage-exec command. Integration
        // fixtures exercise the same launch handshake with the built node.
        #[cfg(test)]
        let executable = std::env::var_os("WEVIA_TEST_NODE_BINARY").map(PathBuf::from).unwrap_or(executable);
        let mut command = Command::new(executable);
        command.arg("__storage-exec").arg(folder).arg(&nonce)
            .arg(if keep_input { "pipe" } else { "null" }).arg(program);
        Ok(Self { command, folder: folder.into(), nonce, keep_input, kind: kind.into() })
    }
    pub fn command(&mut self) -> &mut Command { &mut self.command }
    pub fn spawn(self, slot: Lease<'_>) -> Result<Writer> {
        self.spawn_while(slot, || true)
    }
    pub fn spawn_while(mut self, slot: Lease<'_>, wanted: impl Fn() -> bool) -> Result<Writer> {
        ensure!(wanted() && !self.folder.join("cancel").exists(), "复制已取消。");
        let name = match slot { Lease::Log(_) => "transfer.log".into(), _ => format!("writer-{}.lease", self.nonce) };
        let lease = match slot { Lease::Log(log) => log.try_clone()?, _ => log_file(&self.folder.join(&name))? };
        #[cfg(unix)] lease.lock()?;
        let path = self.folder.join(format!("writer-{}.json", self.nonce));
        let mut record = json!({"version":1,"nonce":self.nonce,"stage":"prepared","lease":name,"kind":self.kind});
        persist(&path, &record)?;
        self.command.stdin(Stdio::piped());
        match slot {
            Lease::Stdout => { self.command.stdout(lease.try_clone()?); }
            Lease::Stderr | Lease::Log(_) => { self.command.stderr(lease.try_clone()?); }
        }
        // Even if Job assignment fails on Windows, the blocked launcher sees
        // EOF when spawn drops its pipe; no real command has been started.
        let mut group = StorageChild::spawn(&mut self.command)?;
        drop(lease);
        let mut input = group.inner().stdin.take().context("缺少启动管道。")?;
        let ready = self.folder.join(format!("writer-{}.ready", self.nonce));
        let deadline = Instant::now() + Duration::from_secs(5);
        let identity = loop {
            if let Ok(value) = crate::node::json_file(&ready) {
                ensure!(value["nonce"] == self.nonce && value["pid"].as_u64() == Some(u64::from(group.inner().id())), "复制启动身份不匹配。");
                break value;
            }
            ensure!(wanted() && !self.folder.join("cancel").exists(), "复制已取消。");
            ensure!(group.wait_for(Duration::from_millis(20))?.is_none() && Instant::now() < deadline, "复制启动进程未就绪。");
        };
        record["identity"] = identity;
        record["stage"] = json!("armed");
        persist(&path, &record)?;
        ensure!(wanted() && !self.folder.join("cancel").exists(), "复制已取消。");
        input.write_all(self.nonce.as_bytes())?;
        input.flush()?;
        let input = self.keep_input.then_some(input);
        Ok(Writer { group: Some(group), input, path, record })
    }
}

pub(super) struct Writer {
    group: Option<StorageChild>,
    pub input: Option<ChildStdin>,
    path: PathBuf,
    record: Value,
}
impl Writer {
    pub fn open_log(&self) -> Result<File> {
        let folder = self.path.parent().context("缺少复制任务目录。")?;
        let lease = self.record["lease"].as_str().context("缺少复制进程日志。")?;
        Ok(File::open(folder.join(lease))?)
    }

    pub fn stdout(&mut self) -> Option<ChildStdout> { self.group.as_mut()?.inner().stdout.take() }
    pub fn poll(&mut self) -> io::Result<Option<ExitStatus>> {
        self.group.as_mut().unwrap().wait_for(Duration::ZERO)
    }
    /// Withdraw a speculative read-only Rclone process. There is no remote
    /// write to finish gracefully. Drop reaps the group before recording
    /// completion, without the Unix cancellation grace period.
    pub fn withdraw(self) {
        drop(self);
    }
    pub fn cancel(&mut self) -> io::Result<()> {
        self.input.take();
        #[cfg(unix)] {
            // This is our unreaped leader; ChildGroup retains ownership until
            // Drop kills remaining group members and performs the sole wait.
            let pid = self.group.as_mut().unwrap().inner().id();
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM); }
            let _ = self.group.as_mut().unwrap().wait_for(Duration::from_secs(4))?;
        }
        self.group.take();
        Ok(())
    }
}
impl Drop for Writer {
    fn drop(&mut self) {
        self.input.take();
        self.group.take(); // group shutdown precedes the finished receipt
        self.record["stage"] = json!("finished");
        let _ = persist(&self.path, &self.record);
    }
}

/// Private CLI entry. No actual command can run before armed is durable and a
/// complete nonce frame arrives. Read the raw handle so buffering cannot consume
/// the SSH protocol bytes that follow GO before the actual command inherits it.
pub fn launch(args: &[OsString]) -> Result<()> {
    ensure!(args.len() >= 4, "无效的复制启动参数。");
    let folder = Path::new(&args[0]);
    let nonce = args[1].to_str().filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())).context("启动标识无效。")?;
    let path = folder.join(format!("writer-{nonce}.json"));
    let record = crate::node::json_file(&path)?;
    ensure!(record["nonce"] == nonce && record["stage"] == "prepared", "启动记录无效。");
    let mut identity = identity(std::process::id())?.context("无法确认复制启动身份。")?;
    identity["nonce"] = json!(nonce);
    persist(&folder.join(format!("writer-{nonce}.ready")), &identity)?;
    let mut frame = [0u8; 32];
    {
        #[cfg(unix)]
        let mut input = {
            use std::os::fd::AsFd;
            File::from(io::stdin().as_fd().try_clone_to_owned()?)
        };
        #[cfg(windows)]
        let mut input = {
            use std::os::windows::io::AsHandle;
            File::from(io::stdin().as_handle().try_clone_to_owned()?)
        };
        input.read_exact(&mut frame)?;
    }
    ensure!(frame == nonce.as_bytes() && !folder.join("cancel").exists(), "复制启动已撤回。");
    let armed = crate::node::json_file(&path)?;
    ensure!(armed["stage"] == "armed" && armed["identity"] == identity, "复制启动未登记。");
    let mut command = Command::new(&args[3]);
    command.args(&args[4..]);
    if args[2] == "null" { command.stdin(Stdio::null()); }
    else { ensure!(args[2] == "pipe", "启动管道模式无效。"); }
    #[cfg(unix)] {
        use std::os::unix::process::CommandExt;
        Err(command.exec().into())
    }
    #[cfg(windows)] {
        use std::os::windows::process::CommandExt;
        // The launcher was assigned to the worker-owned kill-on-close Job
        // before GO; its child inherits that membership and all three streams.
        // The launcher's CREATE_NO_WINDOW flag is not inherited by Rclone.
        let status = command.creation_flags(0x08000000).status()?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

fn missing(error: io::Error) -> io::Result<Option<Value>> {
    #[cfg(unix)] let gone = error.raw_os_error() == Some(libc::ESRCH);
    #[cfg(windows)] let gone = error.raw_os_error() == Some(87);
    if error.kind() == io::ErrorKind::NotFound || gone { Ok(None) } else { Err(error) }
}

#[cfg(target_os="linux")]
fn identity(pid: u32) -> io::Result<Option<Value>> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) { Ok(s)=>s, Err(e)=>return missing(e) };
    let tail = stat.rsplit_once(')').ok_or(io::ErrorKind::InvalidData)?.1;
    let fields: Vec<_> = tail.split_whitespace().collect();
    if fields.first().is_some_and(|s| matches!(*s,"Z"|"X")) { return Ok(None); }
    let birth = fields.get(19).ok_or(io::ErrorKind::InvalidData)?;
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(Some(json!({"pid":pid,"birth":birth,"boot":boot.trim()})))
}
#[cfg(target_os="macos")]
fn identity(pid: u32) -> io::Result<Option<Value>> {
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of_val(&info) as i32;
        if libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0, (&mut info as *mut libc::proc_bsdinfo).cast(), size) != size {
            return missing(io::Error::last_os_error());
        }
        if info.pbi_status == 5 { return Ok(None); } // SZOMB
        Ok(Some(json!({"pid":pid,"birth":format!("{}:{}",info.pbi_start_tvsec,info.pbi_start_tvusec),"boot":"darwin"})))
    }
}
#[cfg(windows)]
fn identity(pid: u32) -> io::Result<Option<Value>> {
    use windows_sys::Win32::{Foundation::*,System::Threading::*};
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() { return missing(io::Error::last_os_error()); }
        let (mut created,mut exited,mut kernel,mut user): (FILETIME,FILETIME,FILETIME,FILETIME)=std::mem::zeroed();
        let ok = GetProcessTimes(handle,&mut created,&mut exited,&mut kernel,&mut user);
        CloseHandle(handle);
        if ok == 0 { return Err(io::Error::last_os_error()); }
        if exited.dwLowDateTime != 0 || exited.dwHighDateTime != 0 { return Ok(None); }
        let birth = ((created.dwHighDateTime as u64)<<32) | created.dwLowDateTime as u64;
        Ok(Some(json!({"pid":pid,"birth":birth.to_string(),"boot":"windows"})))
    }
}
fn matches(expected: &Value, actual: &Value) -> bool {
    ["pid","birth","boot"].iter().all(|k| !expected[k].is_null() && expected[k] == actual[k])
}

// Recovered processes are no longer waitable children. Signal the OS object,
// never a bare PID that could be replaced after the birth check.
fn signal_identity(expected: &Value, _force: bool) -> io::Result<()> {
    let pid = expected["pid"].as_u64().and_then(|n|u32::try_from(n).ok()).filter(|n|*n>1).ok_or(io::ErrorKind::InvalidData)?;
    #[cfg(target_os="linux")] {
        use std::os::fd::{FromRawFd,AsRawFd,OwnedFd};
        let raw=unsafe {libc::syscall(libc::SYS_pidfd_open,pid as libc::pid_t,0u32)};
        if raw<0 { let e=io::Error::last_os_error(); return if e.raw_os_error()==Some(libc::ESRCH) {Ok(())}else{Err(e)}; }
        let fd=unsafe {OwnedFd::from_raw_fd(raw as i32)};
        if !identity(pid)?.as_ref().is_some_and(|v|matches(expected,v)) {return Ok(());}
        let result=unsafe {libc::syscall(libc::SYS_pidfd_send_signal,fd.as_raw_fd(),if _force {libc::SIGKILL}else{libc::SIGTERM},std::ptr::null::<libc::siginfo_t>(),0u32)};
        if result<0 && io::Error::last_os_error().raw_os_error()!=Some(libc::ESRCH) {return Err(io::Error::last_os_error());}
        Ok(())
    }
    #[cfg(target_os="macos")] {
        #[repr(C)] struct Unique { uuid:[u8;16], unique:u64, parent:u64, version:i32, reserved:[u8;20] }
        unsafe {
            type Signal=unsafe extern "C" fn(*const u32,i32)->i32;
            let api=libc::dlsym(libc::RTLD_DEFAULT,b"proc_signal_with_audittoken\0".as_ptr().cast());
            if api.is_null(){return Err(io::ErrorKind::Unsupported.into());}
            let mut info:Unique=std::mem::zeroed(); let size=std::mem::size_of_val(&info) as i32;
            if libc::proc_pidinfo(pid as i32,17,0,(&mut info as *mut Unique).cast(),size)!=size{return Err(io::Error::last_os_error());}
            if !identity(pid)?.as_ref().is_some_and(|v|matches(expected,v)){return Ok(());}
            let mut audit=[0u32;8];audit[5]=pid;audit[7]=info.version as u32;
            let send:Signal=std::mem::transmute(api);
            let error=send(audit.as_ptr(),if _force{libc::SIGKILL}else{libc::SIGTERM});
            if error==0 || error==libc::ESRCH {Ok(())}else{Err(io::Error::from_raw_os_error(error))}
        }
    }
    #[cfg(windows)] {
        use windows_sys::Win32::{Foundation::*,System::Threading::*};
        unsafe {
            let handle=OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION|PROCESS_TERMINATE,0,pid);
            if handle.is_null(){return Err(io::Error::last_os_error());}
            let (mut start,mut end,mut kernel,mut user):(FILETIME,FILETIME,FILETIME,FILETIME)=std::mem::zeroed();
            let ok=GetProcessTimes(handle,&mut start,&mut end,&mut kernel,&mut user);
            let birth=(((start.dwHighDateTime as u64)<<32)|start.dwLowDateTime as u64).to_string();
            let result=if ok!=0 && expected["birth"]==birth {TerminateProcess(handle,1)}else{1};
            CloseHandle(handle);
            if result==0 {Err(io::Error::last_os_error())}else{Ok(())}
        }
    }
}

fn lease_busy(path: &Path) -> io::Result<bool> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f)=>f,
        Err(e) if e.kind()==io::ErrorKind::NotFound=>return Ok(false),
        #[cfg(windows)] Err(e) if e.raw_os_error()==Some(32)=>return Ok(true),
        Err(e)=>return Err(e),
    };
    #[cfg(unix)] {
        match file.try_lock() {
            Ok(())=>Ok(false),
            Err(std::fs::TryLockError::WouldBlock)=>Ok(true),
            Err(std::fs::TryLockError::Error(e))=>Err(e),
        }
    }
    #[cfg(windows)] { drop(file); Ok(false) }
}

/// Call only while holding a free worker.lock. The returned value is active
/// when any guarded writer remains, or evidence cannot be read safely.
pub(super) fn recover(folder: &Path, row: &mut Value) -> Result<bool> {
    let mut active=false;
    let mut unknown=None;
    let cancel=folder.join("cancel").exists();
    for entry in fs::read_dir(folder)? {
        let entry=entry?; let name=entry.file_name(); let name=name.to_string_lossy();
        if !(name.starts_with("writer-") && name.ends_with(".json")) {continue;}
        let result=(||->Result<bool>{
            let mut record=crate::node::json_file(&entry.path())?;
            let lease=record["lease"].as_str().filter(|s|!s.contains(['/', '\\']) && *s!=".." ).context("复制租约无效。")?;
            let busy=lease_busy(&folder.join(lease))?;
            // Writer::drop records completion only after reaping the group.
            // A recycled PID may now be inaccessible (e.g. vmmemWSL). Keep
            // checking the inherited lease, but never probe or signal that PID.
            if record["stage"] == "finished" { return Ok(busy); }
            let expected=&record["identity"];
            let pid=expected["pid"].as_u64().and_then(|n|u32::try_from(n).ok());
            let live=pid.map(identity).transpose()?.flatten().is_some_and(|v|matches(expected,&v));
            if cancel && live {
                let now=super::runtime::now();
                let sent=record["cancel_sent"].as_f64();
                signal_identity(expected,sent.is_some_and(|t|now-t>=4.0))?;
                if sent.is_none(){record["cancel_sent"]=json!(now);persist(&entry.path(),&record)?;}
            }
            Ok(busy || live)
        })();
        match result {Ok(busy)=>active|=busy,Err(error)=>{active=true;unknown=Some(error.to_string());}}
    }
    // A remote helper receipt is required even after the local SSH has exited.
    let remote=folder.join("helper.json");
    if remote.exists() {
        match crate::node::json_file(&remote) {
            Ok(r) if r["started"]==true && r["terminal"]!=true=>{active=true;unknown.get_or_insert("等待接收设备确认复制已停止。".into());}
            Err(error)=>{active=true;unknown=Some(error.to_string());}
            _=>{}
        }
    }
    if active {
        row["phase"]=json!("running");
        row["lifecycle"]=json!(if unknown.is_some(){"unknown"}else{"recovering"});
        row["cancel_requested"]=json!(cancel);
        if let Some(error)=unknown {row["lifecycle_error"]=json!(error);}
    } else { row["lifecycle"]=json!("finished"); row.as_object_mut().map(|m|m.remove("lifecycle_error")); }
    Ok(active)
}

pub(super) const INTERRUPTED: &str = "复制进程已中断。已写入的文件保留，可查看文件明细。";

pub(super) fn legacy_candidate(row: &Value) -> bool {
    row["phase"] == "running" || row["failure"]["code"] == "interrupted" || row["error"] == INTERRUPTED
}

/// Upgrade only active legacy tasks, or interrupted tasks with a currently
/// observed writable log handle. A historical error by itself is never live.
pub(super) fn legacy(folder: &Path, row: &mut Value) -> Result<bool> {
    if !legacy_candidate(row) { return Ok(false); }
    #[cfg(target_os="linux")] {
        use std::os::unix::fs::MetadataExt;
        if let Ok(log) = fs::metadata(folder.join("transfer.log")) {
            for process in fs::read_dir("/proc")?.flatten() {
                let Some(pid) = process.file_name().to_str().and_then(|v|v.parse::<u32>().ok()) else { continue };
                if process.metadata().is_ok_and(|m|m.uid()!=unsafe{libc::geteuid()}) { continue; }
                let Ok(files) = fs::read_dir(process.path().join("fd")) else { continue };
                let writable = files.flatten().any(|fd| {
                    if !fs::metadata(fd.path()).is_ok_and(|m|m.dev()==log.dev() && m.ino()==log.ino()) {return false;}
                    fs::read_to_string(process.path().join("fdinfo").join(fd.file_name())).ok()
                        .and_then(|s| s.lines().find_map(|l|l.strip_prefix("flags:").and_then(|v|u32::from_str_radix(v.trim(),8).ok())))
                        .is_some_and(|flags| flags & 3 != 0)
                });
                if writable {
                    if let Some(identity) = identity(pid)? {
                        let nonce = super::rclone::token()?;
                        persist(&folder.join(format!("writer-{nonce}.json")), &json!({"version":1,"nonce":nonce,"stage":"armed","kind":"legacy","lease":"transfer.log","identity":identity}))?;
                        row["lifetime_version"] = json!(1);
                        return recover(folder,row);
                    }
                }
            }
        }
        // A previous boot cannot retain a process from this receipt.
        if let Ok(uptime) = fs::read_to_string("/proc/uptime") {
            if let Some(up) = uptime.split_whitespace().next().and_then(|n|n.parse::<f64>().ok()) {
                if row["created"].as_f64().is_some_and(|n|n < super::runtime::now()-up-1.0) { return Ok(false); }
            }
        }
    }
    if row["phase"] == "running" && row["started"] == true {
        row["lifecycle"] = json!("unknown");
        row["lifecycle_error"] = json!("旧复制任务没有写者身份记录，暂时无法确认已停止。");
        row["cancel_requested"] = json!(folder.join("cancel").exists());
        return Ok(true);
    }
    Ok(false)
}

#[test]
fn finished_writer_only_keeps_the_transfer_busy_while_its_lease_is_held() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let folder = dir.path();
    let receipt = folder.join("writer-fixture.json");
    let mut row = json!({});
    // Use a live PID to make any stale PID check observable, without signals.
    let mut writer = json!({"stage":"armed","lease":"writer-fixture.lease",
        "identity":identity(std::process::id())?.unwrap()});
    persist(&receipt, &writer)?;
    assert!(recover(folder, &mut row)?);
    let lease = log_file(&folder.join("writer-fixture.lease"))?;
    #[cfg(unix)] lease.lock()?;
    writer["stage"] = json!("finished");
    persist(&receipt, &writer)?;
    assert!(recover(folder, &mut row)?);
    drop(lease);
    assert!(!recover(folder, &mut row)?);
    assert_eq!(row["lifecycle"], "finished");
    Ok(())
}

#[cfg(all(test,windows))]
mod tests {
    use super::*;
    #[test]
    fn parent_death_before_job_assignment_closes_the_waiting_gate() {
        const ROLE:&str="WEVIA_TEST_STORAGE_ASSIGNMENT";
        const GATE:&str="WEVIA_TEST_STORAGE_ASSIGNMENT_GATE";
        const TEST:&str="storage::lifetime::tests::parent_death_before_job_assignment_closes_the_waiting_gate";
        if let Some(folder)=std::env::var_os(ROLE).map(PathBuf::from) {
            if std::env::var_os(GATE).is_some() {
                fs::write(folder.join("ready"),b"ready").unwrap();
                let mut go=String::new();
                io::stdin().read_line(&mut go).unwrap();
                if go.trim_end()=="GO" {fs::write(folder.join("target"),b"unexpected").unwrap();}
                return;
            }
            // Exercise native process/pipe ownership directly, independent of
            // PowerShell startup and its console input handling.
            let mut command=Command::new(std::env::current_exe().unwrap());
            command.args(["--exact",TEST,"--nocapture"]).env(GATE,"1")
                .stdin(Stdio::piped()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
            let _gate=StorageChild::spawn_before_assign(&mut command,|child| {
                let deadline=Instant::now()+Duration::from_secs(10);
                while !folder.join("ready").exists() {
                    if let Some(status)=child.try_wait()? {
                        return Err(io::Error::other(format!("test gate exited before GO: {status}")));
                    }
                    if Instant::now()>=deadline {return Err(io::Error::other("test gate did not become ready"));}
                    std::thread::sleep(Duration::from_millis(20));
                }
                // Publish atomically: an existing but empty PID file is not
                // evidence that the unassigned child has reached the gate.
                crate::node::write_json(&folder.join("pid.json"),&json!({"pid":child.id()}))
                    .map_err(io::Error::other)?;
                loop {std::thread::park();}
            }).unwrap_or_else(|error|panic!("assignment worker setup failed: {error}"));
            panic!("assignment worker unexpectedly returned");
        }
        let folder=tempfile::tempdir().unwrap();
        let log_path=folder.path().join("worker.log");
        let log=File::create(&log_path).unwrap();
        let mut command=Command::new(std::env::current_exe().unwrap());
        command.args(["--exact",TEST,"--nocapture"])
            .env(ROLE,folder.path()).env_remove(GATE).stdin(Stdio::null())
            .stdout(log.try_clone().unwrap()).stderr(log);
        // The outer Job is fixture cleanup only, and stays open while the
        // unassigned grandchild must prove it exits from its own stdin EOF.
        let mut worker=crate::agent::transport::ChildGroup::spawn(&mut command).unwrap();
        let diagnostics=||fs::read_to_string(&log_path).unwrap_or_default();
        let deadline=Instant::now()+Duration::from_secs(15);
        while !folder.path().join("pid.json").exists() {
            assert!(Instant::now()<deadline,"assignment worker did not become ready\n{}",diagnostics());
            let status=worker.wait_for(Duration::from_millis(20)).unwrap();
            assert!(status.is_none(),"assignment worker exited {status:?}\n{}",diagnostics());
        }
        let pid=crate::node::json_file(&folder.path().join("pid.json")).unwrap()["pid"].as_u64().unwrap() as u32;
        assert!(identity(pid).unwrap().is_some());
        worker.inner().kill().unwrap();
        assert!(worker.wait_for(Duration::from_secs(5)).unwrap().is_some());
        let deadline=Instant::now()+Duration::from_secs(5);
        while identity(pid).unwrap().is_some() {
            assert!(Instant::now()<deadline,"unassigned gate survived parent death");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!folder.path().join("target").exists());
    }
}
