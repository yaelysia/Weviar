use super::{Process, Termination};
use std::{fs, io};
use std::sync::OnceLock;

pub fn model() -> String {
    let text = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    text.lines().filter_map(|line| line.split_once(':'))
        .find(|(key, _)| matches!(key.trim(), "model name" | "Hardware" | "Processor"))
        .map(|(_, value)| value.trim().to_owned()).unwrap_or_default()
}

pub fn cpu_ticks() -> Option<(u64, u64)> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    let mut fields = text.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" { return None; }
    let values = fields.take(8).map(str::parse::<u64>).collect::<Result<Vec<_>,_>>().ok()?;
    if values.len() < 5 { return None; }
    Some((values.iter().sum(), values[3] + values[4]))
}

pub fn memory() -> Option<(u64, u64)> {
    let data = fs::read_to_string("/proc/meminfo").ok()?;
    let get = |key: &str| data.lines().find_map(|line| {
        let rest = line.strip_prefix(key)?;
        rest.split_whitespace().next()?.parse::<u64>().ok()?.checked_mul(1024)
    });
    Some((get("MemTotal:")?, get("MemAvailable:")?))
}

// Linux volume selection already uses the existing native statvfs bridge and
// mountinfo policy in Python. Preserve that policy until the storage migration.
pub fn volumes() -> Option<Vec<(String, String)>> { None }
pub fn gpus() -> Vec<String> { Vec::new() }

fn stat(pid: u32) -> Option<(String, u32, u64, u64, i64)> {
    let data = fs::read(format!("/proc/{pid}/stat")).ok()?;
    let start = data.iter().position(|b| *b == b'(')?;
    let end = data.iter().rposition(|b| *b == b')')?;
    if end <= start { return None; }
    let name = String::from_utf8_lossy(&data[start+1..end]).into_owned();
    let tail = std::str::from_utf8(&data[end+1..]).ok()?;
    let f: Vec<_> = tail.split_whitespace().collect();
    let parent = f.get(1)?.parse().ok()?;
    let user = f.get(11)?.parse::<u64>().ok()?;
    let kernel = f.get(12)?.parse::<u64>().ok()?;
    Some((name, parent, f.get(19)?.parse().ok()?, user.checked_add(kernel)?, f.get(21)?.parse().ok()?))
}

fn pidfd(pid: u32) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if fd < 0 { Err(io::Error::last_os_error()) }
    else { Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd as i32) }) }
}

fn pidfds() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| pidfd(std::process::id()).is_ok())
}

pub fn processes() -> io::Result<Vec<Process>> {
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let mut rows = Vec::new();
    for entry in fs::read_dir("/proc")?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Some((name, ppid, stamp, cpu, rss)) = stat(pid) else { continue };
        rows.push(Process { pid, ppid, name, stamp: Some(stamp),
            cpu_ns: (tick > 0).then(|| cpu.saturating_mul(1_000_000_000) / tick as u64),
            rss: (page > 0 && rss >= 0).then(|| (rss as u64).saturating_mul(page as u64)),
            terminable: pidfds() });
    }
    Ok(rows)
}

pub fn terminate(pid: u32, stamp: u64) -> Termination {
    use std::os::fd::AsRawFd;
    if !pidfds() { return Termination::Unsupported; }
    let fd = match pidfd(pid) {
        Ok(fd) => fd,
        Err(e) if e.raw_os_error() == Some(libc::ESRCH) => return Termination::Changed,
        Err(_) => return Termination::Denied,
    };
    if stat(pid).map(|s| s.2) != Some(stamp) { return Termination::Changed; }
    let result = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), libc::SIGTERM,
        std::ptr::null::<libc::siginfo_t>(), 0u32) };
    if result == 0 { Termination::Success }
    else if io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) { Termination::Changed }
    else { Termination::Denied }
}

pub fn socket_owner(client: u32, cp: u16, server: u32, sp: u16) -> bool {
    let uid = unsafe { libc::geteuid() };
    let mapped = u32::from_ne_bytes([0,0,255,255]);
    for (path, v6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        let Ok(text) = fs::read_to_string(path) else { continue };
        let address = |ip: u32, port: u16| if v6 {
            format!("0000000000000000{mapped:08X}{ip:08X}:{port:04X}")
        } else { format!("{ip:08X}:{port:04X}") };
        let local = address(client, cp);
        let remote = address(server, sp);
        for line in text.lines().skip(1) {
            let f: Vec<_> = line.split_whitespace().collect();
            if f.len() > 9 && f[1] == local && f[2] == remote && f[3] == "01" && f[9] != "0" {
                return f[7].parse::<u32>().ok() == Some(uid);
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    #[test]
    fn current_process_has_native_stamp() {
        assert!(super::stat(std::process::id()).is_some());
    }
}
