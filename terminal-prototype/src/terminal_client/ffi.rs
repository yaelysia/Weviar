//! Python adapters use the same authenticated connection as the terminal CLI.
use super::MAX_FRAME;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::ffi::{c_char, CStr};
use std::path::Path;
use std::ptr;
use std::time::{Duration, Instant};

fn process(directory: &str, op: &str, key: &str, payload: &[u8]) -> Result<Value> {
    match op {
        "ping" | "list" => ensure!(key.is_empty() && payload.is_empty(), "Unexpected terminal request parameters"),
        "process-status" | "process-stop" | "process-start"
        | "cc-open" | "cc-screen" | "cc-write" | "cc-size" | "cc-stop" => {
            ensure!(
                key.len() == 16 && key.bytes().all(|b| b.is_ascii_hexdigit()),
                "Invalid process identity"
            );
            ensure!(
                matches!(op, "process-start" | "cc-open" | "cc-write" | "cc-size" | "cc-screen") || payload.is_empty(),
                "Unexpected process payload"
            );
        }
        _ => bail!("Invalid process operation"),
    }
    let (_, response) = super::request_until(
        Path::new(directory),
        op,
        key,
        matches!(op, "process-start" | "cc-open" | "cc-write" | "cc-size" | "cc-screen").then_some(payload),
        Some(Instant::now() + Duration::from_secs(8)),
    )?;
    if op == "ping" {
        return Ok(Value::Bool(true));
    }
    Ok(serde_json::from_slice(&response)?)
}

#[no_mangle]
pub unsafe extern "C" fn wevia_managed_process(
    directory: *const c_char,
    op: *const c_char,
    key: *const c_char,
    data: *const u8,
    len: usize,
) -> *mut c_char {
    if directory.is_null() || op.is_null() || key.is_null() {
        return ptr::null_mut();
    }
    crate::system::export_json(|| {
        let call = (|| -> Result<Value> {
            ensure!(len <= MAX_FRAME, "Process request is too large");
            let payload = if len == 0 {
                &[][..]
            } else {
                ensure!(!data.is_null(), "Missing process payload");
                std::slice::from_raw_parts(data, len)
            };
            let directory = CStr::from_ptr(directory)
                .to_str()
                .context("Invalid service directory")?;
            process(
                directory,
                CStr::from_ptr(op).to_str()?,
                CStr::from_ptr(key).to_str()?,
                payload,
            )
        })();
        Some(match call {
            Ok(v) => json!({"value":v}),
            Err(e) => json!({"error":e.to_string()}),
        })
    })
}
