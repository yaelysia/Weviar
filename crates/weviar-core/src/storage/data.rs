//! One-request HTTP/1 data connections. Control/cancel uses its own connection;
//! no file is collected into a JSON value or replayed after an uncertain send.
use super::{receipt::Claim, BoxReader, StorageContext, StorageDispatcher, ReadRequest, WriteRequest, identifier, invalid};
use crate::{rpc::{self, ErrorCode, RpcError, RpcResponse, RPC_PROTOCOL, MAX_HEADER_BYTES, MAX_RESPONSE_BYTES},
    tls::{AuthenticatedIo, AuthenticatedSession, NativeTrust}};
use anyhow::{ensure, Result};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{body::{Body, Frame, Incoming, SizeHint}, client::conn::http1::SendRequest,
    Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{error::Error, io, pin::Pin, sync::{Arc, atomic::{AtomicU64, Ordering}},
    task::{Context, Poll}, time::{Duration, SystemTime, UNIX_EPOCH}};
use tokio::{io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::mpsc, task::JoinHandle, time::timeout};

// Match StorageStore.fileStamp. Never re-open a path to infer what was written.
#[cfg(unix)]
async fn writer_stamp(file: &tokio::fs::File) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().await.ok()?;
    meta.is_file().then(|| format!("{}:{}:{}:{}:{}", meta.dev(), meta.ino(),
        meta.ctime(), meta.ctime_nsec(), meta.len()))
}

#[cfg(not(unix))]
async fn writer_stamp(_: &tokio::fs::File) -> Option<String> { None }

#[cfg(all(unix, test))]
#[tokio::test]
async fn writer_identity_survives_replacement_before_close() -> anyhow::Result<()> {
    use std::os::fd::IntoRawFd;
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("document");
    let fd = std::fs::File::create(&path)?.into_raw_fd();
    let mut stream = super::fd::NativeFd { fd, offset:0, length:None }.into_writer().unwrap();
    stream.writer.write_all(b"first").await?;
    stream.writer.shutdown().await?;
    let moved = dir.path().join("old");
    std::fs::rename(&path, &moved)?;
    std::fs::write(&path, b"other")?;
    let actual = writer_stamp(stream.writer.file().unwrap()).await.unwrap();
    assert_eq!(writer_stamp(&tokio::fs::File::open(moved).await?).await.as_ref(), Some(&actual));
    assert_ne!(writer_stamp(&tokio::fs::File::open(path).await?).await, Some(actual));
    Ok(())
}

pub const DATA_PATH: &str = "/native/v1/data";
const REQUEST_HEADER: &str = "x-weviar-data-request";
const DATA_HEADER_LIMIT: usize = 12 * 1024;
const CHUNK: usize = 64 * 1024;
pub(crate) type BoxError = Box<dyn Error + Send + Sync>;
pub(crate) type HttpBody = UnsyncBoxBody<Bytes, BoxError>;
pub(crate) fn full_body(bytes: impl Into<Bytes>) -> HttpBody {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed_unsync()
}
fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis().min(u64::MAX as u128) as u64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum DataOperation {
    Read { object: super::ObjectRef, #[serde(default)] offset: u64, #[serde(default)] length: Option<u64> },
    Write { intent_id: String, #[serde(default)] offset: u64, #[serde(default)] length: Option<u64> },
    /// An explicit new request bound to a settled, incomplete stream. Never
    /// interpret a repeated Write or an unknown pending claim as an append.
    ResumeWrite { intent_id: String, previous: String, offset: u64, length: u64, prefix_sha256: String },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataRequest {
    pub protocol: u8,
    pub request_id: String,
    pub deadline_unix_ms: u64,
    pub operation: DataOperation,
}
impl DataRequest {
    pub fn new(request_id: String, operation: DataOperation, budget: Duration) -> Self {
        Self { protocol:RPC_PROTOCOL, request_id, deadline_unix_ms:now_ms().saturating_add(
            budget.as_millis().min(u64::MAX as u128) as u64), operation }
    }
    pub(crate) fn validate(&self) -> std::result::Result<Duration, RpcError> {
        if self.protocol != RPC_PROTOCOL { return Err(RpcError::before(ErrorCode::UnsupportedProtocol, "数据协议版本不受支持。")); }
        if !identifier(&self.request_id) { return Err(invalid("数据 request_id 无效。")); }
        match &self.operation {
            DataOperation::Read { object, .. } => object.validate()?,
            DataOperation::ResumeWrite { intent_id, previous, offset, length, prefix_sha256 } => {
                if !identifier(intent_id) || !identifier(previous) || previous == &self.request_id
                    || *offset == 0 || *length == 0 || offset.checked_add(*length).is_none()
                    || prefix_sha256.len() != 64 || !prefix_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid("续写意图、前序收据或摘要无效。"));
                }
            }
            DataOperation::Write { intent_id, offset, .. } => {
                if !identifier(intent_id) || *offset != 0 { return Err(invalid("文件意图无效或请求了未支持的字节续传。")); }
            }
        }
        let remaining = self.deadline_unix_ms.saturating_sub(now_ms());
        if remaining == 0 { return Err(RpcError::before(ErrorCode::DeadlineExceeded, "数据请求已经过期。")); }
        Ok(Duration::from_millis(remaining))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataState { Completed, Unknown, Cancelled }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataReceipt {
    pub protocol: u8,
    pub request_id: String,
    pub intent_id: Option<String>,
    pub bytes_transferred: u64,
    pub state: DataState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}
fn receipt_reply(receipt: &DataReceipt) -> Response<HttpBody> {
    Response::builder().status(StatusCode::OK).header("Content-Type","application/json")
        .header("Connection","close").header("Cache-Control","no-store")
        .body(full_body(serde_json::to_vec(receipt).expect("data receipt serializable"))).expect("fixed data headers")
}

// Opt in over HTTP so older v1 peers can ignore the extension without
// changing the signed object, write fingerprint or receipt. The absolute
// deadline still bounds admission. Only actual payload bytes renew the lease.
const PROGRESS_HEADER: &str = "x-weviar-progress-lease";
const IDLE: Duration = Duration::from_secs(120);

async fn transfer_timeout<T>(budget: Duration, renewable: bool, bytes: &AtomicU64,
    future: impl std::future::Future<Output=T>) -> Result<T, ()> {
    if !renewable { return timeout(budget, future).await.map_err(|_| ()); }
    progress_timeout(IDLE, bytes, future).await
}

async fn progress_timeout<T>(idle: Duration, bytes: &AtomicU64,
    future: impl std::future::Future<Output=T>) -> Result<T, ()> {
    tokio::pin!(future);
    let mut last = bytes.load(Ordering::Relaxed);
    let mut changed = tokio::time::Instant::now();
    loop {
        tokio::select! {
            value = &mut future => return Ok(value),
            _ = tokio::time::sleep(idle.min(Duration::from_secs(1))) => {
                let current = bytes.load(Ordering::Relaxed);
                if current > last {
                    changed = tokio::time::Instant::now();
                    last = current;
                } else if changed.elapsed() >= idle { return Err(()); }
            }
        }
    }
}

pub(crate) async fn serve_request(request: Request<Incoming>, session: &AuthenticatedSession, trust: &NativeTrust,
    owner_account: &str, storage: Option<Arc<StorageDispatcher>>) -> Response<HttpBody> {
    let reject = |request_id: String, error| rpc::reply(RpcResponse::failure(request_id,owner_account,error),true);
    if request.method() != Method::POST || request.uri().path_and_query().map(|v|v.as_str()) != Some(DATA_PATH)
        || request.uri().scheme().is_some() || request.uri().authority().is_some() {
        return reject(String::new(), invalid("此数据入口只接受登记的路径。"));
    }
    if !trust.is_current(session) {
        return reject(String::new(),RpcError::before(ErrorCode::MemberRevoked,"调用成员已撤权。"));
    }
    let Some(storage) = storage else {
        return reject(String::new(),RpcError::before(ErrorCode::UnsupportedCapability,"存储能力未登记。"));
    };
    let metadata = match request.headers().get(REQUEST_HEADER) {
        Some(value) if value.as_bytes().len() <= DATA_HEADER_LIMIT => value.as_bytes(),
        _ => return reject(String::new(),invalid("缺少有界数据请求元数据。")),
    };
    let control: DataRequest = match serde_json::from_slice(metadata) {
        Ok(value) => value, Err(_) => return reject(String::new(),invalid("数据请求元数据无效。")),
    };
    let budget = match control.validate() { Ok(value) => value, Err(error) => return reject(control.request_id,error) };
    let renewable = request.headers().get(PROGRESS_HEADER).is_some_and(|value| value == "1");
    let permit = match storage.data_slot() { Ok(value) => value, Err(error) => return reject(control.request_id,error) };
    let context = StorageContext { member:session.peer().clone(), owner_account:owner_account.to_owned(),
        request_id:control.request_id.clone(), deadline_unix_ms:control.deadline_unix_ms };
    match control.operation.clone() {
        DataOperation::Read { object, offset, length } => {
            if let Err(error) = object.validate_owner(&storage.local) { return reject(control.request_id,error); }
            if request.headers().get(hyper::header::CONTENT_LENGTH).and_then(|v|v.to_str().ok())
                .is_some_and(|v|v != "0") || request.headers().contains_key(hyper::header::TRANSFER_ENCODING) {
                return reject(control.request_id,invalid("读取数据请求不能携带文件正文。"));
            }
            let changes = storage.changes();
            let opened = timeout(if renewable { budget.min(IDLE) } else { budget },storage.provider.open_read(context,ReadRequest { reference:object,offset,length })).await;
            let stream = match opened {
                Ok(Ok(stream)) => stream, Ok(Err(error)) => return reject(control.request_id,error),
                Err(_) => return reject(control.request_id,RpcError::before(ErrorCode::DeadlineExceeded,"打开读取流超时。")),
            };
            let known_length = stream.length.map(|size|length.map(|limit|size.min(limit)).unwrap_or(size));
            let limit = match (stream.length,length) {
                (Some(a),Some(b)) => Some(a.min(b)), (known,None) => known, (None,limit) => limit,
            };
            let body = receive_body(stream.reader,known_length,limit,control.deadline_unix_ms,renewable,changes,permit);
            let mut response = Response::builder().status(StatusCode::OK).header("Content-Type","application/octet-stream")
                .header("Connection","close").header("Cache-Control","no-store")
                .header("X-Weviar-Request-Id",&control.request_id);
            if let Some(length) = known_length { response = response.header("Content-Length",length); }
            response.body(body).expect("validated data response")
        }
        DataOperation::Write { intent_id, offset, .. } | DataOperation::ResumeWrite { intent_id, offset, .. } => {
            let (length,resume) = match &control.operation {
                DataOperation::Write {length,..} => (*length,None),
                DataOperation::ResumeWrite {length,previous,prefix_sha256,..} =>
                    (Some(*length),Some((previous.clone(),prefix_sha256.clone()))),
                _ => unreachable!(),
            };
            let operation = json!({"stream_write":control.operation});
            let (_active,mut cancelled) = match storage.active_write(&context.member,&intent_id) {
                Ok(value) => value, Err(error) => return reject(control.request_id,error),
            };
            let prior = resume.as_ref().map(|(previous,_)| (previous.as_str(),offset));
            match storage.claim_write(&context,&intent_id,&operation,prior) {
                Ok(Claim::Existing(Ok(value))) => match serde_json::from_value::<DataReceipt>(value) {
                    Ok(receipt) => return receipt_reply(&receipt),
                    Err(_) => return reject(control.request_id,RpcError::unknown(ErrorCode::InvalidResponse,"原数据收据无效。")),
                },
                Ok(Claim::Existing(Err(error))) | Err(error) => return reject(control.request_id,error),
                Ok(Claim::New) => {}
            }
            let mut changed = storage.changes();
            let bytes = Arc::new(AtomicU64::new(0));
            let counted = bytes.clone();
            let provider = storage.provider.clone();
            let opened_context = context.clone();
            let opened_intent = intent_id.clone();
            // Managed appends already verify the prefix. A provider may
            // request evidence for a new write without changing wire receipts.
            let witness = if offset == 0 { provider.witness_write(context.clone(), intent_id.clone()) } else { None };
            let mut digest = witness.as_ref().map(|_| Sha256::new());
            let mut stamp = None;
            let written = &mut stamp;
            let observed = &mut digest;
            let transfer = async move {
                let request_info = WriteRequest { intent_id:opened_intent,offset,length };
                let mut writer = if let Some((previous,hash)) = resume {
                    provider.resume_write(opened_context,request_info,previous,hash).await?
                } else { provider.open_write(opened_context,request_info).await? }.writer;
                let mut body = request.into_body();
                while let Some(frame) = body.frame().await {
                    let frame = frame.map_err(|_| RpcError::unknown(ErrorCode::ConnectionClosed,"文件正文接收中断。"))?;
                    let Ok(data) = frame.into_data() else { continue };
                    if length.is_some_and(|max| data.len() as u64 > max.saturating_sub(counted.load(Ordering::Relaxed))) {
                        return Err(RpcError::unknown(ErrorCode::PayloadTooLarge,"文件正文超过声明长度。"));
                    }
                    let mut chunk = data.as_ref();
                    while !chunk.is_empty() {
                        let size = writer.write(chunk).await.map_err(|e| RpcError::unknown(ErrorCode::Internal,format!("文件写入失败：{e}")))?;
                        if size == 0 { return Err(RpcError::unknown(ErrorCode::Internal,"文件写入提前结束。")); }
                        if let Some(hash) = observed.as_mut() { hash.update(&chunk[..size]); }
                        counted.fetch_add(size as u64,Ordering::Relaxed);
                        chunk = &chunk[size..];
                    }
                }
                if length.is_some_and(|size| size != counted.load(Ordering::Relaxed)) {
                    return Err(RpcError::unknown(ErrorCode::ConnectionClosed,"文件正文短于声明长度。"));
                }
                writer.flush().await.map_err(|e| RpcError::unknown(ErrorCode::Internal,format!("文件 flush 失败：{e}")))?;
                writer.shutdown().await.map_err(|e| RpcError::unknown(ErrorCode::Internal,format!("文件关闭失败：{e}")))?;
                if observed.is_some() {
                    if let Some(file) = writer.file() { *written = writer_stamp(file).await; }
                }
                drop(writer);
                Ok::<_,RpcError>(())
            };
            let outcome = transfer_timeout(budget,renewable,&bytes,async {
                tokio::select! {
                    result = transfer => result,
                    _ = changed.changed() => Err(RpcError::unknown(ErrorCode::GrantRevoked,"存储授权或服务状态变化，数据流已停止。")),
                    _ = cancelled.changed() => Err(RpcError::unknown(ErrorCode::Cancelled,"文件写入已取消。")),
                }
            }).await.unwrap_or_else(|_| Err(RpcError::unknown(ErrorCode::DeadlineExceeded,"文件数据流超时。")));
            drop(permit);
            let outcome = if let (Some(finish), Some(hash)) = (witness, digest) {
                let closed = finish(bytes.load(Ordering::Relaxed), format!("{:x}", hash.finalize()), stamp).await;
                outcome.and(closed)
            } else { outcome };
            let state = match &outcome {
                Ok(()) => DataState::Completed,
                Err(error) if error.code == ErrorCode::Cancelled => DataState::Cancelled,
                Err(_) => DataState::Unknown,
            };
            let receipt = DataReceipt { protocol:RPC_PROTOCOL,request_id:control.request_id.clone(),intent_id:Some(intent_id),
                bytes_transferred:offset+bytes.load(Ordering::Relaxed),state,error:outcome.err() };
            let value = serde_json::to_value(&receipt).expect("data receipt serializable");
            match storage.complete(&context,Ok(value)) {
                Ok(_) => receipt_reply(&receipt),
                Err(error) => reject(control.request_id,error),
            }
        }
    }
}

struct ResponseBody {
    receiver: mpsc::Receiver<Bytes>,
    producer: JoinHandle<std::result::Result<(),RpcError>>,
    done: bool,
    remaining: Option<u64>,
}
impl Body for ResponseBody {
    type Data=Bytes;
    type Error=BoxError;
    fn poll_frame(mut self: Pin<&mut Self>, cx:&mut Context<'_>) -> Poll<Option<std::result::Result<Frame<Bytes>,BoxError>>> {
        match self.receiver.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => {
                if let Some(left) = &mut self.remaining { *left = left.saturating_sub(bytes.len() as u64); }
                Poll::Ready(Some(Ok(Frame::data(bytes))))
            }
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) if self.done => Poll::Ready(None),
            // A full payload queue must never mask the producer's final error.
            // Even a panic or cancellation is a truncated response, not EOF.
            Poll::Ready(None) => {
                let result = std::task::ready!(std::future::Future::poll(Pin::new(&mut self.producer), cx));
                self.done = true;
                Poll::Ready(match result {
                    Ok(Ok(())) => None,
                    Ok(Err(error)) => Some(Err(Box::new(error) as BoxError)),
                    Err(error) => Some(Err(Box::new(error) as BoxError)),
                })
            }
        }
    }
    fn size_hint(&self) -> SizeHint {
        let mut hint=SizeHint::new(); if let Some(remaining)=self.remaining {hint.set_exact(remaining);} hint
    }
}
impl Drop for ResponseBody { fn drop(&mut self) { self.producer.abort(); } }
fn receive_body(mut reader:BoxReader,length:Option<u64>,limit:Option<u64>,deadline:u64,renewable:bool,mut changes:tokio::sync::watch::Receiver<u64>,
    permit:tokio::sync::OwnedSemaphorePermit) -> HttpBody {
    let (sender,receiver)=mpsc::channel(2);
    let producer=tokio::spawn(async move {
        let _permit=permit;
        let delivered = AtomicU64::new(0);
        let transfer=async {
            let mut remaining=limit;
            loop {
                if remaining==Some(0) { return Ok::<_,RpcError>(()); }
                let capacity=remaining.map(|value|value.min(CHUNK as u64) as usize).unwrap_or(CHUNK);
                let mut bytes=vec![0;capacity];
                let count=reader.read(&mut bytes).await.map_err(|e|RpcError::unknown(ErrorCode::Internal,format!("文件读取失败：{e}")))?;
                if count==0 {
                    if length.is_some() && remaining.is_some_and(|left|left!=0) {return Err(RpcError::unknown(ErrorCode::ConnectionClosed,"文件流短于声明长度。"));}
                    return Ok(());
                }
                bytes.truncate(count);
                if let Some(left)=&mut remaining {*left-=count as u64;}
                if sender.send(Bytes::from(bytes)).await.is_err() {return Ok(());}
                delivered.fetch_add(count as u64,Ordering::Relaxed);
            }
        };
        transfer_timeout(Duration::from_millis(deadline.saturating_sub(now_ms())),renewable,&delivered,async {
            tokio::select! {
                result=transfer=>result,
                _=changes.changed()=>Err(RpcError::unknown(ErrorCode::GrantRevoked,"存储授权或服务状态变化，数据流已停止。")),
            }
        }).await.unwrap_or_else(|_|Err(RpcError::unknown(ErrorCode::DeadlineExceeded,"文件读取超时。")))
    });
    ResponseBody {receiver,producer,done:false,remaining:length}.boxed_unsync()
}

struct UploadBody { reader:BoxReader, remaining:Option<u64>, bytes:Arc<AtomicU64>, done:bool }
impl Body for UploadBody {
    type Data=Bytes; type Error=BoxError;
    fn poll_frame(mut self:Pin<&mut Self>,cx:&mut Context<'_>)->Poll<Option<std::result::Result<Frame<Bytes>,BoxError>>> {
        if self.done || self.remaining==Some(0) { self.done=true; return Poll::Ready(None); }
        let capacity=self.remaining.map(|n|n.min(CHUNK as u64) as usize).unwrap_or(CHUNK);
        let mut bytes=vec![0;capacity];
        let mut buffer=ReadBuf::new(&mut bytes);
        match Pin::new(&mut self.reader).poll_read(cx,&mut buffer) {
            Poll::Pending=>Poll::Pending,
            Poll::Ready(Err(error))=>{self.done=true;Poll::Ready(Some(Err(Box::new(error))))},
            Poll::Ready(Ok(()))=>{
                let count=buffer.filled().len();
                if count==0 {
                    self.done=true;
                    if self.remaining.is_some_and(|n|n!=0) {
                        return Poll::Ready(Some(Err(Box::new(io::Error::new(io::ErrorKind::UnexpectedEof,"文件源短于声明长度。")))));
                    }
                    return Poll::Ready(None);
                }
                bytes.truncate(count);
                if let Some(left)=&mut self.remaining {*left-=count as u64;}
                self.bytes.fetch_add(count as u64,Ordering::Relaxed);
                Poll::Ready(Some(Ok(Frame::data(Bytes::from(bytes)))))
            }
        }
    }
    fn size_hint(&self)->SizeHint {
        let mut hint=SizeHint::new();if let Some(remaining)=self.remaining {hint.set_exact(remaining);}hint
    }
    fn is_end_stream(&self)->bool {self.done || self.remaining==Some(0)}
}

/// Read-only progress can be sampled while a data future mutably borrows its
/// client. Values count application body bytes, not transport headers/retries.
#[derive(Clone, Debug)]
pub struct TransferProgress { bytes: Arc<AtomicU64> }
impl TransferProgress {
    pub fn bytes(&self)->u64 {self.bytes.load(Ordering::Relaxed)}
}

/// Dedicated data client. A single request consumes it; drop/cancel aborts the
/// owned HTTP driver, never another request's control connection.
pub struct DataClient {
    sender:SendRequest<HttpBody>,
    session:AuthenticatedSession,
    trust:NativeTrust,
    driver:JoinHandle<()>,
    renewable:bool,
    used:bool,
    bytes:Arc<AtomicU64>,
}
struct InFlight<'a>(&'a JoinHandle<()>);
impl Drop for InFlight<'_> {fn drop(&mut self){self.0.abort();}}
impl DataClient {
    pub async fn connect<T>(authenticated:AuthenticatedIo<T>,trust:NativeTrust)->Result<Self>
    where T:AsyncRead+AsyncWrite+Unpin+Send+'static {
        let (io,session)=authenticated.into_parts();
        ensure!(trust.is_current(&session),"原生数据连接成员已撤权。");
        let mut changes=trust.changes();
        let (sender,connection)=hyper::client::conn::http1::Builder::new().max_buf_size(MAX_HEADER_BYTES)
            .handshake(TokioIo::new(io)).await?;
        let check_session=session.clone();let check_trust=trust.clone();
        let driver=tokio::spawn(async move {
            tokio::pin!(connection);
            loop {tokio::select!{
                _=&mut connection=>break,
                changed=changes.changed()=>{if changed.is_err() || !check_trust.is_current(&check_session){break;}}
            }}
        });
        Ok(Self {sender,session,trust,driver,renewable:false,used:false,bytes:Arc::new(AtomicU64::new(0))})
    }
    pub fn peer(&self)->&crate::identity::MemberRef {self.session.peer()}
    /// Application body bytes emitted/read so far; a receiver's durable receipt
    /// is authoritative when available.
    pub fn transferred_bytes(&self)->u64 {self.bytes.load(Ordering::Relaxed)}
    /// Use a rolling inactivity budget for a dedicated file transfer.
    pub fn with_progress_lease(mut self) -> Self { self.renewable=true; self }
    pub fn progress(&self)->TransferProgress {TransferProgress {bytes:self.bytes.clone()}}
    fn prepare(&mut self,request:&DataRequest,body:HttpBody)->std::result::Result<(Duration,Request<HttpBody>),RpcError> {
        if self.used {return Err(RpcError::before(ErrorCode::ConnectionClosed,"数据连接已使用；未自动重连。"));}
        if !self.trust.is_current(&self.session) {return Err(RpcError::before(ErrorCode::MemberRevoked,"数据连接成员已撤权。"));}
        let budget=request.validate()?;
        let metadata=serde_json::to_vec(request).map_err(|_|invalid("数据请求无法编码。"))?;
        if metadata.len()>DATA_HEADER_LIMIT {return Err(RpcError::before(ErrorCode::PayloadTooLarge,"数据请求元数据超过限制。"));}
        let mut message=Request::builder().method(Method::POST).uri(DATA_PATH)
            .header("Host","weviar.native").header("Content-Type","application/octet-stream")
            .header("Connection","close").header(REQUEST_HEADER,metadata)
            .body(body).map_err(|_|invalid("数据请求头无效。"))?;
        if self.renewable { message.headers_mut().insert(PROGRESS_HEADER,hyper::header::HeaderValue::from_static("1")); }
        self.used=true;
        Ok((budget,message))
    }
    pub async fn get<W>(&mut self,request:DataRequest,writer:&mut W)->std::result::Result<DataReceipt,RpcError>
    where W:AsyncWrite+Unpin+Send+?Sized {
        if !matches!(request.operation,DataOperation::Read{..}) {return Err(invalid("下载需要 read 操作。"));}
        if let DataOperation::Read{object,..}=&request.operation {object.validate_owner(self.session.peer())?;}
        let (budget,message)=self.prepare(&request,full_body(Bytes::new()))?;
        let _flight=InFlight(&self.driver);
        transfer_timeout(budget,self.renewable,&self.bytes,async{
            let response=self.sender.send_request(message).await.map_err(|_|RpcError::unknown(ErrorCode::ConnectionClosed,"数据连接中断。"))?;
            if response.status()!=StatusCode::OK || response.headers().get("Content-Type").and_then(|v|v.to_str().ok())!=Some("application/octet-stream") {
                return Err(response_error(response).await);
            }
            if response.headers().get("X-Weviar-Request-Id").and_then(|v|v.to_str().ok())!=Some(request.request_id.as_str()) {
                return Err(RpcError::unknown(ErrorCode::InvalidResponse,"数据响应请求标识不匹配。"));
            }
            let mut body=response.into_body();
            while let Some(frame)=body.frame().await {
                let frame=frame.map_err(|_|RpcError::unknown(ErrorCode::ConnectionClosed,"下载正文接收中断。"))?;
                let Ok(data)=frame.into_data() else {continue};
                if let DataOperation::Read { length: Some(limit), .. }=&request.operation {
                    if data.len() as u64>limit.saturating_sub(self.bytes.load(Ordering::Relaxed)) {
                        return Err(RpcError::unknown(ErrorCode::PayloadTooLarge,"下载正文超过请求的读取上限。"));
                    }
                }
                writer.write_all(&data).await.map_err(|e|RpcError::unknown(ErrorCode::Internal,format!("接收文件写入失败：{e}")))?;
                self.bytes.fetch_add(data.len() as u64,Ordering::Relaxed);
            }
            writer.flush().await.map_err(|e|RpcError::unknown(ErrorCode::Internal,format!("接收文件 flush 失败：{e}")))?;
            if !self.trust.is_current(&self.session) {return Err(RpcError::unknown(ErrorCode::MemberRevoked,"下载完成前成员已撤权。"));}
            Ok(DataReceipt{protocol:RPC_PROTOCOL,request_id:request.request_id,intent_id:None,
                bytes_transferred:self.bytes.load(Ordering::Relaxed),state:DataState::Completed,error:None})
        }).await.map_err(|_|RpcError::unknown(ErrorCode::DeadlineExceeded,"下载超时，未自动重放。"))?
    }
    pub async fn put(&mut self,request:DataRequest,reader:BoxReader)->std::result::Result<DataReceipt,RpcError> {
        let (intent_id,length)=match &request.operation {DataOperation::Write{intent_id,length,..}=>(intent_id.clone(),*length),
            DataOperation::ResumeWrite{intent_id,length,..}=>(intent_id.clone(),Some(*length)),_=>return Err(invalid("上传需要 write 操作。"))};
        let body=UploadBody {reader,remaining:length,bytes:self.bytes.clone(),done:false}.boxed_unsync();
        let (budget,message)=self.prepare(&request,body)?;
        let _flight=InFlight(&self.driver);
        transfer_timeout(budget,self.renewable,&self.bytes,async{
            let response=self.sender.send_request(message).await.map_err(|_|RpcError::unknown(ErrorCode::ConnectionClosed,"上传连接中断，请查询原意图收据。"))?;
            let status=response.status();
            let bytes=Limited::new(response.into_body(),MAX_RESPONSE_BYTES).collect().await
                .map_err(|_|RpcError::unknown(ErrorCode::InvalidResponse,"上传收据未完整收到，请查询原意图。"))?.to_bytes();
            if status!=StatusCode::OK {
                return Err(decode_response_error(&bytes));
            }
            let receipt:DataReceipt=serde_json::from_slice(&bytes).map_err(|_|RpcError::unknown(ErrorCode::InvalidResponse,"上传收据无效。"))?;
            if receipt.protocol!=RPC_PROTOCOL || receipt.request_id!=request.request_id || receipt.intent_id.as_deref()!=Some(intent_id.as_str()) {
                return Err(RpcError::unknown(ErrorCode::InvalidResponse,"上传收据与原请求不匹配。"));
            }
            if !self.trust.is_current(&self.session) {return Err(RpcError::unknown(ErrorCode::MemberRevoked,"上传返回前成员已撤权。"));}
            Ok(receipt)
        }).await.map_err(|_|RpcError::unknown(ErrorCode::DeadlineExceeded,"上传超时，请查询原意图收据。"))?
    }
    pub async fn close(&mut self) {self.used=true;self.driver.abort();let _=(&mut self.driver).await;}
}
impl Drop for DataClient {fn drop(&mut self){self.driver.abort();}}
async fn response_error(response:Response<Incoming>)->RpcError {
    match Limited::new(response.into_body(),MAX_RESPONSE_BYTES).collect().await {
        Ok(bytes)=>decode_response_error(&bytes.to_bytes()),
        Err(_)=>RpcError::unknown(ErrorCode::InvalidResponse,"数据错误响应无法读取。"),
    }
}
fn decode_response_error(bytes:&[u8])->RpcError {
    match serde_json::from_slice::<RpcResponse>(bytes) {
        Ok(RpcResponse::Error{error,..})=>error,
        _=>RpcError::unknown(ErrorCode::InvalidResponse,"数据入口返回无效响应。"),
    }
}

#[cfg(test)]
mod lease_tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn full_download_queue_cannot_erase_unknown_length_error() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let (_tx, changes) = tokio::sync::watch::channel(0);
        let body = receive_body(Box::new(io::Cursor::new(vec![1u8; CHUNK * 3])), None, None,
            now_ms() + 1_000, true, changes, slots.clone().acquire_owned().await.unwrap());
        // The first two chunks fill the queue. Leave the third blocked past
        // both the idle timeout and the old error-enqueue timeout.
        let _released = slots.acquire().await.unwrap();
        let error = body.collect().await.err().expect("timed out producer reported EOF");
        assert_eq!(error.downcast_ref::<RpcError>().unwrap().code, ErrorCode::DeadlineExceeded);
    }

    #[tokio::test(start_paused = true)]
    async fn unknown_length_clean_eof_is_preserved() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let (_tx, changes) = tokio::sync::watch::channel(0);
        let body = receive_body(Box::new(io::Cursor::new(b"abc")), None, None,
            now_ms() + 1_000, true, changes, slots.acquire_owned().await.unwrap());
        assert_eq!(body.collect().await.unwrap().to_bytes(), "abc");
    }

    #[tokio::test(start_paused = true)]
    async fn active_attachment_exceeds_five_minutes_but_stall_expires() {
        let bytes = AtomicU64::new(0);
        let work = async {
            for _ in 0..6 {
                tokio::time::sleep(Duration::from_secs(60)).await;
                bytes.fetch_add(1, Ordering::Relaxed);
            }
        };
        let deadline = Duration::from_secs(300);
        assert_eq!(transfer_timeout(deadline, true, &bytes, work).await, Ok(()));
        assert!(transfer_timeout(deadline, true, &bytes, std::future::pending::<()>()).await.is_err());
    }

    #[tokio::test]
    async fn payload_progress_extends_only_the_renewable_lease() {
        let bytes = AtomicU64::new(0);
        let idle = Duration::from_millis(40);
        let work = async {
            for _ in 0..6 {
                tokio::time::sleep(Duration::from_millis(10)).await;
                bytes.fetch_add(1, Ordering::Relaxed);
            }
        };
        assert_eq!(progress_timeout(idle, &bytes, work).await, Ok(()));
        assert!(progress_timeout(idle, &bytes, std::future::pending::<()>()).await.is_err());
        assert!(transfer_timeout(idle, false, &bytes, tokio::time::sleep(idle*2)).await.is_err());
    }
}
