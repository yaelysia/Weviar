//! Durable request claims. A pending claim is deliberately not replayable:
//! a crash may have crossed the platform side effect before its receipt arrived.
use super::{data::{DataReceipt, DataState}, identifier, invalid, StorageContext, StorageOperation, StorageProvider};
use crate::{content::ContentOperation, identity::{self, MemberRef}, rpc::{ErrorCode, RpcError, MAX_RESPONSE_BYTES}};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, io::Write, path::{Path, PathBuf}, sync::{Arc, Mutex}};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    version: u8,
    caller: MemberRef,
    request_id: String,
    fingerprint: String,
    response: Option<std::result::Result<Value, RpcError>>,
}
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
fn digest(value: &impl Serialize) -> Result<String> {
    // serde_json's Value map is sorted unless preserve_order is requested by a
    // consumer. Sort recursively so a consumer feature cannot change dedup.
    fn canonical(value: Value) -> Value {
        match value {
            Value::Object(values) => {
                let ordered: BTreeMap<_, _> = values.into_iter().map(|(k,v)| (k,canonical(v))).collect();
                Value::Object(ordered.into_iter().collect())
            }
            Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
            value => value,
        }
    }
    Ok(identity::hex(&Sha256::digest(serde_json::to_vec(&canonical(serde_json::to_value(value)?))?)))
}
fn persist(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("收据目录无效。")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file().set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    serde_json::to_writer(&mut temp, value)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    #[cfg(unix)] fs::File::open(parent)?.sync_all()?;
    Ok(())
}
fn read_record(path: &Path) -> Result<Option<Record>> {
    if !path.try_exists()? { return Ok(None); }
    ensure!(fs::metadata(path)?.len() <= (MAX_RESPONSE_BYTES + 16 * 1024) as u64, "收据超过限制。");
    let bytes = fs::read(path)?;
    ensure!(bytes.len() <= MAX_RESPONSE_BYTES + 16 * 1024, "收据超过限制。");
    let record: Record = serde_json::from_slice(&bytes)?;
    ensure!(record.version == 1, "收据版本不受支持。");
    Ok(Some(record))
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
            let receipt: DataReceipt = serde_json::from_value(stream)
                .map_err(|_| invalid("文件流尚无可确认的完成回执。"))?;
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
    pub(crate) fn claim_write(&self, context: &StorageContext, intent_id: &str, operation: &impl Serialize)
        -> std::result::Result<Claim, RpcError> {
        let _guard = self.journal.lock().map_err(internal)?;
        let path = self.index_path(&context.member, intent_id).map_err(internal)?;
        let fingerprint = digest(operation).map_err(internal)?;
        if path.try_exists().map_err(internal)? {
            let bytes = fs::read(&path).map_err(internal)?;
            if bytes.len() > 4096 { return Err(internal("文件意图索引超过限制。")); }
            let index: IntentIndex = serde_json::from_slice(&bytes).map_err(internal)?;
            if index.request_id != context.request_id || index.fingerprint != fingerprint {
                return Err(RpcError::before(ErrorCode::RequestConflict,
                    "该文件意图已关联原数据请求；请查询收据，不能重新打开写入。"));
            }
        } else {
            persist(&path, &IntentIndex { request_id:context.request_id.clone(), fingerprint }).map_err(internal)?;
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
        Ok(match record.and_then(|record|record.response) {
            Some(Ok(result)) => result,
            Some(Err(error)) => json!({"request_id":index.request_id,"intent_id":intent_id,"state":"unknown","error":error}),
            None => json!({"request_id":index.request_id,"intent_id":intent_id,"state":"unknown"}),
        })
    }
    pub(crate) fn active_write(self: &Arc<Self>, member: &MemberRef, intent_id: &str)
        -> std::result::Result<(ActiveWrite, watch::Receiver<bool>), RpcError> {
        let key = Self::intent_key(member,intent_id).map_err(internal)?;
        let (sender, receiver) = watch::channel(false);
        self.active_writes.lock().map_err(internal)?.insert(key.clone(),sender);
        Ok((ActiveWrite { storage:self.clone(), key }, receiver))
    }
}
pub(crate) struct ActiveWrite { storage: Arc<StorageDispatcher>, key: String }
impl Drop for ActiveWrite {
    fn drop(&mut self) { if let Ok(mut active) = self.storage.active_writes.lock() { active.remove(&self.key); } }
}
