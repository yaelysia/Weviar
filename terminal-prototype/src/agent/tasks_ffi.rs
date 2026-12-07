use super::tasks;
use anyhow::{anyhow, Context};
use serde_json::{json, Value};
use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;

type Running = unsafe extern "C" fn(*const c_char) -> i32;

#[no_mangle]
pub unsafe extern "C" fn wevia_codex_tasks(input: *const c_char, running: Running) -> *mut c_char {
    if input.is_null() {
        return ptr::null_mut();
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let req: Value = serde_json::from_slice(CStr::from_ptr(input).to_bytes())?;
        let v = tasks::invoke(&req, |target| {
            let path = CString::new(target.to_str().context("任务目录编码无效")?)?;
            match running(path.as_ptr()) {
                0 => Ok(false),
                1 => Ok(true),
                _ => Err(anyhow!("无法确认托管任务状态")),
            }
        });
        Ok::<_, serde_json::Error>(match v {
            Ok(value) => json!({"value":value}),
            Err(e) => json!({"error":e.to_string()}),
        })
    }));
    result
        .ok()
        .and_then(Result::ok)
        .and_then(|v| CString::new(v.to_string()).ok())
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn wevia_codex_catalog(data: *const u8, len: usize) -> *mut c_char {
    if data.is_null() || len > isize::MAX as usize {
        return ptr::null_mut();
    }
    catch_unwind(
        || match super::catalog::project(std::slice::from_raw_parts(data, len)) {
            Ok(models) => models,
            Err(e) => json!({"error":e.to_string()}).to_string(),
        },
    )
    .ok()
    .and_then(|s| CString::new(s).ok())
    .map(CString::into_raw)
    .unwrap_or(ptr::null_mut())
}
