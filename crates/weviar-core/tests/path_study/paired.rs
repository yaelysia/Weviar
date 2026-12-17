//! An experiment in assigning a foreground range during a two-source copy.
//! Both sources already have useful work. A background range of identical
//! length gives a *proxy* for the path not chosen, not a causal guarantee.
use super::*;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Barrier, Mutex,
    },
};
use weviar_core::{
    rpc::{ErrorCode, RpcError},
    storage::{
        ReadRequest, ReadStream, StorageContext, StorageFuture, StorageOperation, StorageProvider,
        WriteRequest, WriteStream,
    },
};

const BLOCK: usize = 64 * 1024;
const ROUNDS: usize = 120;
const HISTORY: usize = 12;
const MARGIN_US: i64 = 2_000;

#[path = "borrow.rs"]
mod borrow;

fn saving([a, b]: [u32; 2], slack: u32) -> i64 {
    let cost = |us: u32| i64::from(us.saturating_sub(slack).min(250_000));
    cost(a) - cost(b)
}

// Input is restricted to completed reads and the consumer's time budget.
// One instance per source pair, direction, network context and size class.
#[derive(Default)]
struct Assignment {
    previous: Option<[u32; 2]>,
    history: [VecDeque<[u32; 2]>; 3],
}

impl Assignment {
    fn band(&self) -> Option<usize> {
        self.previous.map(|[a, b]| {
            if a >= b {
                2
            } else if a * 5 >= b * 2 {
                1
            } else {
                0
            }
        })
    }

    // Prefer the normally cheaper source A unless prior *next-round* waits
    // in this band repay a small hysteresis cost. Reprice for today's slack.
    fn pick(&self, slack: u32) -> usize {
        let Some(band) = self.band() else { return 0 };
        let history = &self.history[band];
        if history.len() < 3 {
            return 0;
        }
        let mut wins = 0;
        let mut gain = 0;
        for (age, &pair) in history.iter().rev().enumerate() {
            let benefit = saving(pair, slack) - MARGIN_US;
            wins += usize::from(benefit > 0);
            gain += (HISTORY - age) as i64 * benefit;
        }
        // One extreme outlier cannot justify steering most future requests.
        usize::from(gain > 0 && wins * 2 > history.len())
    }

    fn observe(&mut self, elapsed: [u32; 2], slack: u32, choice: usize) {
        if let Some(band) = self.band() {
            let history = &mut self.history[band];
            if choice == 1
                && saving(elapsed, slack) < -MARGIN_US
                && history.back().is_some_and(|&old| saving(old, slack) < -MARGIN_US)
            {
                history.clear();
            }
            if history.len() == HISTORY {
                history.pop_front();
            }
            history.push_back(elapsed);
        }
        self.previous = Some(elapsed);
    }
}

// Two distinct, read-only synthetic grants. The lab knows both sources
// contain exactly the same immutable bytes. An ObjectRef never crosses owners.
struct Source {
    object: ObjectRef,
    pause_ms: AtomicU64,
    fast_blocks: AtomicUsize,
    content: Arc<Vec<u8>>,
}

fn unsupported<T: Send + 'static>() -> StorageFuture<T> {
    Box::pin(async {
        Err(RpcError::before(
            ErrorCode::UnsupportedCapability,
            "read-only fixture",
        ))
    })
}

impl StorageProvider for Source {
    fn control(&self, _: StorageContext, _: StorageOperation) -> StorageFuture {
        unsupported()
    }
    fn open_write(&self, _: StorageContext, _: WriteRequest) -> StorageFuture<WriteStream> {
        unsupported()
    }
    fn open_read(&self, _: StorageContext, r: ReadRequest) -> StorageFuture<ReadStream> {
        let Some(length) = r.length else {
            return unsupported();
        };
        if r.reference != self.object
            || length == 0
            || length > self.content.len() as u64
            || r.offset > self.content.len() as u64 - length
        {
            return unsupported();
        }
        let start = r.offset as usize;
        let block = self.content[start..start + length as usize].to_vec();
        let pause = self.pause_ms.load(Ordering::Relaxed);
        let remaining = self
            .fast_blocks
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count != usize::MAX).then(|| count.saturating_sub(block.len().div_ceil(BLOCK)))
            })
            .ok();
        Box::pin(async move {
            // Mirror variable end-to-end service time at the provider only.
            // No traffic shaping, real network faults or production identities.
            if pause > 0 {
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
            if let Some(fast) = remaining {
                use tokio::io::AsyncWriteExt;
                let (mut send, reader) = tokio::io::duplex(BLOCK);
                tokio::spawn(async move {
                    let mut due = tokio::time::Instant::now();
                    for (i, bytes) in block.chunks(BLOCK).enumerate() {
                        due += Duration::from_millis(if i < fast { 1 } else { 6 });
                        tokio::time::sleep_until(due).await;
                        if send.write_all(bytes).await.is_err() {
                            break;
                        }
                    }
                });
                return Ok(ReadStream {
                    reader: Box::new(reader),
                    length: Some(length),
                });
            }
            Ok(ReadStream {
                reader: Box::new(std::io::Cursor::new(block)),
                length: Some(length),
            })
        })
    }
}

struct Peer {
    _node: Arc<NativeNode>,
    target: CallTarget,
    source: Arc<Source>,
}

fn sources(dir: &tempfile::TempDir) -> (Arc<NativeNode>, [Peer; 2]) {
    members(dir, ["source-a", "source-b"])
}

fn members<const N: usize>(
    dir: &tempfile::TempDir,
    names: [&str; N],
) -> (Arc<NativeNode>, [Peer; N]) {
    let state = dir.path().join("consumer");
    let consumer = NativeNode::open(state.to_str().unwrap(), "consumer").unwrap();
    let owner = profile(&consumer);
    let identity = signer(&state);
    let mut proof = Proof::create(owner.clone(), &identity).unwrap();
    let peers = names.map(|name| {
        let node = NativeNode::open(dir.path().join(name).to_str().unwrap(), name).unwrap();
        proof = proof
            .changed(
                &MemberRef::from(&owner),
                Change::Include(profile(&node)),
                &identity,
            )
            .unwrap();
        node
    });
    let roster = serde_json::to_string(&proof).unwrap();
    for node in peers.iter().chain([&consumer]) {
        node.install_roster(&roster).unwrap();
        node.start(r#"{"direct_only":true}"#).unwrap();
    }
    let content = Arc::new(
        (0..(ROUNDS + 1) * 2 * BLOCK)
            .map(|i| ((i / BLOCK) * 19 + i % 251) as u8)
            .collect::<Vec<_>>(),
    );
    (
        consumer,
        peers.map(|node| {
            let target = direct_target(&node);
            let source = Arc::new(Source {
                object: ObjectRef {
                    owner: target.member.clone(),
                    root: "lab".into(),
                    grant_version: 1,
                    object_id: "test".into(),
                    version: Some("immutable".into()),
                },
                content: content.clone(),
                pause_ms: AtomicU64::new(0),
                fast_blocks: AtomicUsize::new(usize::MAX),
            });
            node.set_storage_provider(source.clone()).unwrap();
            Peer {
                _node: node,
                target,
                source,
            }
        }),
    )
}

fn fetch(consumer: &NativeNode, peer: &Peer, block: usize, id: String) -> u32 {
    fetch_range(consumer, peer, block, 1, id)
}

fn fetch_range(consumer: &NativeNode, peer: &Peer, block: usize, count: usize, id: String) -> u32 {
    let offset = BLOCK * block;
    let len = count * BLOCK;
    let req = read(&id, &peer.source.object, offset as u64, len as u64);
    let (tx, mut rx) = tokio::io::duplex(len);
    let start = Instant::now();
    let result = consumer.data_get(peer.target.clone(), req, Box::new(tx)).unwrap();
    let elapsed = start.elapsed().as_micros() as u32;
    assert_eq!(result.state, DataState::Completed);
    assert_eq!(result.bytes_transferred, len as u64);
    let mut bytes = Vec::with_capacity(len);
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(tokio::io::AsyncReadExt::read_to_end(&mut rx, &mut bytes))
        .unwrap();
    assert!(
        bytes.as_slice() == &peer.source.content[offset..offset + len],
        "unexpected data for block {block}"
    );
    elapsed
}

fn pair(consumer: &NativeNode, peers: &[Peer; 2], round: usize, urgent: usize) -> [u32; 2] {
    let sync = Barrier::new(2);
    thread::scope(|scope| {
        let sync = &sync;
        let handles = [0, 1].map(|index| {
            let peer = &peers[index];
            scope.spawn(move || {
                // Urgent reads advance from the front, background reads from
                // the end. The two ranges never overlap, even at the last pair.
                let block = if index == urgent {
                    round
                } else {
                    (ROUNDS + 1) * 2 - 1 - round
                };
                sync.wait();
                fetch(consumer, peer, block, format!("r-{round}-{index}"))
            })
        });
        handles.map(|h| h.join().unwrap())
    })
}

// Irregular intervals and different service times from the development traces.
// Only the fixture knows whether the previous warning actually predicts a stall.
fn schedule(scenario: &str) -> Vec<[u64; 2]> {
    let mut seed = 91837u32;
    let mut random = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        u64::from(seed >> 16)
    };
    let mut warning = 2;
    (0..ROUNDS)
        .map(|round| {
            let probability = match scenario {
                "recovers" => 12,
                "reversal" if round >= ROUNDS / 2 => 0,
                _ => 76,
            };
            let risk = random() % 100;
            let a = if scenario == "unpredictable" {
                if risk < 20 {
                    100
                } else {
                    3
                }
            } else if round == warning {
                20
            } else if round == warning + 1 {
                warning += 3 + (random() % 5) as usize;
                if risk < probability {
                    100
                } else {
                    3
                }
            } else if risk < 3 {
                73
            } else {
                3
            };
            [a + random() % 5, 31 + random() % 10]
        })
        .collect()
}

#[test]
#[ignore = "two-source foreground scheduling experiment"]
fn foreground_during_copy() {
    for scenario in ["degrades", "recovers", "reversal", "unpredictable"] {
        let dir = tempfile::tempdir().unwrap();
        let (consumer, peers) = sources(&dir);
        let mut assignment = Assignment::default();
        pair(&consumer, &peers, ROUNDS, 0); // Only time requests on established data transports.
        for (round, delays) in schedule(scenario).into_iter().enumerate() {
            let slack = 20_000;
            let urgent = assignment.pick(slack);
            for (peer, ms) in peers.iter().zip(delays) {
                peer.source.pause_ms.store(ms, Ordering::Relaxed);
            }
            let us = pair(&consumer, &peers, round, urgent);
            println!(
                "STUDY {}",
                json!({"test":"paired","scenario":scenario,"sample":round,
                "slack":slack,"chosen":urgent,"band":assignment.band(),"us":us,"delay_ms":delays})
            );
            assignment.observe(us, slack, urgent);
        }
    }
}

// Jointly price the unassigned tail. A is free now, B is expected to be
// busy for d more microseconds. Equal finish implies xa = d + (R-x)b.
// Only assign *new* ranges. An overdue estimate cannot reserve work for B.
#[derive(Default)]
struct Tail {
    next: usize,
    lanes: [Option<(usize, Instant)>; 2],
}

impl Tail {
    fn claim(&mut self, i: usize, total: usize, last: Option<(usize, u32)>) -> (usize, usize) {
        let first = self.next;
        let remaining = total - first;
        if remaining == 0 {
            return (first, 0);
        }
        let now = Instant::now();
        let (n, unit) = if let Some((blocks, us)) = last {
            let a = (us as usize / blocks).max(1);
            let limit = (60_000 / a).clamp(1, 64);
            let fair = self.lanes[1 - i].map_or(limit, |(b, until)| {
                if now.saturating_duration_since(until) > Duration::from_millis(4) {
                    return limit;
                }
                let busy = until.saturating_duration_since(now).as_micros() as usize;
                let share = (remaining * b + busy).div_ceil(a + b);
                // Avoid a new stream to recover less than one setup time.
                if remaining.saturating_sub(share) * a < 5000 {
                    remaining
                } else {
                    share
                }
            });
            (fair.min(limit), a)
        } else {
            (16, 0)
        };
        let count = n.min(remaining);
        self.next += count;
        if unit > 0 {
            self.lanes[i] = Some((unit, now + Duration::from_micros((unit * count) as u64)));
        }
        (first, count)
    }
}

// Static partition, single blocks, fixed batches and a per-source time budget
// all compete for the same two active slots. Allocate each range exactly once.
fn copy(consumer: &NativeNode, peers: &[Peer; 2], trial: usize, case: &str, policy: &str) {
    let small = matches!(case, "stable" | "opening");
    let count = if small { 96 } else { 192 };
    let next = AtomicUsize::new(0);
    let tail = Mutex::new(Tail::default());
    let start = Instant::now();
    let results = thread::scope(|scope| {
        let next = &next;
        let tail = &tail;
        let handles = [0, 1].map(|i| {
            let peer = &peers[i];
            scope.spawn(move || {
                let slow = i == trial % 2;
                if !small {
                    let fast = match case {
                        "early" if slow => 8,
                        "late" if slow => 44,
                        _ => count,
                    };
                    peer.source.fast_blocks.store(fast, Ordering::Relaxed);
                }
                let mut blocks = Vec::new();
                let mut requests = Vec::new();
                let mut last = None;
                let mut width = match policy {
                    "split" if !small => count / 2,
                    "blocks" | "split" => 1,
                    _ => 16,
                };
                loop {
                    let (first, n) = if policy == "coordinated" {
                        tail.lock().unwrap().claim(i, count, last)
                    } else if policy == "split" {
                        if blocks.len() == count / 2 {
                            break;
                        }
                        (i * count / 2 + blocks.len(), width)
                    } else {
                        let first = next.fetch_add(width, Ordering::Relaxed);
                        (first, width.min(count.saturating_sub(first)))
                    };
                    if first >= count {
                        break;
                    }
                    if small {
                        let ms = if case == "opening" && slow && blocks.len() >= 8 {
                            25
                        } else {
                            4
                        };
                        peer.source.pause_ms.store(ms, Ordering::Relaxed);
                    }
                    let id = format!("copy-{case}-{trial}-{policy}-{first}");
                    let us = fetch_range(consumer, peer, first, n, id);
                    last = Some((n, us));
                    requests.push(n);
                    blocks.extend(first..first + n);
                    if policy == "budget" {
                        // Target ~60 ms of future work for each worker. Reuse
                        // its own last completion, including actual setup cost.
                        width = (n * 60_000 / (us.max(1) as usize)).clamp(1, 64);
                    }
                }
                (blocks, requests)
            })
        });
        handles.map(|h| h.join().unwrap())
    });
    let us = start.elapsed().as_micros();
    let split = results.each_ref().map(|(ids, _)| ids.len());
    let mut all: Vec<_> = results.iter().flat_map(|(ids, _)| ids.iter().copied()).collect();
    all.sort_unstable();
    assert!(all.into_iter().eq(0..count));
    println!(
        "STUDY {}",
        json!({"test":"batch","case":case,"trial":trial,"policy":policy,
        "split":split,"requests":results.map(|(_,sizes)|sizes),"bytes":count*BLOCK,"us":us})
    );
}

#[test]
#[ignore = "two-source redistribution with a change in opening time"]
fn tail_redistribution() {
    let dir = tempfile::tempdir().unwrap();
    let (consumer, peers) = sources(&dir);
    pair(&consumer, &peers, ROUNDS, 0);
    for case in ["stable", "opening"] {
        for trial in 0..4 {
            let mut policies = ["split", "blocks"];
            policies.rotate_left(trial % 2);
            for policy in policies {
                copy(&consumer, &peers, trial, case, policy);
            }
        }
    }
}

// A service-rate drop halfway through an already opened stream cannot be
// fixed by faster dialing. Check whether limiting outstanding work helps.
#[test]
#[ignore = "balance continuous reads against scheduling overhead"]
fn paced_batches() {
    let dir = tempfile::tempdir().unwrap();
    let (consumer, peers) = sources(&dir);
    pair(&consumer, &peers, ROUNDS, 0);
    for case in ["even", "early", "late"] {
        for trial in 0..4 {
            let mut policies = ["split", "blocks", "fixed16", "budget", "coordinated"];
            policies.rotate_left(trial);
            for policy in policies {
                copy(&consumer, &peers, trial, case, policy);
            }
        }
    }
}

// Is it economical to make every scheduling unit a separate native
// request? Read the same 8 MiB on an already active connection, no stalls.
#[test]
#[ignore = "native request granularity experiment"]
fn request_grain() {
    const TOTAL: u64 = 8 * 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let (consumer, peers) = sources(&dir);
    let peer = &peers[0];
    fetch(&consumer, peer, 0, "warm".into());
    for trial in 0..4 {
        let mut sizes = [1u64, 4, 16, 128];
        sizes.rotate_left(trial);
        for parts in sizes {
            let len = TOTAL / parts;
            let start = Instant::now();
            let mut received = 0;
            for i in 0..parts {
                let id = format!("grain-{trial}-{parts}-{i}");
                let req = read(&id, &peer.source.object, i * len, len);
                let result = consumer
                    .data_get(peer.target.clone(), req, Box::new(tokio::io::sink()))
                    .unwrap();
                assert_eq!(result.state, DataState::Completed);
                received += result.bytes_transferred;
            }
            let us = start.elapsed().as_micros();
            assert_eq!(received, TOTAL);
            println!(
                "STUDY {}",
                json!({"test":"grain","trial":trial,"bytes":TOTAL,"parts":parts,"us":us})
            );
        }
    }
}
