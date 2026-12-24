use super::tasks;
use anyhow::{anyhow, Context};
use serde_json::{json, Value};
use std::ffi::{c_char, CStr, CString};
use std::panic::AssertUnwindSafe;
use std::ptr;

type Running = unsafe extern "C" fn(*const c_char) -> i32;

#[no_mangle]
pub unsafe extern "C" fn wevia_codex_tasks(input: *const c_char, running: Running) -> *mut c_char {
    if input.is_null() {
        return ptr::null_mut();
    }
    crate::system::export_json(AssertUnwindSafe(|| {
        let req: Value = serde_json::from_slice(CStr::from_ptr(input).to_bytes()).ok()?;
        let v = tasks::invoke(&req, |target| {
            let path = CString::new(target.to_str().context("任务目录编码无效")?)?;
            match running(path.as_ptr()) {
                0 => Ok(false),
                1 => Ok(true),
                _ => Err(anyhow!("无法确认托管任务状态")),
            }
        });
        Some(match v {
            Ok(value) => json!({"value":value}),
            Err(e) => json!({"error":e.to_string()}),
        })
    }))
}

#[no_mangle]
pub unsafe extern "C" fn wevia_codex_catalog(data: *const u8, len: usize) -> *mut c_char {
    if data.is_null() || len > isize::MAX as usize {
        return ptr::null_mut();
    }
    crate::system::export(|| {
        let input = std::slice::from_raw_parts(data, len);
        Some(super::catalog::project(input).unwrap_or_else(|e| json!({"error":e.to_string()}).to_string()))
    })
}
