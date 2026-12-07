use super::{Process, Termination, Volume};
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
pub fn memory() -> Option<(u64,u64)> {
    unsafe {
        let mut value: MEMORYSTATUSEX = mem::zeroed();
        value.dwLength = mem::size_of_val(&value) as u32;
        (GlobalMemoryStatusEx(&mut value) != 0).then_some((value.ullTotalPhys, value.ullAvailPhys))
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
            let ok = GetVolumeInformationW(root.as_ptr(), label.as_mut_ptr(), label.len() as u32,
                ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), ptr::null_mut(), 0) != 0;
            let name = if ok { string(&label) } else { String::new() };
            let (mut total, mut free) = (0, 0);
            // Match shutil.disk_usage: total bytes and total free bytes.
            if GetDiskFreeSpaceExW(root.as_ptr(), ptr::null_mut(), &mut total, &mut free) != 0 {
                rows.push(Volume {
                    name: if name.is_empty() { path.clone() } else { name },
                    path,
                    total: total.into(),
                    used: i128::from(total) - i128::from(free),
                    available: free.into(),
                });
            }
        }
        rows
    }
}

pub fn gpus() -> Vec<String> {
    unsafe {
        let mut rows = Vec::new();
        for i in 0..128 {
            let mut device: DISPLAY_DEVICEW = mem::zeroed();
            device.cb = mem::size_of_val(&device) as u32;
            if EnumDisplayDevicesW(ptr::null(), i, &mut device, 0) == 0 { break; }
            if device.StateFlags & DISPLAY_DEVICE_MIRRORING_DRIVER != 0 { continue; }
            let name = string(&device.DeviceString);
            if !name.is_empty() && !rows.contains(&name) { rows.push(name); }
        }
        rows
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
