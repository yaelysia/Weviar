//! A v3 session owns exactly one loopback TCP socket at each end. A new
//! authenticated QUIC stream can take over *that socket*, never create an
//! application connection from buffered bytes. All state dies with the broker.
//!
//! Open: class (+4 requests readiness), random 32-byte ticket.
//! Resume: class+8, ticket, increasing generation and receive position.
//! Path check: 0x10, random nonce and padding to 2400 bytes, echoed once.
//! Reply: class+8 and receive position. Integers are big-endian.
//! Frames: u32 length (0 = ACK, MAX = half close), u64 cumulative return
//! position (top bit = FIN delivered), then at most CHUNK bytes. Both
//! directions restart exactly at the receiver's next locally written byte.
use super::*;
use std::{
    collections::VecDeque,
    sync::{Mutex as SyncMutex, Weak, atomic::AtomicU64},
};
use tokio::sync::{SemaphorePermit, mpsc, watch};

pub(super) type Ticket = [u8; 32];
const RESUME: u8 = 8;
const CHECK: u8 = 16;
const CHECK_BYTES: usize = 2400;
const EOF: u64 = 1 << 63;
const FIN: u32 = u32::MAX;
const CHUNK: usize = 32 * 1024;
const ACK_STEP: usize = 2 * CHUNK;
const ACK_DELAY: Duration = Duration::from_millis(5);
// A slow sender can receive a timed ACK well before it has delivered ACK_STEP.
// Do not reserve one whole ACK_STEP per competing transfer at a bottleneck.
const MIN_CREDIT: usize = 4096;
const HOLD: Duration = Duration::from_secs(45);
const ATTACH: Duration = Duration::from_secs(4);

// Ordinary short streams pay only for bytes in flight. The common pool limits
// how many simultaneous senders may retain a full bandwidth-delay product.
const SMALL: usize = 256 * 1024;
const LARGE: usize = 8 * 1024 * 1024;
static LARGE_SENDERS: Semaphore = Semaphore::const_new(12);

#[derive(Default)]
struct Journal {
    base: u64,
    pending: VecDeque<u8>,
    closed: bool,
    fin_acked: bool,
    large: Option<SemaphorePermit<'static>>,
    // Local observation only: high bit marks outstanding application
    // bytes, low bits identify the acknowledged prefix. Never on the wire.
    progress: Arc<AtomicU64>,
}
impl Journal {
    fn end(&self) -> u64 {
        self.base + self.pending.len() as u64
    }
    fn acknowledge(&mut self, position: u64) -> Step {
        let end = position & !EOF;
        let done = position & EOF != 0;
        if end < self.base
            || end > self.end()
            || (done && (!self.closed || end != self.end()))
            || (self.fin_acked && !done)
        {
            return Err(Exit::Invalid);
        }
        self.pending.drain(..(end - self.base) as usize);
        self.base = end;
        self.fin_acked = done;
        self.update_progress();
        Ok(())
    }
    fn update_progress(&self) {
        self.progress.store(
            self.base | if self.pending.is_empty() { 0 } else { EOF },
            Ordering::Relaxed,
        );
    }
    fn space(&mut self, budget: usize) -> usize {
        if budget > SMALL && self.pending.len() >= SMALL / 2 && self.large.is_none() {
            self.large = LARGE_SENDERS.try_acquire().ok();
        }
        let limit = if self.large.is_some() { LARGE } else { SMALL };
        CHUNK.min(limit.min(budget).saturating_sub(self.pending.len()))
    }
}

// One controller per live QUIC connection and sending direction. In
// particular, sibling downloads must not each add a full ACK interval to
// the same bottleneck. A path change on that connection resets its samples.
type Window = SyncMutex<BulkWindow>;

#[derive(Clone, Default)]
pub(super) struct BulkPaths(Arc<SyncMutex<HashMap<usize, Weak<Window>>>>);

impl BulkPaths {
    fn sender(&self, connection: &Connection, class: u8) -> Option<BulkSender> {
        if class != 2 {
            return None;
        }
        let id = connection.stable_id();
        let mut paths = self.0.lock().unwrap();
        let window = paths.get(&id).and_then(Weak::upgrade).unwrap_or_else(|| {
            paths.retain(|_, weak| weak.strong_count() != 0);
            let window = Arc::new(SyncMutex::new(BulkWindow::new(connection)));
            paths.insert(id, Arc::downgrade(&window));
            window
        });
        Some(BulkSender {
            window,
            active: false,
        })
    }
}

struct BulkSender {
    window: Arc<Window>,
    active: bool,
}

impl BulkSender {
    fn credit(&mut self, c: &Connection, pending: bool, delivered: u64) -> usize {
        let mut group = self.window.lock().unwrap();
        if self.active != pending {
            if pending {
                group.active += 1;
            } else {
                group.active -= 1;
            }
            self.active = pending;
        }
        group.credit(c, delivered)
    }
}

impl Drop for BulkSender {
    fn drop(&mut self) {
        if self.active {
            self.window.lock().unwrap().active -= 1;
        }
    }
}

// QUIC can prioritize a terminal packet, but it cannot recall bulk bytes
// already queued at a bottleneck. Limit the sender's read-ahead using the
// rate actually written to the other socket and the selected path's RTT.
struct BulkWindow {
    path: Option<iroh::endpoint::PathId>,
    base: Duration,
    since: Instant,
    bytes: u64,
    active: usize,
    limit: usize,
    peak: usize,
    round: Instant,
    constrained: bool,
}

fn selected_path(c: &Connection) -> (Option<iroh::endpoint::PathId>, Duration) {
    c.paths()
        .iter()
        .find(|p| p.is_selected())
        .map(|p| (Some(p.id()), p.rtt()))
        .unwrap_or_default()
}

impl BulkWindow {
    fn new(c: &Connection) -> Self {
        let (path, base) = selected_path(c);
        Self::start(path, base, 0)
    }

    fn start(path: Option<iroh::endpoint::PathId>, base: Duration, active: usize) -> Self {
        let now = Instant::now();
        Self {
            path,
            base,
            since: now,
            bytes: 0,
            active,
            // A cold connection has not earned a large queue yet. Start
            // with enough for multiple QUIC flights, not 512 KiB per file.
            limit: if base <= ACK_DELAY {
                2 * SMALL
            } else {
                4 * CHUNK
            },
            peak: 0,
            round: now,
            constrained: false,
        }
    }

    fn share(&self) -> usize {
        let share = self.limit / self.active.max(1);
        share.clamp(MIN_CREDIT, LARGE).next_multiple_of(MIN_CREDIT)
    }

    fn credit(&mut self, c: &Connection, delivered: u64) -> usize {
        if delivered == 0 {
            return self.share();
        }
        self.bytes += delivered;
        let elapsed = self.since.elapsed();
        let sample = (self.base / 2).clamp(Duration::from_millis(10), Duration::from_millis(50));
        if elapsed >= sample || (self.bytes >= 128 * 1024 && elapsed >= Duration::from_millis(6)) {
            let (path, rtt) = selected_path(c);
            if path.is_some() && path != self.path {
                // E.g. a relay handed off to direct UDP within this connection.
                *self = Self::start(path, rtt, self.active);
                return self.share();
            }
            let bytes = std::mem::take(&mut self.bytes);
            self.since = Instant::now();
            self.update(bytes, elapsed, rtt);
        }
        self.share()
    }

    fn update(&mut self, bytes: u64, elapsed: Duration, rtt: Duration) {
        if rtt.is_zero() {
            return;
        }
        if self.base.is_zero() || rtt < self.base {
            self.base = rtt;
        }
        // Count delivery to the other socket, not the rate of local writes.
        // The timed ACK bounds the gap on a narrow path. Only a fast transfer
        // earns a full additional ACK interval in its read-ahead budget.
        let end_round = self.round.elapsed() >= self.base;
        // A fixed delay allowance starves distant, rate-limited paths.
        // Bound it on both ends so a long RTT cannot excuse a deep queue.
        let slack = (self.base / 4).clamp(Duration::from_millis(16), Duration::from_millis(40));
        let max_flight = LARGE * self.active.clamp(1, 2);
        let flight = ((bytes as u128 * (self.base + slack).as_micros()) / elapsed.as_micros())
            .min(max_flight as u128) as usize;
        let target = (flight + (flight / 8).min(ACK_STEP)).clamp(MIN_CREDIT, max_flight);
        self.peak = self.peak.max(target);
        if rtt > self.base + slack {
            self.constrained = true;
            if end_round && rtt > self.base + slack * 2 {
                // Even an ACK burst at the start of this round cannot
                // justify growing a queue. Trim once, by 1/16 to 1/8.
                self.limit = self
                    .peak
                    .clamp(self.limit * 7 / 8, self.limit * 15 / 16)
                    .max(MIN_CREDIT);
            }
        } else if !self.constrained {
            let room = self.peak * 2;
            self.limit = self
                .limit
                .max(room.min(self.limit + 2 * bytes as usize))
                .min(max_flight);
        } else if end_round {
            self.limit = self
                .limit
                .max(self.peak.min(self.limit + self.limit / 4))
                .min(max_flight);
        }
        if end_round {
            self.peak = 0;
            self.round = Instant::now();
        }
    }
}

// For downloads the retained bytes live on the peer, not in our local
// send journal. An unfinished frame is direct evidence of missing data.
// A quiet bulk stream after a burst is weaker evidence: it only earns a
// single independent check. Do not poll an idle terminal or a blocked
// local consumer. Require another substantial delivery before probing
// another application pause.
struct Download {
    last: u64,
    checked: u64,
    advanced: Instant,
    tested: bool,
}

impl Download {
    fn new(position: u64, now: Instant) -> Self {
        Self {
            last: position,
            checked: position,
            advanced: now,
            tested: false,
        }
    }

    fn due(&mut self, observed: u64, bulk: bool, now: Instant, grace: Duration) -> bool {
        if observed == u64::MAX {
            self.advanced = now;
            return false;
        }
        let position = observed & !EOF;
        if self.last != observed {
            self.last = observed;
            self.advanced = now;
            self.tested = false;
        }
        if self.tested || now.duration_since(self.advanced) < grace {
            return false;
        }
        let cost = if self.checked == 0 {
            2 * CHECK_BYTES
        } else {
            SMALL
        };
        if observed & EOF == 0 && (!bulk || position.saturating_sub(self.checked) < cost as u64) {
            return false;
        }
        self.tested = true;
        self.checked = position;
        true
    }
}

#[derive(Debug, PartialEq)]
enum Exit {
    Link,
    Local,
    Invalid,
}
type Step = std::result::Result<(), Exit>;

#[derive(Default)]
struct Session {
    out: Journal,
    delivered: u64,
}

impl Session {
    async fn forward(
        &mut self,
        socket: &mut TcpStream,
        stream: BiStream,
        connection: &Connection,
        window: Option<BulkSender>,
        download: Option<&AtomicU64>,
    ) -> Step {
        let (input, output) = socket.split();
        let (notify, seen) = watch::channel((
            self.delivered,
            self.out.base | if self.out.fin_acked { EOF } else { 0 },
        ));
        tokio::try_join!(
            transmit(
                input,
                stream.send,
                &mut self.out,
                seen,
                self.delivered,
                connection,
                window
            ),
            deliver(output, stream.recv, &mut self.delivered, notify, download)
        )?;
        Ok(())
    }
}

// No write_all on the local socket. If a replacement wins during a partial
// write, the next generation must see the exact number already delivered.
async fn deliver(
    mut local: tokio::net::tcp::WriteHalf<'_>,
    mut recv: RecvStream,
    delivered: &mut u64,
    notify: watch::Sender<(u64, u64)>,
    download: Option<&AtomicU64>,
) -> Step {
    let mut data = vec![0u8; CHUNK];
    let mut last = notify.borrow().1;
    loop {
        let mut header = [0u8; 12];
        if recv.read_exact(&mut header).await.is_err() {
            return if *delivered & last & EOF != 0 {
                Ok(())
            } else {
                Err(Exit::Link)
            };
        }
        let len = u32::from_be_bytes(header[..4].try_into().unwrap());
        let ack = u64::from_be_bytes(header[4..].try_into().unwrap());
        if ack < last || (*delivered & EOF != 0 && len != 0) {
            return Err(Exit::Invalid);
        }
        last = ack;
        match len {
            FIN => {
                local.shutdown().await.map_err(|_| Exit::Local)?;
                *delivered |= EOF;
                if let Some(position) = download {
                    position.store(u64::MAX, Ordering::Relaxed);
                }
            }
            0 => {}
            n if n as usize <= CHUNK => {
                // Do not wait for a whole frame: the first congestion window
                // can be smaller than CHUNK on a cold, distant connection.
                let mut remaining = n as usize;
                let mut reported = *delivered;
                while remaining > 0 {
                    if let Some(position) = download {
                        // A frame header itself proves that more bytes are due.
                        position.store(*delivered | EOF, Ordering::Relaxed);
                    }
                    let n = recv
                        .read(&mut data[..remaining])
                        .await
                        .map_err(|_| Exit::Link)?
                        .ok_or(Exit::Link)?;
                    if let Some(position) = download {
                        // The network has supplied these bytes. A slow local
                        // application cannot be fixed by changing transports.
                        position.store(u64::MAX, Ordering::Relaxed);
                    }
                    let mut rest = &data[..n];
                    while !rest.is_empty() {
                        let written = local.write(rest).await.map_err(|_| Exit::Local)?;
                        if written == 0 {
                            return Err(Exit::Local);
                        }
                        *delivered += written as u64;
                        rest = &rest[written..];
                    }
                    remaining -= n;
                    if remaining == 0 {
                        if let Some(position) = download {
                            position.store(*delivered, Ordering::Relaxed);
                        }
                    }
                    // Free credit for an already delivered prefix even when
                    // the tail of this frame is still on the wire.
                    if remaining != 0 && *delivered - reported >= CHUNK as u64 / 2 {
                        notify.send_replace((*delivered, ack));
                        reported = *delivered;
                    }
                }
            }
            _ => return Err(Exit::Invalid),
        }
        notify.send_replace((*delivered, ack));
    }
}

async fn transmit(
    mut local: tokio::net::tcp::ReadHalf<'_>,
    mut send: SendStream,
    out: &mut Journal,
    mut seen: watch::Receiver<(u64, u64)>,
    mut reported: u64,
    connection: &Connection,
    mut window: Option<BulkSender>,
) -> Step {
    let mut position = out.base;
    let mut fin_sent = out.fin_acked;
    let mut frame = vec![0; 12 + CHUNK];
    let mut changed = Instant::now();
    loop {
        let (received, ack) = *seen.borrow_and_update();
        let before = out.base;
        out.acknowledge(ack)?;
        if out.fin_acked && received & EOF != 0 && reported == received {
            send.finish().map_err(|_| Exit::Link)?;
            return Ok(());
        }
        let budget = window.as_mut().map_or(LARGE, |w| {
            w.credit(connection, !out.pending.is_empty(), out.base - before)
        });
        let outstanding = position.checked_sub(out.base).ok_or(Exit::Invalid)? as usize;
        let length = if position < out.end() && outstanding < budget {
            // Only after a transport change. A normal write goes straight
            // from the input buffer to QUIC with one bounded retained copy.
            let offset = outstanding;
            let n = (out.pending.len() - offset)
                .min(CHUNK)
                .min(budget - outstanding);
            let (a, b) = out.pending.as_slices();
            let first = a.get(offset..).unwrap_or_default();
            let k = first.len().min(n);
            frame[12..12 + k].copy_from_slice(&first[..k]);
            let j = offset.saturating_sub(a.len());
            frame[12 + k..12 + n].copy_from_slice(&b[j..j + n - k]);
            n as u32
        } else if position == out.end() && out.closed && !fin_sent {
            FIN
        } else if received & EOF != 0 && received != reported
            || received.saturating_sub(reported) >= ACK_STEP as u64
        {
            0
        } else {
            let space = out.space(budget);
            let ack_delay = ACK_DELAY.saturating_sub(changed.elapsed());
            tokio::select! {
                n=local.read(&mut frame[12..12+space]), if space>0 && !out.closed=>{
                    let n=n.map_err(|_|Exit::Local)?;
                    if n==0 {out.closed=true;FIN} else {
                        out.pending.extend(&frame[12..12+n]);
                        out.update_progress();
                        n as u32
                    }
                }
                result=seen.changed()=>{
                    if result.is_err() {return Err(Exit::Link);}
                    continue;
                }
                _=tokio::time::sleep(ack_delay), if received!=reported=>0,
                _=tokio::time::sleep(Duration::from_secs(1)), if out.large.is_some() && out.pending.is_empty()=>{
                    out.pending=VecDeque::new();
                    out.large=None;
                    continue;
                }
            }
        };
        frame[..4].copy_from_slice(&length.to_be_bytes());
        frame[4..12].copy_from_slice(&received.to_be_bytes());
        let n = if length == FIN {
            fin_sent = true;
            0
        } else {
            length as usize
        };
        send.write_all(&frame[..12 + n])
            .await
            .map_err(|_| Exit::Link)?;
        position += n as u64;
        reported = received;
        changed = Instant::now();
    }
}

pub(super) async fn create(
    send: &mut SendStream,
    recv: &mut RecvStream,
    class: u8,
    wait_ready: bool,
) -> Result<Ticket> {
    let ticket = SecretKey::generate().to_bytes();
    let mut header = [0u8; 33];
    header[0] = class | if wait_ready { 4 } else { 0 };
    header[1..].copy_from_slice(&ticket);
    send.write_all(&header).await?;
    if wait_ready {
        let mut ack = [0];
        recv.read_exact(&mut ack).await?;
        ensure!(ack == [class], "invalid session readiness");
    }
    Ok(ticket)
}

struct Link {
    connection: Connection,
    stream: BiStream,
}
struct Handoff {
    link: Link,
    ack: u64,
}

type Key = (EndpointId, Ticket);
struct Entry {
    class: u8,
    generation: u64,
    offer: mpsc::Sender<Handoff>,
}
type Registry = Arc<SyncMutex<HashMap<Key, Entry>>>;

// Removing an entry is the point of no return. A late resume can only
// receive a rejection and can never invoke a new local gateway.
struct Registration {
    table: Registry,
    key: Key,
}
impl Drop for Registration {
    fn drop(&mut self) {
        self.table.lock().unwrap().remove(&self.key);
    }
}

#[derive(Clone)]
pub(super) struct Ingress {
    paths: BulkPaths,
    port: u16,
    connections: Arc<Semaphore>,
    streams: Arc<Semaphore>,
    headers: Arc<Semaphore>,
    sessions: Registry,
}

impl std::fmt::Debug for Ingress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionIngress").finish_non_exhaustive()
    }
}

impl ProtocolHandler for Ingress {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let Ok(_connection) = self.connections.clone().try_acquire_owned() else {
            connection.close(1u32.into(), b"busy");
            return Ok(());
        };
        while let Ok((send, recv)) = connection.accept_bi().await {
            let Ok(header) = self.headers.clone().try_acquire_owned() else {
                continue;
            };
            let service = self.clone();
            let link = Link {
                connection: connection.clone(),
                stream: BiStream { send, recv },
            };
            tokio::spawn(async move {
                let _ = service.accept_stream(link, header).await;
            });
        }
        Ok(())
    }
}

impl Ingress {
    pub(super) fn new(port: u16, connections: Arc<Semaphore>, streams: Arc<Semaphore>) -> Self {
        Self {
            paths: BulkPaths::default(),
            port,
            connections,
            streams,
            headers: Arc::new(Semaphore::new(MAX_STREAMS)),
            sessions: Registry::default(),
        }
    }

    async fn accept_stream(
        &self,
        mut link: Link,
        header: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<()> {
        let mut request = [0u8; 33];
        let mut tail = [0u8; 16];
        tokio::time::timeout(ATTACH, async {
            link.stream.recv.read_exact(&mut request).await?;
            if request[0] & RESUME != 0 {
                link.stream.recv.read_exact(&mut tail).await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        if request[0] == CHECK {
            // A check has no authority to touch the registry or gateway.
            // Bound all reads and return no more than was received.
            let mut packet = [0; CHECK_BYTES];
            packet[..33].copy_from_slice(&request);
            tokio::time::timeout(ATTACH, async {
                link.stream.recv.read_exact(&mut packet[33..]).await?;
                link.stream.send.write_all(&packet).await?;
                link.stream.send.finish()?;
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            return Ok(());
        }
        let class = request[0] & !(4 | RESUME);
        link.stream.send.set_priority(priority(class)?)?;
        let key = (
            link.connection.remote_id(),
            request[1..].try_into().unwrap(),
        );
        if request[0] & RESUME != 0 {
            ensure!(request[0] == class | RESUME, "invalid resume request");
            let generation = u64::from_be_bytes(tail[..8].try_into().unwrap());
            let ack = u64::from_be_bytes(tail[8..].try_into().unwrap());
            let reject = {
                let mut table = self.sessions.lock().unwrap();
                if let Some(entry) = table
                    .get_mut(&key)
                    .filter(|e| e.class == class && generation > e.generation)
                {
                    if let Ok(tx) = entry.offer.try_reserve() {
                        entry.generation = generation;
                        tx.send(Handoff { link, ack });
                        return Ok(());
                    }
                    false
                } else {
                    true
                }
            };
            // Queue pressure is transient. An explicit rejection means this
            // exact session no longer exists, including after a peer restart.
            if reject {
                link.stream.send.write_all(&[0xff]).await?;
            }
            return Ok(());
        }
        let _permit = self.streams.clone().try_acquire_owned()?;
        let (offer, mut incoming) = mpsc::channel(1);
        let _entry = {
            let mut table = self.sessions.lock().unwrap();
            ensure!(!table.contains_key(&key), "duplicate session");
            table.insert(
                key,
                Entry {
                    class,
                    generation: 0,
                    offer,
                },
            );
            Registration {
                table: self.sessions.clone(),
                key,
            }
        };
        drop(header);
        let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port)).await?;
        socket.set_nodelay(true)?;
        if request[0] & 4 != 0 {
            link.stream.send.write_all(&[class]).await?;
        }
        let mut session = Session::default();
        loop {
            let window = self.paths.sender(&link.connection, class);
            let mut offer = tokio::select! {
                next = incoming.recv() => next,
                result = session.forward(&mut socket, link.stream, &link.connection, window, None) => {
                    if result != Err(Exit::Link) { return Ok(()); }
                    // A reset on an otherwise live connection usually means
                    // the caller went away. Allow a racing handoff only.
                    let wait = if link.connection.close_reason().is_some() { HOLD } else { ATTACH };
                    tokio::time::timeout(wait,incoming.recv()).await?
                }
            };
            // A failed handshake must not consume *any* application bytes
            // on that transport. Keep the same socket for the next attempt.
            let until = tokio::time::Instant::now() + HOLD;
            link = loop {
                let Some(mut next) = offer else {
                    return Ok(());
                };
                if session.out.acknowledge(next.ack).is_err() {
                    return Ok(());
                }
                let mut answer = [0u8; 9];
                answer[0] = class | RESUME;
                answer[1..].copy_from_slice(&session.delivered.to_be_bytes());
                if matches!(
                    tokio::time::timeout(ATTACH, next.link.stream.send.write_all(&answer)).await,
                    Ok(Ok(()))
                ) {
                    break next.link;
                }
                offer = tokio::time::timeout_at(until, incoming.recv()).await?;
            };
        }
    }
}

// A handshake can succeed using tiny control packets while full-sized
// stream frames go missing. Require a bidirectional data flight before
// handing off a stalled but still open stream.
async fn check_data_path(c: &Connection) -> Result<()> {
    let (mut send, mut recv) = c.open_bi().await?;
    let mut packet = [0; CHECK_BYTES];
    packet[0] = CHECK;
    packet[1..33].copy_from_slice(&SecretKey::generate().to_bytes());
    send.write_all(&packet).await?;
    send.finish()?;
    let mut reply = [0; CHECK_BYTES];
    recv.read_exact(&mut reply).await?;
    ensure!(reply == packet, "data path check failed");
    Ok(())
}

impl Slot {
    fn promote(&self, c: &Connection, old: usize) {
        if let Ok(mut peer) = self.peer.try_lock() {
            if peer.connection.as_ref().is_none_or(|current| {
                current.stable_id() == old || current.close_reason().is_some()
            }) {
                peer.health = Health::default();
                peer.health.observed(c);
                peer.connection = Some(c.clone());
            }
        }
    }
}

impl Pool {
    // The caller holds the repair gate, never the ordinary stream-open
    // mutex. A speculative dial must not displace a working cached peer.
    async fn candidate(&self, slot: &Slot, target: EndpointId, old: usize) -> Result<Connection> {
        let cached = slot
            .peer
            .try_lock()
            .ok()
            .and_then(|peer| peer.connection.clone());
        if let Some(c) = cached
            .filter(|c| c.stable_id() != old && c.alpn() == SESSION && c.close_reason().is_none())
        {
            return Ok(c);
        }
        let c = self
            .endpoint
            .begin(EndpointAddr::new(target), SESSION, Default::default())
            .await?
            .await?;
        ensure!(
            c.remote_id() == target && c.alpn() == SESSION,
            "invalid replacement"
        );
        Ok(c)
    }

    /// A stream opened before our direct path was ready moves onto it.
    async fn nearer(&self, current: &Connection) -> Option<Connection> {
        let direct = self.endpoint.direct.as_ref()?;
        let target = current.remote_id();
        if carried(current) || !direct.available(target) {
            return None;
        }
        let slot = self.peers.lock().await.get(&target)?.1.clone();
        let cached = slot.peer.try_lock().ok()?.connection.clone()?;
        (carried(&cached) && cached.alpn() == SESSION && cached.close_reason().is_none())
            .then_some(cached)
    }

    async fn replace(
        &self,
        target: EndpointId,
        old: usize,
        needed: impl Fn() -> bool,
    ) -> Result<Connection> {
        let slot = self.slot(target).await?;
        let mut gate = slot.repairing.lock().await;
        ensure!(needed(), "original recovered");
        let c = self.candidate(&slot, target, old).await?;
        ensure!(needed(), "original recovered");
        *gate = None;
        slot.promote(&c, old);
        Ok(c)
    }
}

#[derive(Clone, Copy)]
struct Traffic {
    sent: u64,
    lost: u64,
    streams: u64,
}

impl Traffic {
    fn severe_loss_since(self, first: Self) -> bool {
        let sent = self.sent.saturating_sub(first.sent);
        let lost = self.lost.saturating_sub(first.lost);
        sent >= 4
            && lost >= 3
            && lost.saturating_mul(4) >= sent
            && self.streams.saturating_sub(first.streams) >= 2
    }
}

// UDP from a backup path or a sibling can keep arriving even while
// delivery stops. Track one uninterrupted loss interval per selected path
// and acknowledged offset. Slow local consumption alone is insufficient.
struct Observation {
    offset: u64,
    path: iroh::endpoint::PathId,
    since: Instant,
    baseline: Traffic,
    checked: bool,
}

#[derive(Debug, PartialEq)]
enum Action {
    Wait,
    Check,
    Replace,
}

#[derive(Default)]
struct Stalled(Option<Observation>);

impl Stalled {
    fn observe(
        &mut self,
        progress: u64,
        path: iroh::endpoint::PathId,
        traffic: Traffic,
        now: Instant,
        grace: Duration,
    ) -> Action {
        if progress & EOF == 0 {
            self.0 = None;
        } else if let Some(obs) = self
            .0
            .as_mut()
            .filter(|s| s.offset == progress && s.path == path)
        {
            if now.duration_since(obs.since) < grace {
                return Action::Wait;
            }
            if traffic.severe_loss_since(obs.baseline) {
                self.0 = None;
                return Action::Replace;
            }
            // A black hole can stall loss declaration itself. Test the
            // transport independently of application backpressure once
            // per unmoved prefix; control packets alone are inconclusive.
            if !obs.checked && traffic.streams.saturating_sub(obs.baseline.streams) >= 2 {
                obs.checked = true;
                return Action::Check;
            }
        } else {
            self.0 = Some(Observation {
                offset: progress,
                path,
                since: now,
                baseline: traffic,
                checked: false,
            });
        }
        Action::Wait
    }
}

// Only overlapping repairs on the very same pair of paths may share
// evidence. Never retain a connection, ticket or delivery position here.
pub(super) struct PathProof {
    old: usize,
    new: usize,
    original: Option<iroh::endpoint::PathId>,
    replacement: Option<iroh::endpoint::PathId>,
    completed: Instant,
    tested_original: bool,
}

impl PathProof {
    fn reuse(
        &self,
        slot: &Slot,
        current: &Connection,
        started: Instant,
        check: bool,
    ) -> Option<Connection> {
        if self.completed < started
            || self.completed.elapsed() > ATTACH
            || self.old != current.stable_id()
            || (check && !self.tested_original)
            || self.original != selected_path(current).0
        {
            return None;
        }
        let fresh = slot.peer.try_lock().ok()?.connection.clone()?;
        (fresh.stable_id() == self.new
            && fresh.close_reason().is_none()
            && fresh.remote_id() == current.remote_id()
            && fresh.alpn() == SESSION
            && self.replacement == selected_path(&fresh).0)
            .then_some(fresh)
    }
}

// If the original path needs an independent check, give it two RTTs
// unopposed. A spare may then dial and validate while the original is
// still being checked. Do not send a RESUME or change the pool on a tie.
async fn prepare(
    pool: &Pool,
    current: &Connection,
    check_original: bool,
    grace: Duration,
    rtt: Duration,
    still_stalled: impl Fn() -> bool,
) -> Result<Connection> {
    let target = current.remote_id();
    let old = current.stable_id();
    let started = Instant::now();
    let slot = pool.slot(target).await?;
    let mut gate = slot.repairing.lock().await;
    ensure!(still_stalled(), "original recovered");
    if let Some(fresh) = gate
        .as_ref()
        .and_then(|proof| proof.reuse(&slot, current, started, check_original))
    {
        return Ok(fresh);
    }
    let check = async {
        if check_original {
            let healthy = tokio::time::timeout(grace, check_data_path(current)).await;
            ensure!(!matches!(healthy, Ok(Ok(()))), "original responds");
        }
        Ok(())
    };
    let reserve = async {
        if check_original {
            tokio::time::sleep((2 * rtt).clamp(Duration::from_millis(150), grace / 2)).await;
        }
        ensure!(still_stalled(), "original recovered");
        let fresh = pool.candidate(&slot, target, old).await?;
        let path = selected_path(&fresh).0;
        check_data_path(&fresh).await?;
        Ok::<_, anyhow::Error>((fresh, path))
    };
    let (_, (fresh, path)) = tokio::try_join!(check, reserve)?;
    ensure!(still_stalled(), "original recovered");
    ensure!(
        fresh.close_reason().is_none() && selected_path(&fresh).0 == path,
        "replacement changed"
    );
    *gate = Some(PathProof {
        old,
        new: fresh.stable_id(),
        original: selected_path(current).0,
        replacement: path,
        completed: Instant::now(),
        tested_original: check_original,
    });
    slot.promote(&fresh, old);
    Ok(fresh)
}

async fn alternative(
    pool: &Pool,
    current: &Connection,
    progress: &AtomicU64,
    received: &AtomicU64,
    mut incoming: Download,
    class: u8,
) -> Connection {
    let mut last = current.stats();
    let mut since = Instant::now();
    let mut stall = Stalled::default();
    let mut last_path = selected_path(current).0;
    let trace =
        std::env::var_os("WEVIAR_NETWORK_TRACE").as_deref() == Some(std::ffi::OsStr::new("1"));
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Some(direct) = pool.nearer(current).await {
            return direct;
        }
        let stats = current.stats();
        let offset = progress.load(Ordering::Relaxed);
        let down = received.load(Ordering::Relaxed);
        let now = Instant::now();
        let selected = current.paths();
        let path = selected.iter().find(|p| p.is_selected());
        let id = path.as_ref().map(|p| p.id());
        if id != last_path {
            last_path = id;
            incoming.advanced = now;
            incoming.tested = false;
            since = now;
        }
        let rtt = path.as_ref().map(|p| p.rtt()).unwrap_or_default();
        let idle = Duration::from_secs(7);
        let active = (rtt * 4).clamp(Duration::from_secs(1), idle);
        let action = if let Some(path) = path {
            let s = path.stats();
            stall.observe(
                offset,
                path.id(),
                Traffic {
                    sent: s.sent_packets,
                    lost: s.lost_packets.saturating_sub(s.lost_plpmtud_probes),
                    streams: s.frame_tx.stream,
                },
                now,
                active,
            )
        } else {
            stall = Stalled::default();
            Action::Wait
        };
        let transmitting = stats.frame_tx.stream != last.frame_tx.stream;
        if stats.udp_rx.datagrams != last.udp_rx.datagrams {
            since = now;
            last = stats;
        }
        let quiet = now.duration_since(since);
        let silence = quiet >= idle;
        let unanswered = quiet >= active && (offset & EOF != 0 || transmitting);
        let missing = incoming.due(down, class == 2, now, active);
        if !silence && !unanswered && !missing && action == Action::Wait {
            continue;
        }
        if trace {
            eprintln!("Weviar network session delivery_stalled");
        }
        let same = || {
            selected_path(current).0 == id
                && (!missing || received.load(Ordering::Relaxed) == down)
                && (action == Action::Wait || progress.load(Ordering::Relaxed) == offset)
                && ((!silence && (missing || action != Action::Wait))
                    || current.stats().udp_rx.datagrams == last.udp_rx.datagrams)
        };
        if silence {
            // Preserve recovery for pre-CHECK v3 peers on complete silence.
            if let Ok(Ok(c)) = tokio::time::timeout(
                ATTACH,
                pool.replace(current.remote_id(), current.stable_id(), same),
            )
            .await
            {
                return c;
            }
            continue;
        }
        let check = action != Action::Replace;
        if let Ok(Ok(fresh)) = tokio::time::timeout(
            ATTACH.max(active + rtt),
            prepare(pool, current, check, active, rtt, same),
        )
        .await
        {
            if trace {
                eprintln!("Weviar network session data_path_checked");
            }
            return fresh;
        }
    }
}

async fn resume(
    connection: Connection,
    ticket: Ticket,
    class: u8,
    generation: u64,
    delivered: u64,
) -> Result<Option<(Link, u64)>> {
    let (mut send, mut recv) = connection.open_bi().await?;
    send.set_priority(priority(class)?)?;
    let mut request = [0u8; 49];
    request[0] = class | RESUME;
    request[1..33].copy_from_slice(&ticket);
    request[33..41].copy_from_slice(&generation.to_be_bytes());
    request[41..].copy_from_slice(&delivered.to_be_bytes());
    send.write_all(&request).await?;
    let mut status = [0];
    recv.read_exact(&mut status).await?;
    if status[0] != class | RESUME {
        return Ok(None);
    }
    let mut ack = [0u8; 8];
    recv.read_exact(&mut ack).await?;
    Ok(Some((
        Link {
            connection,
            stream: BiStream { send, recv },
        },
        u64::from_be_bytes(ack),
    )))
}

pub(super) async fn outgoing(
    mut socket: TcpStream,
    pool: Arc<Pool>,
    connection: Connection,
    stream: BiStream,
    ticket: Ticket,
    class: u8,
) -> Result<()> {
    socket.set_nodelay(true)?;
    let target = connection.remote_id();
    let mut link = Link { connection, stream };
    let mut session = Session::default();
    let mut generation = 0u64;
    let progress = session.out.progress.clone();
    loop {
        let window = pool.paths.sender(&link.connection, class);
        let incoming = Download::new(session.delivered & !EOF, Instant::now());
        let received = AtomicU64::new(if session.delivered & EOF == 0 {
            session.delivered
        } else {
            u64::MAX
        });
        let mut fresh = tokio::select! {
            result=session.forward(&mut socket,link.stream,&link.connection,window,Some(&received))=>match result {
                Err(Exit::Link) if link.connection.close_reason().is_some()=>None,
                _=>return Ok(()),
            },
            active=alternative(&pool,&link.connection,&progress,&received,incoming,class)=>Some(active)
        };
        let mut stale = link.connection.stable_id();
        let until = tokio::time::Instant::now() + HOLD;
        loop {
            generation = generation
                .checked_add(1)
                .context("session generation exhausted")?;
            let attempt = async {
                let connection = match fresh.take() {
                    Some(c) => c,
                    None => pool.replace(target, stale, || true).await?,
                };
                stale = connection.stable_id();
                resume(connection, ticket, class, generation, session.delivered).await
            };
            let limit = until.min(tokio::time::Instant::now() + ATTACH);
            match tokio::time::timeout_at(limit, attempt).await {
                Ok(Ok(Some((next, ack)))) => {
                    ensure!(
                        session.out.acknowledge(ack).is_ok(),
                        "invalid resume offset"
                    );
                    link = next;
                    break;
                }
                Ok(Ok(None)) => return Ok(()),
                _ if tokio::time::Instant::now() >= until => bail!("session expired"),
                _ => tokio::time::sleep(Duration::from_millis(400)).await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::address_lookup::memory::MemoryLookup;

    #[test]
    fn receive_gap_is_checked_only_with_evidence_and_never_during_local_backpressure() {
        let start = Instant::now();
        let grace = Duration::from_secs(1);
        let mut gap = Download::new(0, start);
        let burst = CHUNK as u64;
        assert!(!gap.due(0, true, start + grace, grace));
        assert!(!gap.due(burst, false, start + 2 * grace, grace));
        assert!(!gap.due(burst, false, start + 3 * grace, grace));
        assert!(!gap.due(u64::MAX, true, start + 4 * grace, grace));
        assert!(!gap.due(burst, true, start + 4 * grace, grace));
        assert!(gap.due(burst, true, start + 5 * grace, grace));
        assert!(!gap.due(burst, true, start + 6 * grace, grace));
        assert!(!gap.due(burst + 1, true, start + 7 * grace, grace));
        assert!(!gap.due(burst + 1, true, start + 8 * grace, grace));
        // A partially received frame is evidence in any traffic class.
        let partial = EOF | (burst + 2);
        assert!(!gap.due(partial, false, start + 9 * grace, grace));
        assert!(gap.due(partial, false, start + 10 * grace, grace));
        // A resumed socket doesn't owe any more data just because it
        // delivered a large amount on the previous path.
        let mut resumed = Download::new(burst, start);
        assert!(!resumed.due(burst, true, start + grace, grace));
    }

    #[test]
    fn a_shared_narrow_path_can_recover_after_a_queue_drains() {
        let rtt = Duration::from_millis(24);
        let mut group = BulkWindow::start(None, rtt, 3);
        for _ in 0..16 {
            group.round = Instant::now() - rtt;
            group.update(20 * 1024, rtt, 4 * rtt);
        }
        let low = group.share();
        assert!(low >= MIN_CREDIT && low < ACK_STEP);
        // Each round delivers only the current allowance. A small
        // increase can be hidden by rounding the three shares to 4 KiB.
        for _ in 0..3 {
            let previous = group.limit;
            group.round = Instant::now() - rtt;
            group.update(previous as u64, rtt, rtt);
            assert!(group.limit > previous && group.limit <= previous + previous / 4);
        }
        assert!(group.share() > low);
    }

    // Binding each endpoint can take several seconds on Windows. Keep
    // fixture setup bounded separately from the actual handoff deadline.
    async fn session_pair() -> Result<(TcpListener, Ingress, Router, EndpointAddr, Endpoint)> {
        tokio::time::timeout(Duration::from_secs(20), async {
            let gateway = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let server = crate::tests::endpoint().await;
            let service = Ingress::new(
                gateway.local_addr()?.port(),
                Arc::new(Semaphore::new(4)),
                Arc::new(Semaphore::new(2)),
            );
            let router = Router::builder(server.clone())
                .accept(SESSION, service.clone())
                .spawn();
            let lookup = MemoryLookup::from_endpoint_info([server.addr()]);
            let client = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .address_lookup(lookup)
                .bind()
                .await?;
            Ok((gateway, service, router, server.addr(), client))
        })
        .await?
    }

    #[tokio::test]
    async fn sibling_streams_share_only_live_credit_and_overlapping_path_checks() -> Result<()> {
        let (gateway, _, router, destination, client) = session_pair().await?;
        tokio::time::timeout(Duration::from_secs(8), async {
            let pool = Pool::new(client.clone());
            let original = client.connect(destination, SESSION).await?;
            let slot = pool.slot(original.remote_id()).await?;
            slot.promote(&original, original.stable_id());

            let mut first = pool.paths.sender(&original, 2).unwrap();
            let mut second = pool.paths.sender(&original, 2).unwrap();
            assert!(pool.paths.sender(&original, 1).is_none());
            let full = first.credit(&original, true, 0);
            assert_eq!(second.credit(&original, false, 0), full);
            assert_eq!(second.credit(&original, true, 0), full / 2);
            assert_eq!(first.credit(&original, true, 0), full / 2);
            drop(second);
            assert_eq!(first.credit(&original, true, 0), full);

            // A quiet application on a responsive path cannot lose its
            // pooled connection to a speculative repair.
            let grace = Duration::from_secs(1);
            let rtt = Duration::from_millis(25);
            assert!(
                prepare(&pool, &original, true, grace, rtt, || true)
                    .await
                    .is_err()
            );
            assert_eq!(
                slot.peer
                    .lock()
                    .await
                    .connection
                    .as_ref()
                    .unwrap()
                    .stable_id(),
                original.stable_id()
            );
            // A strong loss signal can require a verified replacement.
            // It is reusable only by siblings already waiting on that pair.
            let started = Instant::now();
            let fresh = prepare(&pool, &original, false, grace, rtt, || true).await?;
            assert_ne!(fresh.stable_id(), original.stable_id());
            let new_flow = pool.paths.sender(&fresh, 2).unwrap();
            assert!(!Arc::ptr_eq(&first.window, &new_flow.window));
            {
                let proof = slot.repairing.lock().await;
                let proof = proof.as_ref().unwrap();
                assert_eq!(
                    proof
                        .reuse(&slot, &original, started, false)
                        .unwrap()
                        .stable_id(),
                    fresh.stable_id()
                );
                assert!(proof.reuse(&slot, &original, started, true).is_none());
                assert!(
                    proof
                        .reuse(&slot, &original, proof.completed + grace, false)
                        .is_none()
                );
            }
            assert!(
                prepare(&pool, &original, false, grace, rtt, || false)
                    .await
                    .is_err()
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(40), gateway.accept())
                    .await
                    .is_err()
            );
            client.close().await;
            router.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }

    #[test]
    fn stalled_delivery_needs_new_losses_retransmission_and_an_unmoved_offset() {
        use iroh::endpoint::PathId;
        let now = Instant::now();
        let grace = Duration::from_secs(2);
        // Selected-path counters from the failed real handover. UDP
        // kept arriving on the connection while application data stalled.
        let a = Traffic {
            sent: 19,
            lost: 1,
            streams: 2,
        };
        let b = Traffic {
            sent: 25,
            lost: 15,
            streams: 5,
        };
        let mut journal = Journal::default();
        journal.pending.extend(b"abc");
        journal.update_progress();
        let mut s = Stalled::default();
        let first = journal.progress.load(Ordering::Relaxed);
        assert_eq!(s.observe(first, PathId::ZERO, a, now, grace), Action::Wait);
        assert_eq!(
            s.observe(first, PathId::ZERO, b, now + grace / 2, grace),
            Action::Wait
        );
        assert_eq!(
            s.observe(first, PathId::ZERO, b, now + grace, grace),
            Action::Replace
        );
        for (candidate, expected) in [
            (Traffic { lost: 1, ..b }, Action::Check),
            (Traffic { streams: 2, ..b }, Action::Wait),
        ] {
            let mut stalled = Stalled::default();
            assert_eq!(
                stalled.observe(first, PathId::ZERO, a, now, grace),
                Action::Wait
            );
            assert_eq!(
                stalled.observe(first, PathId::ZERO, candidate, now + grace, grace),
                expected
            );
            assert_eq!(
                stalled.observe(first, PathId::ZERO, candidate, now + grace * 2, grace),
                Action::Wait
            );
        }
        journal.acknowledge(1).unwrap();
        let next = journal.progress.load(Ordering::Relaxed);
        assert_eq!(s.observe(first, PathId::ZERO, a, now, grace), Action::Wait);
        assert_eq!(
            s.observe(next, PathId::ZERO, b, now + grace, grace),
            Action::Wait
        );
        journal.acknowledge(3).unwrap();
        assert_eq!(journal.progress.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn bulk_backpressure_keeps_already_buffered_data_and_releases_on_delivery() {
        let rtt = Duration::from_millis(80);
        let mut flow = BulkWindow::start(None, rtt, 0);
        flow.update(2 * SMALL as u64, Duration::from_millis(10), rtt);
        let fast = flow.limit;
        assert!(fast > 2 * SMALL && fast <= LARGE);
        // A burst of ACKs followed by a queue should not collapse the
        // window several times during the same path round trip.
        flow.round = Instant::now() - rtt;
        flow.update(128 * 1024, rtt, 2 * rtt);
        let reduced = flow.limit;
        assert!(reduced < fast);
        flow.update(128 * 1024, rtt, 2 * rtt);
        assert_eq!(flow.limit, reduced);
        let mut journal = Journal::default();
        journal.pending.extend(vec![42; SMALL]);
        assert_eq!(journal.space(SMALL / 2), 0);
        journal.acknowledge((SMALL - 1) as u64).unwrap();
        assert_eq!(journal.space(SMALL / 2), CHUNK);
        assert_eq!(journal.pending.front(), Some(&42));
    }

    #[test]
    fn acknowledgement_cannot_skip_unsent_bytes_roll_back_or_end_an_open_stream() {
        let mut journal = Journal::default();
        journal.pending.extend(b"abcdef");
        assert_eq!(journal.acknowledge(3), Ok(()));
        assert_eq!(journal.acknowledge(2), Err(Exit::Invalid));
        assert_eq!(journal.acknowledge(7), Err(Exit::Invalid));
        assert_eq!(journal.acknowledge(EOF | 6), Err(Exit::Invalid));
        assert_eq!(journal.pending.make_contiguous(), b"def");
        journal.closed = true;
        assert_eq!(journal.acknowledge(EOF | 6), Ok(()));
        assert_eq!(journal.acknowledge(6), Err(Exit::Invalid));
    }

    // An open terminal moves to the direct path and, when that disappears
    // without notice, back again. Neither end sees anything but its bytes.
    #[tokio::test]
    async fn an_open_session_follows_the_direct_path_and_survives_its_loss() -> Result<()> {
        use crate::direct::{self, Direct};
        let gateway = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let discovery = direct::tests::local_discovery().await;
        let open = |key: SecretKey, lookup: MemoryLookup| {
            Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled)
                .address_lookup(lookup)
                .secret_key(key)
                .bind()
        };
        let (far, near) = (SecretKey::generate(), SecretKey::generate());
        let server = open(far.clone(), MemoryLookup::new()).await?;
        let client = open(near.clone(), MemoryLookup::from_endpoint_info([server.addr()])).await?;
        let protocols = vec![SESSION.to_vec()];
        let attach = |endpoint: &Endpoint, key| {
            Direct::bind(endpoint.clone(), key, protocols.clone(), crate::lan_hints::transport(), discovery.clone())
        };
        let (theirs, ours) = (attach(&server, far).await?, attach(&client, near).await?);
        let service = Ingress::new(gateway.local_addr()?.port(),
            Arc::new(Semaphore::new(8)), Arc::new(Semaphore::new(8)));
        let _ordinary = Router::builder(server.clone()).accept(SESSION, service.clone())
            .accept(direct::ALPN, crate::Meet(theirs.clone())).spawn();
        let _carrier = Router::builder(theirs.carrier().clone()).accept(SESSION, service.clone()).spawn();
        let mut dialer = crate::lan_hints::Dialer::from(client.clone());
        dialer.direct = Some(ours.clone());
        let pool = Arc::new(Pool::new(dialer));
        let target = server.id();
        let opened = pool.open_class(EndpointAddr::new(target), 1).await?;
        assert!(!carried(&opened.connection));
        pool.note_use(&opened, 1).await;
        let (mut remote, _) = tokio::time::timeout(Duration::from_secs(10), gateway.accept())
            .await.context("initial gateway connection timed out")??;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let mut local = TcpStream::connect(listener.local_addr()?).await?;
        let (socket, _) = listener.accept().await?;
        let worker = tokio::spawn(outgoing(socket, pool.clone(), opened.connection, opened.stream,
            opened.ticket.unwrap(), 1));
        // Every handover raises the receiver's generation of its only session.
        let handover = |after: u64| {
            let service = service.clone();
            async move {
                loop {
                    let seen: Vec<_> = service.sessions.lock().unwrap().values().map(|e| e.generation).collect();
                    ensure!(seen.len() == 1, "the session was reopened");
                    if seen[0] > after { return anyhow::Ok(seen[0]); }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        };
        let mut sequence = 0u32;
        let mut talk = async |count: u32| {
            for _ in 0..count {
                sequence += 1;
                local.write_all(&sequence.to_be_bytes()).await?;
                ensure!(remote.read_u32().await? == sequence, "keystrokes out of order");
                remote.write_all(&(!sequence).to_be_bytes()).await?;
                ensure!(local.read_u32().await? == !sequence, "output out of order");
            }
            anyhow::Ok(())
        };
        tokio::time::timeout(Duration::from_secs(10), talk(50))
            .await.context("initial session echo timed out")??;
        let moved = tokio::time::timeout(Duration::from_secs(20), handover(0)).await??;
        let slot = pool.slot(target).await?;
        assert!(slot.peer.lock().await.connection.as_ref().is_some_and(carried));
        tokio::time::timeout(Duration::from_secs(20), talk(200))
            .await.context("echo after switching to the direct path timed out")??;
        direct::tests::sever(&theirs, client.id());
        direct::tests::sever(&ours, target);
        let begun = Instant::now();
        tokio::time::timeout(Duration::from_secs(5), talk(50)).await??;
        eprintln!("resumed within {:?}", begun.elapsed());
        tokio::time::timeout(Duration::from_secs(1), handover(moved)).await??;
        // A new stream has a usable connection as well.
        assert!(!pool.open_class(EndpointAddr::new(target), 1).await?.connection.close_reason().is_some());
        drop((local, remote));
        let _ = tokio::time::timeout(Duration::from_secs(5), worker).await?;
        Ok(())
    }

    // Cut the actual QUIC connection in the middle of one file. The
    // original two sockets must complete both halves in order, including
    // the reply sent after EOF, without a second local gateway accept.
    #[tokio::test]
    async fn reconnects_partial_stream_without_replaying_or_reopening() -> Result<()> {
        let (gateway, service, router, destination, client) = session_pair().await?;
        let other = tokio::time::timeout(Duration::from_secs(10), crate::tests::endpoint()).await?;
        tokio::time::timeout(Duration::from_secs(15), async {
            let pool = Arc::new(Pool::new(client.clone()));
            let Opened {
                connection,
                stream,
                ticket,
                ..
            } = pool.open_class(destination.clone(), 2).await?;
            let ticket = ticket.unwrap();
            let (mut remote, _) = gateway.accept().await?;
            // A data-path check must never create a second local socket.
            check_data_path(&connection).await?;
            assert_eq!(service.sessions.lock().unwrap().len(), 1);
            let stranger = other.connect(destination.clone(), SESSION).await?;
            assert!(resume(stranger, ticket, 2, 1, 0).await?.is_none());
            assert!(resume(connection.clone(), ticket, 1, 1, 0).await?.is_none());
            assert!(resume(connection.clone(), ticket, 2, 0, 0).await?.is_none());
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let mut local = TcpStream::connect(listener.local_addr()?).await?;
            let (socket, _) = listener.accept().await?;
            let worker = tokio::spawn(outgoing(
                socket,
                pool.clone(),
                connection.clone(),
                stream,
                ticket,
                2,
            ));
            let original: Vec<_> = (0..4 * 1024 * 1024 + 113)
                .map(|n| (n % 251) as u8)
                .collect();
            let write = async {
                local.write_all(&original).await?;
                local.shutdown().await?;
                let mut answer = Vec::new();
                local.read_to_end(&mut answer).await?;
                ensure!(answer == b"one reply");
                Ok::<_, anyhow::Error>(())
            };
            let read = async {
                let mut body = vec![0; 100_013];
                remote.read_exact(&mut body).await?;
                connection.close(0u32.into(), b"test path lost");
                remote.read_to_end(&mut body).await?;
                ensure!(body == original, "corrupt or duplicate data");
                remote.write_all(b"one reply").await?;
                remote.shutdown().await?;
                Ok::<_, anyhow::Error>(())
            };
            tokio::try_join!(write, read)?;
            worker.await??;
            while !service.sessions.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            let fresh = client.connect(destination, SESSION).await?;
            assert!(resume(fresh, ticket, 2, 99, 0).await?.is_none());
            assert!(
                tokio::time::timeout(Duration::from_millis(50), gateway.accept())
                    .await
                    .is_err()
            );
            client.close().await;
            other.close().await;
            router.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}
