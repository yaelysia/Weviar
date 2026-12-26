//! Native storage control and sequential data streams. Object identities are opaque;
//! OS paths and Android URIs stay in the platform which owns the resource.
use crate::{content::ContentOperation, identity::MemberRef, rpc::{ErrorCode, RpcError}};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{future::Future, pin::Pin};
use tokio::io::{AsyncRead, AsyncWrite};

mod receipt;
pub mod data;
pub mod fd;
pub use data::{DataClient, DataOperation, DataReceipt, DataRequest, DataState, TransferProgress};
pub use receipt::StorageDispatcher;

pub type StorageFuture<T = Value> = Pin<Box<dyn Future<Output = Result<T, RpcError>> + Send + 'static>>;
pub type BoxReader = Box<dyn AsyncRead + Unpin + Send + 'static>;
pub type BoxWriter = Box<dyn AsyncWrite + Unpin + Send + 'static>;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectRef {
    pub owner: MemberRef,
    pub root: String,
    pub grant_version: u64,
    pub object_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl ObjectRef {
    pub fn validate(&self) -> Result<(), RpcError> {
        if self.owner.validate().is_err() || !opaque(&self.root, 256)
            || !opaque(&self.object_id, 4096) || self.grant_version == 0
            || self.version.as_ref().is_some_and(|v| !opaque(v, 1024)) {
            return Err(invalid("存储对象引用无效。"));
        }
        Ok(())
    }
    pub fn validate_owner(&self, owner: &MemberRef) -> Result<(), RpcError> {
        self.validate()?;
        if &self.owner != owner { return Err(invalid("存储对象所属成员或入域代次不匹配。")); }
        Ok(())
    }
}

pub(crate) fn opaque(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}
pub(crate) fn identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= 128
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}
pub(crate) fn invalid(message: &str) -> RpcError {
    RpcError::before(ErrorCode::InvalidRequest, message)
}
fn name_valid(name: &str) -> bool {
    opaque(name, 1024) && name != "." && name != ".." && !name.contains(['/', '\\'])
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", deny_unknown_fields)]
pub enum StorageOperation {
    /// Desktop provider only. No arbitrary URL, path or installation action.
    #[serde(rename = "storage.android_release")]
    AndroidRelease {
        #[serde(default)] download: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")] alpha: Option<String>,
    },
    #[serde(rename = "storage.roots")]
    Roots,
    #[serde(rename = "storage.list")]
    List { reference: ObjectRef, #[serde(default)] after: Option<String>, #[serde(default)] limit: Option<u32>,
        #[serde(default)] query: Option<String>, #[serde(default)] sort: Option<String>, #[serde(default)] order: Option<String> },
    #[serde(rename = "storage.stat")]
    Stat { reference: ObjectRef },
    #[serde(rename = "storage.begin_write")]
    BeginWrite { parent: ObjectRef, name: String, #[serde(default)] mime_type: Option<String>,
        #[serde(default)] size: Option<u64>, intent_id: String },
    #[serde(rename = "storage.finish")]
    Finish { intent_id: String, bytes_written: u64 },
    #[serde(rename = "storage.abort")]
    Abort { intent_id: String },
    #[serde(rename = "storage.receipt")]
    Receipt { intent_id: String },
    #[serde(rename = "storage.mkdir")]
    Mkdir { parent: ObjectRef, name: String },
    #[serde(rename = "storage.copy")]
    Copy { request: Value },
    #[serde(rename = "storage.task.get")]
    TaskGet { id: String },
    #[serde(rename = "storage.task.cancel")]
    TaskCancel { id: String },
    #[serde(rename = "storage.task.resume")]
    TaskResume { id: String },
    #[serde(rename = "storage.request.receipt")]
    RequestReceipt { request_id: String },
}

impl StorageOperation {
    pub fn is_mutation(&self) -> bool {
        matches!(self, Self::BeginWrite { .. } | Self::Finish { .. } | Self::Abort { .. }
            | Self::Mkdir { .. } | Self::Copy { .. } | Self::TaskCancel { .. } | Self::TaskResume { .. })
    }
    pub fn validate(&self, local: &MemberRef) -> Result<(), RpcError> {
        match self {
            Self::List { reference, after, limit, query, sort, order } => {
                reference.validate_owner(local)?;
                if after.as_ref().is_some_and(|v| !opaque(v, 4096)) || *limit == Some(0)
                    || query.as_ref().is_some_and(|v| v.len() > 1024 || v.chars().any(char::is_control))
                    || sort.as_ref().is_some_and(|v| !["name", "type", "size", "modified"].contains(&v.as_str()))
                    || order.as_ref().is_some_and(|v| !["asc", "desc"].contains(&v.as_str())) {
                    return Err(invalid("存储分页参数无效。"));
                }
            }
            Self::Stat { reference } => reference.validate_owner(local)?,
            Self::BeginWrite { parent, name, mime_type, intent_id, .. } => {
                parent.validate_owner(local)?;
                if !name_valid(name) || !identifier(intent_id)
                    || mime_type.as_ref().is_some_and(|v| !opaque(v, 256)) {
                    return Err(invalid("文件创建参数无效。"));
                }
            }
            Self::Mkdir { parent, name } => {
                parent.validate_owner(local)?;
                if !name_valid(name) { return Err(invalid("目录名称无效。")); }
            }
            Self::Finish { intent_id, .. } | Self::Abort { intent_id } | Self::Receipt { intent_id } => {
                if !identifier(intent_id) { return Err(invalid("文件意图标识无效。")); }
            }
            Self::RequestReceipt { request_id } => {
                if !identifier(request_id) { return Err(invalid("请求收据标识无效。")); }
            }
            Self::TaskGet { id } | Self::TaskCancel { id } | Self::TaskResume { id } => {
                if !identifier(id) { return Err(invalid("任务标识无效。")); }
            }
            Self::Copy { request } => {
                if !request.is_object() { return Err(invalid("复制请求必须为对象。")); }
            }
            Self::Roots | Self::AndroidRelease { .. } => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct StorageContext {
    #[serde(rename = "caller")]
    pub member: MemberRef,
    pub owner_account: String,
    pub request_id: String,
    pub deadline_unix_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadRequest {
    pub reference: ObjectRef,
    #[serde(default)] pub offset: u64,
    #[serde(default)] pub length: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteRequest {
    pub intent_id: String,
    #[serde(default)] pub offset: u64,
    #[serde(default)] pub length: Option<u64>,
}

pub struct ReadStream {
    pub reader: BoxReader,
    /// None means an EOF-terminated sequential stream, not a zero length file.
    pub length: Option<u64>,
}
/// A regular-file writer can identify the exact descriptor it flushed.
/// Pipe-backed documents need a content check after close instead.
pub trait StorageWriter: AsyncWrite + Unpin + Send {
    fn file(&self) -> Option<&tokio::fs::File> { None }
}
impl StorageWriter for tokio::fs::File {
    fn file(&self) -> Option<&tokio::fs::File> { Some(self) }
}
pub struct WriteStream { pub writer: Box<dyn StorageWriter> }

/// One registered provider owned by this node. The context is constructed from
/// authenticated TLS, never from remote JSON. Every platform open revalidates
/// its current grant/enabled state and binds write intents to context.member.
pub trait StorageProvider: Send + Sync + 'static {
    fn control(&self, context: StorageContext, operation: StorageOperation) -> StorageFuture;
    fn content(&self, _context: StorageContext, _operation: ContentOperation) -> StorageFuture {
        Box::pin(async { Err(RpcError::before(ErrorCode::UnsupportedCapability, "内容能力未登记。")) })
    }
    fn open_read(&self, context: StorageContext, request: ReadRequest) -> StorageFuture<ReadStream>;
    /// A write starts once at offset zero. Providers must not reopen/truncate an
    /// already streaming, completed or uncertain intent, including after restart.
    fn open_write(&self, context: StorageContext, request: WriteRequest) -> StorageFuture<WriteStream>;
    /// Local witness for external document providers. Only the bytes actually
    /// accepted by the stream are counted, even on disconnect or cancellation.
    fn witness_write(&self, _context: StorageContext, _intent_id: String)
        -> Option<Box<dyn FnOnce(u64, String, Option<String>) -> StorageFuture<()> + Send>> { None }
    /// Providers opt in separately. Open the existing private object without
    /// truncation and verify the complete prefix on the same descriptor.
    fn resume_write(&self, _context: StorageContext, _request: WriteRequest, _previous: String,
        _prefix_sha256: String) -> StorageFuture<WriteStream> {
        Box::pin(async { Err(RpcError::before(ErrorCode::UnsupportedCapability,"此存储不支持安全续写。")) })
    }
}

pub fn capability_entries() -> Vec<Value> {
    ["storage.roots", "storage.list", "storage.stat", "storage.begin_write", "storage.finish",
        "storage.abort", "storage.receipt", "storage.mkdir", "storage.request.receipt",
        "content.receive", "content.inbox", "content.mark_read", "content.receipt"].into_iter()
        .map(|id| serde_json::json!({"id":id,"description":"成员授权范围内的存储与内容能力",
            "streaming":id.starts_with("storage.")})).collect()
}
