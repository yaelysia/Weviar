//! Drain both short-command streams while retaining only the requested prefix.
//! Sample pending bytes rather than waiting for EOF: a background descendant
//! can inherit a pipe after the foreground shell has already returned.
use crate::agent::transport::ChildGroup;
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{self, PipeReader, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[cfg(unix)]
fn available(pipe: &PipeReader) -> io::Result<usize> {
    use std::os::fd::AsRawFd;
    let mut count: libc::c_int = 0;
    if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut count) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(count as usize)
}

#[cfg(windows)]
fn available(pipe: &PipeReader) -> io::Result<usize> {
    use std::os::windows::io::AsRawHandle;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;
    let mut count = 0;
    if unsafe { PeekNamedPipe(pipe.as_raw_handle(), null_mut(), 0, null_mut(), &mut count, null_mut()) } == 0 {
        let error = io::Error::last_os_error();
        if matches!(error.raw_os_error().map(|n| n as u32), Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED)) {
            return Ok(0);
        }
        return Err(error);
    }
    Ok(count as usize)
}

#[derive(Default)]
struct Output {
    prefix: Vec<u8>,
    total: u64,
}
impl Output {
    fn drain(&mut self, pipe: &mut PipeReader, limit: usize) -> io::Result<usize> {
        let count = available(pipe)?;
        let mut remaining = count;
        let mut chunk = [0; 8192];
        while remaining > 0 {
            let n = remaining.min(chunk.len());
            let read = pipe.read(&mut chunk[..n])?;
            if read == 0 {
                break;
            }
            let keep = read.min(limit - self.prefix.len());
            self.prefix.extend_from_slice(&chunk[..keep]);
            self.total += read as u64;
            remaining -= read;
        }
        Ok(count - remaining)
    }
}

pub(crate) fn capture_short(cmd: &mut Command, timeout: u64, limit: u64, revoked: impl Fn() -> bool) -> Result<Value> {
    let (mut stdout, out_writer) = io::pipe()?;
    let (mut stderr, err_writer) = io::pipe()?;
    let mut child = ChildGroup::spawn(cmd.stdout(out_writer).stderr(err_writer))?;
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let mut out = Output::default();
    let mut err = Output::default();
    let limit = limit as usize;
    let mut next_check = Instant::now();
    let mut result = loop {
        if let Some(status) = child.wait_for(Duration::ZERO)? {
            break json!({"phase":if status.success() {"complete"} else {"error"},
                "exit_code":status.code(),"success":status.success()});
        }
        let now = Instant::now();
        if now >= next_check {
            if revoked() {
                break json!({"phase":"unknown","exit_code":null,"success":null});
            }
            next_check = now + Duration::from_millis(50);
        }
        if now >= deadline {
            break json!({"phase":"timed_out","exit_code":null,"success":false});
        }
        let read = out.drain(&mut stdout, limit)? + err.drain(&mut stderr, limit)?;
        if read == 0 {
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    // Terminate a timed-out group before counting its last bytes.
    drop(child);
    out.drain(&mut stdout, limit)?;
    err.drain(&mut stderr, limit)?;
    result["stdout"] = String::from_utf8_lossy(&out.prefix).into_owned().into();
    result["stderr"] = String::from_utf8_lossy(&err.prefix).into_owned().into();
    result["stdout_bytes"] = out.total.into();
    result["stderr_bytes"] = err.total.into();
    result["stdout_truncated"] = (out.total > out.prefix.len() as u64).into();
    result["stderr_truncated"] = (err.total > err.prefix.len() as u64).into();
    result["encoding"] = "utf-8-lossy".into();
    Ok(result)
}
