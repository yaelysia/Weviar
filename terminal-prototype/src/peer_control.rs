//! Authenticated node control over the stdin/stdout of an OpenSSH forward.
//! The caller supplies the pairing-scoped SSH configuration; this module owns
//! connection reuse, request serialization, deadlines and process teardown.
use command_group::{CommandGroup, GroupChild};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

mod ffi;
mod pipe;

const MAX_REPLY: usize = 8 * 1024 * 1024;
const MAX_HEAD: usize = 64 * 1024;
pub(crate) const MANAGEMENT_BODY_LIMIT: usize = 4 * 1024 * 1024;
pub(crate) const REQUEST_HEAD_LIMIT: usize = 512 * 1024;
#[cfg(any(windows, test))]
pub(crate) const MANAGEMENT_FRAME_LIMIT: usize = MANAGEMENT_BODY_LIMIT + REQUEST_HEAD_LIMIT;
pub(crate) const PIGEONS_ROUTE_LOG: &str = "iroh::_events::path::selected=debug";
pub const ROUTES: [&str; 3] = ["/api/node-info", "/api/directory", "/api/node-manage"];
pub(crate) const WINDOWS_MANAGEMENT_PIPE: &str = "node.management.windows-pipe.v1";

pub(crate) const WINDOWS_NATIVE_MANAGEMENT_PIPE: &str = "node.management.windows-pipe.v2";
pub(crate) const UNIX_MANAGEMENT_RELAY: &str = "node.management.unix-relay.v1";

#[cfg(any(windows, test))]
pub(crate) fn check_management_frame_size(frame: &[u8]) -> io::Result<()> {
    // The Windows relay already stages a complete stdin frame. Check its body
    // before opening the pipe: a header allowance must not enlarge the JSON
    // allowance, and an early server close can discard the pipe's error reply.
    let mut headers = [httparse::EMPTY_HEADER; 100];
    let mut request = httparse::Request::new(&mut headers);
    let head = match request.parse(frame) {
        Ok(httparse::Status::Complete(size)) => size,
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, "管理请求头无效。")),
    };
    if head > REQUEST_HEAD_LIMIT || frame.len() > MANAGEMENT_FRAME_LIMIT {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "管理请求头过大。"));
    }
    if frame.len() - head > MANAGEMENT_BODY_LIMIT {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "管理请求正文超过 4 MiB。"));
    }
    Ok(())
}

fn unix_relay_command(port: u16) -> String {
    format!(r#"exec "$HOME/.local/share/claude-workbench/management/Wevia-management-{port}" __owner-relay {port}"#)
}

pub(crate) fn windows_pipe_command(port: u16, native: bool) -> String {
    if native {
        // Only the numeric port is supplied by the controller. Resolve the
        // account-private executable on the SSH host, independent of the slot.
        return include_str!("peer_control/owner-pipe-v2.cmd").trim().replace("__PORT__", &port.to_string());
    }
    let script = include_str!("peer_control/owner-pipe.ps1").replace("__PORT__", &port.to_string());
    let bytes: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    format!("powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {}", STANDARD.encode(bytes))
}

#[derive(Debug)]
pub enum Error {
    Closed,
    Busy,
    Timeout,
    Disconnected,
    Route,
    Start(io::Error),
}

#[derive(Serialize, Debug)]
pub struct Reply(pub u16, pub Box<RawValue>, pub &'static str);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid node control response")
}

fn exchange(
    input: &mut impl Write,
    output: &mut impl BufRead,
    request: &[u8],
) -> io::Result<(u16, Box<RawValue>, bool)> {
    input.write_all(request)?;
    input.flush()?;
    read_reply(output)
}

pub(crate) fn read_reply(output: &mut impl BufRead) -> io::Result<(u16, Box<RawValue>, bool)> {
    let mut head = Vec::new();
    loop {
        head.clear();
        // BufReader retains bytes after the header for the body and next reply.
        loop {
            let start = head.len();
            if start == MAX_HEAD
                || output
                    .take((MAX_HEAD - start) as u64)
                    .read_until(b'\n', &mut head)?
                    == 0
            {
                return Err(invalid());
            }
            if matches!(&head[start..], b"\r\n" | b"\n") {
                break;
            }
        }
        let mut headers = [httparse::EMPTY_HEADER; 100];
        let mut reply = httparse::Response::new(&mut headers);
        if !reply.parse(&head).map_err(|_| invalid())?.is_complete() {
            return Err(invalid());
        }
        let status = reply.code.ok_or_else(invalid)?;
        if status == 100 {
            continue;
        }
        let mut length = None;
        let mut explicit_close = false;
        let mut keep_alive = false;
        for h in reply.headers.iter() {
            if h.name.eq_ignore_ascii_case("content-length") {
                let value = std::str::from_utf8(h.value)
                    .ok()
                    .and_then(|s| s.trim().parse::<usize>().ok())
                    .ok_or_else(invalid)?;
                if value > MAX_REPLY || length.is_some_and(|old| old != value) {
                    return Err(invalid());
                }
                length = Some(value);
            } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
                return Err(invalid());
            } else if h.name.eq_ignore_ascii_case("connection") {
                for token in std::str::from_utf8(h.value)
                    .map_err(|_| invalid())?
                    .split(',')
                {
                    match token.trim() {
                        s if s.eq_ignore_ascii_case("close") => explicit_close = true,
                        s if s.eq_ignore_ascii_case("keep-alive") => keep_alive = true,
                        _ => {}
                    }
                }
            } else if h.name.eq_ignore_ascii_case("keep-alive") {
                keep_alive = true;
            }
        }
        let close = explicit_close || (reply.version != Some(1) && !keep_alive);
        let length = if status == 204 || status == 304 || status < 200 {
            0
        } else {
            length.ok_or_else(invalid)?
        };
        return read_body(output, status, length, close);
    }
}

fn read_body(
    output: &mut impl BufRead,
    status: u16,
    length: usize,
    close: bool,
) -> io::Result<(u16, Box<RawValue>, bool)> {
    let mut bytes = vec![0; length];
    output.read_exact(&mut bytes)?;
    let raw = if bytes.is_empty() {
        "{}".to_owned()
    } else {
        String::from_utf8(bytes).map_err(|_| invalid())?
    };
    let data = RawValue::from_string(raw).map_err(|_| invalid())?;
    Ok((status, data, close))
}

fn request_bytes(port: u16, route: &str, payload: Option<&[u8]>, connection: &str) -> Vec<u8> {
    let method = if payload.is_some() { "POST" } else { "GET" };
    let mut head = format!("{method} {route} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: {connection}\r\nX-Wevia-Control: 1\r\n");
    if let Some(body) = payload {
        head.push_str(&format!(
            "Content-Type: application/json\r\nX-Wevia-Management: 1\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    if let Some(body) = payload {
        out.extend_from_slice(body);
    }
    out
}

pub(crate) fn windows_management_request(port: u16, payload: &[u8]) -> io::Result<Vec<u8>> {
    validate_payload(Some(payload))?;
    Ok(request_bytes(port, "/api/node-manage", Some(payload), "close"))
}

fn validate_payload(payload: Option<&[u8]>) -> io::Result<()> {
    if payload.is_some_and(|body| body.len() > MANAGEMENT_BODY_LIMIT) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "管理请求正文超过 4 MiB"));
    }
    Ok(())
}

pub(crate) fn windows_management_reply(mut output: &[u8]) -> io::Result<(u16, Box<RawValue>)> {
    let (status, body, _) = read_reply(&mut output)?;
    if !output.is_empty() {
        return Err(invalid());
    }
    Ok((status, body))
}

pub(crate) fn selected_route(line: &[u8]) -> Option<&'static str> {
    let clean;
    let raw = if line.contains(&0x1b) {
        clean = strip_ansi_escapes::strip(line);
        &clean[..]
    } else {
        line
    };
    let log = String::from_utf8_lossy(raw);
    match log.trim_end() {
        "Weviar native path direct" => return Some("direct"),
        "Weviar native path relay" => return Some("relay"),
        _ => {},
    }
    if log.trim_end().strip_prefix("Weviar member relay ").is_some_and(|id| id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())) {
        return Some("member_relay");
    }
    let (_, after) = log.split_once("iroh::_events::path::selected:")?;
    let (_, path) = after.split_once("network_path=")?;
    if path.starts_with("Ip(") {
        Some("direct")
    } else if path.starts_with("Relay(") {
        Some("relay")
    } else {
        None
    }
}

fn route_hints(stderr: impl Read, route: Arc<AtomicU8>) {
    let mut stream = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        if matches!(
            (&mut stream)
                .take(MAX_HEAD as u64)
                .read_until(b'\n', &mut line),
            Ok(0) | Err(_)
        ) {
            break;
        }
        match selected_route(&line) {
            Some("member_relay") => route.store(3, Ordering::Relaxed),
            Some("direct") if route.load(Ordering::Relaxed) != 3 => route.store(1, Ordering::Relaxed),
            Some("relay") if route.load(Ordering::Relaxed) != 3 => route.store(2, Ordering::Relaxed),
            _ => {}
        }
    }
}

struct Work {
    bytes: Arc<[u8]>,
    done: mpsc::Sender<io::Result<(u16, Box<RawValue>, bool)>>,
}

struct Transport {
    child: GroupChild,
    requests: mpsc::Sender<Work>,
    cancel: pipe::Cancellation,
    route: Arc<AtomicU8>,
    workers: Vec<JoinHandle<()>>,
}

impl Transport {
    fn start(argv: &[String], port: u16) -> io::Result<Self> {
        if argv.len() < 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing SSH command",
            ));
        }
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..argv.len() - 2]);
        cmd.args(["-o", "StrictHostKeyChecking=yes"]);
        cmd.args(["-T", "peer", &unix_relay_command(port)])
            .env("RUST_LOG", PIGEONS_ROUTE_LOG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut group = cmd.group();
        #[cfg(windows)]
        group
            .creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW)
            .kill_on_drop(true);
        let cancel = pipe::Cancellation::new()?;
        let child = group.spawn()?;
        let (tx, rx) = mpsc::channel::<Work>();
        let route = Arc::new(AtomicU8::new(0));
        let mut transport = Self {
            child,
            requests: tx,
            route: route.clone(),
            workers: Vec::new(),
            cancel,
        };
        let mut input = transport
            .cancel
            .pipe(transport.child.inner().stdin.take().unwrap())?;
        let mut output = BufReader::new(
            transport
                .cancel
                .pipe(transport.child.inner().stdout.take().unwrap())?,
        );
        let stderr = transport
            .cancel
            .pipe(transport.child.inner().stderr.take().unwrap())?;
        let io_thread = thread::Builder::new()
            .name("peer-control-io".into())
            .spawn(move || {
                while let Ok(work) = rx.recv() {
                    let result = exchange(&mut input, &mut output, &work.bytes);
                    let finished = !matches!(result, Ok((_, _, false)));
                    if work.done.send(result).is_err() || finished {
                        break;
                    }
                }
            })?;
        transport.workers.push(io_thread);
        let stderr_thread = thread::Builder::new()
            .name("peer-control-route".into())
            .spawn(move || route_hints(stderr, route))?;
        transport.workers.push(stderr_thread);
        Ok(transport)
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        // Closing the queue wakes an idle I/O worker; killing SSH breaks an
        // outstanding pipe read/write. Reap before releasing this connection.
        self.cancel.stop();
        let (empty, _) = mpsc::channel();
        drop(std::mem::replace(&mut self.requests, empty));
        // Keep ownership of the leader until signalling the group. A cached
        // process-group number must never be used after reaping its leader.
        if !matches!(self.child.inner().try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.inner().wait();
        }
        for worker in self.workers.drain(..) {
            pipe::join(worker);
        }
    }
}

struct State {
    transport: Option<Transport>,
    busy: bool,
    closed: bool,
    used_at: Instant,
}

pub struct Channel {
    state: Mutex<State>,
    ready: Condvar,
}

impl Default for Channel {
    fn default() -> Self {
        Self {
            state: Mutex::new(State {
                transport: None,
                busy: false,
                closed: false,
                used_at: Instant::now(),
            }),
            ready: Condvar::new(),
        }
    }
}

struct Active<'a>(&'a Channel);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        let mut state = lock(&self.0.state);
        state.used_at = Instant::now();
        state.busy = false;
        self.0.ready.notify_all();
    }
}

impl Channel {
    pub fn request<F>(
        &self,
        command: F,
        port: u16,
        route: &str,
        payload: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<Reply, Error>
    where
        F: Fn() -> io::Result<Vec<String>>,
    {
        if !ROUTES.contains(&route) {
            return Err(Error::Route);
        }
        validate_payload(payload).map_err(Error::Start)?;
        let start = Instant::now();
        let state = lock(&self.state);
        let (mut state, _) = self
            .ready
            .wait_timeout_while(state, timeout, |s| s.busy && !s.closed)
            .unwrap_or_else(|err| err.into_inner());
        if state.closed {
            return Err(Error::Closed);
        }
        if state.busy {
            return Err(Error::Busy);
        }
        state.busy = true;
        let retry_read = payload.is_none() && state.transport.is_some();
        drop(state);
        let _active = Active(self);
        let bytes: Arc<[u8]> = Arc::from(request_bytes(port, route, payload, "keep-alive"));
        for attempt in 0..=usize::from(retry_read) {
            if start.elapsed() >= timeout {
                return Err(Error::Timeout);
            }
            let mut state = lock(&self.state);
            if state.closed {
                return Err(Error::Closed);
            }
            let needs_start = match &mut state.transport {
                Some(t) => !matches!(t.child.inner().try_wait(), Ok(None)),
                None => true,
            };
            if needs_start {
                let old = state.transport.take();
                drop(state);
                drop(old);
                let argv = command().map_err(Error::Start)?;
                if start.elapsed() >= timeout {
                    return Err(Error::Timeout);
                }
                state = lock(&self.state);
                if state.closed {
                    return Err(Error::Closed);
                }
                state.transport = Some(
                    Transport::start(&argv, port)
                        .map_err(Error::Start)?,
                );
            }
            let transport = state.transport.as_ref().unwrap();
            let route_hint = transport.route.clone();
            let (done, rx) = mpsc::channel();
            let sent = transport
                .requests
                .send(Work {
                    bytes: bytes.clone(),
                    done,
                })
                .is_ok();
            drop(state);
            let remaining = timeout.saturating_sub(start.elapsed());
            let response = if sent {
                rx.recv_timeout(remaining)
            } else {
                Err(mpsc::RecvTimeoutError::Disconnected)
            };
            let mut state = lock(&self.state);
            if state.closed {
                return Err(Error::Closed);
            }
            if let Ok(Ok((code, value, close))) = response {
                if close {
                    let old = state.transport.take();
                    drop(state);
                    drop(old);
                }
                let selected = match route_hint.load(Ordering::Relaxed) {
                    1 => "direct",
                    2 => "relay",
                    3 => "member_relay",
                    _ => "",
                };
                return Ok(Reply(code, value, selected));
            }
            let old = state.transport.take();
            drop(state);
            drop(old);
            if matches!(response, Err(mpsc::RecvTimeoutError::Timeout)) {
                return Err(Error::Timeout);
            }
            if attempt == usize::from(retry_read) {
                return Err(Error::Disconnected);
            }
        }
        Err(Error::Disconnected)
    }

    fn retire(&self, idle_only: bool, jobs: &mut Vec<Transport>) -> bool {
        let mut state = lock(&self.state);
        if idle_only && (state.busy || state.used_at.elapsed() <= Duration::from_secs(65)) {
            return false;
        }
        state.closed = true;
        if let Some(transport) = state.transport.take() {
            jobs.push(transport);
        }
        self.ready.notify_all();
        true
    }
}

pub type Key = (String, String, String);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Lane {
    Management,
    Probe,
}
#[derive(Default)]
struct Entries {
    closed: bool,
    channels: HashMap<(Key, Lane), Arc<Channel>>,
}

#[derive(Default)]
pub struct Pool(Mutex<Entries>);

impl Pool {
    /// Call while the node holds its pairing lock and has checked the generation.
    pub fn channel(&self, key: Key) -> Result<Arc<Channel>, Error> {
        self.lane(key, Lane::Management)
    }

    /// Background discovery and directory exchange must not wait behind a
    /// management operation. Both lanes still share generation invalidation.
    pub(crate) fn probe_channel(&self, key: Key) -> Result<Arc<Channel>, Error> {
        self.lane(key, Lane::Probe)
    }

    fn lane(&self, key: Key, lane: Lane) -> Result<Arc<Channel>, Error> {
        let mut entries = lock(&self.0);
        if entries.closed {
            return Err(Error::Closed);
        }
        Ok(entries.channels.entry((key, lane)).or_default().clone())
    }

    pub fn forget(&self, endpoint: Option<&str>) {
        let mut jobs = Vec::new();
        lock(&self.0).channels.retain(|(key, _), channel| {
            !endpoint.is_none_or(|ep| ep == key.0) || !channel.retire(false, &mut jobs)
        });
        // Waiting for the SSH processes happens outside the pool lock.
        drop(jobs);
    }

    pub fn reap(&self) {
        let mut jobs = Vec::new();
        lock(&self.0)
            .channels
            .retain(|_, channel| !channel.retire(true, &mut jobs));
        drop(jobs);
    }

    pub fn close(&self) {
        lock(&self.0).closed = true;
        self.forget(None);
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn probe_and_management_lanes_reuse_independently_and_retire_together() {
        let pool = Pool::default();
        let key: Key = ("peer".into(), "owner".into(), "generation".into());
        let management = pool.channel(key.clone()).unwrap();
        let probe = pool.probe_channel(key.clone()).unwrap();
        assert!(Arc::ptr_eq(&management, &pool.channel(key.clone()).unwrap()));
        assert!(Arc::ptr_eq(&probe, &pool.probe_channel(key.clone()).unwrap()));
        assert!(!Arc::ptr_eq(&management, &probe));
        // A long management request occupies only its own lane.
        lock(&management.state).busy = true;
        assert!(!lock(&probe.state).busy);

        let other = pool.probe_channel(("other".into(), key.1.clone(), key.2.clone())).unwrap();
        pool.forget(Some(&key.0));
        for channel in [&management, &probe] {
            assert!(matches!(
                channel.request(|| panic!("retired lane opened SSH"), 18769,
                    "/api/node-info", None, Duration::from_secs(1)),
                Err(Error::Closed)
            ));
        }
        assert!(!lock(&other.state).closed);
        assert!(!Arc::ptr_eq(&management, &pool.channel(key.clone()).unwrap()));
        assert!(!Arc::ptr_eq(&probe, &pool.probe_channel(key.clone()).unwrap()));
        pool.close();
        assert!(matches!(pool.channel(key.clone()), Err(Error::Closed)));
        assert!(matches!(pool.probe_channel(key), Err(Error::Closed)));
        assert!(lock(&other.state).closed);
    }

    #[test]
    fn management_frames_use_utf8_body_bytes_and_the_receiver_limit() {
        for body in ["中".repeat(512*1024).into_bytes(), vec![b' '; MANAGEMENT_BODY_LIMIT]] {
            let frame=windows_management_request(18769,&body).unwrap();
            let end=frame.windows(4).position(|v|v==b"\r\n\r\n").unwrap()+4;
            assert_eq!(&frame[end..],body);
            assert!(std::str::from_utf8(&frame[..end]).unwrap().contains(&format!("Content-Length: {}\r\n",body.len())));
            assert!(frame.len() <= MANAGEMENT_BODY_LIMIT + REQUEST_HEAD_LIMIT);
            assert!(check_management_frame_size(&frame).is_ok());
        }
        let body=vec![b' ';MANAGEMENT_BODY_LIMIT+1];
        assert!(windows_management_request(18769,&body).is_err());
        let mut oversized = format!("POST /api/node-manage HTTP/1.1\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        oversized.extend_from_slice(&body);
        assert!(oversized.len() < MANAGEMENT_FRAME_LIMIT);
        assert!(check_management_frame_size(&oversized).unwrap_err().to_string().contains("正文超过"));
        let header = format!("GET /api/node-manage HTTP/1.1\r\nX-Padding: {}\r\n\r\n", "x".repeat(REQUEST_HEAD_LIMIT));
        assert!(check_management_frame_size(header.as_bytes()).unwrap_err().to_string().contains("请求头过大"));
        assert!(check_management_frame_size(b"POST /api/node-manage HTTP/1.1\r\n").is_err());
        let channel=Channel::default();
        let result=channel.request(||panic!("oversized request must not open SSH"),18769,"/api/node-manage",Some(&body),Duration::from_secs(1));
        assert!(matches!(result,Err(Error::Start(_))));
    }

    #[test]
    fn colored_pigeons_log_reports_the_last_selected_path() {
        let hints = b"iroh::_events::path::selected: network_path=Ip(fixture)\n\x1b[32miroh::_events::path::selected\x1b[0m: network_path\x1b[0m=Relay(fixture)\n";
        let last = Arc::new(AtomicU8::new(0));
        route_hints(&hints[..], last.clone());
        assert_eq!(last.load(Ordering::Relaxed), 2);
        assert_eq!(
            hints.split(|b| *b == b'\n').filter_map(selected_route).next_back(),
            Some("relay")
        );
    }

    #[test]
    fn consumes_one_framed_reply_and_rejects_ambiguous_lengths() {
        let wire = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ntrueHTTP/1.0 204 OK\r\nContent-Length: 0\r\n\r\n";
        let mut input = Cursor::new(wire);
        let (code, body, close) = exchange(&mut Vec::new(), &mut input, &[]).unwrap();
        assert_eq!((code, body.get(), close), (200, "true", false));
        let (code, body, close) = exchange(&mut Vec::new(), &mut input, &[]).unwrap();
        assert_eq!((code, body.get(), close), (204, "{}", true));
        for raw in [
            &b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nContent-Length: 0\r\n\r\n"[..],
            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 9000000\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n1",
        ] {
            assert!(exchange(&mut Vec::new(), &mut Cursor::new(raw), &[]).is_err());
        }
    }
}
