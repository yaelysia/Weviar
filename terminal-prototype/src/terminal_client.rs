//! Client protocol shared by the terminal CLI and the node's local session operations.
mod ffi;
use std::{
    env, fs,
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpStream},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
fn error(message: &str) -> io::Error {
    io::Error::other(message)
}
pub const PROTOCOL: &str = "1";
pub const VERSION: &str = env!("WEVIAR_TERMINAL_VERSION");
pub const BUILD: &str = env!("WEVIAR_TERMINAL_BUILD");
pub fn service_info() -> serde_json::Value {
    serde_json::json!({"version":VERSION,"build":BUILD,"no_window":true})
}

pub fn compatible(info: &serde_json::Value) -> bool {
    info["version"] == VERSION && info["build"] == BUILD && info["no_window"] == true
}

pub fn starts_work(op: &str) -> bool {
    matches!(op, "new" | "agent-new" | "agent-new-wsl" | "cc-open" | "process-start")
}

pub fn current(directory: &Path) -> io::Result<()> {
    client(directory, "service-info", "").map(|_| ())
}
pub const MAX_FRAME: usize = 2 * 1024 * 1024;
pub const PROCESS_START_REJECTED: &str = "Process start rejected: ";

#[derive(Debug)]
struct ProcessStartRejected(String);

impl std::fmt::Display for ProcessStartRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProcessStartRejected {}

pub(crate) fn start_rejection(error: &io::Error) -> Option<&str> {
    error.get_ref()?.downcast_ref::<ProcessStartRejected>().map(|error| error.0.as_str())
}

fn response_error(operation: &str, body: &[u8]) -> io::Error {
    let text = String::from_utf8_lossy(body);
    if operation == "process-start" {
        // Older services return this parser error before creating a Worker.
        if let Some(reason) = text.strip_prefix(PROCESS_START_REJECTED)
            .or_else(|| (text == "Invalid process environment key").then_some(text.as_ref()))
        {
            return io::Error::other(ProcessStartRejected(reason.to_owned()));
        }
    }
    error(&text)
}
pub fn home() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("WORKBENCH_TERMINAL_HOME") {
        return Ok(path.into());
    }
    #[cfg(unix)]
    let path = env::var_os("HOME")
        .map(|path| PathBuf::from(path).join(".local/share/claude-workbench/terminal"));
    #[cfg(windows)]
    let path = env::var_os("LOCALAPPDATA")
        .map(|path| PathBuf::from(path).join("ClaudeWorkbench/terminal"));
    path.ok_or_else(|| error("Terminal service directory unavailable"))
}

#[cfg(unix)]
pub fn check_directory(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let stat = fs::symlink_metadata(path)?;
    if !stat.is_dir() || stat.uid() != unsafe { libc::geteuid() } || stat.mode() & 0o077 != 0 {
        return Err(error("Terminal service directory must be private (0700)"));
    }
    Ok(())
}

pub fn read_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    read_bounded_frame(reader, MAX_FRAME)
}

pub fn read_bounded_frame(reader: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > limit {
        return Err(error("Invalid terminal frame length"));
    }
    let mut data = vec![0; length];
    reader.read_exact(&mut data)?;
    Ok(data)
}

pub fn write_frame(writer: &mut impl Write, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(error("Terminal frame too large"));
    }
    writer.write_all(&(data.len() as u32).to_be_bytes())?;
    writer.write_all(data)
}

pub fn client(directory: &Path, operation: &str, id: &str) -> io::Result<(TcpStream, Vec<u8>)> {
    request(directory, operation, id, None)
}

pub fn request(
    directory: &Path,
    operation: &str,
    id: &str,
    body: Option<&[u8]>,
) -> io::Result<(TcpStream, Vec<u8>)> {
    request_until(directory, operation, id, body, None)
}

// The regular terminal client can stay connected for an attachment; short
// adapter calls retain the existing eight-second end-to-end request deadline.
struct Exchange<'a> {
    stream: &'a mut TcpStream,
    deadline: Option<Instant>,
}
impl Exchange<'_> {
    fn remaining(&self) -> io::Result<Option<Duration>> {
        let Some(end) = self.deadline else {
            return Ok(None);
        };
        let timeout = end.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok((timeout < Duration::from_secs(5)).then_some(timeout))
    }
}
impl Read for Exchange<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        if let Some(timeout) = self.remaining()? {
            self.stream.set_read_timeout(Some(timeout))?;
        }
        self.stream.read(bytes)
    }
}
impl Write for Exchange<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(timeout) = self.remaining()? {
            self.stream.set_write_timeout(Some(timeout))?;
        }
        self.stream.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

fn request_until(
    directory: &Path,
    operation: &str,
    id: &str,
    body: Option<&[u8]>,
    deadline: Option<Instant>,
) -> io::Result<(TcpStream, Vec<u8>)> {
    let before_send = |e: io::Error| {
        if operation == "process-start" {
            io::Error::other(ProcessStartRejected(e.to_string()))
        } else { e }
    };
    let info = endpoint(directory).map_err(before_send)?;
    // Pin both exchanges to the same credential. A concurrent upgrade must
    // never redirect a start to an unverified endpoint or cause a retry.
    if starts_work(operation) || operation == "service-info" {
        let response = exchange(&info, "service-info", "", None, deadline, crate::system::verify_socket_server)
            .map_err(before_send)?;
        let actual: serde_json::Value = serde_json::from_slice(&response.1)
            .map_err(|e| before_send(io::Error::other(e)))?;
        if !compatible(&actual) {
            return Err(before_send(error("持久终端服务版本不匹配或不支持无窗口启动")));
        }
        if operation == "service-info" { return Ok(response); }
    }
    exchange(&info, operation, id, body, deadline, crate::system::verify_socket_server)
}

pub fn endpoint(directory: &Path) -> io::Result<String> {
    #[cfg(unix)]
    check_directory(directory).map_err(|problem| {
        if problem.kind() == io::ErrorKind::NotFound {
            error("Terminal service is offline")
        } else {
            problem
        }
    })?;
    fs::read_to_string(directory.join("server.info"))
}

/// Old owners are only queried for existing sessions and process keys.
pub fn previous(info: &str, op: &str, id: &str, body: Option<&[u8]>) -> io::Result<(TcpStream, Vec<u8>)> {
    if starts_work(op) { return Err(error("旧服务不能接收新任务")); }
    exchange(info, op, id, body, None, crate::system::verify_socket_server)
}

fn exchange(
    info: &str, operation: &str, id: &str, body: Option<&[u8]>, deadline: Option<Instant>,
    verify: impl FnOnce(&TcpStream, Option<Instant>) -> io::Result<()>,
) -> io::Result<(TcpStream, Vec<u8>)> {
    let (port, token) = info
        .trim()
        .split_once(' ')
        .ok_or_else(|| error("Invalid terminal service state"))?;
    let port = port
        .parse()
        .map_err(|_| error("Invalid terminal service port"))?;
    // Windows may time out instead of refusing a closed loopback port.
    // Only a definite absence of a listener is evidence of a stopped owner.
    #[cfg(windows)]
    if crate::system::port_owners(port)
        .is_some_and(|rows| !rows.iter().any(|(state, _)| *state == 2)) {
        return Err(io::Error::new(io::ErrorKind::ConnectionRefused, "Terminal service is offline"));
    }
    let mut stream = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(2))
        .map_err(|e| io::Error::new(e.kind(), "Terminal service is offline"))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    verify(&stream, deadline)?;
    let mut exchange = Exchange {
        stream: &mut stream,
        deadline,
    };
    write_frame(
        &mut exchange,
        format!("{token} {operation} {id} {PROTOCOL}").as_bytes(),
    )?;
    if let Some(body) = body {
        write_frame(&mut exchange, body)?;
    }
    let response = read_frame(&mut exchange)?;
    match response.split_first() {
        Some((b'+', body))
            if operation == "ping" && !body.is_empty() && body != PROTOCOL.as_bytes() =>
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Incompatible terminal service protocol",
            ))
        }
        Some((b'+', body)) => Ok((stream, body.to_vec())),
        Some((b'-', body)) if body == b"Incompatible terminal service protocol" => {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Incompatible terminal service protocol",
            ))
        }
        Some((b'-', body)) => Err(response_error(operation, body)),
        _ => Err(error("Invalid terminal service response")),
    }
}

#[cfg(test)]
mod account_tests {
    use super::*;

    #[test]
    fn protocol_one_alone_does_not_qualify_a_service_for_new_work() {
        assert!(compatible(&service_info()));
        assert!(!compatible(&serde_json::json!(1)));
        for (field, value) in [("version", serde_json::json!("old")),
            ("build", serde_json::json!("old")), ("no_window", serde_json::json!(false))] {
            let mut other = service_info();
            other[field] = value;
            assert!(!compatible(&other));
        }
    }

    #[test]
    fn only_definite_process_start_rejections_are_classified() {
        let offline = tempfile::tempdir().unwrap();
        let not_sent = request(offline.path(), "process-start", "1234567890abcdef", Some(b"task")).unwrap_err();
        assert!(start_rejection(&not_sent).is_some());
        let rejected = response_error("process-start", b"Process start rejected: cannot open log");
        assert_eq!(start_rejection(&rejected), Some("cannot open log"));
        let legacy = response_error("process-start", b"Invalid process environment key");
        assert_eq!(start_rejection(&legacy), Some("Invalid process environment key"));
        let disconnected = response_error("process-start", b"Connection reset");
        assert_eq!(start_rejection(&disconnected), None);
    }

    #[test]
    fn rejected_terminal_server_receives_no_token_or_request() {
        let directory = tempfile::tempdir().unwrap();
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST,0)).unwrap();
        fs::write(directory.path().join("server.info"),format!("{} secret",listener.local_addr().unwrap().port())).unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket,_) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut bytes=Vec::new(); socket.read_to_end(&mut bytes).unwrap(); bytes
        });
        let result = exchange(&endpoint(directory.path()).unwrap(),"input","session",Some(b"private payload"),None,
            |_,_| Err(io::ErrorKind::PermissionDenied.into()));
        assert_eq!(result.unwrap_err().kind(),io::ErrorKind::PermissionDenied);
        assert!(server.join().unwrap().is_empty());
    }
}
