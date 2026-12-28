//! In-process system telemetry ABI. No shell commands or external service.
//! A returned string belongs to this library and must be released here.
use crate::ffi::export;
use std::collections::HashMap;
use std::ffi::{c_char, CString};
use std::fmt::Write;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

#[cfg(target_os = "linux")]
#[path = "system/linux.rs"]
mod platform;
#[cfg(windows)]
pub(crate) use platform::{current_user_sid, handle_owned_by_current_user, port_owners, process_owned_by_current_user};
#[cfg(target_os = "macos")]
#[path = "system/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "system/windows.rs"]
mod platform;

pub(super) struct Memory {
    pub total: u64,
    pub available: u64,
    // Some platforms do not expose a compatible free-page counter.
    pub free: Option<u64>,
}

pub(super) struct Volume {
    path: String,
    filesystem: String,
    name: String,
    total: i128,
    used: i128,
    available: i128,
}

#[cfg(unix)]
fn unix_volume(path: &std::ffi::OsStr, filesystem: String) -> Option<Volume> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(c_path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    let stats = unsafe { stats.assume_init() };
    let unit = i128::from(stats.f_frsize);
    let blocks = i128::from(stats.f_blocks);
    let path = path.to_string_lossy().into_owned();
    // Keep reserved blocks separate: shutil.disk_usage uses bfree for
    // occupied space and bavail for space available to the caller.
    Some(Volume {
        name: path.clone(),
        path,
        filesystem,
        total: blocks * unit,
        used: (blocks - i128::from(stats.f_bfree)) * unit,
        available: i128::from(stats.f_bavail) * unit,
    })
}

pub(super) struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub name: String,
    pub stamp: Option<u64>,
    pub cpu_ns: Option<u64>,
    pub rss: Option<u64>,
    pub terminable: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Termination {
    Success = 0,
    Changed = 1,
    Denied = 2,
    #[cfg(unix)]
    Unsupported = 3,
}

// Only serialize known structures; quote all arbitrary OS-provided strings.
fn quote(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0}'..='\u{1f}' => { let _ = write!(out, "\\u{:04x}", c as u32); }
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn number<T: ToString>(value: Option<T>) -> String {
    value.map(|n| n.to_string()).unwrap_or_else(|| "null".into())
}

fn utilization(previous: (u64, u64), current: (u64, u64)) -> Option<f64> {
    let all = current.0.checked_sub(previous.0)?;
    let idle = current.1.checked_sub(previous.1)?;
    if all == 0 || idle > all { return None; }
    Some(((all - idle) as f64 * 1000.0 / all as f64).round() / 10.0)
}

static CPU: Mutex<Option<(u64, u64)>> = Mutex::new(None);
static MODEL: OnceLock<String> = OnceLock::new();

pub(crate) fn logical_cpus()->Option<u32>{
    #[cfg(windows)]
    let count=unsafe{
        use windows_sys::Win32::System::Threading::{GetActiveProcessorCount, ALL_PROCESSOR_GROUPS};
        GetActiveProcessorCount(ALL_PROCESSOR_GROUPS)
    };
    #[cfg(unix)]
    let count=u32::try_from(unsafe {libc::sysconf(libc::_SC_NPROCESSORS_ONLN)}).ok()?;
    (count!=0).then_some(count)
}

pub(crate) fn virtual_gpu_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["virtual","vmware","virtio","qxl","hyper-v","parallels","microsoft basic","remote display",
     "displaylink","aspeed","g200e","llvmpipe","swiftshader","vgpu","nvidia grid","tegra","jetson"]
        .iter().any(|v|name.contains(v))
}

/// Fallback when the OS cannot classify the hardware. Unknown models
/// are not claimed to be discrete.
pub(crate) fn known_discrete_gpu_name(name: &str) -> bool {
    if virtual_gpu_name(name) {return false;}
    let n=name.to_ascii_lowercase();
    if ["rx vega 3","rx vega 6","rx vega 7","rx vega 8","rx vega 10","rx vega 11",
        "radeon vega 3","radeon vega 6","radeon vega 7","radeon vega 8","radeon vega 10","radeon vega 11"]
        .iter().any(|s|n.match_indices(s).any(|(i,m)|!n.as_bytes().get(i+m.len()).is_some_and(u8::is_ascii_digit))) {return false;}
    ["geforce","quadro","tesla","titan","nvidia rtx","radeon rx","radeon pro","navi ","firepro",
     "arc a3","arc a5","arc a7","arc b5","arc pro a","arc pro b","nvidia a10","nvidia a40",
     "nvidia a100","nvidia h100","nvidia h200","nvidia l4","nvidia l40","nvidia b200"]
        .iter().any(|s|n.contains(s))
}

#[cfg(windows)]
pub(crate) use platform::graphics_inventory;

pub(crate) fn snapshot() -> String {
    snapshot_with_gpus(&platform::gpus())
}

// The native service samples graphics separately so a slow driver cannot
// delay CPU, memory or volume publication. Keep the existing FFI snapshot.
pub(crate) fn snapshot_with_gpus(graphics: &[String]) -> String {
    let load = {
        let mut last = CPU.lock().unwrap_or_else(|e| e.into_inner());
        platform::cpu_ticks().and_then(|now| last.replace(now).and_then(|before| utilization(before, now)))
    };
    let memory = platform::memory().filter(|m| m.total > 0 && m.available <= m.total)
        .map(|m| {
            let free = m.free.filter(|f| *f <= m.available);
            let reclaimable = free.and_then(|f| m.available.checked_sub(f));
            format!(r#"{{"total":{},"available":{},"used":{},"free":{},"reclaimable":{}}}"#,
                m.total, m.available, m.total-m.available, number(free), number(reclaimable))
        })
        .unwrap_or_else(|| "{}".into());
    let volumes: Vec<_> = platform::volumes().iter().map(|v| format!(
        r#"{{"path":{},"name":{},"filesystem":{},"total":{},"used":{},"available":{}}}"#,
        quote(&v.path), quote(&v.name), quote(&v.filesystem), v.total, v.used, v.available)).collect();
    let gpus: Vec<_> = graphics.iter().map(|name| format!(r#"{{"name":{}}}"#, quote(name))).collect();
    format!(r#"{{"cpu":{{"model":{},"percent":{}}},"memory":{},"volumes":[{}],"gpus":[{}]}}"#,
        quote(MODEL.get_or_init(platform::model)), number(load), memory, volumes.join(","), gpus.join(","))
}

struct ProcessSample {
    at: Instant,
    values: HashMap<(u32, u64), u64>,
}
static PROCESSES: Mutex<Option<ProcessSample>> = Mutex::new(None);

/// Legacy services cannot report their managed worker count. Never use
/// server.pid alone: bind the listener to the same process incarnation.
pub fn retire_legacy_terminal(pid: u32, port: u16) {
    if pid <= 1 || pid == std::process::id() { return; }
    let Ok(rows) = platform::processes() else { return };
    let Some(server) = rows.iter().find(|p| p.pid == pid && p.terminable) else { return };
    let Some(stamp) = server.stamp else { return };
    if !server.name.starts_with("workbench-termi") || !platform::owns_listener(pid, port)
        || rows.iter().any(|p| p.ppid == pid) { return; }
    let _ = platform::terminate(pid, stamp);
}

/// One account service can have many disconnected PTYs. Sample the process
/// tree once for all of them. Missing CPU or parent data excludes a shell.
pub fn childless_shells(owner: u32) -> HashMap<u32, u64> {
    if owner <= 1 { return HashMap::new(); }
    let Ok(rows) = platform::processes() else { return HashMap::new() };
    let parents: std::collections::HashSet<_> = rows.iter().map(|p| p.ppid).collect();
    rows.iter().filter(|p| p.ppid == owner && !parents.contains(&p.pid) &&
        matches!(p.name.to_ascii_lowercase().as_str(),
            "bash" | "sh" | "dash" | "zsh" | "fish" | "ksh" | "powershell.exe" | "pwsh.exe" | "cmd.exe"))
        .filter_map(|p| Some((p.pid, p.cpu_ns?))).collect()
}

pub(crate) fn processes(logical: u32) -> std::io::Result<String> {
    // Serialize samples so overlapping management requests do not reorder them.
    let mut previous = PROCESSES.lock().unwrap_or_else(|e| e.into_inner());
    let rows = platform::processes()?;
    let now = Instant::now();
    let scale = if cfg!(windows) { logical.max(1) as f64 } else { 1.0 };
    let mut values = HashMap::with_capacity(rows.len());
    let mut json = String::from("[");
    for (i, row) in rows.iter().enumerate() {
        let mut percent = None;
        if let (Some(stamp), Some(cpu)) = (row.stamp, row.cpu_ns) {
            let key = (row.pid, stamp);
            values.insert(key, cpu);
            if let Some(old) = previous.as_ref() {
                if let Some(delta) = old.values.get(&key).and_then(|v| cpu.checked_sub(*v)) {
                    let elapsed = now.duration_since(old.at).as_secs_f64() * 1e9;
                    if elapsed > 0.0 {
                        let rate = delta as f64 * 100.0 / elapsed / scale;
                        // Counter sampling can straddle a clock boundary.
                        percent = Some((rate * 10.0).round() / 10.0);
                    }
                }
            }
        }
        let identity = row.stamp.filter(|_| row.terminable)
            .map(|stamp| quote(&format!("native-v1:{}:{stamp}", row.pid)))
            .unwrap_or_else(|| "null".into());
        if i != 0 { json.push(','); }
        let _ = write!(json, r#"{{"pid":{},"ppid":{},"name":{},"cpu":{},"memory":{},"identity":{}}}"#,
            row.pid, row.ppid, quote(&row.name), number(percent), number(row.rss), identity);
    }
    json.push(']');
    *previous = Some(ProcessSample { at: now, values });
    Ok(json)
}

#[no_mangle]
pub extern "C" fn wevia_system_abi() -> u32 { 3 }

#[no_mangle]
pub extern "C" fn wevia_system_snapshot() -> *mut c_char {
    export(|| Some(snapshot()))
}

#[no_mangle]
pub extern "C" fn wevia_system_processes(logical: u32) -> *mut c_char {
    export(|| processes(logical).ok())
}

#[no_mangle]
pub extern "C" fn wevia_system_terminate(pid: u32, stamp: u64) -> i32 {
    if pid <= 1 || pid == std::process::id() { return Termination::Denied as i32; }
    std::panic::catch_unwind(|| platform::terminate(pid, stamp) as i32)
        .unwrap_or(Termination::Denied as i32)
}

pub fn socket_owner(client: std::net::SocketAddrV4, server: std::net::SocketAddrV4) -> bool {
    client.ip().is_loopback() && server.ip() == &std::net::Ipv4Addr::LOCALHOST &&
        platform::socket_owner(u32::from_ne_bytes(client.ip().octets()), client.port(),
            u32::from_ne_bytes(server.ip().octets()), server.port())
}

/// Authenticate the *server* end of an already connected loopback socket.
/// No credential or application bytes may be sent until this succeeds.
pub(crate) fn verify_socket_server(stream: &std::net::TcpStream, deadline: Option<Instant>) -> std::io::Result<()> {
    use std::{io, net::SocketAddr, time::Duration};
    let (SocketAddr::V4(server), SocketAddr::V4(client)) = (stream.peer_addr()?, stream.local_addr()?) else {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "服务端连接地址无效"));
    };
    if !server.ip().is_loopback() || !client.ip().is_loopback() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "服务端必须位于回环地址"));
    }
    let until = deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(1))
        .min(Instant::now() + Duration::from_secs(1));
    // The accepted socket may not yet appear in the OS connection table.
    loop {
        if socket_owner(server, client) { return Ok(()); }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "无法确认服务端属于当前账户"));
        }
        std::thread::sleep(left.min(Duration::from_millis(10)));
    }
}

#[no_mangle]
pub extern "C" fn wevia_system_owner(client: u32, cp: u16, server: u32, sp: u16) -> i32 {
    let addr = |ip: u32, port| std::net::SocketAddrV4::new(std::net::Ipv4Addr::from(ip.to_ne_bytes()),port);
    std::panic::catch_unwind(|| socket_owner(addr(client,cp), addr(server,sp)) as i32).unwrap_or(0)
}

/// # Safety
/// ptr must be null or returned exactly once by a matching ABI buffer export.
#[no_mangle]
pub unsafe extern "C" fn wevia_system_free(ptr: *mut c_char) {
    if !ptr.is_null() { drop(CString::from_raw(ptr)); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn counter_delta_and_unknown() {
        assert_eq!(utilization((100, 30), (200, 100)), Some(30.0));
        assert_eq!(utilization((100, 30), (100, 30)), None);
        assert_eq!(utilization((100, 30), (90, 25)), None);
    }
    #[test]
    fn escape_process_names() {
        assert_eq!(quote("a\"\\\n\u{0}中"), "\"a\\\"\\\\\\u000a\\u0000中\"");
    }
    #[test]
    fn live_native_data_and_protected_pid() {
        assert!(platform::memory().is_some());
        assert!(platform::cpu_ticks().is_some());
        assert!(platform::processes().unwrap().iter().any(|p| p.pid == std::process::id()));
        assert_eq!(wevia_system_terminate(std::process::id(), 0), Termination::Denied as i32);
    }
}

#[cfg(test)]
mod discrete_gpu_tests {
    use super::*;
    #[test]
    fn conservative_fallback_keeps_dedicated_models_only() {
        for n in ["NVIDIA GeForce RTX 3060","AMD Radeon RX 7800 XT","Intel Arc A770","AMD Navi 23"] {
            assert!(known_discrete_gpu_name(n), "{n}");
        }
        for n in ["Intel UHD Graphics","AMD Radeon 780M","AMD Radeon RX Vega 8","Microsoft Remote Display Adapter","VMware SVGA","Virtual NVIDIA RTX"] {
            assert!(!known_discrete_gpu_name(n), "{n}");
        }
    }
}
