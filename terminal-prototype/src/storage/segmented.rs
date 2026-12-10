//! Parallel, retryable byte ranges for member SFTP downloads. Only a fully
//! checked file is published in the destination directory.
use super::{copy, lifetime, rclone, transfer};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
pub(super) const MIN_SIZE: u64 = 32 * MIB;
const PART_SIZE: u64 = 16 * MIB;
const STREAMS: usize = 3;
const RETRY_LIMIT: Duration = Duration::from_secs(90);

#[derive(Deserialize, Serialize)]
pub(super) struct Plan {
    pub program: PathBuf,
    pub source: String,
    pub target: PathBuf,
    pub size: u64,
    pub modified: String,
    pub object: Value,
}

fn same_source(plan: &Plan) -> Result<()> {
    let file = rclone::query(&plan.program, &rclone::Env::new(), "lsjson", &[&plan.source], &["--stat", "--no-mimetype"])?;
    let actual: Value = serde_json::from_reader(file)?;
    ensure!(actual["IsDir"] == false && actual["Size"] == plan.size && actual["ModTime"] == plan.modified
        && actual["ID"] == plan.object, "复制期间来源文件已变化，请重新选择文件。");
    Ok(())
}

fn error_tail(mut file: File) -> Result<String> {
    let size = file.seek(SeekFrom::End(0))?;
    file.seek(SeekFrom::Start(size.saturating_sub(16 * 1024)))?;
    let mut bytes = Vec::new();
    file.take(16 * 1024).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn link_failure(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    if ["host key verification failed", "remote host identification has changed", "permission denied",
        "authentication failed", "no such file", "object not found"]
        .iter().any(|text| message.contains(text)) {
        return false;
    }
    ["connection reset", "connection closed", "connection refused", "broken pipe", "timed out", "timeout",
        "connection lost", "eof", "exit status 255", "无法直达目标", "织域连接已关闭"]
        .iter().any(|text| message.contains(text))
}

// None means that this range can be fetched again over a newly selected route.
fn fetch(plan: &Plan, folder: &Path, offset: u64, size: u64, stop: impl Fn() -> bool) -> Result<Option<File>> {
    let data = tempfile::tempfile_in(folder)?;
    let offset = format!("--offset={offset}");
    let count = format!("--count={size}");
    let args = rclone::cli(&plan.program, "cat", &[&plan.source], &[&offset, &count, "--retries=1", "--low-level-retries=1"]);
    let mut launch = lifetime::Launch::new(folder, "segment", &plan.program, false)?;
    launch.command().args(&args[1..]).stdout(Stdio::from(data.try_clone()?));
    let mut child = launch.spawn(lifetime::Lease::Stderr)?;
    let mut progress = (0, Instant::now());
    loop {
        if stop() {
            let _ = child.cancel();
            return Ok(None);
        }
        let length = data.metadata()?.len();
        if length > size {
            let _ = child.cancel();
            bail!("单个分片超过请求的字节范围。");
        }
        if let Some(status) = child.poll()? {
            if status.success() {
                let mut data = data;
                let actual = data.seek(SeekFrom::End(0))?;
                ensure!(actual <= size, "单个分片超过请求的字节范围。");
                data.rewind()?;
                return Ok((actual == size).then_some(data));
            }
            let message = error_tail(child.open_log()?)?;
            let failure = transfer::failure_bytes(message.as_bytes());
            let reason = failure["message"].as_str().unwrap_or("无法读取文件分片。");
            if failure["code"] != "host_key" && link_failure(reason) { return Ok(None); }
            bail!("{reason}");
        }
        if length != progress.0 {
            progress = (length, Instant::now());
        } else if progress.1.elapsed() >= Duration::from_secs(70) {
            let _ = child.cancel();
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(75));
    }
}

fn write_part(mut data: File, out: &mut File, offset: u64, size: u64) -> Result<[u8; 32]> {
    out.seek(SeekFrom::Start(offset))?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut remaining = size;
    while remaining != 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        data.read_exact(&mut buffer[..count])?;
        hash.update(&buffer[..count]);
        out.write_all(&buffer[..count])?;
        remaining -= count as u64;
    }
    Ok(hash.finalize().into())
}

fn verified_digest(file: &mut File, size: u64, parts: &[[u8; 32]]) -> Result<[u8; 32]> {
    file.rewind()?;
    ensure!(file.metadata()?.len() == size, "暂存文件大小不符。");
    let mut whole = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut remaining = size;
    for expected in parts {
        let mut part = Sha256::new();
        let mut length = remaining.min(PART_SIZE);
        remaining -= length;
        while length != 0 {
            let count = length.min(buffer.len() as u64) as usize;
            file.read_exact(&mut buffer[..count])?;
            whole.update(&buffer[..count]);
            part.update(&buffer[..count]);
            length -= count as u64;
        }
        let actual: [u8; 32] = part.finalize().into();
        ensure!(&actual == expected, "暂存文件分片校验失败。");
    }
    ensure!(remaining == 0, "部分分片尚未完成。");
    Ok(whole.finalize().into())
}

struct State {
    next: AtomicUsize,
    stopped: AtomicBool,
    progress: Mutex<Progress>,
}

struct Progress {
    hashes: Vec<[u8; 32]>,
    bytes: u64,
}

fn download_parts(plan: &Plan, folder: &Path, staging: &Path, log: &File) -> Result<Option<Vec<[u8; 32]>>> {
    let count = usize::try_from(plan.size.div_ceil(PART_SIZE))?;
    let state = State {
        next: AtomicUsize::new(0), stopped: AtomicBool::new(false),
        progress: Mutex::new(Progress { hashes: vec![[0; 32]; count], bytes: 0 }),
    };
    let start = Instant::now();
    let marker = folder.join("cancel");
    let stop = || state.stopped.load(Ordering::Acquire) || marker.exists();
    let work = || -> Result<()> {
        let mut out = OpenOptions::new().write(true).open(staging)?;
        while !stop() {
            let part = state.next.fetch_add(1, Ordering::Relaxed);
            if part >= count { break; }
            let offset = part as u64 * PART_SIZE;
            let length = (plan.size - offset).min(PART_SIZE);
            let mut retry_until = None;
            loop {
                if stop() { return Ok(()); }
                if let Some(data) = fetch(plan, folder, offset, length, stop)? {
                    let hash = write_part(data, &mut out, offset, length)?;
                    let mut progress = state.progress.lock().unwrap();
                    progress.hashes[part] = hash;
                    progress.bytes += length;
                    let speed = (progress.bytes as f64 / start.elapsed().as_secs_f64().max(1.0)) as u64;
                    writeln!(&*log, "{}", json!({"stats":{"bytes":progress.bytes,"totalBytes":plan.size,"speed":speed},
                        "weviaStage":"segments","part":part,"parts":count}))?;
                    break;
                }
                let deadline = *retry_until.get_or_insert_with(|| Instant::now() + RETRY_LIMIT);
                ensure!(Instant::now() < deadline, "分片连接长时间未恢复。");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        Ok(())
    };
    let outcomes = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..STREAMS.min(count)).map(|_| scope.spawn(|| {
            let result = work();
            if result.is_err() { state.stopped.store(true, Ordering::Release); }
            result
        })).collect();
        threads.into_iter().map(|thread| thread.join().expect("segment worker panicked")).collect::<Vec<_>>()
    });
    if marker.exists() { return Ok(None); }
    for outcome in outcomes { outcome?; }
    let progress = state.progress.into_inner().unwrap();
    ensure!(progress.bytes == plan.size, "部分分片尚未完成。");
    Ok(Some(progress.hashes))
}

fn publish(candidate: tempfile::NamedTempFile, target: &Path, size: u64, digest: [u8; 32]) -> Result<()> {
    if let Err(failure) = candidate.persist_noclobber(target) {
        if failure.error.kind() != io::ErrorKind::AlreadyExists { return Err(failure.error.into()); }
        ensure!(fs::symlink_metadata(target)?.is_file(), "目标已有同名项目，原项目已保留。");
        let existing = File::open(target)?;
        let mut hash = Sha256::new();
        let actual = io::copy(&mut existing.take(size.saturating_add(1)), &mut hash)?;
        let existing: [u8; 32] = hash.finalize().into();
        ensure!(actual == size && existing == digest, "目标已有不同内容的同名文件，原文件已保留。");
    }
    Ok(())
}

pub(super) fn receive(plan: &Plan, folder: &Path, log: &File) -> Result<&'static str> {
    let parent = plan.target.parent().context("目标目录无效。")?;
    ensure!(copy::canonical(parent)? == parent, "目标目录已变化，请重新选择。");
    let parent_identity = same_file::Handle::from_path(parent)?;
    let mut candidate = tempfile::Builder::new().prefix(".wevia-").suffix(".partial").tempfile_in(parent)?;
    candidate.as_file().set_len(plan.size)?;
    let Some(parts) = download_parts(plan, folder, candidate.path(), log)? else { return Ok("cancelled") };
    same_source(plan)?;
    let digest = verified_digest(candidate.as_file_mut(), plan.size, &parts)?;
    if let Ok(time) = chrono::DateTime::parse_from_rfc3339(&plan.modified) {
        candidate.as_file().set_times(fs::FileTimes::new().set_modified(time.into()))?;
    }
    candidate.as_file().sync_all()?;
    if folder.join("cancel").exists() { return Ok("cancelled"); }
    ensure!(copy::canonical(parent)? == parent && same_file::Handle::from_path(parent)? == parent_identity,
        "目标目录已变化，请重新选择。");
    publish(candidate, &plan.target, plan.size, digest)?;
    let hash = digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    writeln!(&*log, "{}", json!({"level":"info","object":plan.target.file_name(),"msg":"已复制并校验 SHA-256","sha256":hash}))?;
    Ok("complete")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_sftp_session_is_retryable_but_authentication_failure_is_not() {
        assert!(link_failure("error receiving version packet: server unexpectedly closed connection: unexpected EOF"));
        assert!(!link_failure("permission denied (publickey): unexpected EOF"));
        assert!(!link_failure("remote host identification has changed: connection closed"));
    }

    #[test]
    fn occupied_target_is_kept_and_checked_for_identical_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("existing");
        fs::write(&target, b"old").unwrap();
        for (bytes, identical) in [(b"new", false), (b"old", true)] {
            let mut candidate = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
            candidate.write_all(bytes).unwrap();
            assert_eq!(publish(candidate, &target, 3, Sha256::digest(bytes).into()).is_ok(), identical);
            assert_eq!(fs::read(&target).unwrap(), b"old");
        }
    }
}
