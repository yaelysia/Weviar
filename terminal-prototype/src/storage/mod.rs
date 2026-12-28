//! Storage operations shared by the native node and its in-process Python adapter.
pub mod batch;
mod browse;
pub mod cloud;
mod controller;
mod copy;
pub(crate) use copy::CopyConflict;
pub(crate) mod dispatch_receipt;
pub(crate) mod dispatch;
pub(crate) mod remote_cloud;
pub mod reservation;
mod resource_stream;
mod resource_transfer;
mod disk_listing;
mod file_read;
pub mod helper;
pub mod listing;
pub mod lifetime;
mod locations;
mod mkdir;
pub(crate) use mkdir::child_name;
mod native;
pub(crate) mod native_client;
pub(crate) mod native_peer;
mod native_transfer;
mod path_names;
mod project_path;
pub mod rclone;
mod segmented;
pub(crate) use segmented::link_failure;
pub mod runtime;
mod sftp_path;
pub(crate) mod starts;
pub mod traffic;
pub mod transfer;

use crate::ffi::{self, copy_file_handle};
use std::ffi::c_char;
use std::io::{self, BufReader, Seek};

// SQLite's Unix VFS compares the open inode with the path. This also catches a
// replacement before a ledger or an ordered listing reuses a stale path.
// Windows normally prevents deleting an open database and returns NOTFOUND.
fn database_moved(db: &rusqlite::Connection) -> bool {
    use rusqlite::ffi;
    let mut moved = 0i32;
    // SQLite writes one C int to the supplied pointer during this call.
    let rc = unsafe {
        ffi::sqlite3_file_control(
            db.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_HAS_MOVED,
            (&mut moved as *mut i32).cast(),
        )
    };
    moved != 0 || !matches!(rc, ffi::SQLITE_OK | ffi::SQLITE_NOTFOUND)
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
    ffi::export_json(|| {
        let file = copy_file_handle(handle).ok()?;
        traffic::scan(
            file,
            offset,
            previous.try_into().ok(),
            created,
            now,
            finished,
        ).ok()
    })
}

// Directory scans always start at zero. The caller retains its original handle.
unsafe fn reader(handle: isize) -> io::Result<BufReader<std::fs::File>> {
    let mut file = copy_file_handle(handle)?;
    file.rewind()?;
    Ok(BufReader::new(file))
}

unsafe fn open_index(
    handle: isize,
    count: *mut usize,
    on_error: usize,
    load: impl FnOnce(BufReader<std::fs::File>) -> io::Result<Option<listing::Index>> + std::panic::UnwindSafe,
) -> *mut listing::Index {
    if count.is_null() {
        return std::ptr::null_mut();
    }
    // In-memory parses distinguish malformed data (MAX) from budget refusal
    // (zero). The optional disk backend uses zero for either fallback.
    *count = on_error;
    ffi::owned(|| {
        let index = load(reader(handle).ok()?).ok()?;
        *count = index.as_ref().map_or(0, listing::Index::len);
        index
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
    open_index(handle, count, usize::MAX, |file| {
        listing::Index::load(file, budget, |bytes| reserve(bytes))
    })
}

/// # Safety
/// Same handle/count ownership as index_open. Optional for older Python clients.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_disk_open(handle:isize,count:*mut usize)->*mut listing::Index {
    open_index(handle, count, 0, listing::Index::disk)
}

/// # Safety
/// Release a live pointer returned by index_open after all its views have finished.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_index_drop(ptr: *mut listing::Index) {
    ffi::release(ptr);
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
    ffi::owned(|| {
        if count.is_null() {
            return None;
        }
        let index = index.as_ref()?;
        let req: ViewRequest = ffi::decode(request)?;
        let view = index.view(&req.query, req.sort, req.descending).ok()?;
        count.write(view.len());
        Some(view)
    })
}

/// # Safety
/// Release a live pointer returned by view_new, once all page requests finish.
#[no_mangle]
pub unsafe extern "C" fn wevia_storage_view_drop(ptr: *mut listing::View) {
    ffi::release(ptr);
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
    ffi::export_json(|| {
        let index = index.as_ref()?;
        let view = view.as_ref()?;
        let boundary: Option<listing::Boundary> = ffi::decode(after)?;
        view.page(index, boundary.as_ref(), consumed, limit).ok()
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
    ffi::export_json(|| {
        let file = reader(handle).ok()?;
        let req: ViewRequest = ffi::decode(view)?;
        let boundary: Option<listing::Boundary> = ffi::decode(after)?;
        listing::stream_page(
            file,
            &req.query,
            req.sort,
            req.descending,
            boundary.as_ref(),
            consumed,
            limit,
        ).ok()
    })
}
