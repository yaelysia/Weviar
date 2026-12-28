use super::{unix_volume, Memory, Process, Termination, Volume};
use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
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

pub fn memory() -> Option<Memory> {
    let data = fs::read_to_string("/proc/meminfo").ok()?;
    let get = |key: &str| data.lines().find_map(|line| {
        let rest = line.strip_prefix(key)?;
        rest.split_whitespace().next()?.parse::<u64>().ok()?.checked_mul(1024)
    });
    Some(Memory { total:get("MemTotal:")?, available:get("MemAvailable:")?, free:get("MemFree:") })
}

fn mount_path(mut field: &[u8]) -> OsString {
    let mut bytes = Vec::with_capacity(field.len());
    while let Some((&first, rest)) = field.split_first() {
        if let [b'\\', a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', tail @ ..] = field {
            bytes.push(((a - b'0') << 6) | ((b - b'0') << 3) | (c - b'0'));
            field = tail;
        } else {
            bytes.push(first);
            field = rest;
        }
    }
    OsString::from_vec(bytes)
}

fn auxiliary_mount(path: &OsStr, kind: &[u8]) -> bool {
    let path = Path::new(path);
    path != Path::new("/") && (matches!(kind, b"squashfs" | b"tmpfs" | b"devtmpfs" |
        b"overlay" | b"iso9660" | b"erofs") || ["/boot", "/snap", "/run", "/dev", "/proc", "/sys",
        "/var/snap", "/var/lib/docker", "/var/lib/container", "/var/lib/containers", "/var/lib/lxd",
        "/var/lib/lxc", "/var/lib/kubelet", "/var/lib/snapd"].iter().any(|prefix| path.starts_with(prefix)))
}

fn mount_paths(table: &[u8], is_dir: impl Fn(&OsStr) -> bool) -> Vec<(OsString, String)> {
    let mut selected = HashMap::new();
    for line in table.split(|&byte| byte == b'\n') {
        let mut fields = line.split(|&byte| byte == b' ').filter(|f| !f.is_empty());
        let (Some(id), Some(root), Some(path), Some(_options)) =
            (fields.nth(2), fields.next(), fields.next(), fields.next()) else { continue };
        if !fields.any(|f| f == b"-") { continue; }
        let (Some(kind), Some(source)) = (fields.next(), fields.next()) else { continue };
        if path != b"/" && !source.starts_with(b"/dev/") && kind != b"zfs" && kind != b"bcachefs" {
            continue;
        }
        let key = if kind == b"zfs" { source } else { id };
        let path = mount_path(path);
        let depth = root.strip_suffix(b"/").unwrap_or(root).iter().filter(|&&b| b == b'/').count();
        let rank = (auxiliary_mount(&path, kind), depth, path.to_string_lossy().chars().count(), path);
        // Prefer visible paths, then the whole volume and its shortest alias.
        if selected.get(key).is_some_and(|(previous, _)| previous <= &rank) { continue; }
        if root == b"/" || is_dir(&rank.3) {
            selected.insert(key, (rank, kind));
        }
    }
    let mut paths: Vec<_> = selected.into_values()
        .map(|((_, _, _, path), kind)| (path, String::from_utf8_lossy(kind).into_owned())).collect();
    if !paths.iter().any(|(path, _)| path == OsStr::new("/")) {
        paths.push((OsString::from("/"), String::new()));
    }
    paths.sort();
    paths.dedup_by(|left, right| left.0 == right.0);
    // Preserve the root and data volumes ahead of package/container
    // mounts, which the device panel excludes from storage warnings.
    if paths.len() > 128 {
        paths.sort_by_key(|(path, kind)| auxiliary_mount(path, kind.as_bytes()));
        paths.truncate(128);
    }
    paths
}

pub fn volumes() -> Vec<Volume> {
    let table = fs::read("/proc/self/mountinfo").unwrap_or_default();
    mount_paths(&table, |path| Path::new(path).is_dir())
        .into_iter().filter_map(|(path, kind)| unix_volume(&path, kind)).collect()
}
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

fn cpu_nanoseconds(ticks: u64, hz: i64) -> Option<u64> {
    let hz = u128::try_from(hz).ok()?;
    let nanos = (u128::from(ticks) * 1_000_000_000).checked_div(hz)?;
    u64::try_from(nanos).ok()
}

pub fn processes() -> io::Result<Vec<Process>> {
    let tick = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    let mut rows = Vec::new();
    for entry in fs::read_dir("/proc")?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let Some((name, ppid, stamp, cpu, rss)) = stat(pid) else { continue };
        rows.push(Process { pid, ppid, name, stamp: Some(stamp),
            cpu_ns: cpu_nanoseconds(cpu, tick),
            rss: (page > 0 && rss >= 0).then(|| (rss as u64).saturating_mul(page as u64)),
            terminable: pidfds() });
    }
    Ok(rows)
}

pub(super) fn owns_listener(pid: u32, port: u16) -> bool {
    let addr = format!("{:08X}:{port:04X}", u32::from_ne_bytes(std::net::Ipv4Addr::LOCALHOST.octets()));
    let Ok(table) = fs::read_to_string("/proc/net/tcp") else { return false };
    let Some(inode) = table.lines().find_map(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        (fields.len() > 9 && fields[1] == addr && fields[3] == "0A"
            && fields[7].parse().ok() == Some(unsafe { libc::geteuid() }))
            .then(|| fields[9])
    }) else { return false };
    let socket = std::path::PathBuf::from(format!("socket:[{inode}]"));
    fs::read_dir(format!("/proc/{pid}/fd")).is_ok_and(|fds| {
        fds.flatten().any(|fd| fs::read_link(fd.path()).is_ok_and(|p| p == socket))
    })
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

fn tcp_table_owner(mut table: impl io::BufRead, local: &str, remote: &str, uid: u32) -> Option<bool> {
    let mut line = String::new();
    loop {
        line.clear();
        if table.read_line(&mut line).ok()? == 0 { return None; }
        let mut fields = line.split_ascii_whitespace();
        if fields.nth(1) != Some(local) || fields.next() != Some(remote) || fields.next() != Some("01") {
            continue;
        }
        // Fields 7 and 9 are the socket UID and inode.
        let owner = fields.nth(3).and_then(|s| s.parse::<u32>().ok());
        if matches!(fields.nth(1), Some(inode) if inode != "0") {
            return Some(owner == Some(uid));
        }
    }
}

pub fn socket_owner(client: u32, cp: u16, server: u32, sp: u16) -> bool {
    let uid = unsafe { libc::geteuid() };
    let mapped = u32::from_ne_bytes([0,0,255,255]);
    for (path, v6) in [("/proc/net/tcp", false), ("/proc/net/tcp6", true)] {
        let Ok(file) = fs::File::open(path) else { continue };
        let address = |ip: u32, port: u16| if v6 {
            format!("0000000000000000{mapped:08X}{ip:08X}:{port:04X}")
        } else { format!("{ip:08X}:{port:04X}") };
        let local = address(client, cp);
        let remote = address(server, sp);
        if let Some(owned) = tcp_table_owner(io::BufReader::new(file), &local, &remote, uid) {
            return owned;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{mount_paths, OsStr, OsString};
    use std::os::unix::ffi::OsStringExt;

    #[test]
    fn process_clock_keeps_advancing_on_busy_long_running_processes() {
        let ticks = 20_000_000_000;
        let nanos = super::cpu_nanoseconds(ticks, 100).unwrap();
        assert_eq!(nanos, 200_000_000_000_000_000);
        assert_eq!(super::cpu_nanoseconds(ticks + 1, 100), Some(nanos + 10_000_000));
        assert_eq!(super::cpu_nanoseconds(ticks, 0), None);
    }

    #[test]
    fn selects_local_volumes_over_bind_aliases() {
        let table = br"1 0 0:1 / / rw - overlay overlay rw
2 1 8:1 /deep /b rw shared:1 - ext4 /dev/disk rw
3 1 8:1 / /mnt/My\040Disk rw - ext4 /dev/disk rw
4 1 8:2 /file /etc/example rw - ext4 /dev/other rw
5 1 0:2 / /proc rw - proc proc rw
6 1 0:3 / /share rw - nfs server:/share rw
7 1 0:4 / /zfs/one rw - zfs pool/one rw
8 1 0:4 / /zfs/two rw - zfs pool/two rw
9 1 0:5 / /cache\134data rw - bcachefs UUID=example rw
10 1 8:1 / /mnt/longer-alias rw - ext4 /dev/disk rw
11 1 8:3 / /nonutf\377 rw - ext4 /dev/demo rw
malformed";
        let paths = mount_paths(table, |path| path != OsStr::new("/etc/example"));
        let expected = vec![
            OsString::from("/"), OsString::from(r"/cache\data"), OsString::from("/mnt/My Disk"),
            OsString::from_vec(b"/nonutf\xff".to_vec()), OsString::from("/zfs/one"),
            OsString::from("/zfs/two"),
        ];
        assert_eq!(paths.iter().map(|(path, _)| path).collect::<Vec<_>>(), expected.iter().collect::<Vec<_>>());
        assert_eq!(paths.iter().map(|(_, kind)| kind.as_str()).collect::<Vec<_>>(),
            ["overlay", "bcachefs", "ext4", "ext4", "zfs", "zfs"]);
    }

    #[test]
    fn package_mounts_cannot_crowd_out_data_volumes() {
        let mut table: String = (0..127).map(|id|
            format!("1 0 7:{id} / /snap/pkg{id} rw - squashfs /dev/loop{id} ro\n")).collect();
        table.push_str("2 0 8:1 / / rw - ext4 /dev/sda rw\n3 0 8:2 / /srv/data rw - xfs /dev/sdb rw\n");
        table.push_str("4 0 8:2 / /run/b rw - xfs /dev/sdb rw\n");
        let paths = mount_paths(table.as_bytes(), |_| false);
        assert_eq!(paths.len(), 128);
        assert_eq!(paths[0].0, OsStr::new("/"));
        assert_eq!(paths[1].0, OsStr::new("/srv/data"));
    }

    #[test]
    fn root_survives_missing_mountinfo_and_path_limit() {
        assert_eq!(mount_paths(b"", |_| false), [(OsString::from("/"), String::new())]);
        let table: String = (0..140).map(|id|
            format!("1 0 8:{id} / /v{id:03} rw - ext4 /dev/example rw\n")).collect();
        let paths = mount_paths(table.as_bytes(), |_| false);
        assert_eq!(paths.len(), 128);
        assert_eq!(paths[0].0, OsStr::new("/"));
        assert_eq!(paths[127].0, OsStr::new("/v126"));
    }

    #[test]
    fn socket_owner_stops_at_the_first_established_outbound_socket() {
        let local = "0100007F:1357";
        let remote = "0100007F:2468";
        let rows = format!(
            "0: {remote} {local} 01 0 0 0 2000 0 42\n\
             1: {local} {remote} 06 0 0 0 2000 0 43\n\
             2: {local} {remote} 01 0 0 0 2000 0 0\n\
             3: {local} {remote} 01 0 0 0 1000 0 44\n"
        );
        let mut table = std::io::Cursor::new(format!("{rows}remaining rows\n"));
        assert_eq!(super::tcp_table_owner(&mut table, local, remote, 1000), Some(true));
        assert_eq!(table.position(), rows.len() as u64);
        table.set_position(0);
        assert_eq!(super::tcp_table_owner(&mut table, local, remote, 2000), Some(false));
    }

    #[test]
    fn current_process_has_native_stamp() {
        assert!(super::stat(std::process::id()).is_some());
    }
}
