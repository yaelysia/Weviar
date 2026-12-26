//! Durable request claims. A pending claim is deliberately not replayable:
//! a crash may have crossed the platform side effect before its receipt arrived.
use super::{data::{DataReceipt, DataState}, identifier, invalid, StorageContext, StorageOperation, StorageProvider};
use crate::{content::ContentOperation, identity::MemberRef, rpc::{ErrorCode, RpcError, MAX_RESPONSE_BYTES},
    request_receipt::{digest, persist, read_record, Record}};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fs, path::{Path, PathBuf}, sync::{Arc, Mutex}};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

#[derive(Serialize, Deserialize)]
struct IntentIndex { request_id: String, fingerprint: String }

pub(crate) enum Claim { New, Existing(std::result::Result<Value, RpcError>) }

pub struct StorageDispatcher {
    pub(crate) local: MemberRef,
    pub(crate) provider: Arc<dyn StorageProvider>,
    directory: PathBuf,
    journal: Mutex<()>,
    changed: watch::Sender<u64>,
    data_slots: Arc<Semaphore>,
    active_writes: Mutex<BTreeMap<String, watch::Sender<bool>>>,
}

fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError::unknown(ErrorCode::Internal, format!("存储收据不可用：{error}"))
}
impl StorageDispatcher {
    pub fn new(local: MemberRef, state_dir: impl AsRef<Path>, provider: Arc<dyn StorageProvider>) -> Result<Self> {
        local.validate()?;
        let directory = state_dir.as_ref().join("native-storage-receipts");
        fs::create_dir_all(&directory)?;
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        }
        let (changed, _) = watch::channel(0);
        Ok(Self { local, provider, directory, journal: Mutex::new(()), changed,
            data_slots: Arc::new(Semaphore::new(4)), active_writes: Mutex::new(BTreeMap::new()) })
    }
    /// Called for platform grant/enabled changes and local stop. It invalidates
    /// current streams; a new open still has to pass the provider's grant check.
    pub fn changed(&self) { self.changed.send_modify(|value| *value = value.wrapping_add(1)); }
    pub(crate) fn changes(&self) -> watch::Receiver<u64> { self.changed.subscribe() }
    pub(crate) fn data_slot(&self) -> std::result::Result<OwnedSemaphorePermit, RpcError> {
        self.data_slots.clone().try_acquire_owned().map_err(|_| RpcError::before(
            ErrorCode::CapabilityUnavailable, "原生数据流并发已达到上限。"))
    }
    fn record_path(&self, caller: &MemberRef, request_id: &str) -> Result<PathBuf> {
        Ok(self.directory.join(format!("request-{}.json", digest(&(caller, request_id))?)))
    }
    fn intent_key(caller: &MemberRef, intent_id: &str) -> Result<String> { digest(&(caller, intent_id)) }
    fn index_path(&self, caller: &MemberRef, intent_id: &str) -> Result<PathBuf> {
        Ok(self.directory.join(format!("intent-{}.json", Self::intent_key(caller,intent_id)?)))
    }
    pub(crate) fn claim(&self, context: &StorageContext, operation: &impl Serialize) -> std::result::Result<Claim, RpcError> {
        let _guard = self.journal.lock().map_err(internal)?;
        self.claim_locked(context, operation)
    }
    fn claim_locked(&self, context: &StorageContext, operation: &impl Serialize) -> std::result::Result<Claim, RpcError> {
        if !identifier(&context.request_id) { return Err(invalid("request_id 无效。")); }
        let path = self.record_path(&context.member, &context.request_id).map_err(internal)?;
        let fingerprint = digest(operation).map_err(internal)?;
        if let Some(record) = read_record(&path).map_err(internal)? {
            if record.caller != context.member || record.request_id != context.request_id
                || record.fingerprint != fingerprint {
                return Err(RpcError::before(ErrorCode::RequestConflict, "同一 request_id 已用于不同参数。"));
            }
            return Ok(Claim::Existing(record.response.unwrap_or_else(|| Err(RpcError::unknown(
                ErrorCode::ResultUnknown, "原请求已受理但结果未知；请查询原意图，不自动重放。")))));
        }
        persist(&path, &Record { version:1, caller:context.member.clone(), request_id:context.request_id.clone(),
            fingerprint, response:None }).map_err(internal)?;
        Ok(Claim::New)
    }
    pub(crate) fn complete(&self, context: &StorageContext, response: std::result::Result<Value, RpcError>)
        -> std::result::Result<Value, RpcError> {
        let _guard = self.journal.lock().map_err(internal)?;
        let path = self.record_path(&context.member, &context.request_id).map_err(internal)?;
        let mut record = read_record(&path).map_err(internal)?.ok_or_else(|| internal("缺少已受理请求。"))?;
        // A provider cannot expand a persistent receipt beyond the control bound.
        let encoded = serde_json::to_vec(&response).map_err(internal)?;
        let response = if encoded.len() > MAX_RESPONSE_BYTES - 4096 {
            Err(RpcError::unknown(ErrorCode::PayloadTooLarge, "平台收据超过控制面大小限制。"))
        } else { response };
        record.response = Some(response.clone());
        persist(&path, &record).map_err(internal)?;
        response
    }
    fn request_receipt(&self, member: &MemberRef, request_id: &str) -> std::result::Result<Value, RpcError> {
        let _guard = self.journal.lock().map_err(internal)?;
        let path = self.record_path(member, request_id).map_err(internal)?;
        let Some(record) = read_record(&path).map_err(internal)? else {
            return Ok(json!({"request_id":request_id,"state":"not_found"}));
        };
        Ok(match record.response {
            Some(Ok(result)) => json!({"request_id":request_id,"state":"completed","result":result}),
            Some(Err(error)) => json!({"request_id":request_id,"state":"completed","error":error}),
            None => json!({"request_id":request_id,"state":"unknown"}),
        })
    }
    pub async fn control(self: &Arc<Self>, context: StorageContext, operation: StorageOperation)
        -> std::result::Result<Value, RpcError> {
        operation.validate(&self.local)?;
        if let StorageOperation::RequestReceipt { request_id } = &operation {
            return self.request_receipt(&context.member, request_id);
        }
        if let StorageOperation::Receipt { intent_id } = &operation {
            let mut result = self.provider.control(context.clone(), operation.clone()).await?;
            if let Some(value) = result.as_object_mut() {
                value.insert("stream_receipt".into(), self.stream_receipt(&context.member, intent_id)?);
            }
            return Ok(result);
        }
        // Completed requests can return their durable receipt without reopening
        // an object. A provider still authorizes every new operation/open.
        if operation.is_mutation() {
            match self.claim(&context, &json!({"storage":operation}))? {
                Claim::Existing(result) => return result,
                Claim::New => {}
            }
        }
        if let StorageOperation::Finish { intent_id, bytes_written } = &operation {
            let stream = self.stream_receipt(&context.member, intent_id)?;
            let receipt: DataReceipt = match serde_json::from_value(stream) {
                Ok(receipt) => receipt,
                Err(_) => return self.complete(&context, Err(invalid("文件流尚无可确认的完成回执。"))),
            };
            if receipt.state != DataState::Completed || receipt.bytes_transferred != *bytes_written {
                return self.complete(&context, Err(RpcError::unknown(ErrorCode::ResultUnknown,
                    "文件流尚未确认完成或字节数不一致；请查询原收据。")));
            }
        }
        if let StorageOperation::Abort { intent_id } = &operation {
            let key = Self::intent_key(&context.member, intent_id).map_err(internal)?;
            if let Some(sender) = self.active_writes.lock().map_err(internal)?.get(&key) { let _ = sender.send(true); }
        }
        let mutation = operation.is_mutation();
        let result = self.provider.control(context.clone(), operation).await;
        if mutation { self.complete(&context, result) } else { result }
    }
    pub async fn content(self: &Arc<Self>, context: StorageContext, operation: ContentOperation)
        -> std::result::Result<Value, RpcError> {
        operation.validate()?;
        let mutation = operation.is_mutation();
        if mutation {
            match self.claim(&context, &json!({"content":operation}))? {
                Claim::Existing(result) => return result,
                Claim::New => {}
            }
        }
        let result = self.provider.content(context.clone(), operation).await;
        if mutation { self.complete(&context, result) } else { result }
    }
    pub(crate) fn claim_write(&self, context: &StorageContext, intent_id: &str, operation: &impl Serialize, prior: Option<(&str,u64)>)
        -> std::result::Result<Claim, RpcError> {
        let _guard = self.journal.lock().map_err(internal)?;
        let path = self.index_path(&context.member, intent_id).map_err(internal)?;
        let fingerprint = digest(operation).map_err(internal)?;
        if path.try_exists().map_err(internal)? {
            let bytes = fs::read(&path).map_err(internal)?;
            if bytes.len() > 4096 { return Err(internal("文件意图索引超过限制。")); }
            let index: IntentIndex = serde_json::from_slice(&bytes).map_err(internal)?;
            if let Some((previous,offset)) = prior.filter(|_| index.request_id != context.request_id) {
                let conflict = || RpcError::before(ErrorCode::RequestConflict,"原数据流尚未停止或续写位置已变化。");
                if index.request_id != previous { return Err(conflict()); }
                let old = read_record(&self.record_path(&context.member,previous).map_err(internal)?)
                    .map_err(internal)?.ok_or_else(conflict)?;
                if old.fingerprint != index.fingerprint || old.caller != context.member { return Err(conflict()); }
                let receipt: DataReceipt = serde_json::from_value(old.response.and_then(Result::ok)
                    .ok_or_else(conflict)?).map_err(|_| conflict())?;
                if receipt.request_id != previous || receipt.intent_id.as_deref() != Some(intent_id)
                    || receipt.state == DataState::Completed || receipt.bytes_transferred != offset {
                    return Err(conflict());
                }
                // Keep the old request receipt immutable. A crash between the
                // two writes can leave an unexecuted claim, never a replay.
                let claim = self.claim_locked(context,operation)?;
                if matches!(claim, Claim::New) {
                    persist(&path,&IntentIndex { request_id:context.request_id.clone(),fingerprint }).map_err(internal)?;
                }
                return Ok(claim);
            }
            if prior.is_none() && index.request_id != context.request_id && index.fingerprint == fingerprint {
                // Older nodes saved the index before rejecting a reused request
                // ID. Only repair when its actual claim proves a different
                // operation owns that ID. Missing or pending matching claims
                // must never cause a new write to an uncertain stream.
                let path_old = self.record_path(&context.member, &index.request_id).map_err(internal)?;
                if read_record(&path_old).map_err(internal)?.is_some_and(|old|
                    old.caller == context.member && old.request_id == index.request_id
                    && old.fingerprint != index.fingerprint)
                {
                    let claim = self.claim_locked(context, operation)?;
                    persist(&path,&IntentIndex {request_id:context.request_id.clone(),fingerprint}).map_err(internal)?;
                    return Ok(claim);
                }
            }
            if index.request_id != context.request_id || index.fingerprint != fingerprint {
                return Err(RpcError::before(ErrorCode::RequestConflict,
                    "该文件意图已关联原数据请求；请查询收据，不能重新打开写入。"));
            }
        } else {
            if prior.is_some() { return Err(invalid("续写缺少原文件意图。")); }
            // Register the request first. A conflicting request must not
            // publish an index for a different file. If only the claim
            // survived a crash, the same request repairs the index without
            // re-opening the stream.
            let claim=self.claim_locked(context,operation)?;
            persist(&path, &IntentIndex { request_id:context.request_id.clone(), fingerprint }).map_err(internal)?;
            return Ok(claim);
        }
        self.claim_locked(context, operation)
    }
    pub(crate) fn stream_receipt(&self, member: &MemberRef, intent_id: &str) -> std::result::Result<Value, RpcError> {
        let _guard = self.journal.lock().map_err(internal)?;
        let path = self.index_path(member, intent_id).map_err(internal)?;
        if !path.try_exists().map_err(internal)? { return Ok(Value::Null); }
        let bytes = fs::read(path).map_err(internal)?;
        if bytes.len() > 4096 { return Err(internal("文件意图索引超过限制。")); }
        let index: IntentIndex = serde_json::from_slice(&bytes).map_err(internal)?;
        let record = read_record(&self.record_path(member, &index.request_id).map_err(internal)?).map_err(internal)?;
        if let Some(row)=&record {
            if row.caller!=*member || row.request_id!=index.request_id || row.fingerprint!=index.fingerprint {
                return Ok(Value::Null);
            }
        }
        Ok(match record.and_then(|record|record.response) {
            Some(Ok(result)) if result["request_id"]==index.request_id && result["intent_id"]==intent_id => result,
            Some(Ok(_)) => Value::Null,
            Some(Err(error)) => json!({"request_id":index.request_id,"intent_id":intent_id,"state":"unknown","error":error}),
            None => json!({"request_id":index.request_id,"intent_id":intent_id,"state":"unknown"}),
        })
    }
    pub(crate) fn active_write(self: &Arc<Self>, member: &MemberRef, intent_id: &str)
        -> std::result::Result<(ActiveWrite, watch::Receiver<bool>), RpcError> {
        let key = Self::intent_key(member,intent_id).map_err(internal)?;
        let (sender, receiver) = watch::channel(false);
        let mut active = self.active_writes.lock().map_err(internal)?;
        if active.contains_key(&key) {
            return Err(RpcError::before(ErrorCode::RequestConflict,"原文件仍在写入。"));
        }
        active.insert(key.clone(),sender);
        Ok((ActiveWrite { storage:self.clone(), key }, receiver))
    }
}
pub(crate) struct ActiveWrite { storage: Arc<StorageDispatcher>, key: String }
impl Drop for ActiveWrite {
    fn drop(&mut self) { if let Ok(mut active) = self.storage.active_writes.lock() { active.remove(&self.key); } }
}

#[cfg(test)]
mod shared_journal_tests {
    use super::*;
    use crate::storage::{ReadRequest, ReadStream, StorageFuture, WriteRequest, WriteStream};
    struct UnusedProvider;
    impl StorageProvider for UnusedProvider {
        fn control(&self, _: StorageContext, _: StorageOperation) -> StorageFuture { panic!("journal test never calls platform") }
        fn open_read(&self, _: StorageContext, _: ReadRequest) -> StorageFuture<ReadStream> { panic!("unused") }
        fn open_write(&self, _: StorageContext, _: WriteRequest) -> StorageFuture<WriteStream> { panic!("unused") }
    }
    #[test]
    fn request_conflict_does_not_bind_another_file() {
        let temp=tempfile::tempdir().unwrap();
        let member=MemberRef {endpoint:"11".repeat(32),member:"22".repeat(32),incarnation:"33".repeat(16)};
        let mut ctx=StorageContext {member:member.clone(),owner_account:"fixture".into(),request_id:"r".into(),deadline_unix_ms:1};
        let storage=StorageDispatcher::new(member.clone(),temp.path(),Arc::new(UnusedProvider)).unwrap();
        let op=|file:&str|json!({"stream_write":{"intent_id":file}});
        assert!(matches!(storage.claim_write(&ctx,"a",&op("a"),None),Ok(Claim::New)));
        storage.complete(&ctx,Ok(json!({"request_id":"r","intent_id":"a","state":"completed"}))).unwrap();
        assert!(storage.claim_write(&ctx,"b",&op("b"),None).is_err());
        assert!(storage.stream_receipt(&member,"b").unwrap().is_null());
        let stale = storage.index_path(&member, "b").unwrap();
        assert!(!stale.exists());
        // Simulate upgrading with a stale index left by the previous order.
        persist(&stale, &IntentIndex {request_id:"r".into(),fingerprint:digest(&op("b")).unwrap()}).unwrap();
        assert!(storage.stream_receipt(&member,"b").unwrap().is_null());
        drop(storage);
        let storage=StorageDispatcher::new(member.clone(),temp.path(),Arc::new(UnusedProvider)).unwrap();
        ctx.request_id="second".into();
        assert!(matches!(storage.claim_write(&ctx,"b",&op("b"),None),Ok(Claim::New)));
        assert_eq!(storage.stream_receipt(&member,"a").unwrap()["intent_id"],"a");
        assert_eq!(storage.stream_receipt(&member,"b").unwrap()["request_id"],"second");
        ctx.request_id="third".into();
        assert!(storage.claim_write(&ctx,"b",&op("b"),None).is_err());
    }

    #[test]
    fn resume_requires_a_settled_partial_receipt_and_current_request_id() {
        let temp=tempfile::tempdir().unwrap();
        let member=MemberRef {endpoint:"11".repeat(32),member:"22".repeat(32),incarnation:"33".repeat(16)};
        let mut context=StorageContext {member:member.clone(),owner_account:"fixture".into(),
            request_id:"first".into(),deadline_unix_ms:1};
        let storage=StorageDispatcher::new(member.clone(),temp.path(),Arc::new(UnusedProvider)).unwrap();
        let op=json!({"stream_write":1});
        assert!(matches!(storage.claim_write(&context,"file",&op,None),Ok(Claim::New)));
        let old=context.clone();
        context.request_id="second".into();
        assert!(storage.claim_write(&context,"file",&op,Some(("first",5))).is_err());
        storage.complete(&old,Ok(json!({"protocol":1,"request_id":"first","intent_id":"file",
            "state":"unknown","bytes_transferred":5}))).unwrap();
        assert!(storage.claim_write(&context,"file",&op,Some(("first",4))).is_err());
        assert!(matches!(storage.claim_write(&context,"file",&op,Some(("first",5))),Ok(Claim::New)));
        context.request_id="third".into();
        assert!(storage.claim_write(&context,"file",&op,Some(("first",5))).is_err());
        assert_eq!(storage.stream_receipt(&member,"file").unwrap()["request_id"],"second");
    }

    #[test]
    fn shared_receipt_primitives_preserve_storage_pending_complete_and_caller_keys() {
        let temp=tempfile::tempdir().unwrap();
        let member=MemberRef {endpoint:"11".repeat(32),member:"22".repeat(32),incarnation:"33".repeat(16)};
        let context=StorageContext {member:member.clone(),owner_account:"fixture".into(),
            request_id:"original".into(),deadline_unix_ms:1};
        let storage=StorageDispatcher::new(member.clone(),temp.path(),Arc::new(UnusedProvider)).unwrap();
        let operation=json!({"storage":{"method":"fixture","nested":{"b":2,"a":1}}});
        assert!(matches!(storage.claim(&context,&operation).unwrap(),Claim::New));
        drop(storage);
        let storage=StorageDispatcher::new(member,temp.path(),Arc::new(UnusedProvider)).unwrap();
        assert!(matches!(storage.claim(&context,&operation).unwrap(),
            Claim::Existing(Err(RpcError {code:ErrorCode::ResultUnknown,..}))));
        assert_eq!(storage.claim(&context,&json!({"changed":true})).err().unwrap().code,ErrorCode::RequestConflict);
        let completed=json!({"state":"completed","object":"original-object"});
        storage.complete(&context,Ok(completed.clone())).unwrap();
        assert!(matches!(storage.claim(&context,&operation).unwrap(),Claim::Existing(Ok(value)) if value==completed));
        let mut other=context.clone();other.member.incarnation="44".repeat(16);
        assert!(matches!(storage.claim(&other,&operation).unwrap(),Claim::New));
        assert!(temp.path().join("native-storage-receipts").is_dir());
    }
}
