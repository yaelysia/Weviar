//! Serve inside a process owned by a pre-native Windows updater. That
//! updater checks the exact child PID and may terminate it on rollback.
use anyhow::{ensure, Result};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

unsafe fn wide_path(ptr: *const u16, len: u32) -> Result<PathBuf> {
    ensure!(
        !ptr.is_null() && (1..=32767).contains(&len),
        "Invalid Windows path"
    );
    let units = std::slice::from_raw_parts(ptr, len as usize);
    ensure!(!units.contains(&0), "Invalid Windows path");
    Ok(OsString::from_wide(units).into())
}

#[no_mangle]
pub unsafe extern "C" fn wevia_node_serve_windows(
    app: *const u16,
    app_len: u32,
    state: *const u16,
    state_len: u32,
    workbench: u32,
    legacy: u32,
    ssh_port: u16,
) -> i32 {
    let result = std::panic::catch_unwind(|| -> Result<()> {
        let app = dunce::canonicalize(wide_path(app, app_len)?)?;
        let state = wide_path(state, state_len)?;
        ensure!(state.is_absolute(), "Expected an absolute state directory");
        super::private_directory(&state)?;
        let state = dunce::canonicalize(state)?;
        super::configure(&state, (ssh_port != 0).then_some(ssh_port), &[])?;
        super::http::serve_in_process(
            &app,
            &state,
            super::LocalNode::new()?.port,
            workbench != 0,
            legacy != 0,
        )
    });
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(error)) => {
            eprintln!("{error}");
            1
        }
        Err(_) => 1,
    }
}
