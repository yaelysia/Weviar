//! Parallel, retryable byte ranges for member SFTP downloads. Only a fully
//! checked file is published in the destination directory.
use super::{copy, lifetime, rclone, transfer};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

mod spare;
pub(super) use spare::Activity;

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
    #[serde(default)]
    pub endpoint: Option<String>,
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
fn write_part(mut data: impl Read, out: &mut (impl Write + Seek), offset: u64, size: u64,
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
        written.fetch_add(count as u64, Ordering::Relaxed);
    }
    ensure!(data.read(&mut buffer[..1])? == 0, "单个分片超过请求的字节范围。");
    Ok(Some(hash.finalize().into()))
}

// Own the writer here so every exit closes the process group before the
// scoped pipe reader is joined, including cancellation and polling errors.
fn wait_for_part(mut child: lifetime::Writer, state: &Download, worker: usize, yielded: &AtomicBool) -> Result<bool> {
    let mut progress = (state.position(worker), Instant::now());
    loop {
        if yielded.load(Ordering::Acquire) {
            child.withdraw();
            return Ok(false);
        }
        if state.stop() {
            child.cancel()?;
            return Ok(false);
        }
        if let Some(status) = child.poll()? {
            if status.success() { return Ok(true); }
            if yielded.load(Ordering::Acquire) { return Ok(false); }
            let message = error_tail(child.open_log()?)?;
            let failure = transfer::failure_bytes(message.as_bytes());
            let reason = failure["message"].as_str().unwrap_or("无法读取文件分片。");
            if failure["code"] != "host_key" && link_failure(reason) { return Ok(false); }
            bail!("{reason}");
        }
        let length = state.position(worker);
        if length != progress.0 {
            progress = (length, Instant::now());
        }
        if state.tick(worker, progress.1.elapsed())? {
            child.cancel()?;
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(75));
    }
}

// One Rclone/SFTP process streams a contiguous run of checksum parts. A
// truncated run keeps its complete prefix. Only the last part needs process
// success and a clean EOF before it can be counted.
fn fetch(plan: &Plan, folder: &Path, out: &mut File, parts: Range<usize>,
    state: &Download, worker: usize) -> Result<()> {
    let width = part_size(plan.size);
    let offset = parts.start as u64 * width;
    let size = plan.size.saturating_sub(offset).min(parts.len() as u64 * width);
    let launch = range_command(plan, folder, offset, size, None)?;
    let mut child = launch.spawn(lifetime::Lease::Stderr)?;
    let data = child.stdout().context("缺少分片读取管道。")?;
    let written = &state.cursors[worker];
    let yielded = AtomicBool::new(false);
    let last = parts.end - 1;
    let (success, tail) = std::thread::scope(|scope| -> Result<_> {
        let reader = scope.spawn(|| -> Result<_> {
            let mut data = data;
            for part in parts {
                let offset = part as u64 * width;
                let len = (plan.size - offset).min(width);
                let mut range = data.by_ref().take(len);
                let Some(hash) = write_part(&mut range, out, offset, len, written)? else {
                    return Ok(None);
                };
                if part == last {
                    ensure!(data.read(&mut [0])? == 0, "分片流超过请求的字节范围。");
                    return Ok(Some((len, hash)));
                }
                // The scheduler and the reader agree on the next owner under
                // the same lock. Never read into a range handed to a sibling.
                if state.commit(worker, part, len, hash)? {
                    yielded.store(true, Ordering::Release);
                    return Ok(None);
                }
            }
            unreachable!()
        });
        let success = wait_for_part(child, state, worker, &yielded);
        let read = reader.join().map_err(|_| anyhow::anyhow!("分片读取线程异常退出。"))??;
        Ok((success?, read))
    })?;
    if let (true, Some((len, hash))) = (success, tail) {
        state.commit(worker, last, len, hash)?;
    }
    Ok(())
}

fn range_command(plan: &Plan, folder: &Path, offset: u64, size: u64, spare: Option<&str>) -> Result<lifetime::Launch> {
    let start = format!("--offset={offset}");
    let count = format!("--count={size}");
    // SFTP already pipelines reads. Do not keep a second read-ahead buffer
    // that would be discarded when another stream takes the tail.
    let args = rclone::cli(&plan.program, "cat", &[&plan.source],
        &[&start, &count, "--buffer-size=0", "--retries=1", "--low-level-retries=1"]);
    let mut launch = lifetime::Launch::new(folder, "segment", &plan.program, false)?;
    let command = launch.command();
    command.args(&args[1..]).env_remove("WEVIAR_UPLOAD")
        .env("WEVIAR_RANGE_DOWNLOAD", "1").env("WEVIAR_TRAFFIC","bulk").stdout(Stdio::piped());
    if let Some(hop) = spare { command.env("WEVIAR_SPARE_RELAY", "1").env("WEVIAR_SPARE_HOP",hop); }
    else { command.env_remove("WEVIAR_SPARE_RELAY").env_remove("WEVIAR_SPARE_HOP"); }
    Ok(launch)
}

fn lanes(count: usize) -> impl Iterator<Item=std::ops::Range<usize>> {
    let n = count.min(STREAMS);
    (0..n).map(move |i| i * count / n..(i + 1) * count / n)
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

// Only unstarted checksum parts may change hands. The reader owns pending.start
// until commit advances it, including while the process is being restarted.
struct Lane {
    pending: Range<usize>,
    origin: u64,
    started: Instant,
    startup: Option<Duration>,
    sample: (Instant, u64),
    recent: f64,
    last_progress: Option<Instant>,
    first_part: Option<Duration>,
    expedited: bool,
}

impl Lane {
    fn new(parts: Range<usize>, width: u64, now: Instant) -> Self {
        let origin = parts.start as u64 * width;
        Self { origin, pending: parts, started: now, startup: None, sample: (now, origin),
            recent: 0.0, last_progress: None, first_part: None, expedited: false }
    }

    fn observe(&mut self, cursor: u64, now: Instant) {
        if self.startup.is_none() && cursor > self.origin {
            self.startup = Some(now.duration_since(self.started));
        }
        let elapsed = now.duration_since(self.sample.0);
        if elapsed >= Duration::from_secs(1) {
            if cursor > self.sample.1 { self.last_progress = Some(now); }
            self.recent = cursor.saturating_sub(self.sample.1) as f64 / elapsed.as_secs_f64();
            self.sample = (now, cursor);
        }
    }

    fn rate(&self, cursor: u64, now: Instant) -> f64 {
        cursor.saturating_sub(self.origin) as f64 / now.duration_since(self.started).as_secs_f64().max(0.001)
    }
}

// Estimate the time saved by a split at the nearest whole part to equal
// finish times. Charge setup to the helper; small differences are noise.
fn split_tail(parts: Range<usize>, remaining: u64, width: u64, slow: f64,
    fast: f64, setup: Duration) -> Option<(usize, f64)> {
    if parts.len() < 2 || slow <= 0.0 || fast < slow * 2.0 { return None; }
    let delay = setup.as_secs_f64().max(0.25);
    let bytes = remaining as f64;
    let ideal = (bytes - slow * delay) * fast / (fast + slow);
    let count = ((ideal / width as f64).round() as usize).min(parts.len() - 1);
    if count == 0 { return None; }
    let tail = (count as u64 * width) as f64;
    let gain = bytes / slow - ((bytes - tail) / slow).max(delay + tail / fast);
    // The gain must pay for a new session even if its first part is slow.
    (gain >= (delay + width as f64 / fast).max(1.0)).then_some((parts.end - count, gain))
}

struct Download<'a> {
    marker: PathBuf,
    stopped: AtomicBool,
    log: &'a File,
    size: u64,
    width: u64,
    // A cursor is the absolute end of a successful write. Only its current
    // owner writes it outside the lock. No mutex on the 64 KiB data path.
    cursors: [AtomicU64; STREAMS],
    // Count a private read as wire traffic immediately, but never include
    // it in the file position until the range is committed.
    spare_ingress: AtomicU64,
    progress: Mutex<Progress>,
}

struct Progress {
    lanes: Vec<Lane>,
    hashes: Vec<[u8; 32]>,
    confirmed: u64,
    borrowed: u64,
    discarded: u64,
    sample: (Instant, u64),
    speed: u64,
}

impl Progress {
    // A sibling that finished a part through the same source is positive
    // evidence of connectivity. Allow one early reset per assignment, never
    // a retry loop on uniformly slow networks or without a successful peer.
    fn stalled(&mut self, worker: usize, quiet: Duration) -> bool {
        if quiet >= Duration::from_secs(70) { return true; }
        if quiet < Duration::from_secs(8) || self.lanes[worker].expedited { return false; }
        let healthy = self.lanes.iter().enumerate().any(|(i, lane)| {
            i != worker && lane.first_part.is_some_and(|cost| quiet >= cost.saturating_mul(4))
                && lane.last_progress.is_some_and(|at| at.elapsed() < quiet / 2)
        });
        if healthy { self.lanes[worker].expedited = true; }
        healthy
    }
}

impl Download<'_> {
    fn stop(&self) -> bool {
        self.stopped.load(Ordering::Acquire) || self.marker.exists()
    }

    fn position(&self, worker: usize) -> u64 {
        self.cursors[worker].load(Ordering::Relaxed)
    }

    fn live(&self, p: &Progress) -> u64 {
        p.confirmed + p.lanes.iter().enumerate().map(|(i,lane)| {
            self.position(i).saturating_sub(lane.pending.start as u64 * self.width)
        }).sum::<u64>()
    }

    fn report(&self, p: &mut Progress, part: Option<usize>, now: Instant) -> Result<()> {
        let elapsed = now.duration_since(p.sample.0);
        let live = self.live(p);
        let provisional = self.spare_ingress.load(Ordering::Relaxed);
        let received = live + p.discarded + provisional;
        if elapsed >= Duration::from_millis(500) {
            let delta = received.saturating_sub(p.sample.1);
            let idle = delta == 0 && p.speed == 0;
            p.speed = (delta as f64 / elapsed.as_secs_f64()) as u64;
            p.sample = (now, received);
            if idle && part.is_none() { return Ok(()); }
        }
        let done = p.confirmed == self.size;
        let mut event = json!({
            "time":chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "stats":{"bytes":live,"totalBytes":self.size,"speed":(!done).then_some(p.speed),
                "confirmedBytes":p.confirmed,"retryBytes":p.discarded,"assistedBytes":p.borrowed,
                "pendingAssistanceBytes":provisional},
            "weviaStage":if done {"verify"} else {"segments"},
            "parts":p.hashes.len()
        });
        if let Some(part) = part { event["part"] = json!(part); }
        writeln!(&*self.log, "{event}")?;
        Ok(())
    }

    fn tick(&self, worker: usize, quiet: Duration) -> Result<bool> {
        let mut p = self.progress.lock().unwrap();
        let now = Instant::now();
        p.lanes[worker].observe(self.position(worker), now);
        if now.duration_since(p.sample.0) >= Duration::from_millis(500) {
            self.report(&mut p, None, now)?;
        }
        Ok(p.stalled(worker, quiet))
    }

    // true means the next part is no longer ours. A concurrent handoff can
    // only split *after* the part which this method is committing.
    fn commit(&self, worker: usize, part: usize, length: u64, hash: [u8;32]) -> Result<bool> {
        let mut p = self.progress.lock().unwrap();
        let lane = &mut p.lanes[worker];
        ensure!(lane.pending.next() == Some(part), "分片任务范围已变化。");
        lane.first_part.get_or_insert_with(|| lane.started.elapsed());
        lane.last_progress = Some(Instant::now());
        p.hashes[part] = hash;
        p.confirmed += length;
        self.report(&mut p, Some(part), Instant::now())?;
        Ok(p.lanes[worker].pending.is_empty())
    }

    fn help(&self, p: &mut Progress, worker: usize) -> bool {
        let now = Instant::now();
        let free = &p.lanes[worker];
        let Some(setup) = free.startup else { return false };
        let fast = free.rate(self.position(worker), now);
        let best = p.lanes.iter().enumerate().filter_map(|(i,lane)| {
            if lane.pending.len() < 2 || lane.startup.is_none() { return None; }
            let cursor = self.position(i);
            let end = self.size.min(lane.pending.end as u64 * self.width);
            // A slow-starting stream may already be catching up. Credit it
            // with the better of the recent and whole-run measurements.
            let slow = lane.rate(cursor, now).max(lane.recent);
            let (at, gain) = split_tail(lane.pending.clone(), end.saturating_sub(cursor),
                self.width, slow, fast, setup)?;
            Some((i, at, gain))
        }).max_by(|a,b|a.2.total_cmp(&b.2));
        let Some((i, at, _)) = best else { return false };
        let end = std::mem::replace(&mut p.lanes[i].pending.end, at);
        p.lanes[worker] = Lane::new(at..end, self.width, now);
        self.cursors[worker].store(at as u64 * self.width, Ordering::Relaxed);
        true
    }
}

fn download_parts(plan: &Plan, folder: &Path, staging: &tempfile::NamedTempFile, log: &File,
    activity: Option<&Activity>) -> Result<Option<(Vec<[u8; 32]>,u64)>> {
    let width = part_size(plan.size);
    let count = usize::try_from(plan.size.div_ceil(width))?;
    let start = Instant::now();
    let ranges: Vec<_> = lanes(count).map(|parts| Lane::new(parts, width, start)).collect();
    let workers = ranges.len();
    let state = Download {
        marker: folder.join("cancel"), stopped: AtomicBool::new(false), log, size: plan.size, width,
        cursors: std::array::from_fn(|i| AtomicU64::new(ranges.get(i).map_or(0, |lane|lane.origin))),
        spare_ingress: AtomicU64::new(0),
        progress: Mutex::new(Progress { lanes: ranges, hashes: vec![[0; 32]; count], confirmed: 0, borrowed: 0,
            discarded: 0, sample: (start, 0), speed: 0 }),
    };
    let work = |worker: usize| -> Result<()> {
        let mut out = staging.reopen()?;
        let mut retry_until = None;
        while !state.stop() {
            let range = state.progress.lock().unwrap().lanes[worker].pending.clone();
            fetch(plan, folder, &mut out, range.clone(), &state, worker)?;
            if state.stop() { break; }
            {
                let mut p = state.progress.lock().unwrap();
                let remaining = &p.lanes[worker].pending;
                if remaining.is_empty() {
                    if !state.help(&mut p, worker) { break; }
                    retry_until = None;
                    continue;
                }
                if remaining.start != range.start { retry_until = None; }
                // A failed tail is not a checkpoint. Reset only this cursor,
                // keeping cumulative ingress separate from file progress.
                let restart = remaining.start as u64 * width;
                let partial = state.cursors[worker].swap(restart, Ordering::Relaxed) - restart;
                p.discarded += partial;
                if partial > 0 { state.report(&mut p, None, Instant::now())?; }
            }
            let deadline = *retry_until.get_or_insert_with(|| Instant::now() + RETRY_LIMIT);
            ensure!(Instant::now() < deadline, "分片连接长时间未恢复。");
            std::thread::sleep(Duration::from_secs(1));
        }
        Ok(())
    };
    let outcomes = std::thread::scope(|scope| {
        let work = &work;
        let stopped = &state.stopped;
        let threads: Vec<_> = (0..workers).map(|worker| scope.spawn(move || {
            let result = work(worker);
            if result.is_err() { stopped.store(true, Ordering::Release); }
            result
        })).collect();
        let shared = &state;
        let spare = activity.filter(|_| count >= STREAMS*2 && plan.endpoint.is_some()).and_then(|activity|
            std::thread::Builder::new().name("range-assist".into()).spawn_scoped(scope, move || {
                let result = spare::run(plan, folder, staging, shared, activity);
                if result.is_err() { stopped.store(true, Ordering::Release); }
                result
            }).ok());
        let mut results = threads.into_iter().map(|thread| thread.join().expect("segment worker panicked")).collect::<Vec<_>>();
        stopped.store(true, Ordering::Release);
        if let Some(spare) = spare { results.push(spare.join().expect("range assistant panicked")); }
        results
    });
    if state.marker.exists() { return Ok(None); }
    for outcome in outcomes { outcome?; }
    let progress = state.progress.into_inner().unwrap();
    ensure!(progress.confirmed == plan.size, "部分分片尚未完成。");
    Ok(Some((progress.hashes,progress.borrowed)))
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

// None denotes cancellation. Only a published, verified result may advertise
// how many bytes actually arrived through a spare member.
pub(super) fn receive(plan: &Plan, folder: &Path, log: &File, activity: Option<&Activity>) -> Result<Option<u64>> {
    let parent = plan.target.parent().context("目标目录无效。")?;
    ensure!(copy::canonical(parent)? == parent, "目标目录已变化，请重新选择。");
    let parent_identity = same_file::Handle::from_path(parent)?;
    let mut candidate = tempfile::Builder::new().prefix(".wevia-").suffix(".partial").tempfile_in(parent)?;
    candidate.as_file().set_len(plan.size)?;
    let Some((parts,assisted)) = download_parts(plan, folder, &candidate, log, activity)? else { return Ok(None) };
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
    if folder.join("cancel").exists() { return Ok(None); }
    ensure!(copy::canonical(parent)? == parent && same_file::Handle::from_path(parent)? == parent_identity,
        "目标目录已变化，请重新选择。");
    publish(candidate, &plan.target, plan.size, digest)?;
    let hash = digest.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
    writeln!(&*log, "{}", json!({"level":"info","object":plan.target.file_name(),"msg":"已复制，已复核来源版本并校验本机暂存 SHA-256","sha256":hash}))?;
    Ok(Some(assisted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_files_reuse_three_disjoint_ranges() {
        for count in [1, 2, 3, 4, 32, 320, 3200] {
            assert_eq!(lanes(count).count(), count.min(STREAMS));
            assert!(lanes(count).flatten().eq(0..count));
        }
    }

    #[test]
    fn only_unstarted_work_moves_when_a_split_pays_for_setup() {
        let fast = (40 * MIB) as f64;
        let slow = (6 * MIB) as f64;
        let open = Duration::from_millis(350);
        // 24 MiB have arrived in part 0. Only parts 1 to 3 can move.
        let (at, gain) = split_tail(0..4, 104 * MIB, MAX_PART, slow, fast, open).unwrap();
        assert_eq!(at, 1);
        assert!(gain > 10.0);
        // A faster last sample, a nearly finished file or costly setup can
        // make a new session counterproductive.
        assert!(split_tail(0..4, 104 * MIB, MAX_PART, fast * 0.7, fast, open).is_none());
        assert!(split_tail(3..4, 20 * MIB, MAX_PART, slow, fast, open).is_none());
        assert!(split_tail(2..4, 40 * MIB, MAX_PART, slow, fast, Duration::from_secs(6)).is_none());
    }

    #[test]
    fn a_hung_reader_can_restart_early_only_once_after_a_sibling_delivers() {
        let now = Instant::now();
        let mut p = Progress {
            lanes: lanes(6).map(|parts| Lane::new(parts, MAX_PART, now)).collect(),
            hashes: vec![], confirmed: 0, borrowed: 0, discarded: 0, sample: (now, 0), speed: 0,
        };
        let quiet = |seconds| Duration::from_secs(seconds);
        p.lanes[0].first_part = Some(quiet(1));
        // A historic checkpoint cannot justify resetting all lanes together.
        assert!(!p.stalled(1, quiet(12)));
        p.lanes[0].last_progress = Some(now);
        assert!(!p.stalled(0, quiet(12)));
        assert!(!p.stalled(1, quiet(6)));
        p.lanes[0].first_part = Some(quiet(3));
        assert!(!p.stalled(1, quiet(9)));
        assert!(p.stalled(1, quiet(12)));
        assert!(!p.stalled(1, quiet(12)));
        assert!(p.stalled(1, quiet(70)));
    }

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
