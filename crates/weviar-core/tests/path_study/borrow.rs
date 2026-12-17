//! A helper can reduce the original's outstanding obligation only by returning
//! a complete, independently validated suffix. It cannot reserve any work.
//! The primary never waits for a helper, even if the latter is still reading.
use super::*;
use std::ops::Range;
use std::sync::atomic::AtomicBool;
use tokio::sync::oneshot;

#[path = "service.rs"]
mod service;

const MIB: usize = 1 << 20;
const SIZE: usize = 15 * MIB;
const OLD: usize = 8 * MIB;
const PRIMARY: usize = 2 * MIB;
const OFFER: usize = MIB / 2;

struct Pending {
    range: Range<usize>,
    cancel: oneshot::Sender<()>,
}

// One scheduler, at most one request per source. Neither network calls nor
// validation run under this lock. Neither writer can touch the output.
struct Copy {
    output: Vec<u8>,
    primary_end: usize,
    suffix: usize,
    pending: Option<Pending>,
    withdrawn: usize,
    retired: bool,
}

impl Copy {
    fn new(size: usize) -> Self {
        Self {
            output: vec![0; size],
            primary_end: 0,
            suffix: size,
            pending: None,
            withdrawn: 0,
            retired: false,
        }
    }

    fn primary(&mut self, width: usize) -> Option<Range<usize>> {
        let start = self.primary_end;
        if start == self.suffix {
            return None;
        }
        self.primary_end = start.saturating_add(width).min(self.suffix);
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.range.start < self.primary_end)
        {
            // A result may already be in the caller's hands. Invalidate the
            // claim under the same lock even if cancellation loses the race.
            let _ = self.pending.take().unwrap().cancel.send(());
            self.withdrawn += 1;
        }
        Some(start..self.primary_end)
    }

    // Leave roughly half the unstarted work open. Once it becomes clear
    // nobody is helping, avoid paying for a long series of small reads.
    fn next_width(&self) -> usize {
        let remaining = self.suffix - self.primary_end;
        if self.retired {
            return remaining;
        }
        remaining
            .div_ceil(2 * OFFER)
            .saturating_mul(OFFER)
            .max(PRIMARY)
    }

    fn offer(&mut self, width: usize) -> Option<(Range<usize>, oneshot::Receiver<()>)> {
        if self.retired
            || width == 0
            || self.pending.is_some()
            || self.suffix - self.primary_end < width
        {
            return None;
        }
        let range = self.suffix - width..self.suffix;
        let (cancel, signal) = oneshot::channel();
        self.pending = Some(Pending {
            range: range.clone(),
            cancel,
        });
        Some((range, signal))
    }

    // Inputs are already authenticated, complete and checked for content
    // equivalence. A cancelled, failed or stale read contributes no bytes.
    fn settle(&mut self, range: Range<usize>, bytes: Option<&[u8]>) -> bool {
        if !self.pending.as_ref().is_some_and(|p| p.range == range) {
            return false;
        }
        self.pending.take();
        let Some(valid) = bytes.filter(|v| v.len() == range.len()) else {
            return false;
        };
        self.output[range.clone()].copy_from_slice(valid);
        self.suffix = range.start;
        true
    }
}

#[test]
fn late_results_cannot_own_the_tail_or_overwrite_the_primary() {
    let mut task = Copy::new(3 * OFFER + 1);
    let bytes = vec![7; OFFER];
    let (first, _signal) = task.offer(OFFER).unwrap();
    assert!(task.settle(first, Some(&bytes)));
    let (part, _signal) = task.offer(OFFER).unwrap();
    assert!(!task.settle(part, Some(&bytes[..1])));
    let (late, mut signal) = task.offer(OFFER).unwrap();
    assert_eq!(task.primary(2 * OFFER), Some(0..2 * OFFER));
    assert_eq!(signal.try_recv(), Ok(()));
    assert!(!task.settle(late, Some(&bytes)));
    assert_eq!(task.primary(OFFER), Some(2 * OFFER..2 * OFFER + 1));
    assert!(task.primary(OFFER).is_none());
    assert_eq!(task.output[2 * OFFER], 0);
    assert_eq!(&task.output[2 * OFFER + 1..], &bytes);
}

// Count bytes that have actually reached each private sink, including
// discarded attempts. No timing signal comes from the synthetic shaper.
#[derive(Clone, Default)]
struct Meter(Arc<AtomicUsize>);
impl Meter {
    fn bytes(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
    fn wait(&self, n: usize) {
        let until = Instant::now() + Duration::from_secs(5);
        while self.bytes() < n {
            assert!(
                Instant::now() < until,
                "no progress toward {n} (received {})",
                self.bytes()
            );
            thread::sleep(Duration::from_millis(1));
        }
    }
}

struct Sink {
    meter: Meter,
    data: Arc<Mutex<Vec<u8>>>,
}
impl tokio::io::AsyncWrite for Sink {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        data: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.data.lock().unwrap().extend_from_slice(data);
        self.meter.0.fetch_add(data.len(), Ordering::Relaxed);
        std::task::Poll::Ready(Ok(data.len()))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.poll_flush(cx)
    }
}

fn pull(
    node: &NativeNode,
    target: &CallTarget,
    object: &ObjectRef,
    meter: &Meter,
    range: Range<usize>,
    name: &str,
    signal: Option<oneshot::Receiver<()>>,
) -> Option<Vec<u8>> {
    let buffer = Arc::new(Mutex::new(Vec::with_capacity(range.len())));
    let writer = Box::new(Sink {
        meter: meter.clone(),
        data: buffer.clone(),
    });
    let request = read(
        &format!("{name}-{}", range.start),
        object,
        range.start as u64,
        range.len() as u64,
    );
    let receipt = match signal {
        Some(rx) => node
            .data_get_cancellable(target.clone(), request, writer, rx)
            .ok()??,
        None => node.data_get(target.clone(), request, writer).unwrap(),
    };
    let data = Arc::try_unwrap(buffer).unwrap().into_inner().unwrap();
    (receipt.state == DataState::Completed
        && receipt.bytes_transferred == range.len() as u64
        && data.len() == range.len())
    .then_some(data)
}

// A separate, already active job. Freeze its rate before inviting a helper.
// When service falls behind, withdraw new offers until that job completes.
// A cautious first offer bounds interference in the shared FIFO experiment.
struct Baseline(Instant, usize, f64);
impl Baseline {
    fn capture(start: Instant, prior: usize, old: &Meter) -> Self {
        let bytes = old.bytes();
        Self(
            Instant::now(),
            bytes,
            bytes.saturating_sub(prior) as f64 / start.elapsed().as_secs_f64(),
        )
    }
    fn lost(&self, now: usize) -> Duration {
        if self.2 <= 0.0 {
            return Duration::ZERO;
        }
        self.0.elapsed().saturating_sub(Duration::from_secs_f64(
            now.saturating_sub(self.1) as f64 / self.2,
        ))
    }
}

// Counterfactual side channel only. A fourth node observes its own stream.
// The borrower gets one bit with a simulated one-way delay, never the rate,
// topology, old job identity, file data, or when assistance began.
fn warn(old: &Meter, pressure: &AtomicBool, delay: Duration, reserve: bool) {
    old.wait(4 * BLOCK);
    let start = Instant::now();
    let initial = old.bytes();
    if !reserve {
        old.wait(24 * BLOCK);
        let baseline = Baseline::capture(start, initial, old);
        while old.bytes() < OLD && baseline.lost(old.bytes()) <= Duration::from_millis(12) {
            thread::sleep(Duration::from_millis(2));
        }
        if old.bytes() >= OLD {
            return;
        }
    }
    thread::sleep(delay);
    pressure.store(true, Ordering::Release);
    old.wait(OLD);
    thread::sleep(delay);
    pressure.store(false, Ordering::Release);
}

fn run(case: &str, policy: &str, trial: usize) {
    let guard = !matches!(policy, "eager" | "solo" | "fixed");
    let solo = policy == "solo";
    // In the burst experiment the old task belongs to a different consumer.
    // Its progress is measured for evaluation only, never sent to the borrower.
    let local_job = matches!(case, "occupied" | "hidden" | "separate");
    let old_active = local_job || matches!(case, "bursts" | "unseen" | "distant");
    let cut = matches!(case, "depart" | "early" | "return");
    let dir = tempfile::tempdir().unwrap();
    let (node, peers, remote) = if matches!(case, "unseen" | "distant") {
        let (node, [a, c, d]) = members(&dir, ["source-a", "source-c", "reader-d"]);
        (node, [a, c], Some(d))
    } else {
        let (node, peers) = sources(&dir);
        (node, peers, None)
    };
    let pressure = AtomicBool::new(false);
    let [main, extra] = &peers;
    let work = Mutex::new(Copy::new(SIZE));
    let (front, back, old) = (Meter::default(), Meter::default(), Meter::default());
    let join = if case == "late" {
        SIZE - BLOCK
    } else {
        PRIMARY
    };
    let cutoff = if case == "early" {
        2 * BLOCK
    } else {
        4 * OFFER + 2 * BLOCK
    };
    let start = Instant::now();
    let ms = |d: Duration| d.as_micros() as f64 / 1000.;
    let result = thread::scope(|timers| {
        let other = service::install(timers, &peers, case, guard);
        let user = if matches!(case, "hidden" | "unseen" | "distant") {
            main
        } else {
            extra
        };
        let previous_client = match &remote {
            Some(peer) => &peer._node,
            None if case == "bursts" => &main._node,
            None => &node,
        };
        let outcome = thread::scope(|scope| {
            if matches!(policy, "signal" | "delayed" | "reserve") {
                scope.spawn(|| {
                    warn(
                        &old,
                        &pressure,
                        Duration::from_millis(if policy == "signal" { 0 } else { 50 }),
                        policy == "reserve",
                    )
                });
            }
            let mut before = 0;
            let existing = old_active.then(|| {
                scope.spawn(|| {
                    let data = pull(
                        previous_client,
                        &user.target,
                        &other,
                        &old,
                        0..OLD,
                        "active",
                        None,
                    )
                    .unwrap();
                    let elapsed = ms(start.elapsed());
                    let received_during = SIZE - work.lock().unwrap().suffix;
                    for (a, b) in data.chunks(BLOCK).zip(user.source.content.chunks(BLOCK)) {
                        assert_eq!(a[0], b[0] ^ 1);
                        assert!(a[1..] == b[1..]);
                    }
                    (elapsed, received_during)
                })
            });
            if old_active {
                old.wait(4 * BLOCK);
                before = old.bytes();
            }
            let request = Instant::now();
            let (work, node, front, back) = (&work, &node, &front, &back);
            let original = scope.spawn(move || {
                let mut requests = 0;
                loop {
                    let range = {
                        let mut task = work.lock().unwrap();
                        let width = match policy {
                            "solo" => SIZE,
                            "fixed" => PRIMARY,
                            _ => task.next_width(),
                        };
                        task.primary(width)
                    };
                    let Some(range) = range else {
                        break;
                    };
                    let bytes = pull(
                        node,
                        &main.target,
                        &main.source.object,
                        front,
                        range.clone(),
                        "primary",
                        None,
                    )
                    .unwrap();
                    work.lock().unwrap().output[range].copy_from_slice(&bytes);
                    requests += 1;
                }
                (ms(request.elapsed()), requests)
            });
            let (tx, rx) = std::sync::mpsc::channel();
            let departure = (cut && !solo).then(|| {
                scope.spawn(move || {
                    back.wait(cutoff);
                    let at = ms(request.elapsed());
                    extra._node.stop().unwrap();
                    if case == "return" {
                        let threshold = (front.bytes() + MIB).min(SIZE - 4 * MIB);
                        front.wait(threshold);
                        extra._node.start(r#"{"direct_only":true}"#).unwrap();
                        tx.send(direct_target(&extra._node)).unwrap();
                    }
                    at
                })
            });
            let mut attempts = 0;
            let mut declines = 0;
            let mut delayed = None;
            let mut added = None;
            let mut returned = None;
            let mut at_exit = 0;
            let mut no_gain = false;
            let mut paused_remotely = false;
            if !solo && policy != "fixed" {
                front.wait(4 * BLOCK);
                let observed = (Instant::now(), front.bytes());
                front.wait(join);
                let primary = Baseline::capture(observed.0, observed.1, front);
                let local = local_job.then(|| Baseline::capture(request, before, &old));
                added = Some(ms(request.elapsed()));
                let mut route = extra.target.clone();
                loop {
                    while pressure.load(Ordering::Acquire) && !original.is_finished() {
                        paused_remotely = true;
                        thread::sleep(Duration::from_millis(2));
                    }
                    if guard
                        && local.as_ref().is_some_and(|r| {
                            old.bytes() < OLD && r.lost(old.bytes()) > Duration::from_millis(8)
                        })
                    {
                        delayed = Some(old.bytes() / BLOCK);
                        while old.bytes() < OLD && !original.is_finished() {
                            thread::sleep(Duration::from_millis(2));
                        }
                    }
                    // If we ate almost as much progress as we contributed,
                    // keep the path in reserve instead of feeding it.
                    let contributed = SIZE - work.lock().unwrap().suffix;
                    if guard
                        && contributed >= OFFER
                        && primary.2 > 0.
                        && primary.lost(front.bytes()).as_secs_f64() * primary.2
                            > contributed as f64 * 0.70
                    {
                        no_gain = true;
                        break;
                    }
                    let width = local
                        .as_ref()
                        .filter(|_| guard && attempts < 2 && old.bytes() < OLD)
                        .map_or(OFFER, |r| {
                            ((r.2 * 0.012) as usize / BLOCK * BLOCK).clamp(BLOCK, OFFER)
                        });
                    let Some((range, cancel)) = work.lock().unwrap().offer(width) else {
                        break;
                    };
                    attempts += 1;
                    let response = pull(
                        node,
                        &route,
                        &extra.source.object,
                        back,
                        range.clone(),
                        "extra",
                        Some(cancel),
                    );
                    // Trusted fixture oracle only. A real multi-owner copy would require
                    // owner-authorized evidence of content equality for each range.
                    let valid = response
                        .as_deref()
                        .filter(|x| *x == &main.source.content[range.clone()]);
                    if !work.lock().unwrap().settle(range, valid) {
                        declines += 1;
                        if cut && returned.is_none() {
                            at_exit = SIZE - work.lock().unwrap().suffix;
                        }
                        if case != "return" || returned.is_some() {
                            break;
                        }
                        route = rx.recv_timeout(Duration::from_secs(4)).unwrap();
                        returned = Some(ms(request.elapsed()));
                    }
                }
                work.lock().unwrap().retired = true;
            }
            let (ready, requests) = original.join().unwrap();
            let done = ms(request.elapsed());
            let quit = departure.map(|t| t.join().unwrap());
            let prior = existing.map(|t| t.join().unwrap());
            let task = work.lock().unwrap();
            assert!(
                task.output == main.source.content[..SIZE],
                "incorrect assembled object"
            );
            assert_eq!(front.bytes(), task.suffix);
            assert!(task.pending.is_none());
            let kept = SIZE - task.suffix;
            if !solo && policy != "fixed" {
                if matches!(case, "early" | "late" | "wrong") {
                    assert_eq!(kept, 0);
                }
                if matches!(case, "depart" | "silent") {
                    assert_eq!(kept, 4 * OFFER);
                }
                if case == "return" {
                    assert!(kept > at_exit && returned.is_some(),
                        "received {kept} bytes, before exit {at_exit}, left at {quit:?}, returned at {returned:?}, ready {ready}, attempts {attempts}, declined {declines}");
                }
                if case == "silent" {
                    assert_eq!(task.withdrawn, 1);
                }
                if case == "wrong" {
                    assert_eq!(back.bytes(), OFFER);
                    assert_eq!(declines, 1);
                }
            }
            json!({"case":case,"policy":policy,"trial":trial,
                "ready_ms":ready,"done_ms":done,"old_ms":prior.map(|p|p.0),"joined_ms":added,
                "helper_bytes_before_old_done":prior.map(|p|p.1),
                "remote_pause":paused_remotely,
                "departed_ms":quit,"rejoined_ms":returned,"helper_attempts":attempts,
                "helper_bytes":kept,"discarded_bytes":back.bytes()-kept,"declined":declines,
                "at_exit":at_exit,"withdrawn":task.withdrawn,"paused_at_block":delayed,
                "primary_requests":requests,"no_gain":no_gain})
        });
        for peer in &peers {
            peer._node
                .set_storage_provider(peer.source.clone())
                .unwrap();
        }
        outcome
    });
    println!("STUDY {result}");
}

#[test]
#[ignore = "local authorized replicas and synthetic service limits"]
fn temporary_member() {
    for case in ["free", "occupied", "hidden", "separate", "shared", "bursts"] {
        let policies: &[&str] = match case {
            "free" => &["solo", "fixed", "protect"],
            "occupied" | "hidden" | "shared" | "bursts" => &["solo", "eager", "protect"],
            "separate" => &["solo", "protect"],
            _ => &["protect"],
        };
        for trial in 0..3 {
            for i in 0..policies.len() {
                run(case, policies[(i + trial) % policies.len()], trial);
            }
        }
    }
}

#[test]
#[ignore = "competing third-party transfer, with and without a feedback channel"]
fn invisible_competition() {
    let policies = ["solo", "protect", "signal", "delayed"];
    for trial in 0..3 {
        for i in 0..policies.len() {
            run("unseen", policies[(trial + i) % policies.len()], trial);
        }
    }
}

#[test]
#[ignore = "compare asking early on a shared and an independent access link"]
fn prior_notice() {
    let policies = ["solo", "delayed", "reserve"];
    for case in ["unseen", "distant"] {
        for trial in 0..3 {
            for i in 0..policies.len() {
                run(case, policies[(trial + i) % policies.len()], trial);
            }
        }
    }
}

#[test]
#[ignore = "withdraw and rejoin during native reads"]
fn temporary_departure() {
    for case in ["return", "silent", "wrong", "late", "early", "depart"] {
        run(case, "protect", 0);
    }
}
