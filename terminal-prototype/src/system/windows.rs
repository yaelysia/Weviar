use super::{Memory, Process, Termination, Volume};
use std::{io, mem, ptr};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Threading::{GetProcessTimes, GetSystemTimes, OpenProcess, QueryFullProcessImageNameW, TerminateProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW,
    Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW};
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows_sys::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW, DISPLAY_DEVICE_MIRRORING_DRIVER};

struct Handle(HANDLE);
impl Handle {
    fn new(value: HANDLE) -> Option<Self> {
        (!value.is_null() && value != INVALID_HANDLE_VALUE).then(|| Self(value))
    }
}
impl Drop for Handle {
    fn drop(&mut self) { unsafe { CloseHandle(self.0); } }
}

fn wide(value: &str) -> Vec<u16> { value.encode_utf16().chain(Some(0)).collect() }
fn string(value: &[u16]) -> String {
    String::from_utf16_lossy(value.split(|v| *v == 0).next().unwrap_or(&[])).trim().to_owned()
}
fn time(value: FILETIME) -> u64 { (value.dwHighDateTime as u64) << 32 | value.dwLowDateTime as u64 }

pub fn model() -> String {
    unsafe {
        let key = wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
        let value = wide("ProcessorNameString");
        let mut data = [0u16;512];
        let mut size = mem::size_of_val(&data) as u32;
        if RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ,
            ptr::null_mut(), data.as_mut_ptr().cast(), &mut size) == 0 { string(&data) } else { String::new() }
    }
}

pub fn cpu_ticks() -> Option<(u64,u64)> {
    unsafe {
        let (mut idle, mut kernel, mut user): (FILETIME, FILETIME, FILETIME) = mem::zeroed();
        (GetSystemTimes(&mut idle, &mut kernel, &mut user) != 0)
            .then(|| (time(kernel) + time(user), time(idle)))
    }
}
pub fn memory() -> Option<Memory> {
    unsafe {
        let mut value: MEMORYSTATUSEX = mem::zeroed();
        value.dwLength = mem::size_of_val(&value) as u32;
        if GlobalMemoryStatusEx(&mut value)==0 {return None;}
        #[cfg(target_env="msvc")]
        let free={
            extern "C" {fn wevia_free_memory(bytes:*mut u64)->i32;}
            let mut bytes=0;
            (wevia_free_memory(&mut bytes)!=0).then_some(bytes)
        };
        #[cfg(not(target_env="msvc"))]
        let free=None;
        Some(Memory { total:value.ullTotalPhys, available:value.ullAvailPhys, free })
    }
}

pub fn volumes() -> Vec<Volume> {
    unsafe {
        let mask = GetLogicalDrives();
        let mut rows = Vec::new();
        for i in 0..26 {
            if mask & (1u32 << i) == 0 { continue; }
            let path = format!("{}:\\", (b'A' + i as u8) as char);
            let root = wide(&path);
            // DRIVE_REMOVABLE and DRIVE_FIXED, matching the old CIM filter.
            if !matches!(GetDriveTypeW(root.as_ptr()), 2 | 3) { continue; }
            let mut label = [0u16;256];
            let mut filesystem = [0u16;256];
            let ok = GetVolumeInformationW(root.as_ptr(), label.as_mut_ptr(), label.len() as u32,
                ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), filesystem.as_mut_ptr(), filesystem.len() as u32) != 0;
            let name = if ok { string(&label) } else { String::new() };
            let (mut total, mut free) = (0, 0);
            // Match shutil.disk_usage: total bytes and total free bytes.
            if GetDiskFreeSpaceExW(root.as_ptr(), ptr::null_mut(), &mut total, &mut free) != 0 {
                rows.push(Volume {
                    name: if name.is_empty() { path.clone() } else { name },
                    path,
                    filesystem: if ok { string(&filesystem) } else { String::new() },
                    total: total.into(),
                    used: i128::from(total) - i128::from(free),
                    available: free.into(),
                });
            }
        }
        rows
    }
}

pub fn gpus() -> Vec<String> { graphics_inventory().0 }

pub fn graphics_inventory() -> (Vec<String>, bool) {
    let mut rows = Vec::new();
    #[cfg(target_env = "msvc")]
    {
        extern "C" {
            fn wevia_discrete_gpu(emit: extern "C" fn(*const u8, usize, *mut std::ffi::c_void), context: *mut std::ffi::c_void) -> i32;
        }
        extern "C" fn emit(name:*const u8, size:usize, context:*mut std::ffi::c_void) {
            let rows = unsafe { &mut *context.cast::<Vec<String>>() };
            let name = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(name,size) }).trim().to_owned();
            if !name.is_empty() && !super::virtual_gpu_name(&name) && !rows.contains(&name) {rows.push(name);}
        }
        if unsafe { wevia_discrete_gpu(emit, (&mut rows as *mut Vec<String>).cast()) } != 0 {
            return (rows, true);
        }
    }
    // Preserve usable DXCore rows on partial failure. The display-device
    // fallback is heuristic and cannot prove that a discrete card is absent.
    unsafe {
        for i in 0..128 {
            let mut device: DISPLAY_DEVICEW = mem::zeroed();
            device.cb = mem::size_of_val(&device) as u32;
            if EnumDisplayDevicesW(ptr::null(), i, &mut device, 0) == 0 { break; }
            if device.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER != 0 { continue; }
            let name = string(&device.DeviceString);
            if super::known_discrete_gpu_name(&name) && !rows.contains(&name) { rows.push(name); }
        }
        (rows, false)
    }
}

fn times(handle: HANDLE) -> Option<(u64,u64)> {
    unsafe {
        let (mut start, mut end, mut kernel, mut user): (FILETIME,FILETIME,FILETIME,FILETIME) = mem::zeroed();
        (GetProcessTimes(handle, &mut start, &mut end, &mut kernel, &mut user) != 0)
            .then(|| (time(start), time(kernel).saturating_add(time(user)).saturating_mul(100)))
    }
}

pub fn processes() -> io::Result<Vec<Process>> {
    unsafe {
        let snap = Handle::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0))
            .ok_or_else(io::Error::last_os_error)?;
        let mut entry: PROCESSENTRY32W = mem::zeroed();
        entry.dwSize = mem::size_of_val(&entry) as u32;
        if Process32FirstW(snap.0, &mut entry) == 0 { return Err(io::Error::last_os_error()); }
        let mut rows = Vec::new();
        let mut image = vec![0u16; 32768];
        loop {
            let pid = entry.th32ProcessID;
            if pid > 0 {
                let handle = Handle::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid));
                let name = string(&entry.szExeFile);
                // Bind the displayed executable name to the opened process,
                // not a ToolHelp entry that could have been recycled.
                let actual_name = handle.as_ref().and_then(|h| {
                    let mut length = image.len() as u32;
                    if QueryFullProcessImageNameW(h.0, 0, image.as_mut_ptr(), &mut length) == 0 { return None; }
                    let path = String::from_utf16_lossy(&image[..length as usize]);
                    std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned())
                });
                if let Some(actual) = actual_name.as_ref() {
                    if !actual.eq_ignore_ascii_case(&name) {
                        if Process32NextW(snap.0, &mut entry) == 0 { break; }
                        continue;
                    }
                }
                let sample = handle.as_ref().and_then(|h| times(h.0));
                let rss = handle.as_ref().and_then(|h| {
                    let mut counters: PROCESS_MEMORY_COUNTERS = mem::zeroed();
                    counters.cb = mem::size_of_val(&counters) as u32;
                    let size = counters.cb;
                    (K32GetProcessMemoryInfo(h.0, &mut counters, size) != 0)
                        .then_some(counters.WorkingSetSize as u64)
                });
                rows.push(Process { pid, ppid: entry.th32ParentProcessID, name,
                    stamp: sample.map(|t| t.0), cpu_ns: sample.map(|t| t.1), rss,
                    terminable: sample.is_some() && actual_name.is_some() });
            }
            if Process32NextW(snap.0, &mut entry) == 0 { break; }
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{GetLastError, SetLastError, ERROR_INVALID_PARAMETER};

    #[test]
    fn failed_handle_acquisition_preserves_the_api_error() {
        for invalid in [ptr::null_mut(), INVALID_HANDLE_VALUE] {
            unsafe { SetLastError(ERROR_INVALID_PARAMETER); }
            assert!(Handle::new(invalid).is_none());
            assert_eq!(unsafe { GetLastError() }, ERROR_INVALID_PARAMETER);
        }
    }
}

pub fn terminate(pid: u32, stamp: u64) -> Termination {
    unsafe {
        let Some(handle) = Handle::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE, 0, pid))
            else { return if io::Error::last_os_error().raw_os_error() == Some(87) {
                Termination::Changed } else { Termination::Denied }; };
        if times(handle.0).map(|t| t.0) != Some(stamp) { return Termination::Changed; }
        // The queried process object is held until TerminateProcess returns.
        if TerminateProcess(handle.0, 1) != 0 { Termination::Success }
        else { Termination::Denied }
    }
}

fn tcp_table(family: u16) -> Option<Vec<u32>> {
    use windows_sys::Win32::{Foundation::ERROR_INSUFFICIENT_BUFFER,
        NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_ALL}};
    let mut bytes = 0;
    let mut buffer = Vec::<u32>::new();
    for _ in 0..4 {
        let ptr = if buffer.is_empty() { ptr::null_mut() } else { buffer.as_mut_ptr().cast() };
        match unsafe { GetExtendedTcpTable(ptr, &mut bytes, 0, family as u32, TCP_TABLE_OWNER_PID_ALL, 0) } {
            ERROR_INSUFFICIENT_BUFFER if (4..=64 << 20).contains(&bytes) => {
                buffer.resize((bytes as usize).div_ceil(4), 0);
            }
            0 if !buffer.is_empty() => return Some(buffer),
            _ => return None,
        }
    }
    None
}

// T must match the requested Windows address family. Both OWNER_PID row
// layouts consist of DWORD-aligned POD records following the entry count.
unsafe fn tcp_rows<T>(buffer: &[u32]) -> Option<&[T]> {
    let (&count, words) = buffer.split_first()?;
    if count as usize > mem::size_of_val(words) / mem::size_of::<T>() { return None; }
    Some(std::slice::from_raw_parts(words.as_ptr().cast::<T>(), count as usize))
}

pub(super) fn owns_listener(pid: u32, port: u16) -> bool {
    process_owned_by_current_user(pid).ok() == Some(Some(true)) &&
        port_owners(port).is_some_and(|rows| rows.contains(&(2, pid))) // MIB_TCP_STATE_LISTEN
}

pub(crate) fn port_owners(port: u16) -> Option<Vec<(u32,u32)>> {
    use windows_sys::Win32::{NetworkManagement::IpHelper::MIB_TCPROW_OWNER_PID, Networking::WinSock::AF_INET};
    let data = tcp_table(AF_INET)?;
    let rows = unsafe { tcp_rows::<MIB_TCPROW_OWNER_PID>(&data)? };
    let loopback = u32::from_ne_bytes(std::net::Ipv4Addr::LOCALHOST.octets());
    Some(rows.iter().filter(|r| r.dwLocalPort == u32::from(port.to_be()) &&
            (r.dwLocalAddr == 0 || r.dwLocalAddr == loopback)).map(|r| (r.dwState,r.dwOwningPid)).collect())
}

fn token_user(process: HANDLE) -> Option<Vec<usize>> {
    use windows_sys::Win32::{Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER},
        System::Threading::OpenProcessToken};
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 { return None; }
        let token = Handle::new(token)?;
        let mut bytes = 0;
        GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut bytes);
        if (bytes as usize) < mem::size_of::<TOKEN_USER>() { return None; }
        let mut data = vec![0usize; (bytes as usize).div_ceil(mem::size_of::<usize>())];
        (GetTokenInformation(token.0, TokenUser, data.as_mut_ptr().cast(), bytes, &mut bytes) != 0).then_some(data)
    }
}

pub(crate) fn process_owned_by_current_user(pid: u32) -> io::Result<Option<bool>> {
    use windows_sys::Win32::{
        Foundation::ERROR_INVALID_PARAMETER,
        Security::{EqualSid, TOKEN_USER},
        System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };
    let Some(process) = Handle::new(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) }) else {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(error);
    };
    let owner = token_user(process.0).ok_or_else(io::Error::last_os_error)?;
    let caller = token_user(unsafe { GetCurrentProcess() }).ok_or_else(io::Error::last_os_error)?;
    let same = unsafe {
        EqualSid((*owner.as_ptr().cast::<TOKEN_USER>()).User.Sid, (*caller.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0
    };
    Ok(Some(same))
}

pub(crate) fn current_user_sid() -> io::Result<String> {
    use windows_sys::Win32::{Foundation::LocalFree, Security::{Authorization::ConvertSidToStringSidW, TOKEN_USER},
        System::Threading::GetCurrentProcess};
    let user = token_user(unsafe { GetCurrentProcess() }).ok_or_else(io::Error::last_os_error)?;
    let mut text = ptr::null_mut();
    unsafe {
        if ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let len = (0..).take_while(|i| *text.add(*i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        Ok(sid)
    }
}

pub(crate) fn handle_owned_by_current_user(file: &impl std::os::windows::io::AsRawHandle) -> io::Result<bool> {
    use windows_sys::Win32::{Foundation::LocalFree, Security::{
        Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT}, EqualSid, OWNER_SECURITY_INFORMATION, TOKEN_USER,
    }, System::Threading::GetCurrentProcess};
    let user = token_user(unsafe { GetCurrentProcess() }).ok_or_else(io::Error::last_os_error)?;
    let mut owner = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    unsafe {
        let result = GetSecurityInfo(file.as_raw_handle(), SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION,
            &mut owner, ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), &mut descriptor);
        if result != 0 { return Err(io::Error::from_raw_os_error(result as i32)); }
        let matches = !owner.is_null() && EqualSid(owner, (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0;
        LocalFree(descriptor);
        Ok(matches)
    }
}

pub fn socket_owner(client: u32, cp: u16, server: u32, sp: u16) -> bool {
    use windows_sys::Win32::{
        NetworkManagement::IpHelper::{MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, MIB_TCP_STATE_ESTAB},
        Networking::WinSock::{AF_INET, AF_INET6}, Security::{EqualSid, TOKEN_USER},
        System::Threading::GetCurrentProcess};
    let pid_for = |family| unsafe {
        let buffer = tcp_table(family)?;
        let state = MIB_TCP_STATE_ESTAB as u32;
        let local = u32::from(cp.to_be());
        let remote = u32::from(sp.to_be());
        if family == AF_INET {
            return tcp_rows::<MIB_TCPROW_OWNER_PID>(&buffer)?.iter().find(|r| r.dwState == state &&
                r.dwLocalPort == local && r.dwRemotePort == remote && r.dwLocalAddr == client &&
                r.dwRemoteAddr == server).map(|r| r.dwOwningPid);
        }
        let mapped = |ip: u32| std::net::Ipv4Addr::from(ip.to_ne_bytes()).to_ipv6_mapped().octets();
        tcp_rows::<MIB_TCP6ROW_OWNER_PID>(&buffer)?.iter().find(|r| r.dwState == state &&
            r.dwLocalPort == local && r.dwRemotePort == remote && r.ucLocalAddr == mapped(client) &&
            r.ucRemoteAddr == mapped(server)).map(|r| r.dwOwningPid)
    };
    for family in [AF_INET, AF_INET6] {
        if let Some(pid) = pid_for(family) {
            unsafe {
                let Some(process) = Handle::new(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid)) else {
                    return false;
                };
                if pid_for(family) != Some(pid) { return false; }
                let (Some(caller), Some(owner)) = (token_user(process.0), token_user(GetCurrentProcess())) else { return false; };
                return EqualSid((*caller.as_ptr().cast::<TOKEN_USER>()).User.Sid,
                    (*owner.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0;
            }
        }
    }
    false
}
