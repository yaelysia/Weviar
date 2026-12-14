//! Canonical request records and atomic persistence shared by storage and input.
//! The owning dispatcher keeps its own namespace and serializes journal access.
use crate::{identity::{self, MemberRef}, rpc::{RpcError, MAX_RESPONSE_BYTES}};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, io::Write, path::Path};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Record {
    pub(crate) version: u8,
    pub(crate) caller: MemberRef,
    pub(crate) request_id: String,
    pub(crate) fingerprint: String,
    pub(crate) response: Option<std::result::Result<Value, RpcError>>,
}

pub(crate) fn digest(value: &impl Serialize) -> Result<String> {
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
pub(crate) fn persist(path: &Path, value: &impl Serialize) -> Result<()> {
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
pub(crate) fn read_record(path: &Path) -> Result<Option<Record>> {
    if !path.try_exists()? { return Ok(None); }
    ensure!(fs::metadata(path)?.len() <= (MAX_RESPONSE_BYTES + 16 * 1024) as u64, "收据超过限制。");
    let bytes = fs::read(path)?;
    ensure!(bytes.len() <= MAX_RESPONSE_BYTES + 16 * 1024, "收据超过限制。");
    let record: Record = serde_json::from_slice(&bytes)?;
    ensure!(record.version == 1, "收据版本不受支持。");
    Ok(Some(record))
}
