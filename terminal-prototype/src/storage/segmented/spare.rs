//! Optional, revocable work on the *same* authenticated SFTP source.
//! The ordinary lanes own every byte until an optional read has completed.
//! Never put a relay on the critical path or give it a write handle.
use super::*;
use crate::node::mesh_gateway;
use std::collections::BTreeMap;
use std::fs::OpenOptions;

const POLL: Duration = Duration::from_millis(75);

// At most the first local transfer can borrow. Subsequent transfers signal
// contention with shared locks. Process exit releases both kinds of lease.
// Optional accounting failures never prevent a normal job from starting.
pub(in crate::storage) struct Activity {
    state: PathBuf,
    _foreground: Option<File>,
    _lease: File,
    others: Option<File>,
}

fn open(path: PathBuf) -> Option<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .ok()
}

impl Activity {
    pub(in crate::storage) fn start(folder: &Path) -> Option<Self> {
        let jobs = folder.parent()?;
        if jobs.file_name()? != "storage-transfers" {
            return None;
        }
        let state = jobs.parent()?.to_owned();
        let mesh = state.join("mesh");
        let foreground = mesh_gateway::foreground_activity(&state);
        let first = open(mesh.join("transfer-first.lock"))?;
        let others = open(mesh.join("transfer-others.lock"))?;
        let (lease, others) = if first.try_lock().is_ok() {
            (first, Some(others))
        } else {
            // The only exclusive holder is the instantaneous alone() probe.
            // Register after that probe rather than losing a concurrent job.
            others.lock_shared().ok()?;
            (others, None)
        };
        Some(Self {
            state,
            _foreground: foreground,
            _lease: lease,
            others,
        })
    }

    fn alone(&self) -> bool {
        self.others
            .as_ref()
            .is_some_and(|file| file.try_lock().is_ok() && file.unlock().is_ok())
    }
}

impl Progress {
    // The first pending part belongs to its current writer, even on retry.
    // Re-check after every I/O boundary. An ordinary split may have moved
    // the tail to a different lane while the optional request was in flight.
    fn donor(&self, part: usize) -> Option<usize> {
        self.lanes
            .iter()
            .position(|l| l.pending.start < part && l.pending.end == part + 1)
    }
}

impl Download<'_> {
    fn primary_bytes(&self) -> u64 {
        let p = self.progress.lock().unwrap();
        self.live(&p).saturating_sub(p.borrowed)
    }

    // Prefer a tail with the longest remaining service time. Do not start
    // another SFTP process when its donor would reach it during setup.
    fn tail(&self) -> Option<(usize, f64)> {
        let p = self.progress.lock().unwrap();
        let now = Instant::now();
        p.lanes
            .iter()
            .enumerate()
            .filter_map(|(i, lane)| {
                if lane.pending.len() < 2 {
                    return None;
                }
                let part = lane.pending.end - 1;
                let position = self.position(i);
                let rate = lane.recent.max(lane.rate(position, now));
                if rate <= 0. {
                    return None;
                }
                let headroom = (part as u64 * self.width).saturating_sub(position) as f64 / rate;
                let setup = lane.startup?.as_secs_f64();
                (headroom > setup.max(0.5)).then_some((part, headroom))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
    }

    fn eligible(&self, part: usize) -> bool {
        !self.stop() && self.progress.lock().unwrap().donor(part).is_some()
    }
}

// Compare against the measured sum of all original lanes before the first
// offer. Never learn a lower baseline from contention we just introduced.
fn displaced(rate: f64, elapsed: Duration, primary: u64, extra: u64) -> bool {
    if elapsed < Duration::from_secs(1) || extra < MIB {
        return false;
    }
    let expected = elapsed.as_secs_f64() * rate;
    let loss = expected - primary as f64;
    loss > expected * 0.12 && loss > extra as f64 * 0.70
}

struct Comparison {
    rate: f64,
    first: Option<(Instant, u64, u64)>,
}

impl Comparison {
    // Keep the pre-assistance baseline across successful requests. Several
    // shorter-than-one-second parts together can displace the original.
    fn lost_capacity(&mut self, now: Instant, primary: u64, extra: u64) -> bool {
        let (at, base, first) = *self.first.get_or_insert((now, primary, extra));
        displaced(
            self.rate,
            now.duration_since(at),
            primary.saturating_sub(base),
            extra.saturating_sub(first),
        )
    }
}

enum Read {
    Ready(Vec<u8>, [u8; 32]),
    Unavailable,
    Contended,
    Yield,
}

// Always drop the process group before joining a possibly blocked pipe
// reader. A stalled, incompatible or busy helper has no retry authority
// over the original lanes.
fn attempt(
    plan: &Plan,
    folder: &Path,
    state: &Download,
    activity: &Activity,
    hop: &str,
    part: usize,
    comparison: &mut Comparison,
) -> Result<Read> {
    let received = &state.spare_ingress;
    let offset = part as u64 * state.width;
    let size = state.width.min(plan.size - offset);
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size as usize)?;
    bytes.resize(size as usize, 0);
    if !state.eligible(part) || !activity.alone() {
        return Ok(Read::Yield);
    }
    let mut child = range_command(plan, folder, offset, size, Some(hop))?
        .spawn_while(lifetime::Lease::Stderr, || {
            state.eligible(part) && activity.alone()
        })?;
    let pipe = child.stdout().context("缺少协作读取管道。")?;
    std::thread::scope(|scope| {
        let reader = std::thread::Builder::new()
            .name("range-input".into())
            .spawn_scoped(scope, move || {
                let mut out = io::Cursor::new(&mut bytes[..]);
                write_part(pipe, &mut out, 0, size, received)
                    .map(|digest| digest.map(|hash| (bytes, hash)))
            })?;
        let poll = move || -> Result<Read> {
            let prior = state.progress.lock().unwrap().borrowed;
            let mut last = (0, Instant::now());
            loop {
                if !state.eligible(part) || !activity.alone() {
                    child.withdraw();
                    return Ok(Read::Yield);
                }
                let n = received.load(Ordering::Relaxed);
                if n != last.0 {
                    last = (n, Instant::now());
                }
                if last.1.elapsed() > Duration::from_secs(4) {
                    child.withdraw();
                    return Ok(Read::Unavailable);
                }
                if n > 0
                    && comparison.lost_capacity(Instant::now(), state.primary_bytes(), prior + n)
                {
                    child.withdraw();
                    return Ok(Read::Contended);
                }
                if let Some(status) = child.poll()? {
                    drop(child);
                    if status.success() {
                        if let Some((bytes, hash)) = reader
                            .join()
                            .map_err(|_| anyhow::anyhow!("协作读取异常退出。"))??
                        {
                            return Ok(Read::Ready(bytes, hash));
                        }
                    }
                    return Ok(Read::Unavailable);
                }
                std::thread::sleep(POLL);
            }
        };
        poll()
    })
}

pub(super) fn run(
    plan: &Plan,
    folder: &Path,
    staging: &tempfile::NamedTempFile,
    state: &Download,
    activity: &Activity,
) -> Result<()> {
    let Some(endpoint) = plan.endpoint.as_deref() else {
        return Ok(());
    };
    if activity.others.is_none() {
        return Ok(());
    }
    // An ordinary transfer can start and finish without a relay, or before
    // the observation window closes. A newly available member can still
    // participate as long as at least one complete tail remains unstarted.
    let mut observation = None;
    let mut comparison = None;
    let mut next = Instant::now();
    // Scoped to this download and to both enrollments. Refusal must not count
    // as route failure or hide a different member who can help right now.
    let mut deferred: BTreeMap<String, (u32, Instant)> = BTreeMap::new();
    let mut estimate = None;
    loop {
        std::thread::sleep(POLL);
        if state.stop() {
            break;
        }
        let now = Instant::now();
        if now < next {
            continue;
        }
        let done = state.primary_bytes();
        if done < MIB {
            continue;
        }
        let (at, base) = *observation.get_or_insert((now, done));
        if at.elapsed() < Duration::from_millis(1200) {
            continue;
        }
        if !activity.alone() {
            observation = None;
            comparison = None;
            next = now + Duration::from_millis(500);
            continue;
        }
        let Some((part, headroom)) = state.tail() else {
            break;
        };
        if estimate.is_some_and(|cost: f64| cost > headroom) {
            break;
        }
        let rate = done.saturating_sub(base) as f64 / at.elapsed().as_secs_f64();
        if rate <= 0. {
            break;
        }
        let Some(hop) = mesh_gateway::spare_candidate(&activity.state, endpoint, |id| {
            deferred.get(id).is_none_or(|(_, until)| now >= *until)
        }) else {
            next = now + Duration::from_secs(1);
            continue;
        };
        let Ok(mut out) = staging.reopen() else {
            break;
        };
        let window = comparison.get_or_insert(Comparison { rate, first: None });
        let result =
            attempt(plan, folder, state, activity, &hop, part, window).unwrap_or(Read::Unavailable);
        let bytes = state.spare_ingress.load(Ordering::Relaxed);
        if let Read::Ready(data, hash) = result {
            let mut p = state.progress.lock().unwrap();
            if let Some(i) = p.donor(part) {
                // Ownership changes only after the optional process has exited
                // successfully. A lane can never start this part after this
                // point. No blocking file writes under the scheduling lock.
                p.lanes[i].pending.end = part;
                drop(p);
                out.seek(SeekFrom::Start(part as u64 * state.width))?;
                out.write_all(&data)?;
                let mut p = state.progress.lock().unwrap();
                state.spare_ingress.store(0, Ordering::Relaxed);
                p.confirmed += bytes;
                p.borrowed += bytes;
                p.hashes[part] = hash;
                state.report(&mut p, Some(part), Instant::now())?;
                estimate = Some(now.elapsed().as_secs_f64());
                deferred.remove(&hop);
                continue;
            }
            state.spare_ingress.store(0, Ordering::Relaxed);
            p.discarded += bytes;
            state.report(&mut p, None, Instant::now())?;
            break;
        }
        if bytes > 0 {
            let mut p = state.progress.lock().unwrap();
            state.spare_ingress.store(0, Ordering::Relaxed);
            p.discarded += bytes;
            state.report(&mut p, None, Instant::now())?;
        }
        if matches!(result, Read::Contended) {
            break;
        }
        comparison = None;
        observation = None;
        if matches!(result, Read::Unavailable) {
            if deferred.len() >= 64 && !deferred.contains_key(&hop) {
                break;
            }
            let (misses, until) = deferred.entry(hop).or_insert((0, now));
            // Actual bytes mean the relay admitted us again. A later
            // withdrawal must not inherit a long run of prior refusals.
            *misses = if bytes > 0 { 0 } else { (*misses + 1).min(6) };
            *until = Instant::now() + Duration::from_secs(1u64 << *misses);
            estimate = None;
        }
        next = Instant::now() + Duration::from_millis(250);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_read_cannot_take_a_part_already_owned_or_moved() {
        let now = Instant::now();
        let mut p = Progress {
            lanes: vec![Lane::new(0..4, MAX_PART, now)],
            hashes: vec![],
            confirmed: 0,
            borrowed: 0,
            discarded: 0,
            sample: (now, 0),
            speed: 0,
        };
        assert_eq!(p.donor(3), Some(0));
        p.lanes[0].pending.end = 3;
        p.lanes.push(Lane::new(3..4, MAX_PART, now));
        assert!(p.donor(3).is_none());
        p.lanes[0].pending.start = 2;
        assert!(p.donor(2).is_none());
    }

    #[test]
    fn extra_bytes_are_not_additional_capacity_when_the_original_loses_as_much() {
        let base = 24.0 * MIB as f64;
        let window = Duration::from_secs(1);
        assert!(displaced(base, window, 18 * MIB, 6 * MIB));
        assert!(!displaced(base, window, 23 * MIB, 6 * MIB));
        assert!(!displaced(base, Duration::from_millis(100), 0, 2 * MIB));
        let mut sample = Comparison {
            rate: base,
            first: None,
        };
        let start = Instant::now();
        for i in 0..=2 {
            assert_eq!(
                sample.lost_capacity(
                    start + Duration::from_millis(i * 500),
                    i * 9 * MIB,
                    i * 3 * MIB
                ),
                i == 2
            );
        }
    }

    #[test]
    fn local_work_takes_precedence_and_exiting_releases_its_lease() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("mesh")).unwrap();
        let jobs = dir.path().join("storage-transfers");
        let first = Activity::start(&jobs.join("one")).unwrap();
        assert!(first.alone());
        let second = Activity::start(&jobs.join("two")).unwrap();
        assert!(!first.alone() && !second.alone());
        drop(second);
        assert!(first.alone());
    }
}
