use super::{Process, Termination};
use std::{ffi::CStr, io, mem, ptr};
use std::sync::OnceLock;

// Mach port symbols are provided by libSystem; some libc releases do not
// export all three Rust bindings.
extern "C" {
    fn mach_host_self() -> u32;
    static mach_task_self_: u32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
}

fn sysctl(name: &[u8]) -> Option<Vec<u8>> {
    unsafe {
        let mut len = 0usize;
        if libc::sysctlbyname(name.as_ptr().cast(), ptr::null_mut(), &mut len, ptr::null_mut(), 0) != 0 ||
            len == 0 || len > 65536 { return None; }
        let mut value = vec![0; len];
        if libc::sysctlbyname(name.as_ptr().cast(), value.as_mut_ptr().cast(), &mut len, ptr::null_mut(), 0) != 0 {
            return None;
        }
        value.truncate(len);
        Some(value)
    }
}

fn string(data: &[u8]) -> String {
    String::from_utf8_lossy(data.split(|b| *b == 0).next().unwrap_or(&[])).trim().to_owned()
}

pub fn model() -> String {
    sysctl(b"machdep.cpu.brand_string\0").or_else(|| sysctl(b"hw.model\0"))
        .map(|s| string(&s)).unwrap_or_default()
}

#[allow(deprecated)]
pub fn cpu_ticks() -> Option<(u64, u64)> {
    unsafe {
        let host = mach_host_self();
        let mut load: libc::host_cpu_load_info = mem::zeroed();
        let mut count = (mem::size_of_val(&load) / 4) as u32;
        let code = libc::host_statistics(host, libc::HOST_CPU_LOAD_INFO, (&mut load as *mut libc::host_cpu_load_info).cast(), &mut count);
        mach_port_deallocate(mach_task_self_, host);
        if code != 0 || count < 4 { return None; }
        let ticks = load.cpu_ticks;
        Some((ticks.iter().map(|v| *v as u64).sum(), ticks[2] as u64))
    }
}

#[allow(deprecated)]
pub fn memory() -> Option<(u64, u64)> {
    let total = u64::from_ne_bytes(sysctl(b"hw.memsize\0")?.as_slice().try_into().ok()?);
    unsafe {
        let host = mach_host_self();
        let mut vm: libc::vm_statistics64 = mem::zeroed();
        let mut count = (mem::size_of_val(&vm) / 4) as u32;
        let code = libc::host_statistics64(host, libc::HOST_VM_INFO64, (&mut vm as *mut libc::vm_statistics64).cast(), &mut count);
        mach_port_deallocate(mach_task_self_, host);
        let page = libc::sysconf(libc::_SC_PAGESIZE);
        if code != 0 || count < 4 || page <= 0 { return None; }
        // vm_stat displays free_count minus speculative_count; the old
        // free + inactive + speculative formula equals these two counters.
        Some((total, (vm.free_count as u64 + vm.inactive_count as u64) * page as u64))
    }
}

pub fn volumes() -> Option<Vec<(String,String)>> {
    unsafe {
        let count = libc::getfsstat(ptr::null_mut(), 0, libc::MNT_NOWAIT);
        if count <= 0 || count > 65536 { return None; }
        let mut rows: Vec<libc::statfs> = (0..count+16).map(|_| mem::zeroed()).collect();
        let n = libc::getfsstat(rows.as_mut_ptr(), (rows.len()*mem::size_of::<libc::statfs>()) as i32, libc::MNT_NOWAIT);
        if n < 0 { return None; }
        Some(rows.iter().take(n as usize).filter_map(|row| {
            let device = CStr::from_ptr(row.f_mntfromname.as_ptr()).to_string_lossy();
            if !device.starts_with("/dev/") { return None; }
            let path = CStr::from_ptr(row.f_mntonname.as_ptr()).to_string_lossy().into_owned();
            Some((path.clone(), path))
        }).collect())
    }
}
pub fn gpus() -> Vec<String> { Vec::new() }

#[repr(C)]
struct Unique {
    uuid: [u8;16],
    unique: u64,
    parent_unique: u64,
    version: i32,
    reserved: [u8;20],
}

type Signal = unsafe extern "C" fn(*const u32, i32) -> i32;
fn signal_api() -> Option<Signal> {
    static API: OnceLock<Option<Signal>> = OnceLock::new();
    *API.get_or_init(|| unsafe {
        let p = libc::dlsym(libc::RTLD_DEFAULT, b"proc_signal_with_audittoken\0".as_ptr().cast());
        if p.is_null() { None } else { Some(mem::transmute::<*mut libc::c_void, Signal>(p)) }
    })
}

fn version(pid: u32) -> Option<u64> {
    unsafe {
        let mut info: Unique = mem::zeroed();
        let len = mem::size_of_val(&info) as i32;
        (libc::proc_pidinfo(pid as i32, 17, 0, (&mut info as *mut Unique).cast(), len) == len)
            .then_some(info.version as u32 as u64)
    }
}

fn bsd_name(bsd: &libc::proc_bsdinfo) -> String {
    let data: Vec<u8> = bsd.pbi_name.iter().map(|c| *c as u8).collect();
    let name = string(&data);
    if !name.is_empty() { return name; }
    string(&bsd.pbi_comm.iter().map(|c| *c as u8).collect::<Vec<_>>())
}

pub fn processes() -> io::Result<Vec<Process>> {
    unsafe {
        let count = libc::proc_listallpids(ptr::null_mut(), 0);
        if count <= 0 || count > 1_000_000 { return Err(io::Error::last_os_error()); }
        let mut pids = vec![0i32; count as usize + 128];
        let n = libc::proc_listallpids(pids.as_mut_ptr().cast(), (pids.len()*4) as i32);
        if n <= 0 { return Err(io::Error::last_os_error()); }
        let mut rows = Vec::new();
        for &pid in pids.iter().take(n as usize).filter(|p| **p > 0) {
            let mut info: libc::proc_taskallinfo = mem::zeroed();
            let len = mem::size_of_val(&info) as i32;
            let full = libc::proc_pidinfo(pid, libc::PROC_PIDTASKALLINFO, 0,
                (&mut info as *mut libc::proc_taskallinfo).cast(), len) == len;
            if !full {
                let len = mem::size_of_val(&info.pbsd) as i32;
                if libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0,
                    (&mut info.pbsd as *mut libc::proc_bsdinfo).cast(), len) != len { continue; }
            }
            let pid = pid as u32;
            let stamp = version(pid);
            // The BSD start timestamp and pidversion must describe the same
            // process if a PID was recycled during the task info query.
            let mut current: libc::proc_bsdinfo = mem::zeroed();
            let len = mem::size_of_val(&current) as i32;
            let valid = libc::proc_pidinfo(pid as i32, libc::PROC_PIDTBSDINFO, 0,
                (&mut current as *mut libc::proc_bsdinfo).cast(), len) == len &&
                current.pbi_start_tvsec == info.pbsd.pbi_start_tvsec &&
                current.pbi_start_tvusec == info.pbsd.pbi_start_tvusec && version(pid) == stamp;
            if !valid { continue; }
            rows.push(Process { pid, ppid: info.pbsd.pbi_ppid, name: bsd_name(&info.pbsd),
                stamp, cpu_ns: full.then(|| info.ptinfo.pti_total_user.saturating_add(info.ptinfo.pti_total_system)),
                rss: full.then_some(info.ptinfo.pti_resident_size), terminable: signal_api().is_some() });
        }
        Ok(rows)
    }
}

pub fn terminate(pid: u32, stamp: u64) -> Termination {
    let Some(send) = signal_api() else { return Termination::Unsupported; };
    if version(pid) != Some(stamp) || stamp > u32::MAX as u64 { return Termination::Changed; }
    let mut audit = [0u32;8];
    audit[5] = pid;
    audit[7] = stamp as u32;
    match unsafe { send(audit.as_ptr(), libc::SIGTERM) } {
        0 => Termination::Success,
        libc::ESRCH => Termination::Changed,
        _ => Termination::Denied,
    }
}
