//! Parallel, retryable byte ranges for member SFTP downloads. Only a fully
//! checked file is published in the destination directory.
use super::{copy, lifetime, rclone, transfer};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
pub(super) const MIN_SIZE: u64 = 32 * MIB;
const MIN_PART: u64 = 16 * MIB;
const MAX_PART: u64 = 32 * MIB;
const STREAMS: usize = 3;
const RETRY_LIMIT: Duration = Duration::from_secs(90);

// Spread the tail over the available streams instead of opening a new
// SFTP session for a few bytes. Bound the cost of retrying a failed range.
fn part_size(size: u64) -> u64 {
    let streams = (size / MIN_PART).min(STREAMS as u64);
    let parts = size.div_ceil(MAX_PART).max(streams).max(1);
    size.div_ceil(parts).max(1)
}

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

// Each worker owns an independently opened handle. A failed attempt may
// leave bytes in its own range, but cannot commit a hash or touch a neighbour.
fn write_part(mut data: impl Read, out: &mut File, offset: u64, size: u64,
    written: &AtomicU64) -> Result<Option<[u8; 32]>> {
    out.seek(SeekFrom::Start(offset))?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let mut remaining = size;
    while remaining != 0 {
        let limit = remaining.min(buffer.len() as u64) as usize;
        let count = match data.read(&mut buffer[..limit]) {
            Ok(0) => return Ok(None),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        hash.update(&buffer[..count]);
        out.write_all(&buffer[..count])?;
        remaining -= count as u64;
        written.store(size - remaining, Ordering::Relaxed);
    }
    ensure!(data.read(&mut buffer[..1])? == 0, "单个分片超过请求的字节范围。");
    Ok(Some(hash.finalize().into()))
}

// Own the writer here so every exit closes the process group before the
// scoped pipe reader is joined, including cancellation and polling errors.
fn wait_for_part(mut child: lifetime::Writer, written: &AtomicU64, stop: impl Fn() -> bool) -> Result<bool> {
    let mut progress = (0, Instant::now());
    loop {
        if stop() {
            child.cancel()?;
            return Ok(false);
        }
        if let Some(status) = child.poll()? {
            if status.success() { return Ok(true); }
            let message = error_tail(child.open_log()?)?;
            let failure = transfer::failure_bytes(message.as_bytes());
            let reason = failure["message"].as_str().unwrap_or("无法读取文件分片。");
            if failure["code"] != "host_key" && link_failure(reason) { return Ok(false); }
            bail!("{reason}");
        }
        let length = written.load(Ordering::Relaxed);
        if length != progress.0 {
            progress = (length, Instant::now());
        } else if progress.1.elapsed() >= Duration::from_secs(70) {
            child.cancel()?;
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(75));
    }
}

// None means that this range can be fetched again over a newly selected route.
fn fetch(plan: &Plan, folder: &Path, out: &mut File, offset: u64, size: u64,
    stop: impl Fn() -> bool) -> Result<Option<[u8; 32]>> {
    let start = format!("--offset={offset}");
    let count = format!("--count={size}");
    let args = rclone::cli(&plan.program, "cat", &[&plan.source], &[&start, &count, "--retries=1", "--low-level-retries=1"]);
    let mut launch = lifetime::Launch::new(folder, "segment", &plan.program, false)?;
    launch.command().args(&args[1..]).env("WEVIAR_RANGE_DOWNLOAD", "1").stdout(Stdio::piped());
    let mut child = launch.spawn(lifetime::Lease::Stderr)?;
    let data = child.stdout().context("缺少分片读取管道。")?;
    let written = AtomicU64::new(0);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| write_part(data, out, offset, size, &written));
        let success = wait_for_part(child, &written, stop);
        let hash = reader.join().map_err(|_| anyhow::anyhow!("分片读取线程异常退出。"))??;
        Ok(if success? { hash } else { None })
    })
}

fn verified_digest(file: &mut File, size: u64, parts: &[[u8; 32]]) -> Result<[u8; 32]> {
    file.rewind()?;
    ensure!(file.metadata()?.len() == size, "暂存文件大小不符。");
    let mut whole = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    let width = part_size(size);
    let mut remaining = size;
    for expected in parts {
        let mut part = Sha256::new();
        let mut length = remaining.min(width);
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

fn download_parts(plan: &Plan, folder: &Path, staging: &tempfile::NamedTempFile, log: &File) -> Result<Option<Vec<[u8; 32]>>> {
    let width = part_size(plan.size);
    let count = usize::try_from(plan.size.div_ceil(width))?;
    let state = State {
        next: AtomicUsize::new(0), stopped: AtomicBool::new(false),
        progress: Mutex::new(Progress { hashes: vec![[0; 32]; count], bytes: 0 }),
    };
    let start = Instant::now();
    let marker = folder.join("cancel");
    let stop = || state.stopped.load(Ordering::Acquire) || marker.exists();
    let work = || -> Result<()> {
        // A cloned handle would share its seek position with other workers.
        let mut out = staging.reopen()?;
        while !stop() {
            let part = state.next.fetch_add(1, Ordering::Relaxed);
            if part >= count { break; }
            let offset = part as u64 * width;
            let length = (plan.size - offset).min(width);
            let mut retry_until = None;
            loop {
                if stop() { return Ok(()); }
                if let Some(hash) = fetch(plan, folder, &mut out, offset, length, stop)? {
                    let mut progress = state.progress.lock().unwrap();
                    progress.hashes[part] = hash;
                    progress.bytes += length;
                    let speed = (progress.bytes as f64 / start.elapsed().as_secs_f64().max(1.0)) as u64;
                    writeln!(&*log, "{}", json!({"stats":{"bytes":progress.bytes,"totalBytes":plan.size,"speed":speed},
                        "weviaStage":"segments","part":part,"parts":count}))?;
                    break;
                }
                if stop() { return Ok(()); }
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
    let Some(parts) = download_parts(plan, folder, &candidate, log)? else { return Ok("cancelled") };
    // Both checks depend on all writers finishing, but not on each other.
    let digest = std::thread::scope(|scope| -> Result<_> {
        let source = scope.spawn(|| same_source(plan));
        let digest = verified_digest(candidate.as_file_mut(), plan.size, &parts);
        source.join().map_err(|_| anyhow::anyhow!("来源核验线程异常退出。"))??;
        digest
    })?;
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
    fn ranges_balance_tails_and_bound_retransmission() {
        for (size, count) in [(MIN_SIZE, 2), (MIN_SIZE + 1, 2), (64 * MIB + 5, 3),
            (96 * MIB, 3), (96 * MIB + 1, 4), (1024 * MIB, 32)] {
            let width = part_size(size);
            assert_eq!(size.div_ceil(width), count);
            assert!(width <= MAX_PART);
            assert!(size - (count - 1) * width >= MIN_PART);
        }
    }

    #[test]
    fn a_retry_overwrites_only_its_own_range_and_never_accepts_extra_bytes() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"L...R").unwrap();
        let written = AtomicU64::new(0);
        assert!(write_part(&b"ab"[..], &mut file, 1, 3, &written).unwrap().is_none());
        assert_eq!(written.load(Ordering::Relaxed), 2);
        assert!(write_part(&b"abcd"[..], &mut file, 1, 3, &written).is_err());
        let hash = write_part(&b"xyz"[..], &mut file, 1, 3, &written).unwrap().unwrap();
        assert_eq!(hash, <[u8; 32]>::from(Sha256::digest(b"xyz")));
        file.rewind().unwrap();
        let mut actual = String::new();
        file.read_to_string(&mut actual).unwrap();
        assert_eq!(actual, "LxyzR");
    }

    #[test]
    fn final_verification_rejects_changed_staging_bytes() {
        let mut file = tempfile::tempfile().unwrap();
        let hash = write_part(&b"original"[..], &mut file, 0, 8, &AtomicU64::new(0)).unwrap().unwrap();
        assert_eq!(verified_digest(&mut file, 8, &[hash]).unwrap(), hash);
        file.rewind().unwrap();
        file.write_all(b"modified").unwrap();
        assert!(verified_digest(&mut file, 8, &[hash]).is_err());
    }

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
