//! Opaque pool and channel handles. Python keeps each handle live until its
//! last call returns. The argv callback runs on the calling thread only when
//! a new SSH transport is needed.
use super::{Channel, Error, Key, Pool, Reply};
use serde::Serialize;
use serde_json::json;
use std::ffi::{c_char, CStr, CString};
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

unsafe fn bytes<'a>(s: *const c_char) -> Option<&'a [u8]> {
    if s.is_null() {
        None
    } else {
        Some(CStr::from_ptr(s).to_bytes())
    }
}

#[no_mangle]
pub extern "C" fn wevia_peer_pool_new() -> *mut Pool {
    Box::into_raw(Box::new(Pool::default()))
}

#[no_mangle]
pub unsafe extern "C" fn wevia_peer_pool_drop(pool: *mut Pool) {
    if !pool.is_null() {
        drop(Box::from_raw(pool));
    }
}

#[no_mangle]
pub unsafe extern "C" fn wevia_peer_pool_close(pool: *const Pool) {
    if let Some(pool) = pool.as_ref() {
        pool.close();
    }
}

#[no_mangle]
pub unsafe extern "C" fn wevia_peer_pool_reap(pool: *const Pool) {
    if let Some(pool) = pool.as_ref() {
        pool.reap();
    }
}

#[no_mangle]
pub unsafe extern "C" fn wevia_peer_pool_forget(pool: *const Pool, endpoint: *const c_char) {
    if let Some(pool) = pool.as_ref() {
        match bytes(endpoint) {
            None => pool.forget(None),
            Some(b) => {
                if let Ok(id) = std::str::from_utf8(b) {
                    pool.forget(Some(id));
                }
            }
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn wevia_peer_pool_channel(
    pool: *const Pool,
    key: *const c_char,
) -> *const Channel {
    catch_unwind(AssertUnwindSafe(|| {
        let key: Key = serde_json::from_slice(bytes(key)?).ok()?;
        pool.as_ref()?.channel(key).ok().map(Arc::into_raw)
    }))
    .ok()
    .flatten()
    .unwrap_or(ptr::null())
}

#[no_mangle]
pub unsafe extern "C" fn wevia_peer_channel_drop(channel: *const Channel) {
    if !channel.is_null() {
        drop(Arc::from_raw(channel));
    }
}

#[no_mangle]
pub unsafe extern "C" fn wevia_peer_request(
    channel: *const Channel,
    command: unsafe extern "C" fn() -> *const c_char,
    port: u16,
    route: *const c_char,
    body: *const c_char,
    millis: u64,
) -> *mut c_char {
    #[derive(Serialize)]
    struct Success {
        reply: Reply,
    }
    let result = catch_unwind(AssertUnwindSafe(|| -> Option<String> {
        let make = || {
            let args = bytes(command()).ok_or_else(|| io::Error::other("missing SSH command"))?;
            serde_json::from_slice(args).map_err(io::Error::other)
        };
        let route = std::str::from_utf8(bytes(route)?).ok()?;
        let result = channel.as_ref()?.request(
            make,
            port,
            route,
            bytes(body),
            Duration::from_millis(millis),
        );
        Some(
            match result {
                Ok(reply) => return serde_json::to_string(&Success { reply }).ok(),
                Err(Error::Closed) => json!({"error":"closed"}),
                Err(Error::Busy) => json!({"error":"busy"}),
                Err(Error::Timeout) => json!({"error":"timeout"}),
                Err(Error::Disconnected) => json!({"error":"disconnected"}),
                Err(Error::Route) => json!({"error":"route"}),
                Err(Error::Start(error)) => json!({"error":"start","errno":error.raw_os_error()}),
            }
            .to_string(),
        )
    }));
    result
        .ok()
        .flatten()
        .and_then(|v| CString::new(v).ok())
        .map(CString::into_raw)
        .unwrap_or(ptr::null_mut())
}
