use super::{json_file, mesh, transport};
use anyhow::{bail, ensure, Context, Result};
use std::{io, net::{Ipv4Addr, SocketAddr, TcpStream}, path::Path, ptr, thread, time::{Duration, Instant}};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_CANCELLED, ERROR_SERVICE_ALREADY_RUNNING,
        ERROR_SERVICE_DISABLED, ERROR_SERVICE_DOES_NOT_EXIST, WAIT_OBJECT_0},
    NetworkManagement::NetManagement::{NERR_Success, NetApiBufferFree, NetUserGetInfo, NetUserModalsGet,
        UF_LOCKOUT, USER_INFO_1, USER_MODALS_INFO_3},
    System::{
        Services::*,
        StationsAndDesktops::{GetProcessWindowStation, GetUserObjectInformationW, USEROBJECTFLAGS, UOI_FLAGS},
        SystemInformation::GetSystemDirectoryW,
        Threading::{GetExitCodeProcess, WaitForSingleObject},
    },
    UI::{Shell::{ShellExecuteExW, ShellExecuteW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW},
        WindowsAndMessaging::{MessageBoxW, IDYES, MB_ICONWARNING, MB_OK, MB_SETFOREGROUND,
            MB_YESNO, SW_HIDE, SW_SHOWNORMAL, WSF_VISIBLE}},
};

pub(super) struct ServiceHandle(pub(super) SC_HANDLE);

impl ServiceHandle {
    pub(super) fn checked(handle: SC_HANDLE) -> Result<Self> {
        if handle.is_null() {
            return Err(io::Error::last_os_error().into());
        }
        Ok(Self(handle))
    }
}

impl Drop for ServiceHandle {
    fn drop(&mut self) {
        unsafe { CloseServiceHandle(self.0) };
    }
}

pub(super) fn interactive_desktop() -> bool {
    let mut flags = USEROBJECTFLAGS::default();
    let read = unsafe {
        GetUserObjectInformationW(GetProcessWindowStation(), UOI_FLAGS,
            (&mut flags as *mut USEROBJECTFLAGS).cast(),
            std::mem::size_of_val(&flags) as u32, ptr::null_mut())
    };
    read != 0 && flags.dwFlags & WSF_VISIBLE as u32 != 0
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

/// Memory returned by the account functions of Windows.
struct Buffer(*mut u8);

impl Drop for Buffer {
    fn drop(&mut self) {
        if !self.0.is_null() { unsafe { NetApiBufferFree(self.0.cast()) }; }
    }
}

/// Wrong passwords from any program, such as Chrome testing for an empty one,
/// make Windows refuse every login of a local account, public keys included.
/// Returns the longest wait in minutes, or 0 if it is unknown or an
/// administrator has to unlock the account.
pub(super) fn locked_minutes(account: &str) -> Option<u32> {
    let account = wide(account);
    let mut user = Buffer(ptr::null_mut());
    let read = unsafe { NetUserGetInfo(ptr::null(), account.as_ptr(), 1, &mut user.0) };
    if read != NERR_Success || user.0.is_null()
        || unsafe { (*user.0.cast::<USER_INFO_1>()).usri1_flags } & UF_LOCKOUT == 0 { return None; }
    let mut policy = Buffer(ptr::null_mut());
    let read = unsafe { NetUserModalsGet(ptr::null(), 3, &mut policy.0) };
    if read != NERR_Success || policy.0.is_null() { return Some(0); }
    match unsafe { (*policy.0.cast::<USER_MODALS_INFO_3>()).usrmod3_lockout_duration } {
        u32::MAX => Some(0),
        seconds => Some(seconds.div_ceil(60)),
    }
}

fn alert(message: &str, buttons: u32) -> i32 {
    unsafe { MessageBoxW(ptr::null_mut(), wide(message).as_ptr(), wide("Wevia 织域 · OpenSSH Server").as_ptr(),
        MB_ICONWARNING | MB_SETFOREGROUND | buttons) }
}

fn offer_install() -> Result<()> {
    if alert("未检测到 Windows OpenSSH Server（sshd）。\n\n请在 Windows 的「可选功能」里添加 OpenSSH Server，安装完成后重新打开织域。\n\n现在打开「可选功能」吗？", MB_YESNO) == IDYES {
        let opened = unsafe { ShellExecuteW(ptr::null_mut(), wide("open").as_ptr(),
            wide("ms-settings:optionalfeatures").as_ptr(), ptr::null(), ptr::null(), SW_SHOWNORMAL) };
        ensure!(opened as isize > 32, "无法打开 Windows 设置。请在开始菜单搜索「可选功能」，添加 OpenSSH Server 后重新打开织域。");
    }
    Ok(())
}

fn start_elevated() -> Result<()> {
    // Use the system executable with fixed arguments. Only the service start requests elevation.
    let mut program = vec![0; 260];
    let length = unsafe { GetSystemDirectoryW(program.as_mut_ptr(), program.len() as u32) } as usize;
    ensure!(length > 0 && length < program.len(), "无法定位 Windows 系统目录。");
    program.truncate(length);
    program.extend(wide("\\sc.exe"));
    let verb = wide("runas");
    let args = wide("start sshd");
    let mut execution = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: verb.as_ptr(),
        lpFile: program.as_ptr(),
        lpParameters: args.as_ptr(),
        nShow: SW_HIDE as i32,
        ..Default::default()
    };
    if unsafe { ShellExecuteExW(&mut execution) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_CANCELLED as i32) {
            bail!("已取消启动 OpenSSH Server 的管理员授权。");
        }
        return Err(error).context("无法请求管理员权限以启动 OpenSSH Server。");
    }
    ensure!(!execution.hProcess.is_null(), "无法取得 OpenSSH Server 的启动结果。");
    let mut code = 1;
    let wait = unsafe { WaitForSingleObject(execution.hProcess, 10_000) };
    let read = unsafe { GetExitCodeProcess(execution.hProcess, &mut code) };
    unsafe { CloseHandle(execution.hProcess) };
    ensure!(wait == WAIT_OBJECT_0 && read != 0, "未能在等待时间内取得 OpenSSH Server 的启动结果。");
    start_result(code)
}

fn start_result(code: u32) -> Result<()> {
    match code {
        0 | ERROR_SERVICE_ALREADY_RUNNING => Ok(()),
        ERROR_SERVICE_DISABLED => bail!("OpenSSH Server（sshd）已禁用。请在 Windows「服务」中启用后重新打开织域。"),
        code => Err(io::Error::from_raw_os_error(code as i32)).context("OpenSSH Server（sshd）启动失败。"),
    }
}

fn start(manager: &ServiceHandle, name: &[u16]) -> Result<()> {
    let starter = match ServiceHandle::checked(unsafe { OpenServiceW(manager.0, name.as_ptr(), SERVICE_START) }) {
        Ok(service) => service,
        Err(error) if error.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error)
            == Some(ERROR_ACCESS_DENIED as i32) => return start_elevated(),
        Err(error) => return Err(error).context("无法打开 OpenSSH Server（sshd）以启动服务。"),
    };
    if unsafe { StartServiceW(starter.0, 0, ptr::null()) } != 0 {
        return Ok(());
    }
    let code = io::Error::last_os_error().raw_os_error().unwrap_or(1) as u32;
    start_result(code)
}

fn service_status(service: &ServiceHandle) -> Result<SERVICE_STATUS> {
    let mut status = SERVICE_STATUS::default();
    if unsafe { QueryServiceStatus(service.0, &mut status) } == 0 {
        return Err(io::Error::last_os_error()).context("无法读取 OpenSSH Server（sshd）的服务状态。");
    }
    Ok(status)
}

fn check_listener(port: u16) -> Result<()> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&address, Duration::from_millis(350))
        .with_context(|| format!("无法连接 {address}。请核对 OpenSSH Server 的监听地址、端口及织域的 SSH 接入端口。"))
        .map(drop)
}

fn check_host_keys(port: u16) -> Result<()> {
    mesh::host_keys(port).with_context(|| format!(
        "127.0.0.1:{port} 已接受连接，但未取得可用的 SSH 主机公钥。请检查该端口是否由 OpenSSH 服务监听，以及系统 OpenSSH Client 是否已安装。"))
        .map(drop)
}

fn prepare(port: u16) -> Result<bool> {
    let probe_error = match check_listener(port).and_then(|()| check_host_keys(port)) {
        Ok(()) => return Ok(true),
        Err(error) => error,
    };
    let manager = ServiceHandle::checked(unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) })
        .context("无法连接 Windows 服务管理器。")?;
    let name = wide("sshd");
    let service = match ServiceHandle::checked(unsafe { OpenServiceW(manager.0, name.as_ptr(), SERVICE_QUERY_STATUS) }) {
        Ok(service) => service,
        Err(error) if error.downcast_ref::<io::Error>().and_then(io::Error::raw_os_error)
            == Some(ERROR_SERVICE_DOES_NOT_EXIST as i32) => {
                offer_install()?;
                return Ok(false);
            }
        Err(error) => return Err(error).context("无法检测 Windows OpenSSH Server（sshd）。"),
    };
    match service_status(&service)?.dwCurrentState {
        SERVICE_RUNNING => return Err(probe_error),
        SERVICE_STOPPED => start(&manager, &name)?,
        SERVICE_START_PENDING => {},
        _ => bail!("OpenSSH Server（sshd）未就绪。请在 Windows「服务」中检查其状态。"),
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let status = service_status(&service)?;
        if status.dwCurrentState == SERVICE_RUNNING {
            // SCM can mark sshd as running just before it binds the port.
            match check_listener(port) {
                Ok(()) => return check_host_keys(port).map(|()| true),
                Err(error) if Instant::now() >= deadline => return Err(error),
                Err(_) => {},
            }
        }
        if status.dwCurrentState == SERVICE_STOPPED && status.dwWin32ExitCode != 0 {
            start_result(status.dwWin32ExitCode)?;
            bail!("OpenSSH Server（sshd）启动后停止。请检查 OpenSSH 事件日志。");
        }
        ensure!(Instant::now() < deadline, "OpenSSH Server（sshd）尚未运行，请在 Windows「服务」中检查启动状态。");
        thread::sleep(Duration::from_millis(200));
    }
}

pub fn first_launch(state: &Path) -> bool {
    if !interactive_desktop() {
        return false;
    }
    let settings = json_file(&state.join("receiver.json")).unwrap_or_default();
    match prepare(transport::receiver_port(&settings)) {
        Ok(ready) => ready,
        Err(error) => {
            alert(&error.to_string(), MB_OK);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::NetworkManagement::NetManagement::NetUserModalsSet;

    #[test]
    fn preflight_checks_the_configured_port() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let settings = serde_json::json!({"port": port});
        assert!(check_listener(transport::receiver_port(&settings)).is_ok());
    }

    /// The next test changes the lockout policy of the whole machine. CI has to
    /// ask for it by name, and only on a machine that is discarded afterwards:
    /// GITHUB_ACTIONS is set on somebody's own runner as well.
    fn disposable_machine() -> bool {
        if std::env::var("WEVIAR_DISPOSABLE_MACHINE").as_deref() != Ok("1") { return false; }
        assert_eq!(std::env::var("RUNNER_ENVIRONMENT").as_deref(), Ok("github-hosted"),
            "refusing to change the account policy of a machine that is kept");
        true
    }

    fn net(args: &[&str]) -> bool {
        std::process::Command::new("net").args(args).output().is_ok_and(|done| done.status.success())
    }

    /// Lockout duration and observation window in seconds, and the threshold.
    fn policy() -> [u32; 3] {
        let mut found = Buffer(ptr::null_mut());
        assert_eq!(unsafe { NetUserModalsGet(ptr::null(), 3, &mut found.0) }, NERR_Success);
        let info = unsafe { &*found.0.cast::<USER_MODALS_INFO_3>() };
        [info.usrmod3_lockout_duration, info.usrmod3_lockout_observation_window, info.usrmod3_lockout_threshold]
    }

    fn set_policy([duration, window, threshold]: [u32; 3]) -> bool {
        let info = USER_MODALS_INFO_3 { usrmod3_lockout_duration: duration,
            usrmod3_lockout_observation_window: window, usrmod3_lockout_threshold: threshold };
        unsafe { NetUserModalsSet(ptr::null(), 3, (&raw const info).cast(), ptr::null_mut()) == NERR_Success }
    }

    /// An account that three wrong passwords lock. Dropping it, also after a
    /// failed assertion, removes the account and restores the policy.
    struct Lockable { name: String, created: bool, before: [u32; 3] }

    impl Lockable {
        fn new() -> Self {
            let mut account = Self { name: format!("wevia-{}", std::process::id()), created: false, before: policy() };
            assert!(set_policy([600, 600, 3]));
            account.created = net(&["user", &account.name, "Fixture-7d1f!", "/add"]);
            assert!(account.created);
            account
        }
    }

    impl Drop for Lockable {
        fn drop(&mut self) {
            let removed = !self.created || net(&["user", &self.name, "/delete"]);
            let restored = set_policy(self.before);
            if !(removed && restored) { eprintln!("account removed: {removed}, policy restored: {restored}"); }
        }
    }

    #[test]
    fn wrong_passwords_are_reported_until_the_account_is_unlocked() {
        use windows_sys::Win32::Security::{LogonUserW, LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT};
        if !disposable_machine() { return; }
        let before = policy();
        let mut names = Vec::new();
        for interrupted in [true, false] {
            let outcome = std::panic::catch_unwind(|| {
                let account = Lockable::new();
                let name = account.name.as_str();
                assert_eq!(policy(), [600, 600, 3]);
                assert_eq!(locked_minutes(name), None);
                if interrupted { std::panic::resume_unwind(Box::new(account.name.clone())); }
                for _ in 0..4 {
                    let mut token = ptr::null_mut();
                    assert_eq!(0, unsafe { LogonUserW(wide(name).as_ptr(), wide(".").as_ptr(), wide("wrong").as_ptr(),
                        LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, &mut token) });
                }
                assert_eq!(locked_minutes(name), Some(10));
                assert!(net(&["user", name, "/active:yes"]));
                assert_eq!(locked_minutes(name), None);
                account.name.clone()
            });
            assert_eq!(policy(), before, "the policy was not restored");
            names.push(match outcome {
                Err(stopped) if interrupted => *stopped.downcast::<String>().unwrap(),
                Err(failed) => std::panic::resume_unwind(failed),
                Ok(name) => name,
            });
        }
        assert!(names.iter().all(|name| !net(&["user", name])), "an account was left behind");
    }

    #[test]
    fn service_already_running_is_ok_and_disabled_service_has_guidance() {
        assert!(start_result(ERROR_SERVICE_ALREADY_RUNNING).is_ok());
        let disabled = start_result(ERROR_SERVICE_DISABLED).unwrap_err();
        assert!(disabled.to_string().contains("已禁用"));
    }
}
