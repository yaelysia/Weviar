use super::Directory;
use serde::Deserialize;
use serde_json::{json, Value};
use std::ffi::{c_char, CStr, CString};
use std::ptr;
use std::sync::Mutex;

#[no_mangle]
pub unsafe extern "C" fn wevia_directory_new(rows: *const c_char) -> *mut Mutex<Directory> {
    if rows.is_null() {
        return ptr::null_mut();
    }
    serde_json::from_slice::<Vec<Value>>(CStr::from_ptr(rows).to_bytes())
        .ok()
        .map(|rows| Box::into_raw(Box::new(Mutex::new(Directory::from_records(&rows)))))
        .unwrap_or(ptr::null_mut())
}

#[no_mangle]
pub unsafe extern "C" fn wevia_directory_drop(handle: *mut Mutex<Directory>) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}

#[derive(Deserialize)]
struct Input {
    local: Value,
    owner: String,
    protected: Vec<String>,
    incoming: Option<Value>,
    direct: Option<(String, Value)>,
}

#[no_mangle]
pub unsafe extern "C" fn wevia_directory_apply(
    handle: *const Mutex<Directory>,
    data: *const c_char,
) -> *mut c_char {
    if handle.is_null() || data.is_null() {
        return ptr::null_mut();
    }
    let body = std::panic::catch_unwind(|| {
        let input: Input = serde_json::from_slice(CStr::from_ptr(data).to_bytes()).ok()?;
        let mut dir = (*handle).lock().ok()?;
        let direct = input.direct.as_ref().map(|(k, v)| (k.as_str(), v));
        match dir.apply(
            &input.local,
            &input.owner,
            &input.protected,
            input.incoming.as_ref(),
            direct,
        ) {
            Ok(snapshot) => serde_json::to_string(&snapshot).ok(),
            Err(error) => Some(json!({"error":error}).to_string()),
        }
    });
    body.ok()
        .flatten()
        .and_then(|s| CString::new(s).ok())
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}
