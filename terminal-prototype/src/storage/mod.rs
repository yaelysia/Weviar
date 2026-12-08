//! Storage operations shared by the native node and its in-process Python adapter.
pub mod batch;
mod browse;
pub mod cloud;
mod controller;
mod copy;
pub mod helper;
pub mod listing;
mod locations;
mod native;
pub mod rclone;
pub mod runtime;
pub mod traffic;
pub mod transfer;

use std::ffi::{c_char, CString};
use std::fs::File;
use std::io;

// Python owns the original, opened file throughout this call. On Windows its
// CRT fd is translated to the corresponding Win32 HANDLE before entering Rust.
unsafe fn copy_file_handle(handle: isize) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::fd::BorrowedFd;
        let fd = i32::try_from(handle)
            .ok()
            .filter(|fd| *fd >= 0)
            .ok_or(io::ErrorKind::InvalidInput)?;
        Ok(BorrowedFd::borrow_raw(fd).try_clone_to_owned()?.into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::BorrowedHandle;
        if handle == 0 || handle == -1 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(BorrowedHandle::borrow_raw(handle as *mut _)
            .try_clone_to_owned()?
            .into())
    }
}

fn export<T: serde::Serialize>(
    f: impl FnOnce() -> io::Result<T> + std::panic::UnwindSafe,
) -> *mut c_char {
    std::panic::catch_unwind(f)
        .ok()
        .and_then(|r| r.ok())
        .and_then(|value| CString::new(serde_json::to_vec(&value).ok()?).ok())
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// The caller must hold a valid, readable handle without concurrent reads.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_scan_traffic(
    handle: isize,
    offset: u64,
    previous: i64,
    created: f64,
    now: f64,
    finished: bool,
) -> *mut c_char {
    export(|| {
        let file = copy_file_handle(handle)?;
        traffic::scan(
            file,
            offset,
            previous.try_into().ok(),
            created,
            now,
            finished,
        )
    })
}

/// # Safety
/// The stream handle and output count are valid for the duration of the call.
/// The returned index is owned by the caller and released by index_drop.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_index_open(
    handle: isize,
    budget: usize,
    reserve: extern "C" fn(usize) -> bool,
    count: *mut usize,
) -> *mut listing::Index {
    if count.is_null() {
        return std::ptr::null_mut();
    }
    *count = usize::MAX;
    std::panic::catch_unwind(|| {
        use std::io::{Seek, SeekFrom};
        let mut file = copy_file_handle(handle)?;
        file.seek(SeekFrom::Start(0))?;
        let index = listing::Index::load(io::BufReader::new(file), budget, |bytes| reserve(bytes))?;
        Ok::<_, io::Error>(match index {
            Some(index) => {
                *count = index.len();
                Box::into_raw(Box::new(index))
            }
            None => {
                *count = 0;
                std::ptr::null_mut()
            }
        })
    })
    .ok()
    .and_then(Result::ok)
    .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// Release a live pointer returned by index_open after all its views have finished.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_index_drop(ptr: *mut listing::Index) {
    if !ptr.is_null() {
        drop(Box::from_raw(ptr));
    }
}

#[derive(serde::Deserialize)]
struct ViewRequest {
    query: String,
    sort: listing::Column,
    descending: bool,
}

/// # Safety
/// index and count must be valid, request must be null-terminated JSON.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_view_new(
    index: *const listing::Index,
    request: *const c_char,
    count: *mut usize,
) -> *mut listing::View {
    if index.is_null() || request.is_null() || count.is_null() {
        return std::ptr::null_mut();
    }
    std::panic::catch_unwind(|| {
        let req: ViewRequest =
            serde_json::from_slice(std::ffi::CStr::from_ptr(request).to_bytes()).ok()?;
        let view = (*index).view(&req.query, req.sort, req.descending).ok()?;
        *count = view.len();
        Some(Box::into_raw(Box::new(view)))
    })
    .ok()
    .flatten()
    .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// Release a live pointer returned by view_new, once all page requests finish.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_view_drop(ptr: *mut listing::View) {
    if !ptr.is_null() {
        drop(Box::from_raw(ptr));
    }
}

/// # Safety
/// view must have been built from this live index; after is null-terminated JSON.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_view_page(
    index: *const listing::Index,
    view: *const listing::View,
    after: *const c_char,
    consumed: usize,
    limit: usize,
) -> *mut c_char {
    if index.is_null() || view.is_null() || after.is_null() {
        return std::ptr::null_mut();
    }
    export(|| {
        let boundary: Option<listing::Boundary> =
            serde_json::from_slice(std::ffi::CStr::from_ptr(after).to_bytes())?;
        Ok((*view).page(&*index, boundary.as_ref(), consumed, limit))
    })
}

/// # Safety
/// The caller owns this readable file and valid NUL-terminated JSON arguments.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_stream_page(
    handle: isize,
    view: *const c_char,
    after: *const c_char,
    consumed: usize,
    limit: usize,
) -> *mut c_char {
    if view.is_null() || after.is_null() {
        return std::ptr::null_mut();
    }
    export(|| {
        use std::io::{Seek, SeekFrom};
        let mut file = copy_file_handle(handle)?;
        file.seek(SeekFrom::Start(0))?;
        let req: ViewRequest = serde_json::from_slice(std::ffi::CStr::from_ptr(view).to_bytes())?;
        let boundary = serde_json::from_slice::<Option<listing::Boundary>>(
            std::ffi::CStr::from_ptr(after).to_bytes(),
        )?;
        listing::stream_page(
            io::BufReader::new(file),
            &req.query,
            req.sort,
            req.descending,
            boundary.as_ref(),
            consumed,
            limit,
        )
    })
}

#[derive(serde::Deserialize)]
struct SourceRequest {
    source: std::path::PathBuf,
    cancel: std::path::PathBuf,
    limits: batch::Limits,
}

/// # Safety
/// request must point to NUL-terminated UTF-8 JSON for the duration of this call.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_source_manifest(request: *const c_char) -> *mut c_char {
    if request.is_null() {
        return std::ptr::null_mut();
    }
    export(|| {
        let req: SourceRequest =
            serde_json::from_slice(std::ffi::CStr::from_ptr(request).to_bytes())?;
        let result = batch::source_manifest(&req.source, &req.cancel, req.limits);
        Ok(match result {
            Ok(entries) => serde_json::json!({"entries": entries}),
            Err(_) => serde_json::json!({"error": "无法读取小文件归档源目录。"}),
        })
    })
}

/// # Safety
/// The caller owns the live readable file and NUL-terminated JSON limits.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_archive_manifest(
    handle: isize,
    limits: *const c_char,
) -> *mut c_char {
    if limits.is_null() {
        return std::ptr::null_mut();
    }
    export(|| {
        let limits = serde_json::from_slice(std::ffi::CStr::from_ptr(limits).to_bytes())?;
        let file = copy_file_handle(handle)?;
        Ok(match batch::archive_manifest(file, limits) {
            Ok(entries) => serde_json::json!({"entries": entries}),
            Err(message) => serde_json::json!({"error": message}),
        })
    })
}
