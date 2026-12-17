//! Synthetic service capacity. A ticket releases one useful 64 KiB block.
//! A reader queues at most one ticket. The "hidden" case puts two unrelated
//! providers behind a FIFO link where neither can grant the other priority.
use super::*;
use std::sync::mpsc;

type Ticket = (bool, oneshot::Sender<()>);
#[derive(Clone)]
struct Port(mpsc::Sender<Ticket>);

impl Port {
    fn new<'s>(scope: &'s thread::Scope<'s, '_>) -> Self {
        let (send, recv) = mpsc::channel::<Ticket>();
        scope.spawn(move || {
            let step = Duration::from_millis(5);
            let mut next = Instant::now();
            let mut queue = VecDeque::new();
            loop {
                if queue.is_empty() {
                    let Ok(ticket) = recv.recv_timeout(Duration::from_secs(8)) else {
                        break;
                    };
                    queue.push_back(ticket);
                }
                // The old reader gets the same service clock whether the
                // intervening slots are idle or occupied by donated work.
                next += step;
                let now = Instant::now();
                while next < now {
                    next += step;
                }
                thread::sleep(next.saturating_duration_since(Instant::now()));
                queue.extend(recv.try_iter());
                let index = queue
                    .iter()
                    .position(|(priority, _)| *priority)
                    .unwrap_or(0);
                let _ = queue.remove(index).unwrap().1.send(());
            }
        });
        Self(send)
    }
}

// Both copies have their own grants. The competing user reads a different
// object. No priority flag comes from a remote caller.
struct Paced {
    source: Arc<Source>,
    old: ObjectRef,
    link: Port,
    other: Port,
    protect: bool,
    bursts: bool,
    stall_after: usize,
    corrupt: bool,
}

impl StorageProvider for Paced {
    fn control(&self, _: StorageContext, _: StorageOperation) -> StorageFuture {
        unsupported()
    }
    fn open_write(&self, _: StorageContext, _: WriteRequest) -> StorageFuture<WriteStream> {
        unsupported()
    }
    fn open_read(&self, _: StorageContext, req: ReadRequest) -> StorageFuture<ReadStream> {
        let previous = req.reference == self.old;
        let Some(length) = req.length else {
            return unsupported();
        };
        if (!previous && req.reference != self.source.object)
            || length == 0
            || req.offset.saturating_add(length) > self.source.content.len() as u64
        {
            return unsupported();
        }
        let port = if previous { &self.other } else { &self.link }.clone();
        let content = self.source.content.clone();
        let priority = previous && self.protect;
        let bursts = previous && self.bursts;
        let stall = self.stall_after;
        let corrupt = self.corrupt;
        Box::pin(async move {
            use tokio::io::AsyncWriteExt;
            let (mut send, reader) = tokio::io::duplex(BLOCK);
            tokio::spawn(async move {
                let start = req.offset as usize;
                let opened = tokio::time::Instant::now();
                for (i, chunk) in content[start..start + length as usize]
                    .chunks(BLOCK)
                    .enumerate()
                {
                    if bursts && i > 0 && i % 8 == 0 {
                        tokio::time::sleep_until(
                            opened + Duration::from_millis(64 * (i / 8) as u64),
                        )
                        .await;
                    }
                    if !previous && SIZE.saturating_sub(start) > stall && i == 2 {
                        // A silent peer: leave the body open until cancelled.
                        let _ = tokio::io::AsyncReadExt::read_u8(&mut send).await;
                        break;
                    }
                    let (tx, rx) = oneshot::channel();
                    if port.0.send((priority, tx)).is_err() || rx.await.is_err() {
                        break;
                    }
                    let mut payload = chunk.to_vec();
                    if previous || corrupt {
                        payload[0] ^= 1;
                    }
                    if send.write_all(&payload).await.is_err() {
                        break;
                    }
                }
            });
            Ok(ReadStream {
                reader: Box::new(reader),
                length: Some(length),
            })
        })
    }
}

pub(super) fn install<'s>(
    scope: &'s thread::Scope<'s, '_>,
    peers: &[Peer; 2],
    case: &str,
    guard: bool,
) -> ObjectRef {
    let main = Port::new(scope);
    let extra = if case == "shared" {
        main.clone()
    } else {
        Port::new(scope)
    };
    let existing = if matches!(case, "separate" | "distant") {
        Port::new(scope)
    } else {
        extra.clone()
    };
    let hidden = matches!(case, "hidden" | "unseen" | "distant");
    let old_index = if hidden { 0 } else { 1 };
    let mut old = peers[old_index].source.object.clone();
    old.object_id = "existing".into();
    for (i, peer) in peers.iter().enumerate() {
        let mut other = peer.source.object.clone();
        other.object_id = "existing".into();
        let source = Paced {
            source: peer.source.clone(),
            old: other,
            link: if i == 0 { main.clone() } else { extra.clone() },
            other: existing.clone(),
            protect: guard && !hidden && i == 1,
            bursts: case == "bursts",
            stall_after: if i == 1 && case == "silent" {
                2 * MIB
            } else {
                usize::MAX
            },
            corrupt: i == 1 && case == "wrong",
        };
        peer._node.set_storage_provider(Arc::new(source)).unwrap();
    }
    old
}
