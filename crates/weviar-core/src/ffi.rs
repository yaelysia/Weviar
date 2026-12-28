//! Coarse business calls shared by the Android UI and its debug harness.

use std::sync::Arc;

use crate::{network::NativeNode, content::ContentOperation,
    android_control::{AndroidControlContext, AndroidControlFuture, AndroidControlProvider},
    assistant::{AssistantContext, AssistantFuture, AssistantOperation, AssistantProvider},
    rpc::{ErrorCode, RpcError, MAX_RESPONSE_BYTES},
    storage::{StorageContext, StorageOperation, StorageProvider, StorageFuture, ReadRequest, WriteRequest, ReadStream, WriteStream}};
pub use crate::storage::fd::NativeFd;
use serde_json::{json, Value};

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum CoreError {
    #[error("{detail}")]
    Operation { detail: String },
}

impl From<anyhow::Error> for CoreError {
    fn from(error: anyhow::Error) -> Self {
        Self::Operation {
            detail: format!("{error:#}"),
        }
    }
}

#[derive(uniffi::Object)]
pub struct NativeCore {
    node: Arc<NativeNode>,
}

#[uniffi::export]
impl NativeCore {
    #[uniffi::constructor]
    pub fn new(state_dir: String, name: String) -> Result<Arc<Self>, CoreError> {
        Ok(Arc::new(Self {
            node: NativeNode::open(&state_dir, &name)?,
        }))
    }

    pub fn start(&self, options_json: String) -> Result<String, CoreError> {
        self.node.start(&options_json).map_err(Into::into)
    }

    pub fn status(&self) -> Result<String, CoreError> {
        self.node.status().map_err(Into::into)
    }

    pub fn install_roster(&self, proof_json: String) -> Result<String, CoreError> {
        self.node.install_roster(&proof_json).map_err(Into::into)
    }

    pub fn native_request_join(&self) -> Result<String, CoreError> {
        self.node.request_join().map_err(Into::into)
    }

    pub fn native_cancel_join_request(&self) -> Result<String, CoreError> {
        self.node.cancel_join_request().map_err(Into::into)
    }

    pub fn native_refresh_membership(&self) -> Result<String, CoreError> {
        self.node.refresh_membership().map_err(Into::into)
    }

    pub fn native_network_changed(&self) -> Result<String, CoreError> {
        self.node.network_changed().map_err(Into::into)
    }

    pub fn native_update_platform_status(&self, snapshot_json: String) -> Result<String, CoreError> {
        self.node.update_platform_status(&snapshot_json).map_err(Into::into)
    }

    pub fn call(&self, target_json: String, request_json: String) -> Result<String, CoreError> {
        self.node.call(&target_json, &request_json).map_err(Into::into)
    }

    /// Pull one sender-owned, versioned attachment into a private staging FD.
    /// The platform publishes only after verifying the size and syncing it.
    pub fn native_receive_attachment(
        &self, sender_json: String, object_json: String, request_id: String, output: NativeFd,
    ) -> Result<u64, CoreError> {
        use crate::storage::{DataOperation, DataRequest, DataState, ObjectRef};
        let receive = || -> anyhow::Result<u64> {
            let member = serde_json::from_str(&sender_json)?;
            let object: ObjectRef = serde_json::from_str(&object_json)?;
            object.validate_owner(&member)?;
            anyhow::ensure!(object.version.is_some(), "附件缺少文件版本。");
            let target = crate::network::CallTarget {
                member, direct_addresses: vec![], relay_url: None, via_member: None,
            };
            let request = DataRequest::new(request_id, DataOperation::Read {
                object, offset: 0, length: output.length,
            // Compatibility deadline for v1 peers without progress leases.
            }, std::time::Duration::from_secs(24 * 60 * 60));
            let receipt = self.node.receive_attachment(target, request, output.into_writer()?.writer)?;
            anyhow::ensure!(receipt.state == DataState::Completed, "附件未完整接收。");
            Ok(receipt.bytes_transferred)
        };
        receive().map_err(Into::into)
    }

    /// Register once for the service-owned core. The platform owns grants and
    /// opaque references; Rust owns every detached FD returned by the callback.
    pub fn native_set_storage(&self, provider: Box<dyn PlatformStorage>) -> Result<(), CoreError> {
        self.node.set_storage_provider(Arc::new(ForeignStorage { provider: Arc::from(provider) })).map_err(Into::into)
    }

    pub fn native_storage_changed(&self) {
        self.node.storage_changed();
    }

    pub fn native_set_android_control(&self, provider: Box<dyn PlatformAndroidControl>) -> Result<(), CoreError> {
        self.node.set_android_control_provider(Arc::new(ForeignAndroidControl {provider:Arc::from(provider)}))
            .map_err(Into::into)
    }

    /// Phone-side notification receiver. Only assistant.notify and
    /// assistant.withdraw are accepted from active desktop members.
    pub fn native_set_assistant(&self, provider: Box<dyn PlatformAssistant>) -> Result<(), CoreError> {
        self.node.set_phone_assistant_provider(Arc::new(ForeignAssistant { provider: Arc::from(provider) }))
            .map_err(Into::into)
    }

    pub fn native_android_control_changed(&self) {
        self.node.android_control_changed();
    }

    pub fn native_android_control_status(&self) -> Result<String, CoreError> {
        self.node.android_control_status().map_err(Into::into)
    }

    pub fn stop(&self) -> Result<(), CoreError> {
        self.node.stop().map_err(Into::into)
    }
}

#[uniffi::export(callback_interface)]
pub trait PlatformStorage: Send + Sync {
    fn control(&self, request_json: String) -> String;
    fn open_read(&self, request_json: String) -> Result<NativeFd, CoreError>;
    fn open_write(&self, request_json: String) -> Result<NativeFd, CoreError>;
}
struct ForeignStorage { provider: Arc<dyn PlatformStorage> }

#[uniffi::export(callback_interface)]
pub trait PlatformAndroidControl: Send + Sync {
    fn control(&self, request_json: String) -> String;
    fn stop(&self);
}
struct ForeignAndroidControl { provider: Arc<dyn PlatformAndroidControl> }

#[uniffi::export(callback_interface)]
pub trait PlatformAssistant: Send + Sync {
    fn control(&self, request_json: String) -> String;
}
struct ForeignAssistant { provider: Arc<dyn PlatformAssistant> }
impl AssistantProvider for ForeignAssistant {
    fn call(&self, context: AssistantContext, operation: AssistantOperation) -> AssistantFuture {
        if !matches!(
            &operation,
            AssistantOperation::Notify { .. } | AssistantOperation::Withdraw { .. }
        ) {
            return Box::pin(async {
                Err(RpcError::before(
                    ErrorCode::UnsupportedCapability,
                    "该中控能力仅由电脑提供。",
                ))
            });
        }
        let provider = self.provider.clone();
        let mut request = serde_json::to_value(&context).expect("assistant context serializable");
        request["operation"] = serde_json::to_value(&operation).expect("assistant operation serializable");
        let request = request.to_string();
        Box::pin(async move {
            let text = tokio::task::spawn_blocking(move || provider.control(request))
                .await
                .map_err(platform_error)?;
            platform_result(text)
        })
    }
}
impl AndroidControlProvider for ForeignAndroidControl {
    fn control(&self, context: AndroidControlContext, operation: Value) -> AndroidControlFuture {
        let provider = self.provider.clone();
        let mut request = serde_json::to_value(context).expect("control context serializable");
        request["operation"] = operation;
        let request = request.to_string();
        Box::pin(async move {
            android_platform_result(tokio::task::spawn_blocking(move || provider.control(request))
                .await.map_err(platform_error)?)
        })
    }
    fn stop(&self) { self.provider.stop(); }
}

fn envelope(context: &StorageContext, operation: Value) -> String {
    let mut value = serde_json::to_value(context).expect("storage context serializable");
    value["operation"] = operation;
    serde_json::to_string(&value).expect("storage envelope serializable")
}
fn android_platform_result(text: String) -> Result<Value,RpcError> {
    let result = platform_result(&text);
    result.map_err(|mut error| {
        // Android's platform reasons are not storage error names. Preserve the
        // SDK's before/unknown boundary while mapping its concrete failures.
        if let Ok(value) = serde_json::from_str::<Value>(&text) {
            error.code = match value["error"]["code"].as_str().unwrap_or("") {
                "session_ended" | "interrupted" => ErrorCode::Cancelled,
                "deadline_exceeded" => ErrorCode::DeadlineExceeded,
                "stale_observation" | "precondition_failed" | "busy" => ErrorCode::Conflict,
                "accessibility_not_granted" | "sharing_disabled" | "locked" | "screen_off" |
                "accessibility_not_connected" | "display_unavailable" | "action_unavailable" =>
                    ErrorCode::CapabilityUnavailable,
                "invalid_operation" | "invalid_action" | "invalid_node_ref" |
                "invalid_coordinate" | "invalid_duration" => ErrorCode::InvalidRequest,
                _ => error.code,
            };
        }
        error
    })
}

fn platform_error(error: impl std::fmt::Display) -> RpcError {
    RpcError::unknown(ErrorCode::Internal, format!("平台存储调用失败：{error}"))
}
fn platform_callback_error(error: CoreError) -> RpcError {
    let CoreError::Operation { detail } = error;
    match serde_json::from_str::<Value>(&detail) {
        Ok(value) if value.get("code").is_some() =>
            platform_result(json!({"ok":false,"error":value}).to_string()).unwrap_err(),
        Ok(value) if value.get("error").is_some() =>
            platform_result(json!({"ok":false,"error":value["error"]}).to_string()).unwrap_err(),
        _ => platform_error(detail),
    }
}
fn platform_result(text: impl AsRef<str>) -> Result<Value,RpcError> {
    let text = text.as_ref();
    if text.len()>MAX_RESPONSE_BYTES {
        return Err(RpcError::unknown(ErrorCode::PayloadTooLarge,"平台存储响应超过限制。"));
    }
    let value:Value=serde_json::from_str(&text).map_err(platform_error)?;
    if value["ok"]==true {
        return value.get("result").cloned().ok_or_else(||platform_error("缺少 result。"));
    }
    let error=&value["error"];
    let code=match error["code"].as_str().unwrap_or("internal") {
        "invalid_request"=>ErrorCode::InvalidRequest,
        "unsupported_capability"|"unsupported"=>ErrorCode::UnsupportedCapability,
        "permission_denied"=>ErrorCode::PermissionDenied,
        "grant_revoked"=>ErrorCode::GrantRevoked,
        "capability_unavailable"|"unavailable"=>ErrorCode::CapabilityUnavailable,
        "conflict"|"stale_reference"|"snapshot_expired"|"invalid_state"=>ErrorCode::Conflict,
        "request_conflict"=>ErrorCode::RequestConflict,
        "not_found"=>ErrorCode::NotFound,
        "result_unknown"|"unknown"|"incomplete"|"cleanup_failed"=>ErrorCode::ResultUnknown,
        "payload_too_large"=>ErrorCode::PayloadTooLarge,
        "cancelled"=>ErrorCode::Cancelled,
        _=>ErrorCode::Internal,
    };
    let message=error["message"].as_str().unwrap_or("平台存储操作失败。").to_owned();
    if error["execution"]=="unknown" || code==ErrorCode::ResultUnknown {
        Err(RpcError::unknown(code,message))
    } else {Err(RpcError::before(code,message))}
}
impl StorageProvider for ForeignStorage {
    fn control(&self, context:StorageContext, operation:StorageOperation)->StorageFuture {
        let provider=self.provider.clone();
        let request=envelope(&context,serde_json::to_value(operation).expect("storage operation serializable"));
        Box::pin(async move {
            platform_result(tokio::task::spawn_blocking(move||provider.control(request)).await.map_err(platform_error)?)
        })
    }
    fn content(&self, context:StorageContext, operation:ContentOperation)->StorageFuture {
        let provider=self.provider.clone();
        let request=envelope(&context,serde_json::to_value(operation).expect("content operation serializable"));
        Box::pin(async move {
            platform_result(tokio::task::spawn_blocking(move||provider.control(request)).await.map_err(platform_error)?)
        })
    }
    fn open_read(&self,context:StorageContext,request:ReadRequest)->StorageFuture<ReadStream> {
        let provider=self.provider.clone();
        let request=envelope(&context,json!({"method":"storage.open_read","reference":request.reference,
            "offset":request.offset,"length":request.length}));
        Box::pin(async move {
            tokio::task::spawn_blocking(move||provider.open_read(request)).await.map_err(platform_error)?
                .map_err(platform_callback_error)?.into_reader()
        })
    }
    fn witness_write(&self, context: StorageContext, intent_id: String)
        -> Option<Box<dyn FnOnce(u64, String, Option<String>) -> StorageFuture<()> + Send>> {
        let provider = self.provider.clone();
        Some(Box::new(move |bytes, digest, writer_stamp| {
            // Internal provider callback only, not a remotely callable operation.
            let request = envelope(&context, json!({"method":"storage.write_closed",
                "intent_id":intent_id, "bytes":bytes, "digest":digest, "writer_stamp":writer_stamp}));
            Box::pin(async move {
                platform_result(tokio::task::spawn_blocking(move || provider.control(request))
                    .await.map_err(platform_error)?).map(|_| ())
            })
        }))
    }
    fn resume_write(&self,context:StorageContext,request:WriteRequest,previous:String,hash:String)->StorageFuture<WriteStream> {
        let provider=self.provider.clone();
        let offset=request.offset;
        let input=envelope(&context,json!({"method":"storage.resume_write","intent_id":request.intent_id,
            "offset":offset,"length":request.length,"previous":previous}));
        Box::pin(async move {
            tokio::task::spawn_blocking(move||provider.open_write(input)).await.map_err(platform_error)?
                .map_err(platform_callback_error)?.into_verified_append(offset,&hash).await
        })
    }
    fn open_write(&self,context:StorageContext,request:WriteRequest)->StorageFuture<WriteStream> {
        let provider=self.provider.clone();
        let request=envelope(&context,json!({"method":"storage.open_write","intent_id":request.intent_id,
            "offset":request.offset,"length":request.length}));
        Box::pin(async move {
            tokio::task::spawn_blocking(move||provider.open_write(request)).await.map_err(platform_error)?
                .map_err(platform_callback_error)?.into_writer()
        })
    }
}

#[cfg(test)]
mod storage_callback_tests {
    use super::*;
    #[test]
    fn typed_platform_failures_keep_their_execution_state() {
        let error=platform_callback_error(CoreError::Operation {detail:json!({
            "code":"grant_revoked","message":"fixture grant removed","execution":"not_started"}).to_string()});
        assert_eq!(error.code,ErrorCode::GrantRevoked);
        assert_eq!(error.execution,crate::rpc::ExecutionState::NotStarted);
        let error=platform_callback_error(CoreError::Operation {detail:json!({
            "code":"cleanup_failed","message":"fixture cleanup uncertain","execution":"unknown"}).to_string()});
        assert_eq!(error.code,ErrorCode::ResultUnknown);
        assert_eq!(error.execution,crate::rpc::ExecutionState::Unknown);
        let error=platform_result(json!({"ok":false,"error":{"code":"payload_too_large","message":"bounded"}}).to_string()).unwrap_err();
        assert_eq!(error.code,ErrorCode::PayloadTooLarge);
    }
}

#[cfg(test)]
mod android_callback_tests {
    use super::*;
    #[test]
    fn android_callback_errors_preserve_system_and_execution_states() {
        for (code, expected, execution) in [
            ("session_ended", ErrorCode::Cancelled, "not_started"),
            ("deadline_exceeded", ErrorCode::DeadlineExceeded, "unknown"),
            ("stale_observation", ErrorCode::Conflict, "not_started"),
            ("locked", ErrorCode::CapabilityUnavailable, "not_started"),
        ] {
            let result=android_platform_result(json!({"ok":false,
                "error":{"code":code,"message":"synthetic platform reason","execution":execution}}).to_string()).unwrap_err();
            assert_eq!(result.code,expected);
            assert_eq!(result.execution,if execution=="unknown" {
                crate::rpc::ExecutionState::Unknown
            } else {crate::rpc::ExecutionState::NotStarted});
        }
    }
}

#[cfg(test)]
mod assistant_callback_tests {
    use super::*;
    use crate::assistant::AssistantNoticeKind;
    use std::sync::Mutex;

    struct Callback(Mutex<Option<String>>);
    impl PlatformAssistant for Callback {
        fn control(&self, request_json: String) -> String {
            let request: Value = serde_json::from_str(&request_json).unwrap();
            assert_eq!(request["operation"]["method"], "assistant.notify");
            assert_eq!(request["member"]["endpoint"], "a".repeat(64));
            *self.0.lock().unwrap() = Some(request_json);
            json!({"ok":true,"result":{"shown":false,"reason":"系统通知已关闭"}}).to_string()
        }
    }

    #[test]
    fn platform_assistant_round_trips_notify_and_rejects_control_operations() {
        let callback = Arc::new(Callback(Mutex::new(None)));
        let provider = ForeignAssistant { provider: callback.clone() };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let context = AssistantContext {
            member: crate::identity::MemberRef {
                endpoint: "a".repeat(64),
                member: "b".repeat(64),
                incarnation: "c".repeat(32),
            },
            owner_account: "fixture".into(),
            request_id: "req".into(),
            deadline_unix_ms: 1,
        };
        let notify = AssistantOperation::Notify {
            id: "n1".into(),
            kind: AssistantNoticeKind::Message,
            session: "s".repeat(32),
            title: "标题".into(),
            summary: "摘要".into(),
        };
        let result = runtime.block_on(provider.call(context.clone(), notify)).unwrap();
        assert_eq!(result["shown"], false);
        assert_eq!(result["reason"], "系统通知已关闭");
        assert!(callback.0.lock().unwrap().is_some());
        let error = runtime.block_on(provider.call(context, AssistantOperation::Status {})).unwrap_err();
        assert_eq!(error.code, ErrorCode::UnsupportedCapability);
    }
}
