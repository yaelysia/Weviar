
/* The installed service has one fixed operation: project this node's signed
 * roster into the OpenSSH administrators file. Its binary, enrollment binding,
 * receipt and write journal are protected by an administrator-only DACL. */
use super::{apply_file, grant_id, hex64, legacy_entries, read_keys, unlabelled_entries, Grants, LegacyGrants};
use crate::{node::{self, json_file, mesh, state_id, write_json}, system};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString, c_void},
    fs,
    io::{self, Read},
    os::windows::{ffi::{OsStrExt, OsStringExt}, fs::{MetadataExt, OpenOptionsExt}},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    ptr,
    thread,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_SUCCESS, ERROR_ALREADY_EXISTS, ERROR_CANCELLED, ERROR_INSUFFICIENT_BUFFER, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_EXISTS, LocalFree, WAIT_OBJECT_0},
    Security::{Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES},
    Storage::FileSystem::{CreateDirectoryW, DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT, WRITE_DAC, WRITE_OWNER},
    System::{
        Com::CoTaskMemFree,
        Registry::{RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_SZ},
        Services::*,
        StationsAndDesktops::{GetProcessWindowStation, GetUserObjectInformationW, USEROBJECTFLAGS, UOI_FLAGS},
        Threading::{GetExitCodeProcess, WaitForSingleObject},
    },
    UI::{Shell::{SHGetKnownFolderPath, ShellExecuteExW, FOLDERID_ProgramData, FOLDERID_ProgramFiles,
        SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW},
        WindowsAndMessaging::{MessageBoxW, IDYES, MB_DEFBUTTON2, MB_SETFOREGROUND, MB_ICONQUESTION, MB_OK, MB_YESNO, SW_HIDE, WSF_VISIBLE}},
};

const NAME: &str = "WeviarSshGrants-";
const LIMIT: u64 = 8 * 1024 * 1024;
const PROJECTION_REVISION: u32 = 1;
pub(super) const UPDATE_REQUIRED: &str = "需要更新织域 SSH 公钥授权助手。可从管理员终端运行 Wevia.exe ssh-grants-install。";

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

fn known_folder(id: &windows_sys::core::GUID) -> Result<PathBuf> {
    let mut path = ptr::null_mut();
    let result = unsafe { SHGetKnownFolderPath(id, 0, ptr::null_mut(), &mut path) };
    ensure!(result >= 0 && !path.is_null(), "无法取得 Windows 系统目录。");
    let mut end = 0;
    unsafe {
        while *path.add(end) != 0 { end += 1; }
        let value = OsString::from_wide(std::slice::from_raw_parts(path, end));
        CoTaskMemFree(path.cast());
        Ok(PathBuf::from(value))
    }
}

pub(in crate::node) fn shared_file() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramData)?.join("ssh/administrators_authorized_keys"))
}

fn installation(id: &str) -> Result<PathBuf> {
    ensure!(hex64(id), "节点授权助手标识无效。");
    Ok(known_folder(&FOLDERID_ProgramFiles)?.join(format!("{NAME}{id}")))
}

pub(super) fn projection_files(state: &Path) -> Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let dir = installation(&state_id(state)?)?;
    Ok((["installed.json", "binding.json", "ssh-grants.exe", "ssh-projected"]
        .iter().map(|name| dir.join(name)).collect(),
        ["status.json", "roster.json"].iter().map(|name| dir.join(name)).collect()))
}

fn plain(path: &Path, directory: bool) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_dir() == directory && (directory || metadata.is_file())
        && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0, "授权助手路径无效。");
    Ok(())
}

fn protection(sddl: &str) -> Result<PSECURITY_DESCRIPTOR> {
    let mut raw = ptr::null_mut();
    if unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(wide(sddl).as_ptr(), 1, &mut raw, ptr::null_mut()) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(raw)
}

fn private_installation(path: &Path, user: &str) -> Result<()> {
    // Inherited OWNER RIGHTS keeps a creator from changing a child file ACL.
    let descriptor = protection(&format!("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GRGX;;;{user})(A;OICI;GRGX;;;OW)"))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let ok = unsafe { CreateDirectoryW(wide(path).as_ptr(), &attributes) };
    let error = io::Error::last_os_error();
    unsafe { LocalFree(descriptor) };
    if ok == 0 && error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
        return Err(error.into());
    }
    plain(path, true)
}

#[derive(Deserialize, Serialize)]
pub(in crate::node) struct Binding {
    #[serde(default)]
    revision: u32,
    state: PathBuf,
    owner: String,
    account: String,
    pub(in crate::node) legacy: LegacyGrants,
    pub(in crate::node) unlabelled: BTreeSet<String>,
}

pub(in crate::node) fn current_binding(state: &Path) -> Result<bool> {
    Ok(binding(state)?.is_some_and(|record| record.revision >= PROJECTION_REVISION))
}

pub(in crate::node) fn binding(state: &Path) -> Result<Option<Binding>> {
    let id = state_id(state)?;
    let directory = installation(&id)?;
    if !directory.join("installed.json").try_exists()? { return Ok(None); }
    plain(&directory, true)?;
    let record: Binding = serde_json::from_value(json_file(&directory.join("installed.json"))?)?;
    ensure!(record.owner == system::current_user_sid()? && state_id(&record.state)? == id,
        "授权助手属于其他节点或账户。");
    Ok(Some(record))
}

struct ServiceHandle(SC_HANDLE);
impl ServiceHandle {
    fn checked(handle: SC_HANDLE) -> Result<Self> {
        if handle.is_null() { return Err(io::Error::last_os_error().into()); }
        Ok(Self(handle))
    }
}
impl Drop for ServiceHandle {
    fn drop(&mut self) { unsafe { CloseServiceHandle(self.0) }; }
}

fn installed_service_matches(service: &ServiceHandle, command: &[u16]) -> Result<()> {
    let mut needed = 0;
    unsafe { QueryServiceConfigW(service.0, ptr::null_mut(), 0, &mut needed); }
    ensure!(io::Error::last_os_error().raw_os_error() == Some(ERROR_INSUFFICIENT_BUFFER as i32)
        && needed as usize >= std::mem::size_of::<QUERY_SERVICE_CONFIGW>() && needed <= 8192,
        "无法读取已有授权助手的安装设置。");
    let mut buffer = vec![0_usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
    let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
    if unsafe { QueryServiceConfigW(service.0, config, needed, &mut needed) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let config = unsafe { &*config };
    let system = wide("LocalSystem");
    let matches = |value: *mut u16, expected: &[u16]| {
        let start = buffer.as_ptr() as usize;
        let end = start + std::mem::size_of_val(buffer.as_slice());
        let ptr = value as usize;
        ptr >= start && ptr.is_multiple_of(std::mem::align_of::<u16>()) &&
        ptr.checked_add(std::mem::size_of_val(expected)).is_some_and(|after| after <= end) &&
        unsafe { std::slice::from_raw_parts(value, expected.len()) == expected }
    };
    ensure!(config.dwServiceType == SERVICE_WIN32_OWN_PROCESS && config.dwStartType == SERVICE_DEMAND_START
        && matches(config.lpBinaryPathName, command) && matches(config.lpServiceStartName, &system),
        "已有同名 Windows 服务与本次安装不一致。");
    Ok(())
}

fn installation_manager() -> Result<ServiceHandle> {
    ServiceHandle::checked(unsafe {
        OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)
    }).context("当前终端没有安装 Windows 服务的权限。请以运行织域的同一账户使用已获管理员权限的终端。")
}

fn loader(manager: &ServiceHandle, state: &Path, owner: &str) -> Result<ServiceHandle> {
    let id = state_id(state)?;
    let directory = installation(&id)?;
    let name = wide(format!("{NAME}{id}"));
    let app = directory.join("ssh-grants.exe");
    let command = wide(format!("\"{}\" __ssh-grants-service", app.display()));
    let descriptor = protection(&format!("O:BAD:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;LCRP;;;{owner})"))?;
    let handle = unsafe {
        CreateServiceW(manager.0, name.as_ptr(), wide("Weviar SSH 公钥授权助手").as_ptr(),
            WRITE_DAC | WRITE_OWNER | DELETE, SERVICE_WIN32_OWN_PROCESS, SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL,
            command.as_ptr(), ptr::null(), ptr::null_mut(), ptr::null(), ptr::null(), ptr::null())
    };
    let service = if handle.is_null() && io::Error::last_os_error().raw_os_error() == Some(ERROR_SERVICE_EXISTS as i32) {
        let result = ServiceHandle::checked(unsafe { OpenServiceW(manager.0, name.as_ptr(), SERVICE_QUERY_CONFIG | WRITE_DAC | WRITE_OWNER) });
        result.and_then(|service| { installed_service_matches(&service, &command)?; Ok(service) })
    } else {
        ServiceHandle::checked(handle)
    };
    let result = service.and_then(|service| {
        if unsafe { SetServiceObjectSecurity(service.0,
            OWNER_SECURITY_INFORMATION | windows_sys::Win32::Security::DACL_SECURITY_INFORMATION, descriptor) } == 0
        {
            let error = io::Error::last_os_error();
            if !handle.is_null() { unsafe { DeleteService(service.0) }; }
            return Err(error).context("无法限制授权助手的调用账户。");
        }
        Ok(service)
    });
    unsafe { LocalFree(descriptor.cast::<c_void>()) };
    result.context("无法注册织域 SSH 授权助手。")
}

fn open_authorization() -> Result<(PathBuf, fs::File)> {
    let file = shared_file()?;
    plain(file.parent().context("OpenSSH 授权目录不存在。")?, true)?;
    plain(&file, false)?;
    let handle = fs::OpenOptions::new().read(true).write(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&file).context("无法写入 OpenSSH 共享管理员授权文件，请检查 OpenSSH 安装及文件权限。")?;
    ensure!(handle.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0, "OpenSSH 授权文件路径无效。");
    Ok((file, handle))
}

pub fn install(state: &Path, owner: &str) -> Result<()> {
    ensure!(owner == system::current_user_sid()?, "请使用运行织域的同一 Windows 管理员账户批准授权。");
    let manager = installation_manager()?;
    node::private_directory(state)?;
    let state = dunce::canonicalize(state)?;
    if let Some(pid) = node::read_pid(&state)? {
        ensure!(system::process_owned_by_current_user(pid)? != Some(false),
            "该状态目录正在由其他 Windows 账户的节点使用。");
    }
    if current_binding(&state)? { return Ok(()); }
    let id = state_id(&state)?;
    let dir = installation(&id)?;
    private_installation(&dir, owner)?;
    let lock = fs::OpenOptions::new().write(true).create(true).truncate(false)
        .open(dir.join("install.lock"))?;
    lock.lock()?;
    let existing = binding(&state)?;
    if existing.as_ref().is_some_and(|record| record.revision >= PROJECTION_REVISION) { return Ok(()); }
    let service = existing.as_ref().map(|_| loader(&manager, &state, owner)).transpose()?;
    let mut record = if let Some(record) = existing {
        // Preserve the enrollment and the legacy grants captured at first consent.
        record
    } else {
        let (_, mut file) = open_authorization()?;
        let bytes = read_keys(&mut file)?;
        Binding { revision: 0, state: state.clone(), owner: owner.into(), account: node::manage::account_name()?,
            legacy: legacy_entries(&bytes), unlabelled: unlabelled_entries(&bytes) }
    };
    let target = dir.join("ssh-grants.exe");
    if target.try_exists()? { plain(&target, false)?; }
    let mut staged = tempfile::NamedTempFile::new_in(&dir)?;
    io::copy(&mut fs::File::open(std::env::current_exe()?)?, &mut staged)?;
    staged.as_file().sync_all()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match staged.persist(&target) {
            Ok(_) => break,
            Err(error) if matches!(error.error.raw_os_error(), Some(5 | 32 | 33)) && Instant::now() < deadline => {
                staged = error.file;
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(error.error).context("无法替换受保护的 SSH 授权助手。"),
        }
    }
    record.revision = PROJECTION_REVISION;
    write_json(&dir.join("binding.json"), &serde_json::to_value(&record)?)?;
    // A retry after interruption verifies the existing service configuration
    // before restoring the account's start-only access and installation receipt.
    if service.is_none() { loader(&manager, &state, owner)?; }
    write_json(&dir.join("installed.json"), &serde_json::to_value(&record)?)
}

pub fn install_from_terminal(state: &Path) -> Result<()> {
    let owner = system::current_user_sid()?;
    install(state, &owner)
}

pub(in crate::node) fn request_install(state: &Path) -> Result<bool> {
    if current_binding(state)? { return Ok(true); }
    let owner = system::current_user_sid()?;
    let state_text = dunce::canonicalize(state)?;
    let path = state_text.to_str().context("节点状态目录不是有效的 Unicode 路径。")?;
    ensure!(!path.contains(['"', '\r', '\n']) && !path.ends_with('\\'), "节点状态目录无法安全传给安装程序。");
    let args = wide(format!("__ssh-grants-install \"{path}\" {owner}"));
    let launcher = wide(std::env::current_exe()?);
    let verb = wide("runas");
    let mut execution: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    execution.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    execution.fMask = SEE_MASK_NOCLOSEPROCESS;
    execution.lpVerb = verb.as_ptr();
    execution.lpFile = launcher.as_ptr();
    execution.lpParameters = args.as_ptr();
    execution.nShow = SW_HIDE as i32;
    if unsafe { ShellExecuteExW(&mut execution) } == 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_CANCELLED as i32) { return Ok(false); }
        return Err(error).context("无法启动 Windows 授权助手安装。");
    }
    ensure!(!execution.hProcess.is_null(), "未取得授权助手安装结果。");
    let wait = unsafe { WaitForSingleObject(execution.hProcess, 120_000) };
    let mut code = 1;
    let read = unsafe { GetExitCodeProcess(execution.hProcess, &mut code) };
    unsafe { CloseHandle(execution.hProcess) };
    ensure!(wait == WAIT_OBJECT_0 && read != 0 && code == 0 && current_binding(state)?,
        "授权助手未安装。请确认使用同一 Windows 管理员账户，且 OpenSSH 授权文件可写。");
    Ok(true)
}

const OFFERED: &str = "mesh-ssh-install-offered";
const OFFER_ACTION: &str = "__ssh-grants-offer";

#[derive(Debug, Eq, PartialEq)]
enum Offer {
    Install,
    Update,
}

fn pending_offer(state: &Path, after_upgrade: bool) -> Result<Option<Offer>> {
    if let Some(record) = binding(state)? {
        return Ok((record.revision < PROJECTION_REVISION && !update_offer_marker(state).try_exists()?)
            .then_some(Offer::Update));
    }
    if after_upgrade || state.join(OFFERED).try_exists()? { return Ok(None); }
    let (file, shared) = super::location()?;
    Ok((shared && file.is_file()).then_some(Offer::Install))
}

fn update_offer_marker(state: &Path) -> PathBuf {
    state.join(format!("mesh-ssh-grants-update-{PROJECTION_REVISION}-offered"))
}

fn interactive_desktop() -> bool {
    let mut flags: USEROBJECTFLAGS = unsafe { std::mem::zeroed() };
    let read = unsafe {
        GetUserObjectInformationW(GetProcessWindowStation(), UOI_FLAGS,
            (&mut flags as *mut USEROBJECTFLAGS).cast(),
            std::mem::size_of_val(&flags) as u32, ptr::null_mut())
    };
    read != 0 && flags.dwFlags & WSF_VISIBLE as u32 != 0
}

fn present_offer(state: &Path, upgrade: bool) -> Result<()> {
    if !interactive_desktop() {
        return Ok(());
    }
    // The first double-click and the upgrade worker can reach the same desktop.
    // Record the decision only after the dialog actually runs.
    let lock = fs::OpenOptions::new().write(true).create(true).truncate(false)
        .open(state.join("mesh-ssh-install-offer.lock"))?;
    match lock.try_lock() {
        Ok(()) => {},
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    let Some(offer) = pending_offer(state, upgrade)? else {
        return Ok(());
    };
    let title = wide(if upgrade { "Wevia 织域更新" } else { "Wevia 织域安装" });
    let updating_helper = offer == Offer::Update;
    let message = wide(if updating_helper {
        "要更新织域的 SSH 公钥授权助手吗？\n\n新版修复了共享管理员公钥写入失败的问题。Windows 会请求一次管理员批准。暂缓时，尚未迁入的设备仍可通过旧配对访问。"
    } else {
        "要安装织域的 SSH 公钥授权助手吗？\n\n批准后，当前 Windows 账户可通过织域成员名册维护 Windows OpenSSH 的共享管理员公钥。被接纳的设备将获得本机 OpenSSH 管理员登录权限。Windows 将请求一次管理员批准。织域主程序和 Agent 继续使用普通权限。暂不安装时，现有 SSH 连接可继续使用。"
    });
    let choice = unsafe { MessageBoxW(ptr::null_mut(), message.as_ptr(), title.as_ptr(),
        MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2 | MB_SETFOREGROUND) };
    ensure!(choice != 0, "无法在 Windows 桌面显示授权提示。");
    fs::File::create(if updating_helper { update_offer_marker(state) } else { state.join(OFFERED) })?;
    if choice == IDYES {
        if let Err(error) = request_install(state) {
            unsafe { MessageBoxW(ptr::null_mut(), wide(error.to_string()).as_ptr(), title.as_ptr(), MB_OK | MB_SETFOREGROUND) };
            return Err(error);
        }
    }
    Ok(())
}

fn committed_state(app: &Path) -> Result<Option<&Path>> {
    if !node::is_slot_app(app) { return Ok(None); }
    let root = app.ancestors().nth(4).context("节点更新目录无效。")?;
    let pointer_path = root.join("updates/current.json");
    if !pointer_path.try_exists()? { return Ok(None); }
    let pointer = json_file(&pointer_path)?;
    let Some(slot) = app.parent().and_then(Path::file_name).and_then(OsStr::to_str) else {
        return Ok(None);
    };
    Ok((pointer["slot"] == slot && pointer["version"] == node::version(app)?).then_some(root))
}

fn run_at_sign_in(state: &Path, exe: &Path) -> Result<()> {
    // This entry is scoped to the updater's current Windows account. The
    // command line contains only the committed executable and a fixed action.
    let mut command = OsString::from("\"");
    command.push(exe.as_os_str());
    command.push(format!("\" {OFFER_ACTION}"));
    let command = wide(command);
    ensure!(command.len() <= 260, "启动器路径过长，无法安排登录时的授权提示。");
    let name = wide(format!("WeviarSshConsent-{}", state_id(state)?));
    let path = wide(r"Software\Microsoft\Windows\CurrentVersion\RunOnce");
    let mut key = ptr::null_mut();
    let status = unsafe {
        RegCreateKeyExW(HKEY_CURRENT_USER, path.as_ptr(), 0, ptr::null(), 0,
            KEY_SET_VALUE, ptr::null(), &mut key, ptr::null_mut())
    };
    if status != ERROR_SUCCESS { return Err(io::Error::from_raw_os_error(status as i32).into()); }
    let status = unsafe {
        let result = RegSetValueExW(key, name.as_ptr(), 0, REG_SZ, command.as_ptr().cast(),
            std::mem::size_of_val(command.as_slice()) as u32);
        RegCloseKey(key);
        result
    };
    if status != ERROR_SUCCESS { return Err(io::Error::from_raw_os_error(status as i32).into()); }
    Ok(())
}

pub fn first_launch(state: &Path) -> Result<()> {
    present_offer(state, false)
}

pub fn upgraded_launch(app: &Path) -> Result<()> {
    if let Some(state) = committed_state(app)? {
        present_offer(state, true)?;
    }
    Ok(())
}

pub(in crate::node) fn offer_after_upgrade(app: &Path) -> Result<()> {
    let Some(state) = committed_state(app)? else { return Ok(()); };
    if pending_offer(state, true)?.is_none() { return Ok(()); }
    let exe = node::runtime_launcher(app)?;
    if interactive_desktop() {
        let mut command = Command::new(&exe);
        command.arg(OFFER_ACTION).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        node::detached(&mut command);
        command.spawn()?;
        Ok(())
    } else {
        run_at_sign_in(state, &exe)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Job {
    id: String,
    wanted: Option<Grants>,
    migrated: LegacyGrants,
}

impl Job {
    fn digest(&self) -> Result<String> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&(&self.wanted, &self.migrated))?)))
    }
    fn status_file(&self) -> &'static str {
        if self.wanted.is_some() { "status.json" } else { "check.json" }
    }
}

fn validate_result(value: &Value) -> Result<BTreeSet<String>> {
    ensure!(value["applied"] == true, "授权助手未应用公钥，请检查 SSH 授权文件及织域成员名册。");
    Ok(serde_json::from_value(value["blocked"].clone())?)
}

fn run(state: &Path, wanted: Option<Grants>, migrated: LegacyGrants) -> Result<BTreeSet<String>> {
    let record = binding(state)?.context("织域 SSH 授权助手尚未安装。")?;
    ensure!(record.revision >= PROJECTION_REVISION, "{UPDATE_REQUIRED}");
    let work = state.join("mesh");
    node::private_directory(&work)?;
    let lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(work.join("ssh-grants.lock"))?;
    lock.lock()?;
    let mut nonce = [0u8; 32];
    getrandom::getrandom(&mut nonce).map_err(|e| anyhow::anyhow!("{e}"))?;
    let id: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let request = work.join("ssh-grants-request.json");
    let name = state_id(state)?;
    let job = Job { id: id.clone(), wanted, migrated };
    let expected = job.digest()?;
    let status = installation(&name)?.join(job.status_file());
    // A recent receipt alone cannot prove the actual authorized_keys file
    // is unchanged. The node reuses projections with matching file stamps;
    // an explicit helper call performs the real check.
    let manager = ServiceHandle::checked(unsafe { OpenSCManagerW(ptr::null(), ptr::null(), SC_MANAGER_CONNECT) })?;
    let service = ServiceHandle::checked(unsafe { OpenServiceW(manager.0, wide(format!("{NAME}{name}")).as_ptr(), SERVICE_START) })
        .context("当前节点账户无法启动 SSH 授权助手。")?;
    write_json(&request, &serde_json::to_value(&job)?)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    let answer = loop {
        if let Ok(current) = json_file(&status) {
            if current["id"] == id && current["digest"] == expected { break Ok(current); }
        }
        if Instant::now() >= deadline { break Err(anyhow::anyhow!("未收到 SSH 授权助手的结果。")); }
        if unsafe { StartServiceW(service.0, 0, ptr::null()) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_SERVICE_ALREADY_RUNNING as i32) { break Err(error.into()); }
        }
        thread::sleep(Duration::from_millis(250));
    };
    let _ = fs::remove_file(request);
    validate_result(&answer?)
}

pub(in crate::node) fn check(state: &Path) -> Result<()> {
    run(state, None, LegacyGrants::new()).map(|_| ())
}

pub(in crate::node) fn project(state: &Path, wanted: &Grants, migrated: &LegacyGrants) -> Result<BTreeSet<String>> {
    run(state, Some(wanted.clone()), migrated.clone())
}

#[derive(Deserialize, Serialize)]
struct RosterAnchor {
    checkpoints: BTreeSet<String>,
    member: String,
    incarnation: String,
    retired: bool,
}

fn bounded_file(path: &Path, limit: u64) -> Result<impl Read> {
    let file = fs::OpenOptions::new().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 && meta.len() <= limit,
        "授权请求文件无效。");
    Ok(file.take(limit + 1))
}

fn checked_roster(record: &Binding, dir: &Path, wanted: &Grants) -> Result<Option<RosterAnchor>> {
    let work = record.state.join("mesh");
    plain(&work, true)?;
    let result = (|| mesh::readonly_grant_roster(
        bounded_file(&work.join("ledger.json"), LIMIT)?,
        bounded_file(&work.join("profile.json"), 65535)?,
    ))();
    // A corrupted or missing roster never grants access, but the service can
    // still remove its own recorded keys without consulting user state.
    let (domain, local, active, checkpoints, retired) = match result {
        Ok(roster) => roster,
        Err(_) if wanted.is_empty() => return Ok(None),
        Err(error) => return Err(error),
    };
    ensure!(record.account.eq_ignore_ascii_case(&local.ssh_user), "本机成员身份无效。");
    let local_active = active.iter().any(|p| p.same_enrollment(&local));
    let effective: Grants = if local_active {
        active.iter().filter(|p| !p.same_enrollment(&local))
            .map(|p| (grant_id(&domain, p), p.public_key.clone())).collect()
    } else {
        Grants::new()
    };
    if !wanted.is_empty() {
        ensure!(local_active && wanted == &effective, "请求与已签名的成员名册不一致。");
    }
    if !local_active && !retired { return Ok(None); }
    let previous = dir.join("roster.json");
    if previous.try_exists()? {
        let previous: RosterAnchor = serde_json::from_value(json_file(&previous)?)?;
        let same = previous.member == local.member && previous.incarnation == local.incarnation;
        ensure!((same && previous.checkpoints.is_subset(&checkpoints)) || (!same && previous.retired),
            "不会应用已回退的名册或未经已登记身份退出的新名册。");
    }
    Ok(Some(RosterAnchor { checkpoints, member: local.member, incarnation: local.incarnation, retired }))
}

fn job_plan(record: &Binding, dir: &Path, job: &Job) -> Result<BTreeSet<String>> {
    let (file, mut access) = open_authorization()?;
    let Some(wanted) = &job.wanted else {
        let content = read_keys(&mut access)?;
        ensure!(!content.contains(&0) && !content.starts_with(&[0xef, 0xbb, 0xbf]), "SSH 授权文件编码不受支持。");
        return Ok(BTreeSet::new());
    };
    drop(access);
    let roster = match checked_roster(record, dir, wanted) {
        Ok(roster) => roster,
        Err(_) if wanted.is_empty() => None,
        Err(error) => return Err(error),
    };
    let migrated = permitted_legacy(&record.legacy, &job.migrated);
    // Persist revocations before updating SSH, so a failed projection cannot
    // let an older roster reintroduce a removed key on the following run.
    if let Some(roster) = roster {
        write_json(&dir.join("roster.json"), &serde_json::to_value(roster)?)?;
    }
    apply_file(&record.state, &dir.join("ssh-projected"), &file, true, wanted, &migrated)
}

fn permitted_legacy(installed: &LegacyGrants, requested: &LegacyGrants) -> LegacyGrants {
    requested.iter().filter_map(|(endpoint, keys)| {
        let existing = installed.get(endpoint)?;
        Some((endpoint.clone(), keys.intersection(existing).cloned().collect()))
    }).collect()
}

fn protected_service_dir() -> Result<PathBuf> {
    ensure!(system::current_user_sid()? == "S-1-5-18", "授权助手只由 Windows 服务管理器运行。");
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("授权助手安装目录无效。")?;
    let id = dir.file_name().and_then(OsStr::to_str).and_then(|name| name.strip_prefix(NAME))
        .context("授权助手安装目录无效。")?;
    ensure!(dunce::canonicalize(dir)? == dunce::canonicalize(installation(id)?)?, "授权助手安装目录无效。");
    plain(dir, true)?;
    Ok(dir.to_owned())
}

fn worker(dir: &Path) -> Result<()> {
    let record: Binding = serde_json::from_value(json_file(&dir.join("binding.json"))?)?;
    let id = state_id(&record.state)?;
    ensure!(dunce::canonicalize(installation(&id)?)? == dunce::canonicalize(dir)?, "授权助手绑定已变化。");
    let path = record.state.join("mesh/ssh-grants-request.json");
    plain(path.parent().context("请求目录无效。")?, true)?;
    let job: Job = serde_json::from_reader(bounded_file(&path, LIMIT)?)?;
    ensure!(hex64(&job.id), "授权请求标识无效。");
    let result = job_plan(&record, dir, &job);
    // Never expose raw JSON, errors from untrusted input or privileged paths
    // through the normal user's receipt.
    let digest = job.digest()?;
    let response = match result {
        Ok(blocked) => json!({"id":job.id,"digest":digest,"applied":true,"blocked":blocked}),
        Err(_) => json!({"id":job.id,"digest":digest,"applied":false}),
    };
    write_json(&dir.join(job.status_file()), &response)
}

unsafe extern "system" fn ignore_control(_: u32) {}

unsafe extern "system" fn main_service(_: u32, _: *mut *mut u16) {
    let Ok(directory) = protected_service_dir() else { return; };
    let Some(name) = directory.file_name() else { return; };
    let handle = RegisterServiceCtrlHandlerW(wide(name).as_ptr(), Some(ignore_control));
    if handle.is_null() { return; }
    let mut status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS, dwCurrentState: SERVICE_RUNNING, dwControlsAccepted: 0,
        dwWin32ExitCode: 0, dwServiceSpecificExitCode: 0, dwCheckPoint: 0, dwWaitHint: 0,
    };
    SetServiceStatus(handle, &status);
    let _ = std::panic::catch_unwind(|| worker(&directory));
    status.dwCurrentState = SERVICE_STOPPED;
    SetServiceStatus(handle, &status);
}

pub fn serve() -> Result<()> {
    let directory = protected_service_dir()?;
    let mut name = wide(directory.file_name().context("授权助手服务名无效。")?);
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: name.as_mut_ptr(), lpServiceProc: Some(main_service) },
        SERVICE_TABLE_ENTRYW { lpServiceName: ptr::null_mut(), lpServiceProc: None },
    ];
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_helper_receipt_requires_update_and_keeps_its_original_grants() {
        let legacy = json!({"state":"fixture", "owner":"fixture", "account":"fixture",
            "legacy":{"registered":["old key"]}, "unlabelled":["manual key"]});
        let mut record: Binding = serde_json::from_value(legacy).unwrap();
        assert!(record.revision < PROJECTION_REVISION);
        record.revision = PROJECTION_REVISION;
        let serialized = serde_json::to_value(record).unwrap();
        assert_eq!(serialized["legacy"]["registered"], json!(["old key"]));
        assert_eq!(serialized["unlabelled"], json!(["manual key"]));
    }

    #[test]
    fn terminal_installer_checks_the_os_account_of_the_running_process() {
        assert_eq!(system::process_owned_by_current_user(std::process::id()).unwrap(), Some(true));
    }

    #[test]
    fn upgrade_offer_requires_the_committed_slot_and_respects_an_existing_decision() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path();
        let slot = "v1.2.3-00000000000000000000000000000001";
        let app = state.join("updates/versions").join(slot).join("app");
        fs::create_dir_all(&app).unwrap();
        write_json(&app.join("wevia-release.json"), &json!({"version":"1.2.3"})).unwrap();
        assert_eq!(committed_state(&app).unwrap(), None);
        let pointer = state.join("updates/current.json");
        write_json(&pointer, &json!({"version":"1.2.2","slot":slot})).unwrap();
        assert_eq!(committed_state(&app).unwrap(), None);
        write_json(&pointer, &json!({"version":"1.2.3","slot":slot})).unwrap();
        assert_eq!(committed_state(&app).unwrap(), Some(state));
        assert_eq!(pending_offer(state, true).unwrap(), None);
        fs::File::create(state.join(OFFERED)).unwrap();
        assert_eq!(pending_offer(state, false).unwrap(), None);
    }

    #[test]
    fn preserves_other_legacy_grants_and_binds_receipts_to_the_desired_projection() {
        let keys = |values: &[&str]| values.iter().map(|key| (*key).to_string()).collect();
        let installed = LegacyGrants::from([("registered".into(), keys(&["old"]))]);
        let requested = LegacyGrants::from([
            ("registered".into(), keys(&["old", "new"])),
            ("other".into(), keys(&["other key"])),
        ]);
        assert_eq!(permitted_legacy(&installed, &requested), installed);
        let mut job = Job { id: "a".repeat(64), wanted: Some(Grants::new()), migrated: installed };
        let previous = job.digest().unwrap();
        job.id = "b".repeat(64);
        assert_eq!(job.digest().unwrap(), previous);
        job.wanted = None;
        assert_ne!(job.digest().unwrap(), previous);
        assert_eq!(job.status_file(), "check.json");
    }
}
