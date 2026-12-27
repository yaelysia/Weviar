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
pub(crate) const WINDOWS_PROBE_FORWARD: &str = "node.management.windows-probe.v1";
pub(crate) const WINDOWS_MANAGEMENT_FORWARD: &str = "node.management.windows-forward.v1";
pub(crate) const FORWARD_MAGIC: &[u8; 4] = b"WVP1";
pub(crate) const FORWARD_TOKEN_BYTES: usize = 32;

pub(crate) struct WindowsForward {
    pub(crate) port: u16,
    token: [u8; FORWARD_TOKEN_BYTES],
}

impl WindowsForward {
    pub(crate) fn parse(bytes: &[u8]) -> io::Result<Self> {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        if bytes.len() > 1024 {
            return Err(invalid());
        }
        let value: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        let port = value["port"].as_u64()
            .and_then(|n| u16::try_from(n).ok()).filter(|n| *n != 0).ok_or_else(invalid)?;
        let encoded = value["token"].as_str().filter(|s| s.len() == 43).ok_or_else(invalid)?;
        let token = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| invalid())?
            .try_into().map_err(|_| invalid())?;
        Ok(Self { port, token })
    }
}

// Prove possession in both directions before sending any management bytes.
// A stale private locator must not let a different process on the old port
// impersonate the node. The credential itself never travels over the socket.
pub(crate) fn forward_proof(token: &[u8; FORWARD_TOKEN_BYTES], role: u8,
    client: &[u8; 32], server: &[u8; 32]) -> [u8; 32] {
    let mut transcript = [0; 69];
    transcript[..4].copy_from_slice(FORWARD_MAGIC);
    transcript[4] = role;
    transcript[5..37].copy_from_slice(client);
    transcript[37..].copy_from_slice(server);
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, token);
    ring::hmac::sign(&key, &transcript).as_ref().try_into().unwrap()
}

pub(crate) fn verify_forward_proof(token: &[u8; FORWARD_TOKEN_BYTES], role: u8,
    client: &[u8; 32], server: &[u8; 32], proof: &[u8; 32]) -> bool {
    use subtle::ConstantTimeEq;
    bool::from(forward_proof(token, role, client, server).ct_eq(proof))
}

fn forward_handshake(input: &mut impl Write, output: &mut impl Read,
    token: &[u8; FORWARD_TOKEN_BYTES]) -> io::Result<()> {
    let mut client = [0; 32];
    getrandom::getrandom(&mut client).map_err(|e| io::Error::other(e.to_string()))?;
    input.write_all(FORWARD_MAGIC)?;
    input.write_all(&client)?;
    input.flush()?;
    let mut server = [0; 32];
    let mut proof = [0; 32];
    output.read_exact(&mut server)?;
    output.read_exact(&mut proof)?;
    if !verify_forward_proof(token, b'S', &client, &server, &proof) {
        return Err(invalid());
    }
    input.write_all(&forward_proof(token, b'C', &client, &server))?;
    input.flush()?;
    let mut ack = [0; 4];
    output.read_exact(&mut ack)?;
    if &ack != FORWARD_MAGIC {
        return Err(invalid());
    }
    Ok(())
}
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

/// Start the account's installed helper on a Windows SSH host. An encoded
/// PowerShell command here would look like malware to security software on both
/// ends, and it takes longer to start. The wrapper works with cmd.exe and
/// PowerShell as the default SSH shell, for any profile directory: PowerShell
/// drops quotes around a path without spaces, so the program is started from
/// its own directory. The operation must not need quoting.
pub(crate) fn windows_helper_command(operation: &str) -> String {
    debug_assert!(operation.bytes().all(|c| c.is_ascii_alphanumeric() || b" -+/=".contains(&c)));
    include_str!("peer_control/helper.cmd").trim().replace("__OPERATION__", operation)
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
pub struct Reply(pub u16, pub Box<RawValue>, pub &'static str, #[serde(skip)] pub Timing);

// Keep the three-field FFI wire response unchanged. SSH authentication can
// continue after spawn, so transport setup is never reported as network RTT.
#[derive(Debug, Default, Serialize)]
pub struct Timing {
    queue_us: u64,
    setup_us: u64,
    exchange_us: u64,
    pub reused: bool,
    fallback: bool,
}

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
        "Weviar native path proxy" => return Some("proxy"),
        "Weviar native path public_proxy" => return Some("public_proxy"),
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

fn route_name(route: &AtomicU8) -> &'static str {
    match route.load(Ordering::Relaxed) {
        1 => "direct",
        2 => "relay",
        3 => "member_relay",
        4 => "proxy",
        5 => "public_proxy",
        _ => "",
    }
}

pub(crate) fn reported_route(log: &[u8]) -> &'static str {
    let route = AtomicU8::new(0);
    route_hints(log, &route);
    route_name(&route)
}

fn route_hints(stderr: impl Read, route: &AtomicU8) {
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
            Some("proxy") if route.load(Ordering::Relaxed) != 3 => route.store(4, Ordering::Relaxed),
            Some("public_proxy") if route.load(Ordering::Relaxed) != 3 => route.store(5, Ordering::Relaxed),
            Some("direct") if route.load(Ordering::Relaxed) != 3 => route.store(1, Ordering::Relaxed),
            Some("relay") if route.load(Ordering::Relaxed) != 3 => route.store(2, Ordering::Relaxed),
            _ => {}
        }
    }
}

struct Work {
    bytes: Arc<[u8]>,
    done: mpsc::Sender<Result<(u16, Box<RawValue>, bool), Error>>,
}

struct Transport {
    port: u16,
    windows_forward: bool,
    child: GroupChild,
    requests: mpsc::Sender<Work>,
    cancel: pipe::Cancellation,
    route: Arc<AtomicU8>,
    workers: Vec<JoinHandle<()>>,
}

impl Transport {
    fn start(argv: &[String], port: u16, forward: Option<WindowsForward>) -> io::Result<Self> {
        if argv.len() < 3 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing SSH command",
            ));
        }
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..argv.len() - 2]);
        cmd.args(["-o", "StrictHostKeyChecking=yes"]);
        if let Some(info) = &forward {
            cmd.args(["-T", "-W", &format!("127.0.0.1:{}", info.port), "peer"]);
        } else {
            cmd.args(["-T", "peer", &unix_relay_command(port)]);
        }
        cmd.env("RUST_LOG", PIGEONS_ROUTE_LOG)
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
            port,
            windows_forward: forward.is_some(),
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
                let mut handshake = forward.map(|info| info.token);
                while let Ok(work) = rx.recv() {
                    // A rejected forward handshake is known to precede every
                    // management byte. Once exchange starts, never replay a POST.
                    let result = (|| {
                        if let Some(token) = handshake.take() {
                            forward_handshake(&mut input, &mut output, &token).map_err(Error::Start)?;
                        }
                        exchange(&mut input, &mut output, &work.bytes)
                            .map_err(|_| Error::Disconnected)
                    })();
                    let finished = !matches!(result, Ok((_, _, false)));
                    if work.done.send(result).is_err() || finished {
                        break;
                    }
                }
            })?;
        transport.workers.push(io_thread);
        let stderr_thread = thread::Builder::new()
            .name("peer-control-route".into())
            .spawn(move || route_hints(stderr, &route))?;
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
    change_route: bool,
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
                change_route: false,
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
        let previous = if std::mem::take(&mut state.change_route) { state.transport.take() } else { None };
        self.0.ready.notify_all();
        drop(state);
        drop(previous);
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
        self.request_with(|_| command().map(|argv| (argv, None)),
            port, route, payload, timeout, false)
    }

    pub(crate) fn request_forward<F>(&self, command:F, port:u16, route:&str,
        payload:Option<&[u8]>, timeout:Duration) -> Result<Reply,Error>
    where F: Fn(Duration) -> io::Result<(Vec<String>, WindowsForward)> {
        self.request_with(|remaining|command(remaining).map(|(argv,info)|(argv,Some(info))),
            port,route,payload,timeout,true)
    }

    pub(crate) fn request_windows<F, G>(&self, command: Option<F>, port: u16,
        payload: &[u8], timeout: Duration, fallback: G) -> Result<Reply, Error>
    where
        F: Fn(Duration) -> io::Result<(Vec<String>, WindowsForward)>,
        G: FnOnce(Duration) -> Result<Reply, Error>,
    {
        validate_payload(Some(payload)).map_err(Error::Start)?;
        let start = Instant::now();
        let _active = self.acquire(timeout)?;
        let queued = start.elapsed();
        if let Some(command) = command {
            match self.request_active(
                |remaining| command(remaining).map(|(argv, info)| (argv, Some(info))),
                port, "/api/node-manage", Some(payload), start, timeout, true,
            ) {
                // Only failure known to precede application bytes allows the
                // old route. The management lane remains occupied throughout.
                Err(Error::Start(_)) => {},
                result => return result,
            }
        }
        let old = {
            let mut state = lock(&self.state);
            if state.closed { return Err(Error::Closed); }
            state.transport.take()
        };
        drop(old);
        let remaining = timeout.checked_sub(start.elapsed()).filter(|d| !d.is_zero())
            .ok_or(Error::Timeout)?;
        let setup = start.elapsed();
        let result = fallback(remaining).map(|mut reply| {
            reply.3 = Timing {
                queue_us: queued.as_micros() as u64,
                setup_us: setup.saturating_sub(queued).as_micros() as u64,
                exchange_us: start.elapsed().saturating_sub(setup).as_micros() as u64,
                reused:false, fallback:true,
            };
            reply
        });
        if lock(&self.state).closed { return Err(Error::Closed); }
        result
    }

    fn request_with<F>(&self, command: F, port: u16, route: &str,
        payload: Option<&[u8]>, timeout: Duration, windows_forward: bool) -> Result<Reply, Error>
    where
        F: Fn(Duration) -> io::Result<(Vec<String>, Option<WindowsForward>)>,
    {
        if !ROUTES.contains(&route) {
            return Err(Error::Route);
        }
        validate_payload(payload).map_err(Error::Start)?;
        let start = Instant::now();
        let _active = self.acquire(timeout)?;
        self.request_active(command, port, route, payload, start, timeout, windows_forward)
    }

    /// Connected, or about to be.
    pub(crate) fn is_open(&self) -> bool {
        let state = lock(&self.state);
        state.busy || state.transport.is_some()
    }

    pub(crate) fn is_closed(&self) -> bool {
        lock(&self.state).closed
    }

    fn acquire(&self, timeout: Duration) -> Result<Active<'_>, Error> {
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
        Ok(Active(self))
    }

    fn request_active<F>(&self, command: F, port: u16, route: &str,
        payload: Option<&[u8]>, start: Instant, timeout: Duration, windows_forward: bool)
        -> Result<Reply, Error>
    where
        F: Fn(Duration) -> io::Result<(Vec<String>, Option<WindowsForward>)>,
    {
        let queued = start.elapsed();
        let retry_read = payload.is_none() && lock(&self.state).transport.is_some();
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
                Some(t) => t.port != port || t.windows_forward != windows_forward
                    || !matches!(t.child.inner().try_wait(), Ok(None)),
                None => true,
            };
            if needs_start {
                let old = state.transport.take();
                drop(state);
                drop(old);
                let (argv, forward) = command(timeout.saturating_sub(start.elapsed()))
                    .map_err(Error::Start)?;
                if start.elapsed() >= timeout {
                    return Err(Error::Timeout);
                }
                state = lock(&self.state);
                if state.closed {
                    return Err(Error::Closed);
                }
                state.transport = Some(
                    Transport::start(&argv, port, forward)
                        .map_err(Error::Start)?,
                );
            }
            let setup = start.elapsed();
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
                let selected = route_name(&route_hint);
                return Ok(Reply(code, value, selected, Timing {
                    queue_us: queued.as_micros() as u64,
                    setup_us: setup.saturating_sub(queued).as_micros() as u64,
                    exchange_us: start.elapsed().saturating_sub(setup).as_micros() as u64,
                    reused:!needs_start, fallback:false,
                }));
            }
            let old = state.transport.take();
            drop(state);
            drop(old);
            if matches!(response, Err(mpsc::RecvTimeoutError::Timeout)) {
                return Err(Error::Timeout);
            }
            if let Ok(Err(Error::Start(error))) = response {
                return Err(Error::Start(error));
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

    // A route change must not abort an in-flight write. Keep the channel
    // registered for revocation, but retire its SSH transport before reuse.
    pub(crate) fn change_route(&self, endpoint: &str) {
        let mut idle = Vec::new();
        for ((key, _), channel) in &lock(&self.0).channels {
            if key.0 != endpoint { continue; }
            let mut state = lock(&channel.state);
            if state.busy { state.change_route = true; }
            else { idle.extend(state.transport.take()); }
        }
        drop(idle);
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
    fn forward_descriptor_and_handshake_are_strict_and_bounded() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let token = [42; FORWARD_TOKEN_BYTES];
        let encoded = URL_SAFE_NO_PAD.encode(token);
        let bytes = serde_json::to_vec(&serde_json::json!({"port":12345,"token":encoded})).unwrap();
        let info = WindowsForward::parse(&bytes).unwrap();
        assert_eq!(info.port, 12345);
        assert_eq!(info.token, token);
        for invalid in [
            serde_json::json!({"port":0,"token":encoded}),
            serde_json::json!({"port":65536,"token":encoded}),
            serde_json::json!({"port":12345,"token":"short"}),
            serde_json::json!({"port":12345,"token":format!("{}!", "a".repeat(42))}),
        ] {
            assert!(WindowsForward::parse(&serde_json::to_vec(&invalid).unwrap()).is_err());
        }
        assert!(WindowsForward::parse(&[b' '; 1025]).is_err());
        let (client, server) = ([1; 32], [2; 32]);
        let proof = forward_proof(&token, b'S', &client, &server);
        assert!(verify_forward_proof(&token, b'S', &client, &server, &proof));
        assert!(!verify_forward_proof(&token, b'C', &client, &server, &proof));
        assert!(!verify_forward_proof(&token, b'S', &[3; 32], &server, &proof));
        assert!(!verify_forward_proof(&[41; 32], b'S', &client, &server, &proof));
        for reply in [&[0u8; 3][..], &[0u8; 64][..]] {
            let mut wire = Vec::new();
            assert!(forward_handshake(&mut wire, &mut &reply[..], &token).is_err());
            assert_eq!(wire.len(), 36); // no client proof or management bytes
        }
    }

    #[cfg(unix)]
    #[test]
    fn windows_forward_reuses_transport_and_does_not_replay_a_post() {
        use std::cell::Cell;
        let temp = tempfile::tempdir().unwrap();
        let script = temp.path().join("ssh.py");
        std::fs::write(&script, r#"
import sys, hmac
assert sys.argv[1:] == ["-o", "StrictHostKeyChecking=yes", "-T", "-W", "127.0.0.1:12345", "peer"]
source, target = sys.stdin.buffer, sys.stdout.buffer
assert source.read(4) == b"WVP1"
client, server = source.read(32), bytes([17])*32
def proof(role):
    return hmac.digest(bytes([42])*32, b"WVP1" + role + client + server, "sha256")
target.write(server + proof(b"S"))
target.flush()
assert hmac.compare_digest(source.read(32), proof(b"C"))
target.write(b"WVP1")
target.flush()
while True:
    first = source.readline()
    if not first:
        break
    assert first == b"POST /api/node-manage HTTP/1.1\r\n"
    headers = {}
    while True:
        line = source.readline()
        if line == b"\r\n":
            break
        if not line:
            raise SystemExit(1)
        key, value = line.split(b":", 1)
        headers[key.lower()] = value.strip()
    body = source.read(int(headers[b"content-length"]))
    if body == b'"lost"':
        # Application bytes reached the target, but the reply was lost.
        raise SystemExit(0)
    target.write(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
    target.flush()
"#).unwrap();
        let channel = Channel::default();
        let starts = Cell::new(0);
        let command = |_| {
            starts.set(starts.get() + 1);
            Ok((vec!["python3".into(), script.to_string_lossy().into_owned(),
                "-tt".into(), "peer".into()], WindowsForward { port: 12345,
                token: [42; FORWARD_TOKEN_BYTES] }))
        };
        for index in 0..2 {
            let reply = channel.request_windows(Some(&command), 18769,
                b"{}", Duration::from_secs(5), |_| panic!("unexpected fallback")).unwrap();
            assert_eq!(serde_json::to_value(&reply).unwrap().as_array().unwrap().len(),3);
            let Reply(code, value, _, timing) = reply;
            assert_eq!(timing.reused, index > 0);
            assert_eq!((code, value.get()), (200, "{}"));
        }
        assert_eq!(starts.get(), 1);
        assert!(matches!(channel.request_windows(Some(&command), 18769, b"\"lost\"",
            Duration::from_secs(5), |_| panic!("uncertain write replayed")), Err(Error::Disconnected)));
        assert_eq!(starts.get(), 1, "uncertain write must not start a new connection");
        channel.request_windows(Some(&command), 18769, b"{}", Duration::from_secs(5),
            |_| panic!("unexpected fallback")).unwrap();
        assert_eq!(starts.get(), 2);
    }

    #[test]
    fn windows_compatibility_fallback_holds_management_lane() {
        let channel = Channel::default();
        let command = |_| -> io::Result<(Vec<String>, WindowsForward)> {
            Err(io::Error::other("forward unavailable"))
        };
        let result = channel.request_windows(Some(command), 18769, b"{}", Duration::from_secs(1), |_| {
            assert!(matches!(channel.acquire(Duration::from_millis(1)), Err(Error::Busy)));
            Ok(Reply(200, serde_json::value::to_raw_value(&()).unwrap(), "", Timing::default()))
        });
        assert!(matches!(result, Ok(Reply(200, _, _, _))));
        assert!(!lock(&channel.state).busy);
        let pool = Pool::default();
        let key = ("peer".into(), "user".into(), "generation".into());
        let channel = pool.channel(key).unwrap();
        let result = channel.request_windows(
            None::<fn(Duration) -> io::Result<(Vec<String>, WindowsForward)>>,
            18769, b"{}", Duration::from_secs(1), |_| {
                pool.forget(Some("peer"));
                Ok(Reply(200, serde_json::value::to_raw_value(&()).unwrap(), "", Timing::default()))
            });
        assert!(matches!(result, Err(Error::Closed)));
    }

    #[test]
    fn switching_one_route_drains_only_that_peers_active_requests() {
        let pool = Pool::default();
        let open = |id:&str| pool.channel((id.into(), "user".into(), "gen".into())).unwrap();
        let first = open("a");
        let other = open("b");
        let active = first.acquire(Duration::from_secs(1)).unwrap();
        let _second = other.acquire(Duration::from_secs(1)).unwrap();
        pool.change_route("a");
        assert!(lock(&first.state).change_route);
        assert!(!lock(&other.state).change_route);
        assert!(!first.is_closed());
        drop(active);
        assert!(!lock(&first.state).change_route);
        assert!(Arc::ptr_eq(&open("b"), &other));
    }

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
        assert_eq!(reported_route(hints), "relay");
        assert_eq!(reported_route(b"Weviar native path proxy\n"), "proxy");
        let forwarded = format!("Weviar member relay {}\nWeviar native path direct\n", "a".repeat(64));
        assert_eq!(reported_route(forwarded.as_bytes()), "member_relay");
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
