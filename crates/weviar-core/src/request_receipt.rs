//! Canonical request records and atomic persistence shared by storage and input.
//! A lock covers both a record and any index that refers to it. Dispatchers
//! have separate directories and never hold a guard across a platform call.
use crate::{private_state::{persist, read}, identity::{self, MemberRef}, rpc::{ErrorCode, RpcError, MAX_RESPONSE_BYTES}};
use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}, sync::Mutex};

pub(crate) type Reply = Result<Value, RpcError>;
pub(crate) enum Claim { New, Existing(Reply) }

#[derive(Serialize, Deserialize)]
pub(crate) struct Record {
    version: u8,
    pub(crate) caller: MemberRef,
    request_id: String,
    pub(crate) fingerprint: String,
    pub(crate) response: Option<Reply>,
}

pub(crate) fn digest(value: &impl Serialize) -> Result<String> {
    let mut value = serde_json::to_value(value)?;
    // Preserve the v1 digest even if a consumer selects preserve_order.
    value.sort_all_objects();
    Ok(identity::hash(&serde_json::to_vec(&value)?))
}

fn read_record(path: &Path) -> Result<Option<Record>> {
    let record: Option<Record> = read(path, MAX_RESPONSE_BYTES + 16 * 1024, "收据超过限制。")?;
    ensure!(record.as_ref().is_none_or(|row| row.version == 1), "收据版本不受支持。");
    Ok(record)
}

pub(crate) enum Domain { Storage, Input }

pub(crate) struct Journal {
    pub(crate) directory: PathBuf,
    domain: Domain,
}

impl Journal {
    pub(crate) fn open(state: &Path, domain: Domain) -> Result<Mutex<Self>> {
        let directory = state.join(match domain {
            Domain::Storage => "native-storage-receipts",
            Domain::Input => "native-android-control-receipts",
        });
        fs::create_dir_all(&directory)?;
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Mutex::new(Self { directory, domain }))
    }

    fn internal(&self, error: impl std::fmt::Display) -> RpcError {
        let name = match self.domain { Domain::Storage => "存储", Domain::Input => "控制" };
        RpcError::unknown(ErrorCode::Internal, format!("{name}收据不可用：{error}"))
    }

    pub(crate) fn path(&self, caller: &MemberRef, id: &str) -> Result<PathBuf, RpcError> {
        let key = digest(&(caller, id)).map_err(|e| self.internal(e))?;
        Ok(self.directory.join(format!("request-{key}.json")))
    }

    pub(crate) fn read(&self, caller: &MemberRef, id: &str) -> Result<Option<Record>, RpcError> {
        read_record(&self.path(caller, id)?).map_err(|e| self.internal(e))
    }

    pub(crate) fn claim(&self, caller: &MemberRef, id: &str, fingerprint: &str) -> Result<Claim, RpcError> {
        let path = self.path(caller, id)?;
        if let Some(record) = read_record(&path).map_err(|e| self.internal(e))? {
            if record.caller != *caller || record.request_id != id || record.fingerprint != fingerprint {
                return Err(RpcError::before(ErrorCode::RequestConflict, "同一 request_id 已用于不同参数。"));
            }
            let pending = match self.domain {
                Domain::Storage => "原请求已受理但结果未知；请查询原意图，不自动重放。",
                Domain::Input => "原输入请求结果未知；请查询原回执，不自动重放。",
            };
            return Ok(Claim::Existing(record.response.unwrap_or_else(||
                Err(RpcError::unknown(ErrorCode::ResultUnknown, pending)))));
        }
        let record = Record { version: 1, caller: caller.clone(), request_id: id.to_owned(),
            fingerprint: fingerprint.to_owned(), response: None };
        persist(&path, &record, false).map_err(|e| self.internal(e))?;
        Ok(Claim::New)
    }

    pub(crate) fn complete(&self, caller: &MemberRef, id: &str, mut response: Reply,
        redact: impl FnOnce(&mut Value)) -> Reply {
        let path = self.path(caller, id)?;
        let mut record = read_record(&path).map_err(|e| self.internal(e))?
            .ok_or_else(|| self.internal("缺少已受理请求。"))?;
        if let Err(e) = crate::rpc::serialize_limited(&response, MAX_RESPONSE_BYTES - 4096) {
            if !e.is_io() { return Err(self.internal(e)); }
            let message = match self.domain {
                Domain::Storage => "平台收据超过控制面大小限制。",
                Domain::Input => "输入回执超过控制面大小限制。",
            };
            response = Err(RpcError::unknown(ErrorCode::PayloadTooLarge, message));
        }
        let mut saved = response.clone();
        if let Ok(result) = &mut saved { redact(result); }
        record.response = Some(saved);
        persist(&path, &record, false).map_err(|e| self.internal(e))?;
        response
    }

    pub(crate) fn receipt(&self, caller: &MemberRef, id: &str) -> Reply {
        let key = match self.domain { Domain::Storage => "request_id", Domain::Input => "original_request_id" };
        let Some(record) = self.read(caller, id)? else {
            return Ok(json!({(key):id, "state":"not_found"}));
        };
        Ok(match record.response {
            Some(Ok(result)) => json!({(key):id, "state":"completed", "result":result}),
            Some(Err(error)) => json!({(key):id, "state":"completed", "error":error}),
            None => json!({(key):id, "state":"unknown"}),
        })
    }
}
