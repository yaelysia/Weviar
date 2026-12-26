//! Node installation layout and lifecycle shared by the launcher and updater.
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub mod manage;
pub mod update;

pub const POLL: Duration = Duration::from_millis(200);

// Reuse the roster's handle-based identity for immutable file snapshots.
// Retain only metadata, never an open handle that blocks Windows replacement.
#[cfg(unix)]
fn file_identity(_: &File, metadata: &fs::Metadata) -> Option<(u64, u128)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino().into()))
}

#[cfg(windows)]
fn file_identity(file: &File, _: &fs::Metadata) -> Option<(u64, u128)> {
    use std::{mem::size_of, os::windows::io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO};
    let mut info = FILE_ID_INFO::default();
    let result = unsafe {
        GetFileInformationByHandleEx(file.as_raw_handle(), FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(), size_of::<FILE_ID_INFO>() as u32)
    };
    let id = u128::from_le_bytes(info.FileId.Identifier);
    (result != 0 && id != 0).then_some((info.VolumeSerialNumber, id))
}

#[derive(Clone, Copy, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct MetadataStamp {
    pub modified: std::time::SystemTime,
    size: u64,
    #[cfg(unix)]
    change: (u64, u64, i64, i64, u32),
    #[cfg(windows)]
    change: (u64, u64, u32),
}

pub(crate) fn metadata_stamp(meta: &fs::Metadata) -> Option<MetadataStamp> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt;
    Some(MetadataStamp {
        modified: meta.modified().ok()?, size: meta.len(),
        #[cfg(unix)]
        change: (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec(), meta.mode()),
        #[cfg(windows)]
        change: (meta.creation_time(), meta.last_write_time(), meta.file_attributes()),
    })
}

pub(crate) type FileStamp = ((u64, u128), MetadataStamp, i64);
pub(crate) fn snapshot_stamp(file: &File) -> Option<FileStamp> {
    let meta = file.metadata().ok()?;
    #[cfg(unix)]
    let change = 0;
    #[cfg(windows)]
    let change = {
        use std::{mem::size_of, os::windows::io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{FileBasicInfo, GetFileInformationByHandleEx, FILE_BASIC_INFO};
        let mut basic = FILE_BASIC_INFO::default();
        let result = unsafe {
            GetFileInformationByHandleEx(file.as_raw_handle(), FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(), size_of::<FILE_BASIC_INFO>() as u32)
        };
        if result == 0 { return None; }
        basic.ChangeTime
    };
    Some((file_identity(file, &meta)?, metadata_stamp(&meta)?, change))
}

// Windows 文件锁要求可读或可写的句柄。打开已有锁文件时保留内容。
pub(crate) fn open_lock(path: impl AsRef<Path>) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)
}

pub(crate) fn exclusive_lock(path: impl AsRef<Path>) -> io::Result<File> {
    let file = open_lock(path)?;
    file.lock()?;
    Ok(file)
}

fn operation_lock(folder: &Path) -> io::Result<File> {
    open_lock(folder.join("operation.lock"))
}

pub fn private_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(path)
}

pub fn data_home() -> Result<PathBuf> {
    #[cfg(windows)]
    let path = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| env::var_os("USERPROFILE").map(|s| PathBuf::from(s).join("AppData/Local")))
        .map(|p| p.join("ClaudeWorkbench"));
    #[cfg(unix)]
    let path = env::var_os("HOME").map(|s| PathBuf::from(s).join(".local/share/claude-workbench"));
    path.context("无法确定节点账户的应用目录。")
}

pub fn arch() -> String {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else {
        env::consts::OS
    };
    let cpu = if cfg!(all(
        target_arch = "aarch64",
        any(windows, target_os = "macos")
    )) {
        "arm64"
    } else {
        env::consts::ARCH
    };
    format!("{os}-{cpu}")
}

/// Slice a sorted result before rendering it. The caller validates its own
/// cursor and limit and attaches the rows under the protocol-specific field.
pub(crate) fn offset_page<T>(rows: Vec<T>, cursor: u64, limit: usize) -> (Value, impl Iterator<Item = T>) {
    let total = rows.len();
    let start = cursor.min(total as u64) as usize;
    let next = start.saturating_add(limit);
    let result = json!({"total":total, "next_cursor":(next < total).then_some(next)});
    (result, rows.into_iter().skip(start).take(limit))
}

pub fn json_file(path: &Path) -> Result<Value> {
    let bytes = fs::read(path)?;
    Ok(serde_json::from_slice(
        bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes),
    )?)
}

/// Keep serialization bounded even for large journals. A failed flush must
/// leave the previous file intact, so only publish after this returns.
pub(crate) fn json_to(writer: impl Write, value: &impl serde::Serialize) -> Result<()> {
    let mut out = io::BufWriter::new(writer);
    serde_json::to_writer(&mut out, value)?;
    out.flush()?;
    Ok(())
}

pub(crate) fn json_temp(parent: &Path, value: &impl serde::Serialize) -> Result<tempfile::NamedTempFile> {
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    json_to(&mut temp, value)?;
    Ok(temp)
}

// Publish the already prepared file. Only the caller knows which ACL, mode
// and durability its contents require.
pub(crate) fn publish(temp: tempfile::NamedTempFile, path: &Path) -> Result<File> {
    replace_with_retry(temp, path, Duration::from_secs(1), Duration::from_millis(20))
}

fn replace_with_retry(mut temp: tempfile::NamedTempFile, path: &Path,
                      timeout: Duration, interval: Duration) -> Result<File> {
    let deadline = Instant::now() + timeout;
    loop {
        match temp.persist(path) {
            Ok(file) => return Ok(file),
            Err(e) if cfg!(windows) && matches!(e.error.raw_os_error(), Some(5 | 32 | 33))
                && Instant::now() < deadline =>
            {
                temp = e.file;
                thread::sleep(interval);
            }
            Err(e) => return Err(e.error.into()),
        }
    }
}

fn replace_json(path: &Path, value: &Value) -> Result<File> {
    let mut temp = json_temp(path.parent().context("状态文件缺少父目录")?, value)?;
    writeln!(temp)?;
    temp.flush()?;
    publish(temp, path)
}

pub fn write_json(path: &Path, value: &Value) -> Result<()> {
    replace_json(path, value)?;
    Ok(())
}

pub(crate) fn sync_json(path: &Path, value: &Value) -> Result<()> {
    replace_json(path, value)?.sync_all()?;
    #[cfg(unix)]
    File::open(path.parent().context("状态文件缺少目录。")?)?.sync_all()?;
    Ok(())
}

pub fn version(app: &Path) -> Result<String> {
    json_file(&app.join("wevia-release.json"))?["version"]
        .as_str()
        .map(str::to_owned)
        .context("安装包缺少版本信息。")
}

pub fn active_app(app: &Path, state: &Path) -> PathBuf {
    let selected = (|| -> Option<PathBuf> {
        let record = json_file(&state.join("updates/current.json")).ok()?;
        let (slot, v) = (record["slot"].as_str()?, record["version"].as_str()?);
        if !update::valid_slot(slot, v)
            || update::version_key(v).ok()? < update::version_key(&version(app).ok()?).ok()?
        {
            return None;
        }
        let entry = state.join("updates/versions").join(slot).join("app");
        (has_entry(&entry) && version(&entry).ok()?.as_str() == v).then_some(entry)
    })();
    selected.unwrap_or_else(|| app.to_owned())
}

fn native_manifest(app: &Path) -> bool {
    json_file(&app.join("wevia-release.json")).is_ok_and(|v| v["node_runtime"] == "rust")
}
fn has_entry(app: &Path) -> bool {
    native_manifest(app) && launcher(app).is_ok_and(|p| p.is_file())
}
pub fn node_command(app: &Path, action: &str) -> Command {
    let mut command = Command::new(runtime_launcher(app).expect("absolute installation path"));
    command.arg(action);
    command
}

/// A Windows launcher can itself be the child of a pipe-capturing application.
/// A detached grandchild must not retain an extra handle to that original pipe
/// when its own stdout/stderr are redirected to a log.
#[cfg(windows)]
pub fn isolate_standard_handles() {
    use windows_sys::Win32::{
        Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE},
        System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
    };
    for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let handle = GetStdHandle(stream);
            if !handle.is_null() && handle != INVALID_HANDLE_VALUE {
                SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
            }
        }
    }
}

pub fn detached(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x00000008 | 0x00000200);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Called in the child between fork and exec. setsid is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
    }
}

pub fn launch_node(app: &Path, state: &Path, log: &File, workbench: bool) -> Result<Child> {
    let mut command = node_command(app, "serve");
    command
        .arg("--state")
        .arg(state)
        .current_dir(app)
        .env_remove("WEVIA_COMPAT_PID")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?);
    if workbench {
        command.arg("--workbench");
    }
    detached(&mut command);
    Ok(command.spawn()?)
}

pub fn node_log(state: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(state.join("nodes.log"))
}

pub struct LocalNode {
    pub port: u16,
    pub origin: String,
    http: ureq::Agent,
}

impl LocalNode {
    pub(crate) fn configured_port() -> Result<u16> {
        Ok(env::var("WEVIA_LOOPBACK_PORT")
            .unwrap_or_else(|_| "18769".into())
            .parse()?)
    }

    pub fn new() -> Result<Self> {
        let port = Self::configured_port()?;
        let http = ureq::AgentBuilder::new()
            .try_proxy_from_env(false)
            .redirects(0)
            .timeout(Duration::from_secs(5))
            .build();
        Ok(Self {
            port,
            origin: format!("http://127.0.0.1:{port}"),
            http,
        })
    }

    pub fn health(&self) -> Value {
        self.http
            .get(&format!("{}/api/node-health", self.origin))
            .call()
            .ok()
            .and_then(|reply| reply.into_json().ok())
            .unwrap_or(Value::Null)
    }

    pub fn join_request(&self, state: &Path) -> Result<String> {
        let expected = state_id(state).context("无法读取节点状态目录，请先启动织域节点。")?;
        let url = format!("{}/api/nodes", self.origin);
        let panel: Value = self.http.get(&url).call()
            .context("无法读取本机织域面板，请确认节点已启动，并使用节点的运行账户和面板端口。")?
            .into_json()?;
        let running_state = panel["state_id"].as_str()
            .context("运行中的织域节点不支持 join-request，请更新并重启节点。")?;
        ensure!(running_state == expected, "面板端口对应的节点状态目录与命令参数不符。");
        let csrf = panel["csrf"].as_str().context("本机织域面板缺少操作令牌。")?;

        let response = match self.http.post(&url)
            .set("Origin", &self.origin)
            .set("X-Workbench-Node", csrf)
            .timeout(Duration::from_secs(90))
            .send_json(serde_json::json!({"action":"mesh-join-request"}))
        {
            Ok(response) => response,
            Err(ureq::Error::Status(status, response)) => {
                let error = response.into_json::<Value>().unwrap_or(Value::Null);
                let reason = error["error"].as_str().unwrap_or("节点未提供错误详情。");
                bail!("生成入域申请码失败（HTTP {status}）。{reason}");
            }
            Err(error) => return Err(error).context("未收到节点响应，请重新运行命令获取申请码。"),
        };
        let result: Value = response.into_json()?;
        result["code"].as_str().map(str::to_owned).context("节点未返回入域申请码。")
    }
}

pub fn state_id(path: &Path) -> Result<String> {
    let normalized = dunce::canonicalize(path)?;
    #[cfg(windows)]
    let bytes = &normalized.to_string_lossy().to_lowercase().into_bytes();
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        normalized.as_os_str().as_bytes()
    };
    Ok(weviar_core::identity::hash(bytes))
}

pub fn read_pid(state: &Path) -> Result<Option<u32>> {
    match fs::read_to_string(state.join("node.pid")) {
        Ok(s) => Ok(Some(s.trim().parse()?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

// A node publishes a numeric PID after binding. A truncated older file
// does not identify an owner while a new child is starting.
fn startup_pid(state: &Path) -> Result<Option<u32>> {
    match read_pid(state) {
        Err(e) if e.is::<std::num::ParseIntError>() => Ok(None),
        other => other,
    }
}

pub fn stop(state: &Path) -> Result<()> {
    let Some(pid) = read_pid(state)? else {
        return Ok(());
    };
    File::create(state.join(format!("node-stop-{pid}")))?;
    wait_stopped(state, pid)
}

fn wait_stopped(state: &Path, pid: u32) -> Result<()> {
    let port = LocalNode::new()?.port;
    let end = Instant::now() + Duration::from_secs(55);
    loop {
        if read_pid(state)? != Some(pid) {
            #[cfg(windows)]
            {
                use windows_sys::Win32::NetworkManagement::IpHelper::MIB_TCP_STATE_LISTEN;
                let pending = crate::system::port_owners(port)
                    .is_some_and(|rows| rows.contains(&(MIB_TCP_STATE_LISTEN as u32, pid)));
                if !pending { return Ok(()); }
            }
            #[cfg(not(windows))]
            return Ok(());
        } else if std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).is_ok() {
            // A crash can leave both the PID file and its stop marker behind.
            // The serving process owns this port until after PID cleanup.
            return Ok(());
        }
        ensure!(Instant::now() < end, "节点进程 {pid} 的监听仍在退出，请查看 nodes.log。");
        thread::sleep(POLL);
    }
}

pub fn start(app: &Path, state: &Path, workbench: bool, open: bool) -> Result<()> {
    let local = LocalNode::new()?;
    let id = state_id(state)?;
    if let Some(pid) = startup_pid(state)? {
        if state.join(format!("node-stop-{pid}")).exists() {
            wait_stopped(state, pid)?;
        }
    }
    let ready = || -> Result<bool> {
        let info = local.health();
        if info["protocol"] != 1 {
            return Ok(false);
        }
        ensure!(info["state_id"] == id, "节点端口已被其他状态目录使用。");
        Ok(true)
    };
    let already_running = ready()?;
    update::remember_launcher(app, state);
    if !already_running {
        let mut child = launch_node(&active_app(app, state), state, &node_log(state)?, workbench)?;
        let end = Instant::now() + Duration::from_secs(25);
        while !ready()? {
            if let Some(status) = child.try_wait()? {
                bail!("节点进程已退出（{status}），请查看 nodes.log。");
            }
            ensure!(Instant::now() < end, "节点面板未能启动，请查看 nodes.log。");
            thread::sleep(POLL);
        }
    }
    let url = format!("{}/", local.origin);
    println!("{url}");
    if open {
        #[cfg(windows)]
        let mut browser = {
            let mut c = Command::new("rundll32.exe");
            c.arg("url.dll,FileProtocolHandler");
            c
        };
        #[cfg(target_os = "macos")]
        let mut browser = Command::new("open");
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut browser = Command::new("xdg-open");
        let _ = browser
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
    Ok(())
}

pub fn configure(state: &Path, port: Option<u16>, offers: &[String]) -> Result<()> {
    if let Some(port) = port {
        if port == 0 {
            return Err(anyhow!("SSH 端口必须在 1 到 65535 之间。"));
        }
        let path=state.join("receiver.json");
        let mut settings=if path.try_exists()? {json_file(&path)?} else {json!({})};
        anyhow::ensure!(settings.is_object(),"接入配置无效。");
        settings["enabled"]=true.into();
        settings["port"]=port.into();
        write_json(&path,&settings)?;
    }
    if !offers.is_empty() {
        write_json(&state.join("providers.json"), &json!(offers))?;
    }
    Ok(())
}

pub mod components;
pub mod peers;
pub mod mesh;
pub mod mesh_gateway;
pub mod route_settings;
mod projects;
mod mesh_keys;
pub mod transport;

mod resources;
pub mod service;

pub fn launcher(app: &Path) -> Result<PathBuf> {
    Ok(app
        .parent()
        .context("节点包缺少入口目录。")?
        .join(if cfg!(windows) { "Wevia.exe" } else { "wevia" }))
}

// Keep the original executable that matches the base app after updating the
// public entry. A version-specific name prevents mixing unpacked packages.
fn base_launcher(app: &Path) -> Result<PathBuf> {
    let v = version(app)?;
    update::version_key(&v)?;
    Ok(app.parent().context("节点包缺少入口目录。")?
        .join(format!("wevia-base-{v}{}", std::env::consts::EXE_SUFFIX)))
}

pub fn runtime_launcher(app: &Path) -> Result<PathBuf> {
    if let Ok(base) = base_launcher(app) {
        if base.is_file() { return Ok(base); }
    }
    launcher(app)
}

pub fn is_slot_app(app: &Path) -> bool {
    app.parent().and_then(|p| p.file_name()).and_then(|p| p.to_str())
        .is_some_and(|slot| version(app).is_ok_and(|v| update::valid_slot(slot, &v)))
        && app.parent().and_then(Path::parent).and_then(Path::file_name).is_some_and(|n| n == "versions")
        && app.parent().and_then(Path::parent).and_then(Path::parent).and_then(Path::file_name).is_some_and(|n| n == "updates")
}

pub mod events;

pub mod http;
#[cfg(unix)]
mod owner_relay;
#[cfg(unix)]
pub use owner_relay::relay as relay_owner;
#[cfg(windows)]
mod owner_pipe;
#[cfg(windows)]
mod windows_ssh;
#[cfg(windows)]
pub use windows_ssh::first_launch as prepare_windows_ssh;
#[cfg(windows)]
pub use owner_pipe::{relay as relay_owner_pipe, forward_info as owner_pipe_forward_info};
#[cfg(windows)]
pub use mesh_keys::windows_grants::{first_launch as offer_ssh_grants, install as install_ssh_grants, install_from_terminal as install_ssh_grants_from_terminal, serve as serve_ssh_grants, upgraded_launch as offer_upgraded_ssh_grants};
