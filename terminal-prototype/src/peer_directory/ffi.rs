use super::Directory;
use serde::Deserialize;
use serde_json::{json, Value};
use std::ffi::c_char;
use std::sync::Mutex;

#[no_mangle]
pub unsafe extern "C" fn wevia_directory_new(rows: *const c_char) -> *mut Mutex<Directory> {
    crate::ffi::owned(|| {
        let rows: Vec<Value> = crate::ffi::decode(rows)?;
        Some(Mutex::new(Directory::from_records(&rows)))
    })
}

#[no_mangle]
pub unsafe extern "C" fn wevia_directory_drop(handle: *mut Mutex<Directory>) {
    crate::ffi::release(handle);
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
    crate::ffi::export(|| {
        let handle = handle.as_ref()?;
        let input: Input = crate::ffi::decode(data)?;
        let mut dir = handle.lock().ok()?;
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
    })
}
