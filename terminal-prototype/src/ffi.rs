//! ABI 3 adapters. A result is either a NUL-terminated buffer, an opaque
//! boxed handle, or null. Reference-counted channels keep their own Arc ABI.
use serde::{de::DeserializeOwned, Serialize};
use std::ffi::{c_char, CStr, CString};
use std::panic::{catch_unwind, UnwindSafe};
use std::ptr;

/// # Safety
/// The calling adapter owns this open fd (or Win32 HANDLE) throughout the call.
/// Only the duplicate may be dropped by Rust.
pub(crate) unsafe fn copy_file_handle(handle: isize) -> std::io::Result<std::fs::File> {
    use std::io::ErrorKind::InvalidInput;
    #[cfg(unix)]
    {
        use std::os::fd::BorrowedFd;
        let fd = i32::try_from(handle).ok().filter(|fd| *fd >= 0).ok_or(InvalidInput)?;
        Ok(BorrowedFd::borrow_raw(fd).try_clone_to_owned()?.into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::BorrowedHandle;
        if handle == 0 || handle == -1 {
            return Err(InvalidInput.into());
        }
        Ok(BorrowedHandle::borrow_raw(handle as *mut _).try_clone_to_owned()?.into())
    }
}

// Owned, NUL-terminated ABI results only. The matching free stays in this library.
pub(crate) fn export<T: Into<Vec<u8>>>(f: impl FnOnce() -> Option<T> + UnwindSafe) -> *mut c_char {
    catch_unwind(|| CString::new(f()?).ok())
        .ok().flatten().map(CString::into_raw).unwrap_or(ptr::null_mut())
}

pub(crate) fn export_json<T: Serialize>(f: impl FnOnce() -> Option<T> + UnwindSafe) -> *mut c_char {
    export(|| serde_json::to_vec(&f()?).ok())
}

/// # Safety
/// A non-null pointer must remain a readable NUL-terminated string during the call.
/// Decode into owned data so no reference can escape the input's lifetime.
pub(crate) unsafe fn decode<T: DeserializeOwned>(data: *const c_char) -> Option<T> {
    if data.is_null() {
        return None;
    }
    serde_json::from_slice(CStr::from_ptr(data).to_bytes()).ok()
}

pub(crate) fn owned<T>(make: impl FnOnce() -> Option<T> + UnwindSafe) -> *mut T {
    catch_unwind(make)
        .ok()
        .flatten()
        .map_or(ptr::null_mut(), |value| Box::into_raw(Box::new(value)))
}

/// # Safety
/// The caller must give back a handle from owned exactly once, after its last use.
pub(crate) unsafe fn release<T>(handle: *mut T) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}

// Serialize the original result without copying a potentially large JSON tree.
pub(crate) fn reply<T: Serialize>(result: anyhow::Result<T>) -> impl Serialize {
    #[derive(Serialize)]
    #[serde(rename_all = "lowercase")]
    enum Reply<T> {
        Value(T),
        Error(String),
    }
    match result {
        Ok(v) => Reply::Value(v),
        Err(error) => Reply::Error(error.to_string()),
    }
}
