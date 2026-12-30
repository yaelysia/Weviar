//! Bounded HTTP/1 control RPC on member-authenticated streams.
//! Registered storage/content operations share the same authenticated dispatcher.
//! `capabilities.call` names one operation of the serving node's catalogue. The
//! node checks the calling member's grant and runs it under its own account.
//! There is no URL proxy, account selector, automatic reconnect, or replay of an
//! uncertain request.
use crate::clock::bounded_ms as unix_ms;
use crate::{content::ContentOperation, identity::MemberRef,
    android_control::{AndroidOperation, AndroidControlContext, AndroidControlDispatcher},
    assistant::{AssistantContext, AssistantDispatcher, AssistantOperation},
    storage::{StorageContext, StorageDispatcher, StorageOperation, data::{self, HttpBody}},
    tls::{AuthenticatedIo, AuthenticatedSession, NativeTrust}};
use anyhow::{ensure, Context, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{body::Incoming, client::conn::http1::SendRequest, Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{convert::Infallible, future::Future, io::{self, Write}, pin::Pin,
    sync::{Arc, RwLock}, time::Duration};
use tokio::{io::{AsyncRead, AsyncWrite}, task::JoinHandle, time::{timeout, timeout_at, Instant}};

pub const RPC_PROTOCOL: u8 = 1;
pub const RPC_PATH: &str = "/native/v1/rpc";
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
/// A `capabilities.call` can carry the pictures of a session message. The caller
/// announces such a body in a header, so every other request keeps the small limit.
pub const MAX_ATTACHMENT_REQUEST_BYTES: usize = 4 * 1024 * 1024;
const ATTACHMENT_HEADER: &str = "x-weviar-attachments";
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_HEADER_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
// Reserve half the peer header budget for transport delay and scheduling.
const CLIENT_REUSE_WINDOW: Duration = Duration::from_secs(READ_TIMEOUT.as_secs() / 2);
const MAX_CALL_TIME: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", deny_unknown_fields)]
pub enum RpcOperation {
    #[serde(rename = "device.status")]
    DeviceStatus,
    #[serde(rename = "capabilities.list")]
    ListCapabilities { #[serde(default)] query: Option<String> },
    #[serde(rename = "capabilities.describe")]
    DescribeCapability { id: String },
    #[serde(rename = "capabilities.call")]
    CallCapability { id: String, #[serde(default)] arguments: Map<String, Value> },
    #[serde(rename = "storage")]
    Storage { operation: StorageOperation },
    #[serde(rename = "content")]
    Content { operation: ContentOperation },
    #[serde(rename = "android")]
    Android { operation: AndroidOperation },
    #[serde(rename = "assistant")]
    Assistant { operation: AssistantOperation },
}

impl RpcOperation {
    fn request_limit(&self) -> usize {
        if matches!(self, Self::CallCapability { .. }) { MAX_ATTACHMENT_REQUEST_BYTES } else { MAX_REQUEST_BYTES }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcRequest<Op = RpcOperation> {
    pub protocol: u8,
    pub request_id: String,
    pub deadline_unix_ms: u64,
    pub operation: Op,
}

impl<Op> RpcRequest<Op> {
    pub fn new(request_id: String, operation: Op, budget: Duration) -> Self {
        Self { protocol: RPC_PROTOCOL, request_id,
            deadline_unix_ms: unix_ms().saturating_add(budget.as_millis().min(u64::MAX as u128) as u64),
            operation }
    }

    pub(crate) fn remaining(&self, expired: &str) -> Result<Duration, RpcError> {
        match self.deadline_unix_ms.saturating_sub(unix_ms()) {
            0 => Err(RpcError::before(ErrorCode::DeadlineExceeded, expired)),
            ms => Ok(Duration::from_millis(ms)),
        }
    }
}

impl RpcRequest {
    pub(crate) fn validate(&self) -> std::result::Result<Duration, RpcError> {
        if self.protocol != RPC_PROTOCOL {
            return Err(RpcError::before(ErrorCode::UnsupportedProtocol, "原生 RPC 版本不受支持。"));
        }
        if !crate::storage::identifier(&self.request_id) {
            return Err(RpcError::before(ErrorCode::InvalidRequest, "request_id 无效。"));
        }
        match &self.operation {
            RpcOperation::ListCapabilities { query: Some(query) }
                if query.len() > 256 || query.chars().any(char::is_control) => {
                return Err(RpcError::before(ErrorCode::InvalidRequest, "能力查询条件无效。"));
            }
            RpcOperation::DescribeCapability { id } | RpcOperation::CallCapability { id, .. }
                if id.is_empty() || id.len() > 128 || !id.bytes().all(|b|
                    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) => {
                return Err(RpcError::before(ErrorCode::InvalidRequest, "能力标识无效。"));
            }
            RpcOperation::Assistant { operation } => operation.validate()?,
            _ => {}
        }
        Ok(self.remaining("请求到达时已经过期。")?.min(MAX_CALL_TIME))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    UnsupportedProtocol,
    UnsupportedCapability,
    DeadlineExceeded,
    MemberRevoked,
    PayloadTooLarge,
    ConnectionClosed,
    InvalidResponse,
    Internal,
    PermissionDenied,
    GrantRevoked,
    CapabilityUnavailable,
    Conflict,
    NotFound,
    RequestConflict,
    ResultUnknown,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionState { NotStarted, Unknown }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcError {
    pub code: ErrorCode,
    pub message: String,
    pub execution: ExecutionState,
}

impl RpcError {
    pub fn before(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), execution: ExecutionState::NotStarted }
    }
    pub fn unknown(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), execution: ExecutionState::Unknown }
    }
    pub(crate) fn http_status(&self) -> StatusCode {
        match self.code {
            ErrorCode::InvalidRequest | ErrorCode::UnsupportedProtocol => StatusCode::BAD_REQUEST,
            ErrorCode::UnsupportedCapability => StatusCode::NOT_FOUND,
            ErrorCode::DeadlineExceeded => StatusCode::REQUEST_TIMEOUT,
            ErrorCode::MemberRevoked | ErrorCode::PermissionDenied | ErrorCode::GrantRevoked => StatusCode::FORBIDDEN,
            ErrorCode::Conflict | ErrorCode::RequestConflict => StatusCode::CONFLICT,
            ErrorCode::NotFound => StatusCode::NOT_FOUND,
            ErrorCode::CapabilityUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            ErrorCode::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.message) }
}
impl std::error::Error for RpcError {}

/// The execution account is declared by the serving node, never selected by
/// the remote request. A successful read reports the actual provider's value.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum RpcResponse {
    Ok { protocol: u8, request_id: String, owner_account: String, result: Value },
    Error { protocol: u8, request_id: String, owner_account: String, error: RpcError },
}

impl RpcResponse {
    pub fn request_id(&self) -> &str {
        match self { Self::Ok { request_id, .. } | Self::Error { request_id, .. } => request_id }
    }
    pub fn protocol(&self) -> u8 {
        match self { Self::Ok { protocol, .. } | Self::Error { protocol, .. } => *protocol }
    }
    pub fn owner_account(&self) -> &str {
        match self { Self::Ok { owner_account, .. } | Self::Error { owner_account, .. } => owner_account }
    }
    pub(crate) fn failure(request_id: String, owner_account: &str, error: RpcError) -> Self {
        Self::Error { protocol: RPC_PROTOCOL, request_id, owner_account: owner_account.to_owned(), error }
    }
}

#[derive(Clone, Debug)]
pub struct CallContext {
    pub member: MemberRef,
    pub owner_account: String,
    pub deadline: std::time::Instant,
}

pub type CallFuture = Pin<Box<dyn Future<Output = std::result::Result<Value, RpcError>> + Send + 'static>>;

/// Node status, discovery and catalogue calls. Storage, content, Android control
/// and the assistant use their separately registered providers.
pub trait NodeHandler: Send + Sync + 'static {
    fn call(&self, context: CallContext, operation: RpcOperation) -> CallFuture;
}

/// Small adapter for FFI/platform sampling. Updating this local snapshot does
/// not authenticate a member or change the Rust-owned trust/transport state.
pub struct SnapshotHandler { snapshot: RwLock<ReadOnlySnapshot> }

#[derive(Clone, Debug, Default)]
pub struct ReadOnlySnapshot {
    pub device_status: Value,
    /// Entries use the existing capability catalogue's `id` and description.
    pub capabilities: Vec<Value>,
}

impl SnapshotHandler {
    pub fn new(snapshot: ReadOnlySnapshot) -> Self { Self { snapshot: RwLock::new(snapshot) } }
    pub fn update(&self, snapshot: ReadOnlySnapshot) -> Result<()> {
        *self.snapshot.write().map_err(|_| anyhow::anyhow!("本机状态快照不可用。"))? = snapshot;
        Ok(())
    }

    pub(crate) fn register_capabilities(&self, entries: Vec<Value>) -> Result<()> {
        let mut snapshot=self.snapshot.write().map_err(|_|anyhow::anyhow!("本机能力快照不可用。"))?;
        for entry in entries {
            if let Some(id)=entry.get("id").and_then(Value::as_str) {
                snapshot.capabilities.retain(|value|value.get("id").and_then(Value::as_str)!=Some(id));
            }
            snapshot.capabilities.push(entry);
        }
        let ids:Vec<Value>=snapshot.capabilities.iter().filter_map(|value|value.get("id").cloned()).collect();
        if let Some(status)=snapshot.device_status.as_object_mut() {status.insert("capabilities".into(),Value::Array(ids));}
        Ok(())
    }

    pub(crate) fn device_status(&self) -> Result<Value> {
        Ok(self.snapshot.read().map_err(|_| anyhow::anyhow!("本机状态快照不可用。"))?.device_status.clone())
    }

    /// The platform-facing boundary validates its allowlist before calling
    /// this method. Updating sampled fields keeps the registered catalogue.
    pub(crate) fn merge_device_status(&self, fields: serde_json::Map<String, Value>) -> Result<Value> {
        let mut snapshot = self.snapshot.write().map_err(|_| anyhow::anyhow!("本机状态快照不可用。"))?;
        let status = snapshot.device_status.as_object_mut().ok_or_else(|| anyhow::anyhow!("本机状态格式无效。"))?;
        status.extend(fields);
        Ok(snapshot.device_status.clone())
    }
}

impl NodeHandler for SnapshotHandler {
    fn call(&self, _: CallContext, operation: RpcOperation) -> CallFuture {
        let snapshot = self.snapshot.read().map(|v| v.clone())
            .map_err(|_| RpcError::before(ErrorCode::Internal, "本机状态快照不可用。"));
        Box::pin(async move {
            let snapshot = snapshot?;
            match operation {
                RpcOperation::DeviceStatus => Ok(snapshot.device_status),
                RpcOperation::ListCapabilities { query } => {
                    let query = query.unwrap_or_default().to_lowercase();
                    let capabilities: Vec<_> = snapshot.capabilities.into_iter().filter(|value| {
                        query.is_empty() || value.get("id").and_then(Value::as_str)
                            .is_some_and(|id| id.to_lowercase().contains(&query))
                            || value.get("description").and_then(Value::as_str)
                                .is_some_and(|text| text.to_lowercase().contains(&query))
                    }).collect();
                    Ok(serde_json::json!({"capabilities": capabilities}))
                }
                RpcOperation::DescribeCapability { id } => snapshot.capabilities.into_iter()
                    .find(|value| value.get("id").and_then(Value::as_str) == Some(id.as_str()))
                    .ok_or_else(|| RpcError::before(ErrorCode::UnsupportedCapability, "该能力未登记。")),
                RpcOperation::CallCapability { .. } =>
                    Err(RpcError::before(ErrorCode::UnsupportedCapability, "此设备不提供能力目录调用。")),
                RpcOperation::Storage { .. } | RpcOperation::Content { .. } | RpcOperation::Android { .. }
                    | RpcOperation::Assistant { .. } =>
                    Err(RpcError::before(ErrorCode::UnsupportedCapability, "存储能力未登记。")),
            }
        })
    }
}

pub struct Dispatcher {
    owner_account: String,
    handler: Arc<dyn NodeHandler>,
    storage: RwLock<Option<Arc<StorageDispatcher>>>,
    android_control: RwLock<Option<Arc<AndroidControlDispatcher>>>,
    assistant: RwLock<Option<Arc<AssistantDispatcher>>>,
}

impl Dispatcher {
    pub fn new(owner_account: String, handler: Arc<dyn NodeHandler>) -> Result<Self> {
        ensure!(!owner_account.is_empty() && owner_account.len() <= 256
            && !owner_account.chars().any(char::is_control), "缺少本机执行账户。");
        Ok(Self { owner_account, handler, storage: RwLock::new(None), android_control: RwLock::new(None), assistant: RwLock::new(None) })
    }

    pub fn owner_account(&self) -> &str { &self.owner_account }

    pub fn set_storage(&self, storage: Arc<StorageDispatcher>) -> Result<()> {
        let mut current = self.storage.write().map_err(|_| anyhow::anyhow!("存储能力登记不可用。"))?;
        if let Some(previous) = current.replace(storage) { previous.changed(); }
        Ok(())
    }
    pub fn storage(&self) -> Option<Arc<StorageDispatcher>> {
        self.storage.read().ok().and_then(|value| value.clone())
    }

    pub fn set_android_control(&self, provider: Arc<AndroidControlDispatcher>) -> Result<()> {
        let mut current = self.android_control.write().map_err(|_| anyhow::anyhow!("控制能力登记不可用。"))?;
        if let Some(previous) = current.replace(provider) { previous.changed(); }
        Ok(())
    }
    pub fn android_control(&self) -> Option<Arc<AndroidControlDispatcher>> {
        self.android_control.read().ok().and_then(|value| value.clone())
    }

    pub fn set_assistant(&self, provider: Arc<AssistantDispatcher>) -> Result<()> {
        let mut current = self.assistant.write().map_err(|_| anyhow::anyhow!("中控能力登记不可用。"))?;
        *current = Some(provider);
        Ok(())
    }
    pub fn assistant(&self) -> Option<Arc<AssistantDispatcher>> {
        self.assistant.read().ok().and_then(|value| value.clone())
    }

    async fn dispatch(&self, session: &AuthenticatedSession, trust: &NativeTrust,
        request: RpcRequest) -> RpcResponse
    {
        let request_id = if request.request_id.len() <= 128 { request.request_id.clone() } else { String::new() };
        let failure = |error| RpcResponse::failure(request_id.clone(), &self.owner_account, error);
        if !trust.is_current(session) {
            if let Some(control) = self.android_control() { control.revoke_member(session.peer()); }
            return failure(RpcError::before(ErrorCode::MemberRevoked, "调用成员已撤权。"));
        }
        let budget = match request.validate() { Ok(budget) => budget, Err(error) => return failure(error) };
        let context = CallContext { member: session.peer().clone(), owner_account: self.owner_account.clone(),
            deadline: std::time::Instant::now() + budget };
        let storage_context = StorageContext { member: context.member.clone(),
            owner_account: context.owner_account.clone(), request_id: request.request_id.clone(),
            deadline_unix_ms: request.deadline_unix_ms };
        let storage = self.storage();
        let android = self.android_control();
        let assistant = self.assistant();
        let android_context = AndroidControlContext { member:context.member.clone(),
            owner_account:context.owner_account.clone(), request_id:request.request_id.clone(),
            deadline_unix_ms:request.deadline_unix_ms, control_generation:None };
        let assistant_context = AssistantContext { member:context.member.clone(),
            owner_account:context.owner_account.clone(), request_id:request.request_id.clone(),
            deadline_unix_ms:request.deadline_unix_ms };
        let result = match timeout(budget, async {
            match request.operation {
                RpcOperation::Storage { operation } => match storage {
                    Some(storage) => storage.control(storage_context, operation).await,
                    None => Err(RpcError::before(ErrorCode::UnsupportedCapability, "存储能力未登记。")),
                },
                RpcOperation::Content { operation } => match storage {
                    Some(storage) => storage.content(storage_context, operation).await,
                    None => Err(RpcError::before(ErrorCode::UnsupportedCapability, "内容能力未登记。")),
                },
                RpcOperation::Android { operation } => match android {
                    Some(control) => control.control(android_context, operation).await,
                    None => Err(RpcError::before(ErrorCode::UnsupportedCapability, "Android 控制能力未登记。")),
                },
                RpcOperation::Assistant { operation } => match assistant {
                    Some(provider) => provider.call(assistant_context, operation).await,
                    None => Err(RpcError::before(ErrorCode::UnsupportedCapability, "中控能力未登记。")),
                },
                operation => self.handler.call(context, operation).await,
            }
        }).await {
            Ok(result) => result,
            Err(_) => Err(RpcError::unknown(ErrorCode::DeadlineExceeded, "请求执行超时，未自动重放。")),
        };
        if !trust.is_current(session) {
            if let Some(control) = self.android_control() { control.revoke_member(session.peer()); }
            return failure(RpcError::unknown(ErrorCode::MemberRevoked, "请求期间成员已撤权。"));
        }
        match result {
            Ok(result) => RpcResponse::Ok { protocol: RPC_PROTOCOL, request_id,
                owner_account: self.owner_account.clone(), result },
            Err(error) => failure(error),
        }
    }

    async fn http(&self, request: Request<Incoming>, session: &AuthenticatedSession,
        trust: &NativeTrust) -> Response<HttpBody>
    {
        if request.uri().path() == data::DATA_PATH {
            return data::serve_request(request, session, trust, &self.owner_account, self.storage()).await;
        }
        let reject = |error| reply(RpcResponse::failure(String::new(), &self.owner_account, error), true);
        if request.method() != Method::POST || request.uri().path_and_query().map(|v| v.as_str()) != Some(RPC_PATH)
            || request.uri().scheme().is_some() || request.uri().authority().is_some() {
            return reject(RpcError::before(ErrorCode::InvalidRequest, "此原生入口只接受登记的 RPC 路径。"));
        }
        if !request.headers().get(hyper::header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(';').next().is_some_and(|v| v.trim() == "application/json")) {
            return reject(RpcError::before(ErrorCode::InvalidRequest, "原生 RPC 需要 JSON 内容。"));
        }
        if !trust.is_current(session) {
            return reject(RpcError::before(ErrorCode::MemberRevoked, "调用成员已撤权。"));
        }
        let (limit, wait) = if request.headers().contains_key(ATTACHMENT_HEADER) {
            (MAX_ATTACHMENT_REQUEST_BYTES, MAX_CALL_TIME)
        } else { (MAX_REQUEST_BYTES, READ_TIMEOUT) };
        let bytes = match timeout(wait, Limited::new(request.into_body(), limit).collect()).await {
            Ok(Ok(body)) => body.to_bytes(),
            Ok(Err(error)) => return reject(if error.is::<http_body_util::LengthLimitError>() {
                RpcError::before(ErrorCode::PayloadTooLarge, "请求正文超过限制。")
            } else {
                RpcError::before(ErrorCode::ConnectionClosed, "请求正文未完整收到，未执行操作。")
            }),
            Err(_) => return reject(RpcError::before(ErrorCode::DeadlineExceeded, "读取请求正文超时。")),
        };
        let request = match serde_json::from_slice::<RpcRequest>(&bytes) {
            Ok(request) => request,
            Err(_) => return reject(RpcError::before(ErrorCode::InvalidRequest, "请求格式、操作或字段不受支持。")),
        };
        if bytes.len() > request.operation.request_limit() {
            return reject(RpcError::before(ErrorCode::PayloadTooLarge, "请求正文超过限制。"));
        }
        reply(self.dispatch(session, trust, request).await, false)
    }
}

pub(crate) fn serialize_limited(value: &impl Serialize, limit: usize) -> std::result::Result<Vec<u8>, serde_json::Error> {
    struct Bounded { bytes: Vec<u8>, limit: usize }
    impl Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
                return Err(io::Error::other("原生 JSON 载荷超过限制。"));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> { Ok(()) }
    }
    let mut output = Bounded { bytes: Vec::new(), limit };
    serde_json::to_writer(&mut output, value)?;
    Ok(output.bytes)
}

pub(crate) fn reply(mut response: RpcResponse, close: bool) -> Response<HttpBody> {
    let bytes = match serialize_limited(&response, MAX_RESPONSE_BYTES) {
        Ok(bytes) => bytes,
        Err(_) => {
            response = RpcResponse::failure(response.request_id().to_owned(), response.owner_account(),
                RpcError::unknown(ErrorCode::PayloadTooLarge, "响应超过原生控制面大小限制。"));
            serde_json::to_vec(&response).expect("fixed RPC error is serializable")
        }
    };
    let status = match &response { RpcResponse::Ok { .. } => StatusCode::OK,
        RpcResponse::Error { error, .. } => error.http_status() };
    let mut builder = Response::builder().status(status).header("Content-Type", "application/json")
        .header("Cache-Control", "no-store");
    if close { builder = builder.header("Connection", "close"); }
    builder.body(data::full_body(bytes)).expect("fixed RPC headers are valid")
}

/// Serve one TLS-authenticated stream. Membership changes close affected idle or
/// in-flight connections; unrelated roster changes preserve the connection.
pub async fn serve<T>(authenticated: AuthenticatedIo<T>, dispatcher: Arc<Dispatcher>, trust: NativeTrust) -> Result<()>
where T: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    let (io, session) = authenticated.into_parts();
    let mut changes = trust.changes();
    ensure!(trust.is_current(&session), "原生连接成员已撤权。");
    let context = session.clone();
    let handler_trust = trust.clone();
    let android = dispatcher.android_control();
    let service = hyper::service::service_fn(move |request| {
        let dispatcher = dispatcher.clone();
        let context = context.clone();
        let trust = handler_trust.clone();
        async move { Ok::<_, Infallible>(dispatcher.http(request, &context, &trust).await) }
    });
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder.timer(TokioTimer::new()).header_read_timeout(READ_TIMEOUT).max_buf_size(MAX_HEADER_BYTES);
    let connection = builder.serve_connection(TokioIo::new(io), service);
    tokio::pin!(connection);
    loop {
        tokio::select! {
            result = &mut connection => {
                // The peer's trust watcher may close HTTP before this task
                // selects its own watch notification. Retire the Android
                // session on this exit too; an ordinary disconnect keeps it.
                let current = trust.is_current(&session);
                if !current {
                    if let Some(control) = &android { control.revoke_member(session.peer()); }
                }
                ensure!(current, "原生连接成员已撤权。");
                return Ok(result?);
            }
            update = changes.changed() => {
                let current = update.is_ok() && trust.is_current(&session);
                if !current {
                    if let Some(control) = &android { control.revoke_member(session.peer()); }
                }
                ensure!(current, "原生连接成员已撤权。");
            }
        }
    }
}

/// Keep the transport owner alive after a normal final HTTP response. Even an
/// acknowledged QUIC stream can still be unread by the receiving application;
/// the last receiver closes the connection. The drain has one shared I/O budget.
/// Serve errors and task cancellation skip this drain and retain fast teardown.
pub async fn serve_and_drain<T, A, C>(authenticated: AuthenticatedIo<T>, dispatcher: Arc<Dispatcher>,
    trust: NativeTrust, outgoing: A, peer_closed: C) -> Result<()>
where T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    A: Future<Output=Result<()>>, C: Future<Output=Result<()>> {
    let session = authenticated.session().clone();
    let mut changes = trust.changes();
    serve(authenticated, dispatcher, trust.clone()).await?;
    ensure!(trust.is_current(&session), "原生连接成员已撤权。");
    timeout(READ_TIMEOUT, async {
        let delivery = async {
            outgoing.await?;
            peer_closed.await
        };
        tokio::pin!(delivery);
        loop {
            tokio::select! {
                result = &mut delivery => return result,
                update = changes.changed() => {
                    ensure!(update.is_ok() && trust.is_current(&session), "原生连接成员已撤权。");
                }
            }
        }
    }).await.context("native HTTP response drain timed out")?
}

/// Both HTTP clients subscribe before validating the session. A revocation
/// during the handshake must be observable by the driver on its first poll.
pub(crate) async fn connect_http<T, B>(authenticated: AuthenticatedIo<T>, trust: &NativeTrust, revoked: &'static str)
    -> Result<(SendRequest<B>, AuthenticatedSession, JoinHandle<()>)>
where T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    B: hyper::body::Body<Data = Bytes> + Send + 'static, B::Error: Into<data::BoxError> {
    let (io, session) = authenticated.into_parts();
    let mut changes = trust.changes();
    ensure!(trust.is_current(&session), "{revoked}");
    let (sender, connection) = hyper::client::conn::http1::Builder::new()
        .max_buf_size(MAX_HEADER_BYTES).handshake(TokioIo::new(io)).await?;
    let driver_session = session.clone();
    let driver_trust = trust.clone();
    let driver = tokio::spawn(async move {
        tokio::pin!(connection);
        loop {
            tokio::select! {
                _ = &mut connection => break,
                update = changes.changed() => {
                    if update.is_err() || !driver_trust.is_current(&driver_session) { break; }
                }
            }
        }
    });
    Ok((sender, session, driver))
}

/// One serialized HTTP/1 control connection. Transport setup and pools belong
/// to the runtime. Sending a request never reconnects or retries automatically.
pub struct RpcClient {
    sender: SendRequest<Full<Bytes>>,
    session: AuthenticatedSession,
    trust: NativeTrust,
    driver: JoinHandle<()>,
    closed: bool,
    last_request_started: Option<Instant>,
}

impl RpcClient {
    pub async fn connect<T>(authenticated: AuthenticatedIo<T>, trust: NativeTrust) -> Result<Self>
    where T: AsyncRead + AsyncWrite + Unpin + Send + 'static {
        let (sender, session, driver) = connect_http(authenticated, &trust, "原生连接成员已撤权。").await?;
        Ok(Self { sender, session, trust, driver, closed: false, last_request_started: None })
    }

    pub fn peer(&self) -> &MemberRef { self.session.peer() }

    /// Response transit must not extend a stream beyond the peer's idle timeout.
    /// A new request may reuse it only within half that budget, measured from
    /// the previous request's start, and while the HTTP driver remains alive.
    pub fn is_reusable(&self) -> bool {
        !self.closed && !self.sender.is_closed() && !self.driver.is_finished()
            && self.last_request_started.is_none_or(|started| started.elapsed() < CLIENT_REUSE_WINDOW)
    }

    /// A completed response can precede the HTTP driver's next dispatch permit.
    /// Waiting for that permit does not submit or replay a request.
    pub async fn ready(&mut self) -> std::result::Result<(), RpcError> {
        self.sender.ready().await
            .map_err(|_| RpcError::before(ErrorCode::ConnectionClosed, "原生连接已关闭，未发送请求。"))?;
        self.check_ready()
    }

    fn check_ready(&self) -> std::result::Result<(), RpcError> {
        if !self.trust.is_current(&self.session) {
            return Err(RpcError::before(ErrorCode::MemberRevoked, "目标或本机成员已撤权。"));
        }
        if !self.is_reusable() {
            return Err(RpcError::before(ErrorCode::ConnectionClosed, "原生连接已关闭，未发送请求。"));
        }
        Ok(())
    }

    pub async fn call(&mut self, request: RpcRequest) -> std::result::Result<RpcResponse, RpcError> {
        self.check_ready()?;
        let budget = request.validate()?;
        let deadline = Instant::now() + budget;
        let bytes = serialize_limited(&request, request.operation.request_limit())
            .map_err(|_| RpcError::before(ErrorCode::PayloadTooLarge, "请求超过原生控制面大小限制。"))?;
        let mut message = Request::builder().method(Method::POST).uri(RPC_PATH)
            .header("Host", "weviar.native").header("Content-Type", "application/json");
        if bytes.len() > MAX_REQUEST_BYTES { message = message.header(ATTACHMENT_HEADER, "1"); }
        let message = message
            .body(Full::new(Bytes::from(bytes)))
            .map_err(|_| RpcError::before(ErrorCode::InvalidRequest, "无法构造原生请求。"))?;
        timeout_at(deadline, self.ready()).await
            .map_err(|_| RpcError::before(ErrorCode::DeadlineExceeded, "原生调用在提交前等待连接就绪超时。"))??;
        // Dropping a call future also retires the connection. The next call must
        // not reuse a stream whose previous request/response is uncertain.
        struct InFlight<'a> { closed: &'a mut bool, driver: &'a JoinHandle<()>, complete: bool }
        impl Drop for InFlight<'_> {
            fn drop(&mut self) { if !self.complete { *self.closed = true; self.driver.abort(); } }
        }
        self.last_request_started = Some(Instant::now());
        let mut pending = InFlight { closed: &mut self.closed, driver: &self.driver, complete: false };
        let result = timeout_at(deadline, async {
            let response = self.sender.send_request(message).await
                .map_err(|_| RpcError::unknown(ErrorCode::ConnectionClosed, "原生连接中断，未自动重放请求。"))?;
            let bytes = Limited::new(response.into_body(), MAX_RESPONSE_BYTES).collect().await
                .map_err(|_| RpcError::unknown(ErrorCode::InvalidResponse, "原生响应读取失败或超过限制。"))?.to_bytes();
            let response: RpcResponse = serde_json::from_slice(&bytes)
                .map_err(|_| RpcError::unknown(ErrorCode::InvalidResponse, "原生响应格式无效。"))?;
            if response.protocol() != RPC_PROTOCOL || response.request_id() != request.request_id {
                return Err(RpcError::unknown(ErrorCode::InvalidResponse, "原生响应版本或请求标识不匹配。"));
            }
            Ok(response)
        }).await.map_err(|_| RpcError::unknown(ErrorCode::DeadlineExceeded, "原生请求超时，结果未知且未自动重放。"))??;
        if !self.trust.is_current(&self.session) {
            return Err(RpcError::unknown(ErrorCode::MemberRevoked, "原生响应返回前成员已撤权。"));
        }
        pending.complete = true;
        Ok(result)
    }
}

impl Drop for RpcClient { fn drop(&mut self) { self.driver.abort(); } }


#[cfg(test)]
mod tests;
