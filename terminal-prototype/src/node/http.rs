//! Bound loopback HTTP/1 service. Requests retain their accepted socket's
//! endpoints for account verification; only the explicit control routes may
//! hold a pooled HTTP connection.
use super::{events::Events, manage, service::Node, write_json};
use crate::{capabilities, peer_control, system};
use anyhow::{anyhow, Result};
use bytes::Bytes;
use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::http::request::Parts;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, Version};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Value};
use std::convert::Infallible;
use std::fs;
use std::future::Future;
use std::io::{self, IoSlice};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout, Sleep};

type Body = UnsyncBoxBody<Bytes, Infallible>;
type Reply = Response<Body>;
const SMALL: usize = 8192;
const LARGE: usize = peer_control::MANAGEMENT_BODY_LIMIT;
const CSP:&str="default-src 'self'; frame-ancestors 'none'; base-uri 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:";

struct Server {
    node: Arc<Node>,
    host: String,
    origin: String,
    web: PathBuf,
    events: Arc<Events>,
    controls: Arc<Semaphore>,
}
struct Connection {
    source: Source,
    control: Mutex<Option<OwnedSemaphorePermit>>,
    #[cfg(windows)]
    framed: Arc<AtomicBool>,
}
#[derive(Clone, Copy)]
enum Source {
    Tcp { remote: SocketAddrV4, local: SocketAddrV4 },
    #[cfg(windows)]
    OwnerPipe,
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}
fn token(given: Option<&str>, expected: &str) -> bool {
    given.is_some_and(|v| v.is_ascii() && bool::from(v.as_bytes().ct_eq(expected.as_bytes())))
}
fn media(headers: &HeaderMap) -> bool {
    header(headers, "content-type").is_some_and(|s| {
        s.split(';')
            .next()
            .is_some_and(|t| t.trim().eq_ignore_ascii_case("application/json"))
    })
}
fn blob(status: u16, kind: &str, bytes: impl Into<Bytes>) -> Reply {
    let bytes = bytes.into();
    Response::builder()
        .status(status)
        .header("Content-Type", format!("{kind}; charset=utf-8"))
        .header("Content-Length", bytes.len())
        .header("Cache-Control", "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header("Content-Security-Policy", CSP)
        .body(Full::new(bytes).boxed_unsync())
        .unwrap()
}
fn reply(status: u16, value: Value) -> Reply {
    blob(status, "application/json", value.to_string())
}
fn reject(status: u16, text: impl ToString) -> Reply {
    reply(status, json!({"error":text.to_string()}))
}
async fn blocking(f: impl FnOnce() -> Result<Value> + Send + 'static) -> Reply {
    match tokio::task::spawn_blocking(f).await {
        Ok(Ok(v)) => reply(200, v),
        Ok(Err(e)) => reject(400, e),
        Err(_) => reject(500, "节点请求处理失败。"),
    }
}
async fn owned(c: &Connection) -> bool {
    match c.source {
        Source::Tcp { remote, local } => tokio::task::spawn_blocking(move || system::socket_owner(remote, local))
            .await
            .unwrap_or(false),
        #[cfg(windows)]
        Source::OwnerPipe => true,
    }
}

async fn json_body(parts: &Parts, body: Incoming, limit: usize) -> Result<Value> {
    let len = header(&parts.headers, "content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|n| (1..=limit).contains(n))
        .ok_or_else(|| anyhow!("请求长度无效。"))?;
    let body = timeout(Duration::from_secs(10), Limited::new(body, limit).collect())
        .await
        .map_err(|_| anyhow!("读取请求超时。"))?
        .map_err(|_| anyhow!("读取请求失败。"))?
        .to_bytes();
    if body.len() != len {
        return Err(anyhow!("请求长度无效。"));
    }
    Ok(serde_json::from_slice(&body)?)
}

fn asset(path: &str) -> Option<(&'static str, &'static str)> {
    Some(match path {
        "/" => ("nodes.html", "text/html"),
        "/wevia-ui.css" => ("wevia-ui.css", "text/css"),
        "/nodes.css" => ("nodes.css", "text/css"),
        "/projects.js" => ("projects.js", "application/javascript"),
        "/console-ui.js" => ("console-ui.js", "application/javascript"),
        "/projects.css" => ("projects.css", "text/css"),
        "/nodes.js" => ("nodes.js", "application/javascript"),
        "/android-control.js" => ("android-control.js", "application/javascript"),
        "/storage.css" => ("storage.css", "text/css"),
        "/resources.css" => ("resources.css", "text/css"),
        "/storage.js" => ("storage.js", "application/javascript"),
        "/messages.js" => ("messages.js", "application/javascript"),
        "/agents.js" => ("agents.js", "application/javascript"),
        "/streaming-markdown.js" => ("streaming-markdown.js", "application/javascript"),
        "/ai-runtime.js" => ("ai-runtime.js", "application/javascript"),
        "/ai-runtime.css" => ("ai-runtime.css", "text/css"),
        "/agent-tools.js" => ("agent-tools.js", "application/javascript"),
        "/vendor/markdown-it.min.js" => ("vendor/markdown-it.min.js", "application/javascript"),
        "/agents.css" => ("agents.css", "text/css"),
        "/messages.css" => ("messages.css", "text/css"),
        "/management.js" => ("management.js", "application/javascript"),
        _ => return None,
    })
}

async fn get(server: &Server, c: &Connection, req: &Parts, path: &str) -> Reply {
    let h = &req.headers;
    if header(h, "host") != Some(&server.host) {
        return reject(403, "仅允许从回环地址访问");
    }
    let trial = server.node.trial.load(Ordering::Acquire);
    if path == "/api/node-health" {
        let node = server.node.clone();
        return blocking(move || Ok(node.health())).await;
    }
    if trial {
        return reject(503, "新版正在验证，请稍后重试。");
    }
    if let Some((name, kind)) = asset(path) {
        let file = server.web.join(name);
        return match tokio::task::spawn_blocking(move || fs::read(file)).await {
            Ok(Ok(b)) => blob(200, kind, b),
            _ => reject(500, "无法读取节点界面文件。"),
        };
    }
    let node = server.node.clone();
    match path {
        "/favicon.ico" => blob(204, "image/x-icon", Bytes::new()),
        "/mcp" => reject(405, "Use JSON-RPC POST"),
        "/api/node-info" => blocking(move || node.info()).await,
        "/api/nodes" => {
            if !token(header(h, "x-workbench-node"), &node.csrf) && !owned(c).await {
                return reject(403, "无法确认面板连接属于节点运行账户。");
            }
            blocking(move || {
                let mut p = node.panel()?;
                p["local_resources"] = node.resources(false);
                Ok(p)
            })
            .await
        }
        "/api/nodes-events" => {
            if !(h.get("origin").is_none() || header(h, "origin") == Some(&server.origin))
                || !owned(c).await
            {
                return reject(403, "无法确认面板连接属于节点运行账户。");
            }
            if let Some(body) = server.events.subscribe() {
                Response::builder()
                    .status(200)
                    .header("Content-Type", "text/event-stream; charset=utf-8")
                    .header("Cache-Control", "no-store")
                    .header("X-Content-Type-Options", "nosniff")
                    .body(body.boxed_unsync())
                    .unwrap()
            } else {
                reject(503, "面板订阅繁忙。")
            }
        }
        _ => reject(404, "入口不存在。"),
    }
}

async fn post(server: &Server, c: &Connection, parts: Parts, body: Incoming, path: &str) -> Reply {
    if server.node.trial.load(Ordering::Acquire) {
        return reject(503, "新版正在验证，请稍后重试。");
    }
    let h = &parts.headers;
    if header(h, "host") != Some(&server.host) {
        return reject(403, "请求来源无效。");
    }
    let node = server.node.clone();
    let mcp = path == "/mcp" || path.starts_with("/mcp/");
    let limit = match path {
        "/api/node-manage" => {
            if h.contains_key("origin") || header(h, "x-wevia-management") != Some("1") || !media(h)
            {
                return reject(403, "请求来源无效。");
            }
            if !owned(c).await {
                return reject(403, "无法确认管理连接属于目标节点运行账户。");
            }
            // Authenticated management carries the original MCP watch arguments.
            LARGE
        }
        "/api/directory" => {
            if h.contains_key("origin") || !media(h) {
                return reject(403, "请求来源无效。");
            }
            LARGE
        }
        _ if mcp => {
            if h.contains_key("origin") && header(h, "origin") != Some(&server.origin) {
                return reject(403, "请求来源无效。");
            }
            // Bare MCP is an account-local service. Bound session URLs
            // instead validate the credential issued for the native session.
            if path == "/mcp" && !owned(c).await {
                return reject(403, "无法确认 MCP 连接属于节点运行账户。");
            }
            LARGE
        }
        _ => {
            if header(h, "origin") != Some(&server.origin)
                || !token(header(h, "x-workbench-node"), &node.csrf)
            {
                return reject(403, "请求来源无效。");
            }
            if path != "/api/nodes" {
                return reject(404, "入口不存在。");
            }
            // Android text input is bounded by the native 64 KiB request limit.
            // Other browser actions retain SMALL after the action is decoded.
            if header(h,"x-weviar-attachments")==Some("1") { LARGE } else { weviar_core::rpc::MAX_REQUEST_BYTES }
        }
    };
    if !media(h) {
        return reject(400, "请求格式无效。");
    }
    let bearer = header(h, "authorization").unwrap_or("").to_string();
    let data = match json_body(&parts, body, limit).await {
        Ok(v) => v,
        Err(e) => return reject(400, e),
    };
    if path == "/api/nodes" && data["action"] == "weviar-ai" && !owned(c).await {
        return reject(403, "请使用运行节点的本机账户访问中控 AI。");
    }
    if path == "/api/nodes" && matches!(data["action"].as_str(), Some("route-settings" | "route-probe")) && !owned(c).await {
        return reject(403, "请使用运行织域的本机账户管理线路。");
    }
    let max_body=match (data["action"].as_str(),data["id"].as_str()) {
        (Some("agent-claude"),Some("agent.claude.attach")) | (Some("agent-codex"),Some("agent.codex.submit")) => LARGE,
        (Some("weviar-ai"),_) if matches!(data["op"].as_str(),Some("start"|"append"|"correct"))
            && data["inline_images"].is_array() => 1600 * 1024,
        (Some("android-control"|"messages-send"|"agent-claude"|"weviar-ai"),_) => weviar_core::rpc::MAX_REQUEST_BYTES,
        _=> SMALL,
    };
    if path == "/api/nodes" && header(h, "content-length").and_then(|v| v.parse::<usize>().ok()).unwrap_or(0) > max_body {
        return reject(400, "请求长度无效。");
    }
    if mcp {
        if !data.is_object() || data["jsonrpc"] != "2.0" {
            return reject(400, "仅接受 JSON-RPC 对象。");
        }
        let route = path.strip_prefix("/mcp/").map(str::to_owned);
        let wake = capabilities::mutates(&data);
        return match tokio::task::spawn_blocking(move || {
            let mut host = node.as_ref();
            if let Some(route) = route {
                capabilities::session_rpc(&mut host, &route, &bearer, &data, &node.version)
            } else {
                Ok(capabilities::rpc(&mut host, &data, &node.version))
            }
        })
        .await
        {
            Ok(Ok(Some(v))) => {
                if wake && v.get("error").is_none() && v["result"]["isError"] != true {
                    server.events.wake();
                }
                reply(200, v)
            },
            Ok(Ok(None)) => blob(202, "application/json", Bytes::new()),
            Ok(Err(capabilities::Failure::Unauthorized)) => reject(401, "原生会话凭证无效"),
            Ok(Err(capabilities::Failure::Http(code, msg))) => {
                reject(code, format!("HTTP Error {code}: {msg}"))
            }
            Ok(Err(capabilities::Failure::Invalid(msg))) => reject(400, msg),
            Err(_) => reject(500, "节点能力请求失败。"),
        };
    }
    if path == "/api/directory" {
        return blocking(move || node.directory_post(&data)).await;
    }
    if !data.is_object() {
        return reject(400, "请求格式无效。");
    }
    let github_read = data["operation"] == "github-owner"
        && matches!(data["params"]["operation"].as_str(), Some("receiver_status" | "list" | "get" | "events"));
    let cloud_read=data["operation"]=="cloud-route"
        && matches!(data["params"]["request"]["action"].as_str(),Some("storage-browse"|"storage-file-info"|"storage-file-read"|"storage-cloud-capacity"));
    let wake = if path == "/api/node-manage" {
        !github_read && !cloud_read && !matches!(
            data["operation"].as_str(),
            Some(
                "status"
                    | "environment"
                    | "external-tools-list"
                    | "process-list"
                    | "cloud-capacity"
                    | "cloud-catalog"
                    | "wsl-read"
                    | "update-provider-status"
                    | "update-provider-catalog"
                    | "update-stage-status"
                    | "agent-info"
                    | "transfer-list"
                    | "transfer-get"
                    | "transfer-results"
                    | "task-management-list"
                    | "codex-task-list"
                    | "codex-history"
                    | "codex-sessions"
                    | "codex-models"
                    | "codex-limits"
                    | "codex-task-get"
                    | "codex-task-progress"
                    | "agent-workspace"
                    | "project-agent-sessions"
                    | "task-management-get"
                    | "task-management-log"
                    | "logs"
                    | "transfer-log"
            )
        )
    } else {
        !matches!(
            data["action"].as_str(),
            Some(
                "project-list"
                    | "storage-browse"
                    | "storage-status"
                    | "storage-results"
                    | "storage-sources"
                    | "storage-cloud-summary"
                    | "storage-cloud-capacity"
                    | "messages-list"
                    | "messages-receipt"
                    | "update-catalog"
                    | "update-distribution-status"
            )
        )
    };
    let wake = wake && !(data["action"] == "android-control"
        && matches!(data["id"].as_str(), Some("android.control.status" | "android.screen.inspect" | "android.input.receipt")));
    let wake = wake && !(data["action"] == "node-manage" && data["operation"] == "external-tools-list");
    let target = path == "/api/node-manage";
    let wake = wake && !(data["action"] == "agent-codex" && matches!(data["id"].as_str(),
        Some("agent.codex.sessions" | "agent.codex.history" | "agent.codex.models" | "agent.codex.limits")));
    let wake = wake && !(data["action"] == "agent-claude" && matches!(data["id"].as_str(),
        Some("agent.claude.projects" | "agent.claude.sessions" | "agent.claude.messages" | "agent.claude.state" |
            "agent.claude.live" | "agent.claude.options" | "agent.claude.limits" | "agent.claude.tool" | "agent.claude.extensions")));
    let wake = wake && data["action"] != "weviar-ai";
    let wake = wake && !(data["action"] == "route-settings" && data["save"] != true);
    let wake = wake && data["action"] != "route-probe";
    let res = blocking(move || {
        if !target && data["action"] == "weviar-ai" {
            node.ai_request(&data)
        } else if target {
            manage::target_request(node.as_ref(), &data)
        } else {
            node.operate(&data)
        }
    })
    .await;
    if wake && res.status().is_success() {
        server.events.wake();
    }
    res
}

async fn handle(
    server: Arc<Server>,
    connection: Arc<Connection>,
    req: Request<Incoming>,
) -> Result<Reply, Infallible> {
    let (parts, body) = req.into_parts();
    let path = parts.uri.to_string();
    #[cfg(windows)]
    let http11 = parts.version == Version::HTTP_11;
    let control = parts.version == Version::HTTP_11
        && peer_control::ROUTES.contains(&path.as_str())
        && header(&parts.headers, "x-wevia-control") == Some("1")
        && !parts.headers.contains_key("origin")
        && header(&parts.headers, "host") == Some(&server.host)
        && !server.node.trial.load(Ordering::Acquire);
    #[cfg(windows)]
    if matches!(connection.source, Source::OwnerPipe)
        && (parts.method != Method::POST || path != "/api/node-manage")
        && !(control && ((parts.method == Method::GET && path == "/api/node-info")
            || (parts.method == Method::POST && path == "/api/directory")))
    {
        let mut res = reject(403, "此连接只接受节点管理请求。");
        res.headers_mut().insert("connection", "close".parse().unwrap());
        return Ok(res);
    }
    let mut res = match parts.method {
        Method::GET => get(&server, &connection, &parts, &path).await,
        Method::POST => post(&server, &connection, parts, body, &path).await,
        _ => reject(501, "Unsupported method"),
    };
    let alive = if control && res.status().as_u16() < 400 {
        let mut held = connection.control.lock().unwrap_or_else(|e| e.into_inner());
        if held.is_none() {
            *held = server.controls.clone().try_acquire_owned().ok();
        }
        held.is_some()
    } else {
        false
    };
    #[cfg(windows)]
    connection.framed.store(
        http11 || hyper::body::Body::size_hint(res.body()).exact().is_some(),
        Ordering::Release,
    );
    if !alive {
        res.headers_mut()
            .insert("connection", "close".parse().unwrap());
    }
    Ok(res)
}

// A backpressured socket must release its request/subscription slot. Idle SSE
// readers still receive the 12-second heartbeat, and control connections can
// wait 50 seconds for their next request without starting a write timeout.
struct Socket {
    inner: TcpStream,
    write_timer: Option<Pin<Box<Sleep>>>,
    #[cfg(windows)]
    framed: Arc<AtomicBool>,
    #[cfg(windows)]
    close_timer: Option<Pin<Box<Sleep>>>,
}
impl Socket {
    fn pending<T>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if result.is_ready() {
            self.write_timer = None;
            return result;
        }
        let timer = self
            .write_timer
            .get_or_insert_with(|| Box::pin(sleep(Duration::from_secs(10))));
        if timer.as_mut().poll(cx).is_ready() {
            Poll::Ready(Err(io::ErrorKind::TimedOut.into()))
        } else {
            Poll::Pending
        }
    }
}
impl AsyncRead for Socket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}
impl AsyncWrite for Socket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.pending(cx, r)
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.pending(cx, r)
    }
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let r = Pin::new(&mut self.inner).poll_flush(cx);
        self.pending(cx, r)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        #[cfg(windows)]
        if self.framed.load(Ordering::Acquire) {
            // Content-Length or chunk framing already tells the client that
            // its HTTP response is complete. Let it close first, so the
            // accepted port is not pinned in server-side TIME_WAIT. Clients
            // that wait for TCP EOF still get an orderly FIN after the grace.
            let mut byte = [0u8; 1];
            let mut input = ReadBuf::new(&mut byte);
            if Pin::new(&mut self.inner)
                .poll_read(cx, &mut input)
                .is_pending()
            {
                let timer = self
                    .close_timer
                    .get_or_insert_with(|| Box::pin(sleep(Duration::from_millis(500))));
                if timer.as_mut().poll(cx).is_pending() {
                    return Poll::Pending;
                }
            }
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn connection(
    socket: TcpStream,
    server: Arc<Server>,
    _slot: OwnedSemaphorePermit,
    stop: watch::Receiver<bool>,
) {
    let (Ok(SocketAddr::V4(remote)), Ok(SocketAddr::V4(local))) =
        (socket.peer_addr(), socket.local_addr())
    else {
        return;
    };
    #[cfg(windows)]
    let framed = Arc::new(AtomicBool::new(false));
    let cx = Arc::new(Connection {
        source: Source::Tcp { remote, local },
        control: Mutex::default(),
        #[cfg(windows)]
        framed: framed.clone(),
    });
    let socket = Socket {
        inner: socket,
        write_timer: None,
        #[cfg(windows)]
        framed,
        #[cfg(windows)]
        close_timer: None,
    };
    serve_connection(socket, server, cx, stop).await;
}

async fn serve_connection(
    socket: impl AsyncRead + AsyncWrite + Unpin,
    server: Arc<Server>,
    cx: Arc<Connection>,
    mut stop: watch::Receiver<bool>,
) {
    if *stop.borrow() {
        return;
    }
    let first = Arc::new(AtomicBool::new(false));
    let seen = first.clone();
    let service = service_fn(move |req| {
        seen.store(true, Ordering::Release);
        handle(server.clone(), cx.clone(), req)
    });
    let future = http1::Builder::new()
        .max_buf_size(peer_control::REQUEST_HEAD_LIMIT)
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(50))
        .serve_connection(TokioIo::new(socket), service);
    tokio::pin!(future);
    tokio::select! {
        _=&mut future=>return,
        _=sleep(Duration::from_secs(10))=>if !first.load(Ordering::Acquire){return;},
        _=stop.changed()=>{future.as_mut().graceful_shutdown();let _=future.await;return;},
    }
    tokio::select! {
        _=&mut future=>{},
        _=stop.changed()=>{future.as_mut().graceful_shutdown();let _=future.await;},
    }
}

#[cfg(windows)]
async fn pipe_connections(
    mut pipe: super::owner_pipe::Listener,
    server: Arc<Server>,
    slots: Arc<Semaphore>,
    mut stop: watch::Receiver<bool>,
) {
    let mut tasks = JoinSet::new();
    let mut forward = pipe.forward.take();
    let bridge_slots = Arc::new(Semaphore::new(12));
    let mut bridges = JoinSet::new();
    let result = loop {
        tokio::select! {
            accepted = async {
                match &forward {
                    Some(bridge) => bridge.listener.accept().await,
                    None => std::future::pending().await,
                }
            } => {
                match accepted {
                    Ok((socket, _)) => {
                        if let Ok(slot) = bridge_slots.clone().try_acquire_owned() {
                            let bridge = forward.as_ref().unwrap();
                            let (token, name) = (bridge.token, bridge.name.clone());
                            bridges.spawn(async move {
                                let _slot = slot;
                                let _ = super::owner_pipe::Forward::bridge(socket, token, name).await;
                            });
                        }
                    }
                    Err(_) => {
                        // Keep the v1/v2 pipe service working if forwarding
                        // becomes unavailable; the locator dies with its listener.
                        forward.take();
                        server.node.owner_pipe_version.store(pipe.version(), Ordering::Release);
                    }
                }
            }
            _ = bridges.join_next(), if !bridges.is_empty() => (),
            connected = pipe.connect() => {
                if let Err(ref e) = connected {
                    if e.raw_os_error() != Some(windows_sys::Win32::Foundation::ERROR_NO_DATA as i32) {
                        break connected;
                    }
                }
                let socket = match pipe.accept() { Ok(socket) => socket, Err(e) => break Err(e) };
                if connected.is_ok() {
                    if let Ok(slot) = slots.clone().try_acquire_owned() {
                        let cx = Arc::new(Connection {
                            source: Source::OwnerPipe,
                            control: Mutex::default(),
                            framed: Arc::new(AtomicBool::new(false)),
                        });
                        let server = server.clone();
                        let stop = stop.clone();
                        tasks.spawn(async move {
                            let _slot = slot;
                            serve_connection(socket, server, cx, stop).await;
                        });
                    }
                }
            }
            _ = stop.changed() => break Ok(()),
            _ = tasks.join_next(), if !tasks.is_empty() => (),
        }
    };
    server.node.owner_pipe_version.store(0, Ordering::Release);
    drop(forward);
    drop(pipe);
    if let Err(error) = result {
        eprintln!("Windows 节点管理管道已关闭：{error}");
    }
    let _ = timeout(Duration::from_secs(2), async {
        // Let the underlying pipe flush its accepted response (notably an
        // exit request) before dropping the TCP bridge.
        while tasks.join_next().await.is_some() {}
        while bridges.join_next().await.is_some() {}
    }).await;
}

async fn exit_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

async fn run(listener: &TcpListener, node: Arc<Node>, marker: &Path) -> Result<()> {
    #[cfg(unix)]
    let _owner_relay=super::owner_relay::Binding::publish(&node.app,node.port)?;
    let host = format!("127.0.0.1:{}", node.port);
    let web = if node.app.join("web").is_dir() {
        node.app.join("web")
    } else {
        node.app.clone()
    };
    let events = Events::start(node.clone());
    let server = Arc::new(Server {
        node: node.clone(),
        origin: format!("http://{host}"),
        host,
        web,
        events: events.clone(),
        controls: Arc::new(Semaphore::new(12)),
    });
    let slots = Arc::new(Semaphore::new(32));
    let (stop, _) = watch::channel(false);
    let mut tasks = JoinSet::new();
    #[cfg(windows)]
    match super::owner_pipe::Listener::bind(&node.app, node.port) {
        Ok(pipe) => {
            node.owner_pipe_version.store(pipe.version(), Ordering::Release);
            tasks.spawn(pipe_connections(pipe, server.clone(), slots.clone(), stop.subscribe()));
        }
        Err(error) => eprintln!("Windows 节点管理管道不可用：{error}"),
    }
    let background = node.clone();
    let mut end_tick = stop.subscribe();
    let tick = tokio::spawn(async move {
        let mut last = String::new();
        while !*end_tick.borrow() {
            let node = background.clone();
            let done = tokio::task::spawn_blocking(move || node.tick()).await;
            if let Ok(Err(e)) = done {
                let message = e.to_string();
                if message != last {
                    eprintln!("节点后台状态更新失败：{message}");
                    last = message;
                }
            } else {
                last.clear();
            }
            tokio::select! { _=sleep(Duration::from_millis(500))=>{},_=end_tick.changed()=>break }
        }
    });
    let signal = exit_signal();
    tokio::pin!(signal);
    let mut poll = tokio::time::interval(Duration::from_millis(200));
    let outcome = loop {
        tokio::select! {
            accepted=listener.accept()=>{
                let (socket,_)=match accepted{Ok(v)=>v,Err(e)=>break Err(e.into())};
                #[cfg(windows)]
                if let Err(error) = windows_socket::private(&socket) {
                    eprintln!("节点连接句柄不可用：{error}");
                    continue;
                }
                if let Ok(slot)=slots.clone().try_acquire_owned(){tasks.spawn(connection(socket,server.clone(),slot,stop.subscribe()));}
                else if let Ok(mut rejected)=socket.into_std(){let _=std::io::Write::write(&mut rejected,b"HTTP/1.0 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");}
            },
            _=poll.tick()=>if node.exit.load(Ordering::Acquire)||marker.exists(){break Ok(());},
            _=&mut signal=>break Ok(()),
            _=tasks.join_next(),if !tasks.is_empty()=>{},
        }
    };
    events.close();
    stop.send_replace(true);
    // Flush the accepted exit response and close SSE streams before shutdown.
    let _ = timeout(Duration::from_secs(3), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    let _ = tick.await;
    outcome
}

#[cfg(windows)]
pub(super) mod windows_socket {
    use super::*;
    use socket2::{Domain, Protocol, Socket, Type};
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::{
        Foundation::{SetHandleInformation, HANDLE_FLAG_INHERIT},
        Networking::WinSock::{
            setsockopt, WSAGetLastError, SOCKET_ERROR, SOL_SOCKET, SO_EXCLUSIVEADDRUSE,
        },
    };

    pub(in crate::node) fn private(socket: &impl AsRawSocket) -> io::Result<()> {
        if unsafe { SetHandleInformation(socket.as_raw_socket() as _, HANDLE_FLAG_INHERIT, 0) } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn occupants(port: u16) -> String {
        use windows_sys::Win32::NetworkManagement::IpHelper::{
            MIB_TCP_STATE_CLOSE_WAIT, MIB_TCP_STATE_ESTAB, MIB_TCP_STATE_LISTEN,
            MIB_TCP_STATE_TIME_WAIT,
        };
        let Some(rows) = crate::system::port_owners(port) else {
            return "无法读取 TCP 状态".into();
        };
        let states = rows
            .into_iter()
            .map(|(state, pid)| {
                let name = match state as i32 {
                    MIB_TCP_STATE_LISTEN => "LISTENING".into(),
                    MIB_TCP_STATE_TIME_WAIT => "TIME_WAIT".into(),
                    MIB_TCP_STATE_CLOSE_WAIT => "CLOSE_WAIT".into(),
                    MIB_TCP_STATE_ESTAB => "ESTABLISHED".into(),
                    n => format!("TCP({n})"),
                };
                format!("{name} PID {pid}")
            })
            .collect::<std::collections::BTreeSet<_>>();
        if states.is_empty() {
            "未发现 IPv4 TCP 记录".into()
        } else {
            states.into_iter().collect::<Vec<_>>().join(", ")
        }
    }

    pub(in crate::node) fn listen(port: u16) -> io::Result<std::net::TcpListener> {
        let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
        let yes = 1i32;
        if unsafe {
            setsockopt(
                socket.as_raw_socket() as _,
                SOL_SOCKET,
                SO_EXCLUSIVEADDRUSE,
                (&yes as *const i32).cast(),
                std::mem::size_of_val(&yes) as i32,
            )
        } == SOCKET_ERROR
        {
            return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
        }
        private(&socket)?;
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into();
        // The old node holds its listener through PID-file cleanup. Allow
        // that last handle to close without racing the state-directory handoff.
        let until = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            match socket.bind(&address) {
                Ok(()) => break,
                Err(e)
                    if matches!(e.kind(), io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied)
                        && std::time::Instant::now() < until =>
                {
                    std::thread::sleep(Duration::from_millis(25))
                }
                Err(e) => {
                    let states = occupants(port);
                    return Err(io::Error::new(
                        e.kind(),
                        format!("绑定节点端口 {port} 失败：{e}（{states}）"),
                    ));
                }
            }
        }
        socket.listen(128)?;
        Ok(socket.into())
    }
}

pub fn serve(app: &Path, state: &Path, port: u16, workbench: bool) -> Result<()> {
    #[cfg(windows)]
    let listener = windows_socket::listen(port)?;
    #[cfg(not(windows))]
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let listener = {
        let _entered = rt.enter();
        TcpListener::from_std(listener)?
    };
    let node = Node::open(app, state, port, workbench)?;
    let pid = std::process::id();
    let pid_file = state.join("node.pid");
    let marker = state.join(format!("node-stop-{pid}"));
    let result = (|| {
        // The exclusive listener is ours. A marker left behind by an earlier
        // process with this PID must not stop this new instance.
        match fs::remove_file(&marker) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        write_json(&pid_file, &json!(pid))?;
        rt.block_on(run(&listener, node.clone(), &marker))
    })();
    node.shutdown();
    let _ = fs::remove_file(marker);
    // Keep a single listener through publication and cleanup of this PID.
    // Deregister it from the reactor explicitly, with no duplicated Winsock
    // provider handle surviving in independent component processes.
    let _ = fs::remove_file(pid_file);
    let released = listener.into_std().map(drop);
    rt.shutdown_timeout(Duration::from_secs(3));
    released?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn panel_bootstrap_and_asset_list_are_exact() {
        assert!(token(Some("fixture"), "fixture"));
        assert!(!token(Some("prefix-fixture"), "fixture"));
        assert!(!token(None, "fixture"));
        assert!(asset("/nodes.js").is_some());
        assert_eq!(asset("/vendor/markdown-it.min.js").unwrap().0,"vendor/markdown-it.min.js");
        assert!(asset("/android-control.js").is_some());
        assert!(asset("/../nodes.js").is_none());
        assert!(asset("/nodes.js?other=1").is_none());
    }
}
