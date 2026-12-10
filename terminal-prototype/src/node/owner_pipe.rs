//! A local Windows account can open its management pipe from any logon session.
use super::{data_home, json_file, private_directory, write_json};
use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde_json::json;
use std::{fs, io::{self, Read, Write}, mem, os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf}, ptr, time::{Duration, Instant}};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::{
        Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW,
        PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
    },
};

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn for_user(sid: &str) -> io::Result<Self> {
        // Explicit owner and protected DACL. The account SID is stable across
        // desktop and SSH logons, unlike their per-logon SIDs.
        let sddl: Vec<_> = format!("O:{sid}D:P(A;;GA;;;{sid})")
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut raw = ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut raw, ptr::null_mut())
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(raw))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(self.0) };
    }
}

fn instance(name: &str, sid: &str, first: bool) -> io::Result<NamedPipeServer> {
    let descriptor = Descriptor::for_user(sid)?;
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    unsafe {
        ServerOptions::new()
            .reject_remote_clients(true)
            .first_pipe_instance(first)
            .create_with_security_attributes_raw(name, (&mut attributes as *mut SECURITY_ATTRIBUTES).cast())
    }
}

fn relay_home() -> Result<PathBuf> {
    let profile = std::env::var_os("USERPROFILE").map(PathBuf::from)
        .filter(|path| path.is_absolute()).context("无法确定节点账户目录。")?;
    Ok(profile.join("AppData/Local/ClaudeWorkbench"))
}

struct Binding {
    program: PathBuf,
    extra_locator: Option<PathBuf>,
}

impl Drop for Binding {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.program);
        if let Some(path) = &self.extra_locator { let _ = fs::remove_file(path); }
    }
}

fn bind_relay(app: &Path, port: u16, legacy_home: &Path, locator: &serde_json::Value) -> Result<Binding> {
    // This fixed, account-private name lets SSH locate the exact serving binary
    // without interpreting a path from the node report, request or installation.
    let launcher = dunce::canonicalize(std::env::current_exe()?)?;
    ensure!(same_file::is_same_file(&launcher, super::runtime_launcher(app)?)?,
        "兼容宿主继续使用原有管理中继。");
    // SSH and desktop logons can disagree on LOCALAPPDATA. The native relay
    // uses one account-profile directory for both its executable and locator.
    let home = relay_home()?;
    private_directory(&home)?;
    let binding = home.join(format!("Wevia management-{port}.exe"));
    let temp = tempfile::tempdir_in(&home)?;
    let staging = temp.path().join("relay.exe");
    // A separate file can be replaced or removed while the node image is mapped.
    fs::copy(launcher, &staging)?;
    fs::rename(staging, &binding)?;
    let mut binding = Binding { program: binding, extra_locator: None };
    if !same_file::is_same_file(&home, legacy_home)? {
        let path = home.join(format!("node-management-{port}.json"));
        write_json(&path, locator)?;
        binding.extra_locator = Some(path);
    }
    Ok(binding)
}

pub fn relay(port: u16) -> Result<()> {
    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY},
        Storage::FileSystem::{FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_READ_EA,
            FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, READ_CONTROL, SECURITY_IDENTIFICATION},
    };
    let locator = json_file(&relay_home()?.join(format!("node-management-{port}.json")))?;
    let name = locator["pipe"].as_str().context("管理管道定位信息无效。")?;
    ensure!(name.len() == 22 && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'),
        "管理管道定位信息无效。");
    // Use the same body and header limits as the HTTP receiver. Stage one
    // complete frame without occupying a pipe
    // instance while SSH is still delivering stdin.
    const MAX_REQUEST: usize = crate::peer_control::MANAGEMENT_FRAME_LIMIT;
    let mut request = Vec::new();
    io::stdin().lock().take(MAX_REQUEST as u64 + 1).read_to_end(&mut request)?;
    ensure!(request.len() <= MAX_REQUEST, "管理请求过大。");
    if let Err(error) = crate::peer_control::check_management_frame_size(&request) {
        // The caller consumes HTTP, and cmd.exe's `start /wait` does not
        // reliably propagate a GUI-subsystem child's exit status. Return the
        // local rejection in that protocol, without opening any pipe.
        let body = json!({"error": error.to_string()}).to_string();
        let mut output = io::stdout().lock();
        write!(output, "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
        output.write_all(body.as_bytes())?;
        output.flush()?;
        return Ok(());
    }
    let path = format!(r"\\.\pipe\wevia-manage-{name}");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut pipe = loop {
        match fs::OpenOptions::new()
            .access_mode(FILE_READ_DATA | FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES
                | FILE_READ_EA | FILE_WRITE_EA | READ_CONTROL)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&path)
        {
            Ok(file) => break file,
            Err(e) if e.raw_os_error().is_some_and(|n| matches!(n as u32, ERROR_PIPE_BUSY | ERROR_FILE_NOT_FOUND)) => {
                let left = deadline.saturating_duration_since(Instant::now());
                ensure!(!left.is_zero(), "连接管理管道超时。");
                std::thread::sleep(left.min(Duration::from_millis(20)));
            }
            Err(e) => return Err(e.into()),
        }
    };
    ensure!(crate::system::handle_owned_by_current_user(&pipe)?, "管理管道所有者不匹配。");
    pipe.write_all(&request)?;
    let mut output = io::stdout().lock();
    io::copy(&mut pipe, &mut output)?;
    output.flush()?;
    Ok(())
}

pub(super) struct Listener {
    locator: PathBuf,
    binding: Option<Binding>,
    name: String,
    sid: String,
    server: NamedPipeServer,
}

impl Listener {
    pub(super) fn bind(app: &Path, port: u16) -> Result<Self> {
        let home = data_home()?;
        private_directory(&home)?;
        let locator = home.join(format!("node-management-{port}.json"));
        let mut random = [0; 16];
        getrandom::getrandom(&mut random).map_err(|e| anyhow!("{e}"))?;
        let suffix = URL_SAFE_NO_PAD.encode(random);
        let name = format!(r"\\.\pipe\wevia-manage-{suffix}");
        let sid = crate::system::current_user_sid()?;
        let server = instance(&name, &sid, true)?;
        let descriptor = json!({"pipe":suffix});
        write_json(&locator, &descriptor)?;
        let binding = match bind_relay(app, port, &home, &descriptor) {
            Ok(binding) => Some(binding),
            Err(e) => {
                eprintln!("Windows 原生管理中继不可用：{e}");
                None
            }
        };
        Ok(Self { locator, binding, name, sid, server })
    }

    pub(super) fn version(&self) -> u8 {
        if self.binding.is_some() { 2 } else { 1 }
    }

    pub(super) async fn connect(&self) -> io::Result<()> {
        self.server.connect().await
    }

    pub(super) fn accept(&mut self) -> io::Result<NamedPipeServer> {
        let next = instance(&self.name, &self.sid, false)?;
        Ok(mem::replace(&mut self.server, next))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.locator);
    }
}
