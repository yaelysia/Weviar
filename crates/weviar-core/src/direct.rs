//! A UDP path between two members that Weviar opens itself.
//! Shared by the desktop broker and the phone core.
//!
//! Iroh learns its public address only from relays abroad and punches at full
//! TTL. Both are unreliable between ordinary home and office networks: such a
//! host can have a different public address per destination, a proxy TUN can
//! rewrite the packets, and a router that has already seen an unexpected
//! packet from the peer assigns our reply another port, after which that pair
//! of ports never works. Here each physical interface asks nearby STUN servers
//! for its own address, both sides first open their own router with packets
//! that expire before reaching the other one, and only then exchange probes.
//!
//! This is only a carrier. A second Iroh endpoint with the same identity runs
//! on it, so encryption, peer identity and member admission are unchanged. An
//! unavailable path, or a peer without this protocol, leaves the ordinary
//! connection as it was.
use anyhow::{anyhow, bail, ensure, Context as _, Result};
use iroh::{
    endpoint::{
        presets,
        transports::{CustomEndpoint, CustomSender, CustomTransport, RecvInfo, Transmit},
        ConnectError, ConnectOptions, ConnectingError, Connection, ConnectionError, QuicTransportConfig,
        RelayMode, TransportErrorCode,
    },
    Endpoint, EndpointAddr, EndpointId, SecretKey, Signature, TransportAddr,
};
use iroh_base::CustomAddr;
use std::{
    collections::{HashMap, HashSet},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock,
    },
    task::{Context, Poll},
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, Semaphore},
    task::JoinSet,
    time::{sleep, timeout},
};

pub(crate) const ALPN: &[u8] = b"/weviar/direct/1";
const TRANSPORT: u64 = 0x5745_5649_4152;
const MAGIC: &[u8; 4] = b"WVD1";
const PING: u8 = 1;
const PONG: u8 = 2;
const PROBE: usize = 4 + 16 + 1 + 8 + 64;
const MAX_ADDRESSES: usize = 8;
const MAX_INTERFACES: usize = 3;
// Past a home router and a carrier NAT, but short of another subscriber's.
const OPEN_TTL: u32 = 4;
const TTL: u32 = 64;
// Covers the one-way delay of the answer that starts the other side.
const OPEN: Duration = Duration::from_millis(1500);
const PUNCH: Duration = Duration::from_secs(5);
// Security software can hold back a new socket for most of a second. Ask for
// longer than that, but do not wait for the rest once one server has answered.
const GATHER: Duration = Duration::from_secs(3);
const OTHERS: Duration = Duration::from_millis(400);
const ASK: Duration = Duration::from_millis(200);
// A carrier NAT often uses another port for every destination, which nobody
// can report. One side then opens its router towards this many ports, and the
// other one sends from this many sockets until a pair matches: about 96 % for
// evenly spread ports. More entries can exhaust the per-host limit of a small
// router and would disturb its other traffic.
const SPREAD: usize = 512;
const NEARBY: u16 = 96;
const EXTRA: usize = if cfg!(target_os = "macos") { 96 } else { 400 };
/// How long a router may keep those entries. A little less than the first
/// pause after such a failure, so that a peer which waited is not turned away
/// because the two sides noticed the failure at different times.
const RELEASE: Duration = Duration::from_secs(80);
const CROWDED: &str = "many ports were opened a moment ago";
// The largest datagram QUIC sends here is far smaller.
const DATAGRAM: usize = 9000;
const KEEP: Duration = Duration::from_secs(15);
const SILENT: Duration = Duration::from_millis(1500);
const UNUSED: Duration = Duration::from_secs(600);
const MISSES: u32 = 4;
/// Leave Iroh time to find a local path of its own before opening ours.
pub(crate) const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 400 });
const DISTANT: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 80 });

/// A relay, or a detour such as a proxy abroad, is worth replacing.
pub(crate) fn distant(connection: &Connection) -> bool {
    connection.paths().iter().find(|path| path.is_selected()).is_some_and(|path| match path.remote_addr() {
        TransportAddr::Relay(_) => true,
        TransportAddr::Ip(_) => path.rtt() > DISTANT,
        _ => false,
    })
}

/// Whether a connection runs on a path opened here.
pub(crate) fn carried(connection: &Connection) -> bool {
    connection.paths().iter().any(|path| matches!(path.remote_addr(), TransportAddr::Custom(_)))
}

/// Public resolvers and STUN servers, asked from the physical interface so a
/// proxy can neither answer with a placeholder nor translate the port.
#[derive(Clone, Debug)]
pub(crate) struct Discovery {
    pub(crate) resolvers: Vec<SocketAddr>,
    pub(crate) stun: Vec<(String, u16)>,
    /// Replaces the interface addresses reported by Iroh in tests.
    pub(crate) local: Option<Vec<Ipv4Addr>>,
}

impl Default for Discovery {
    fn default() -> Self {
        let server = |name: &str, port| (name.to_owned(), port);
        Self {
            resolvers: vec![
                (Ipv4Addr::new(223, 5, 5, 5), 53).into(),
                (Ipv4Addr::new(119, 29, 29, 29), 53).into(),
            ],
            // Different networks on purpose: a multi-homed line can present
            // another address to each of them.
            stun: vec![
                server("stun.chat.bilibili.com", 3478),
                server("stun.miwifi.com", 3478),
                server("stun.hitv.com", 3478),
                server("stun.douyucdn.cn", 18000),
                server("stun.cloudflare.com", 3478),
            ],
            local: None,
        }
    }
}

/// The peer knows no such protocol (TLS alert no_application_protocol).
fn refused(error: &ConnectError) -> bool {
    let source = match error {
        ConnectError::Connection { source, .. } => source,
        ConnectError::Connecting { source: ConnectingError::ConnectionError { source, .. }, .. } => source,
        _ => return false,
    };
    matches!(source, ConnectionError::ConnectionClosed(close) if close.error_code == TransportErrorCode::crypto(120))
}

fn random<const N: usize>() -> [u8; N] {
    SecretKey::generate().to_bytes()[..N].try_into().unwrap()
}

fn custom(id: EndpointId) -> CustomAddr {
    CustomAddr::from_parts(TRANSPORT, id.as_bytes())
}

fn peer_of(addr: &CustomAddr) -> Option<EndpointId> {
    (addr.id() == TRANSPORT).then_some(())?;
    EndpointId::from_bytes(addr.data().try_into().ok()?).ok()
}

/// The router chose several ports for one socket, depending on the destination.
fn shifting(addresses: &[SocketAddr]) -> Option<IpAddr> {
    addresses.iter().find(|a| addresses.iter().any(|b| a.ip() == b.ip() && a.port() != b.port())).map(|a| a.ip())
}

/// Whether exactly one of two routers assigns a port per destination, which
/// takes many ports to answer. Each side judges both lists as they were sent,
/// so the two always agree.
fn uneven(ours: &[SocketAddr], theirs: &[SocketAddr]) -> bool {
    shifting(ours).is_some() != shifting(theirs).is_some()
}

/// What to tell the peer about each local address and how the Internet saw it,
/// and the interface whose router assigns a port per destination.
///
/// The peer judges our router by this list alone. Two interfaces behind one
/// router have a port each, which must not look like one socket with several:
/// the first one stands for both, and packets reveal the other port anyway.
fn announce(interfaces: &[(SocketAddr, Vec<SocketAddr>)]) -> (Vec<SocketAddr>, Option<Ipv4Addr>) {
    let several = |found: &[SocketAddr], ip| found.iter().filter(|a| a.ip() == ip)
        .map(|a| a.port()).collect::<HashSet<_>>().len() > 1;
    let mut addresses: Vec<SocketAddr> = Vec::new();
    for (_, found) in interfaces {
        let earlier: HashSet<_> = addresses.iter().map(|a| a.ip()).collect();
        addresses.extend(found.iter().filter(|a| !earlier.contains(&a.ip()) || several(found, a.ip())));
    }
    let mut known = HashSet::new();
    addresses.retain(|a| known.insert(*a));
    // Useful to a peer behind the same router only.
    let local: Vec<_> = interfaces.iter().map(|(own, _)| *own)
        .filter(|own| matches!(own.ip(), IpAddr::V4(ip) if ip.is_private()) && known.iter().all(|a| a.ip() != own.ip()))
        .collect();
    addresses.truncate(MAX_ADDRESSES - local.len());
    addresses.extend(local);
    let from = shifting(&addresses).and_then(|ip| interfaces.iter().find(|(_, found)| several(found, ip)));
    let from = from.and_then(|(own, _)| match own.ip() { IpAddr::V4(ip) => Some(ip), _ => None });
    (addresses, from)
}

/// Ports to open towards a router that assigns them itself: some near those it
/// has used, because many count upwards, and the rest anywhere.
fn spread(seen: &[SocketAddr], ip: IpAddr) -> Vec<SocketAddr> {
    let used: Vec<u16> = seen.iter().filter(|a| a.ip() == ip).map(|a| a.port()).collect();
    let (low, high) = (used.iter().min().copied().unwrap_or(1024), used.iter().max().copied().unwrap_or(1024));
    let mut ports: HashSet<u16> = (high..=high.saturating_add(NEARBY)).chain(low.saturating_sub(NEARBY / 3)..low)
        .filter(|port| *port >= 1024).collect();
    while ports.len() < SPREAD {
        for pair in random::<32>().chunks_exact(2) {
            let port = u16::from_be_bytes([pair[0], pair[1]]);
            if port >= 1024 && ports.len() < SPREAD { ports.insert(port); }
        }
    }
    ports.into_iter().map(|port| (ip, port).into()).collect()
}

/// Peers choose these addresses. Only ordinary Internet hosts are probed,
/// except behind the very same public address (see `reachable`).
fn usable(addr: SocketAddr, loopback: bool) -> bool {
    let IpAddr::V4(ip) = addr.ip() else { return false };
    let [a, b, ..] = ip.octets();
    addr.port() >= 1024
        && (loopback && ip.is_loopback()
            || !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_multicast()
                || ip.is_broadcast() || a == 0 || a >= 240
                || a == 100 && (64..128).contains(&b)
                || a == 198 && (18..20).contains(&b)))
}

fn reachable(theirs: &[SocketAddr], mine: &[SocketAddr], loopback: bool) -> Vec<SocketAddr> {
    // Few routers lead back a packet sent to their own public address.
    let shared = theirs.iter().any(|a| usable(*a, false) && mine.iter().any(|b| a.ip() == b.ip()));
    theirs.iter().copied().filter(|a| usable(*a, loopback)
        || shared && a.port() >= 1024 && matches!(a.ip(), IpAddr::V4(ip) if ip.is_private())).collect()
}

/// What one side offers: its sockets and how the Internet sees them.
struct Offer {
    sockets: Vec<Arc<UdpSocket>>,
    addresses: Vec<SocketAddr>,
    /// The interface whose router assigns a port per destination.
    shifting: Option<Ipv4Addr>,
}

struct Route {
    socket: Arc<UdpSocket>,
    to: SocketAddr,
    started: Instant,
    sent: AtomicU64,
    received: AtomicU64,
    doubted: AtomicBool,
}

impl Route {
    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
    /// How long our packets have gone without any answer.
    fn silence(&self) -> Duration {
        let (sent, received) = (self.sent.load(Ordering::Relaxed), self.received.load(Ordering::Relaxed));
        if sent <= received { return Duration::ZERO; }
        Duration::from_millis(self.now().saturating_sub(received))
    }
    fn unused(&self) -> Duration {
        let last = self.sent.load(Ordering::Relaxed).max(self.received.load(Ordering::Relaxed));
        Duration::from_millis(self.now().saturating_sub(last))
    }
}

type Packet = (EndpointId, Vec<u8>);

struct Net {
    key: SecretKey,
    local: n0_watcher::Watchable<Vec<CustomAddr>>,
    routes: RwLock<HashMap<EndpointId, Arc<Route>>>,
    inbound: Mutex<Option<mpsc::Sender<Packet>>>,
}

impl std::fmt::Debug for Net {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WeviarDirect")
    }
}

impl Net {
    fn route(&self, peer: EndpointId) -> Option<Arc<Route>> {
        self.routes.read().unwrap().get(&peer).cloned()
    }
    fn retire(&self, peer: EndpointId, route: &Arc<Route>) {
        let mut routes = self.routes.write().unwrap();
        if routes.get(&peer).is_some_and(|now| Arc::ptr_eq(now, route)) { routes.remove(&peer); }
    }
}

#[derive(Debug)]
struct Factory(Arc<Net>);

impl CustomTransport for Factory {
    fn bind(&self) -> io::Result<Box<dyn CustomEndpoint>> {
        let (sender, packets) = mpsc::channel(4096);
        *self.0.inbound.lock().unwrap() = Some(sender);
        Ok(Box::new(Port { net: self.0.clone(), packets }))
    }
}

struct Port {
    net: Arc<Net>,
    packets: mpsc::Receiver<Packet>,
}

impl std::fmt::Debug for Port {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.net.fmt(f)
    }
}

impl CustomEndpoint for Port {
    fn watch_local_addrs(&self) -> n0_watcher::Direct<Vec<CustomAddr>> {
        self.net.local.watch()
    }

    fn create_sender(&self) -> Arc<dyn CustomSender> {
        Arc::new(Outlet(self.net.clone()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
        bufs: &mut [io::IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
        infos: &mut [RecvInfo],
    ) -> Poll<io::Result<usize>> {
        let mut count = 0;
        while count < bufs.len() {
            match self.packets.poll_recv(cx) {
                Poll::Ready(Some((peer, data))) => {
                    if data.len() > bufs[count].len() { continue; }
                    bufs[count][..data.len()].copy_from_slice(&data);
                    metas[count] = Default::default();
                    metas[count].len = data.len();
                    metas[count].stride = data.len();
                    infos[count] = RecvInfo::new(custom(peer), Some(custom(self.net.key.public())));
                    count += 1;
                }
                Poll::Ready(None) if count == 0 => return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
                Poll::Pending if count == 0 => return Poll::Pending,
                _ => break,
            }
        }
        Poll::Ready(Ok(count))
    }
}

#[derive(Debug)]
struct Outlet(Arc<Net>);

impl CustomSender for Outlet {
    fn is_valid_send_addr(&self, addr: &CustomAddr) -> bool {
        addr.id() == TRANSPORT
    }

    fn poll_send(
        &self,
        cx: &mut Context<'_>,
        dst: &CustomAddr,
        _: Option<&CustomAddr>,
        transmit: &Transmit<'_>,
    ) -> Poll<io::Result<()>> {
        // A missing route or an undeliverable datagram is ordinary packet
        // loss to QUIC. An error would stop every peer on this endpoint.
        let Some(route) = peer_of(dst).and_then(|peer| self.0.route(peer)) else { return Poll::Ready(Ok(())) };
        for data in transmit.contents.chunks(transmit.segment_size.unwrap_or(usize::MAX).max(1)) {
            match route.socket.try_send_to(data, route.to) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    // A Tokio socket remembers one polling writer, but every
                    // connection has its own sender: wait in separate tasks.
                    let (socket, waker) = (route.socket.clone(), cx.waker().clone());
                    tokio::spawn(async move {
                        let _ = timeout(Duration::from_millis(50), socket.writable()).await;
                        waker.wake();
                    });
                    return Poll::Pending;
                }
                _ => route.sent.store(route.now().max(1), Ordering::Relaxed),
            }
        }
        Poll::Ready(Ok(()))
    }
}

/// One negotiated attempt, and afterwards the owner of its route.
struct Meeting {
    net: Arc<Net>,
    peer: EndpointId,
    session: [u8; 16],
    /// Addresses that produced a signed probe for this very session.
    trusted: RwLock<HashSet<SocketAddr>>,
    /// Sockets that heard the peer. The peer may use any of them.
    used: Mutex<HashSet<usize>>,
    heard: AtomicBool,
    started: Instant,
}

struct Event {
    socket: usize,
    from: SocketAddr,
    kind: u8,
    nonce: [u8; 8],
}

impl Meeting {
    fn signed(session: &[u8; 16], kind: u8, nonce: &[u8; 8], to: EndpointId) -> Vec<u8> {
        [b"weviar-direct-1".as_slice(), session, &[kind], nonce, to.as_bytes()].concat()
    }

    fn probe(&self, kind: u8, nonce: &[u8; 8]) -> Vec<u8> {
        let signature = self.net.key.sign(&Self::signed(&self.session, kind, nonce, self.peer));
        [MAGIC.as_slice(), &self.session, &[kind], nonce, &signature.to_bytes()].concat()
    }

    fn parse(&self, data: &[u8]) -> Option<(u8, [u8; 8])> {
        if data.len() != PROBE || data[..4] != *MAGIC || data[4..20] != self.session { return None; }
        let (kind, nonce) = (data[20], data[21..29].try_into().unwrap());
        let signature = Signature::from_bytes(data[29..].try_into().unwrap());
        self.peer.verify(&Self::signed(&self.session, kind, &nonce, self.net.key.public()), &signature).ok()?;
        Some((kind, nonce))
    }

    async fn read(self: Arc<Self>, index: usize, socket: Arc<UdpSocket>, events: mpsc::Sender<Event>) {
        let sender = self.net.inbound.lock().unwrap().clone();
        let Some(inbound) = sender else { return };
        let mut buffer = vec![0u8; DATAGRAM];
        loop {
            let Ok((size, from)) = socket.recv_from(&mut buffer).await else {
                // Windows reports ICMP answers to earlier packets here. Our
                // expiring packets cause them; the socket itself is fine.
                sleep(Duration::from_millis(2)).await;
                continue;
            };
            let data = &buffer[..size];
            if let Some((kind, nonce)) = self.parse(data) {
                self.heard.store(true, Ordering::Relaxed);
                self.used.lock().unwrap().insert(index);
                {
                    let mut trusted = self.trusted.write().unwrap();
                    if trusted.len() < 16 { trusted.insert(from); }
                }
                if kind == PING {
                    let _ = socket.set_ttl(TTL);
                    let _ = socket.send_to(&self.probe(PONG, &nonce), from).await;
                }
                let _ = events.try_send(Event { socket: index, from, kind, nonce });
            } else if self.trusted.read().unwrap().contains(&from) {
                if let Some(route) = self.net.route(self.peer) {
                    route.received.store(route.now(), Ordering::Relaxed);
                }
                let _ = inbound.try_send((self.peer, data.to_vec()));
            }
        }
    }

    async fn punch(
        self: &Arc<Self>,
        mut sockets: Vec<Arc<UdpSocket>>,
        mut targets: Vec<SocketAddr>,
        plan: Plan,
        events: (mpsc::Sender<Event>, &mut mpsc::Receiver<Event>),
        readers: &mut Readers,
    ) -> Result<Arc<Route>> {
        let (sender, events) = events;
        let given = sockets.len();
        // Some systems need milliseconds for each socket. Use the time until
        // the peer's router is open; fewer only lower the chance of a match.
        let (ready, mut extra) = mpsc::unbounded_channel();
        if let Some(ip) = plan.extra {
            tokio::task::spawn_blocking(move || {
                for _ in 0..EXTRA {
                    let Ok(socket) = bound(ip, false) else { break };
                    if ready.send(socket).is_err() { break; }
                }
            });
        }
        for socket in &sockets { let _ = socket.set_ttl(OPEN_TTL); }
        let mut wide = plan.spread.chunks(plan.spread.len().div_ceil(10).max(1));
        while self.started.elapsed() < OPEN && !self.heard.load(Ordering::Relaxed) {
            for (socket, to) in pairs(&sockets, &targets) { let _ = socket.send_to(&[0], to).await; }
            for to in wide.next().unwrap_or_default() { let _ = sockets[0].send_to(&[0], to).await; }
            sleep(Duration::from_millis(100)).await;
        }
        for socket in &sockets { let _ = socket.set_ttl(TTL); }
        let begun = Instant::now();
        // One signature serves every socket: hundreds of them would outlast
        // the peer's patience. The answer names the socket by arriving there.
        let mut waiting: HashMap<[u8; 8], SocketAddr> = HashMap::new();
        let mut round = 0;
        // Leaves a peer that is slow to open its sockets the time to use them.
        let patience = if plan.spread.is_empty() && plan.extra.is_none() { PUNCH } else { PUNCH * 2 };
        while begun.elapsed() < patience {
            // Not earlier: their packets must not meet a router still closed.
            let before = sockets.len();
            if !self.heard.load(Ordering::Relaxed) {
                while let Ok(socket) = extra.try_recv() { sockets.extend(UdpSocket::from_std(socket.into()).map(Arc::new)); }
            }
            for (index, socket) in sockets.iter().enumerate().skip(before) {
                readers.spawn(index, self.clone().read(index, socket.clone(), sender.clone()));
            }
            let all = begun.elapsed() >= Duration::from_millis(500) * round;
            if all { round += 1; }
            for (index, to) in targets.iter().enumerate() {
                let nonce = random();
                waiting.insert(nonce, *to);
                let probe = self.probe(PING, &nonce);
                let rest = if all { given } else { before.max(given) };
                let more = if index < 2 { &sockets[rest..] } else { &[] };
                for socket in sockets[..given].iter().chain(more) { let _ = socket.send_to(&probe, to).await; }
            }
            let pause = Duration::from_millis(if begun.elapsed() < Duration::from_secs(1) { 60 } else { 250 });
            let deadline = tokio::time::Instant::now() + pause;
            while let Ok(Some(event)) = tokio::time::timeout_at(deadline, events.recv()).await {
                if event.kind == PONG && waiting.get(&event.nonce) == Some(&event.from) {
                    let started = Instant::now();
                    let route = Arc::new(Route { socket: sockets[event.socket].clone(), to: event.from, started,
                        sent: AtomicU64::new(0), received: AtomicU64::new(0), doubted: AtomicBool::new(false) });
                    self.net.routes.write().unwrap().insert(self.peer, route.clone());
                    return Ok(route);
                }
                // The peer's router may have chosen a port nobody reported.
                if !targets.contains(&event.from) && targets.len() < 2 * MAX_ADDRESSES { targets.push(event.from); }
            }
        }
        bail!("no direct path")
    }

    /// Keep the router entries alive while the path is in use, and withdraw it
    /// quickly once it stops answering.
    async fn hold(self: Arc<Self>, route: Arc<Route>, mut events: mpsc::Receiver<Event>, mut readers: Readers) {
        let (mut missed, mut checked, mut rtt) = (0, Instant::now(), Duration::from_millis(100));
        let chosen = Instant::now();
        while missed < MISSES {
            sleep(Duration::from_millis(250)).await;
            // By now the peer has chosen as well.
            if chosen.elapsed() > PUNCH { readers.keep(&self.used.lock().unwrap()); }
            let current = self.net.route(self.peer).is_some_and(|now| Arc::ptr_eq(&now, &route));
            if !current || route.unused() > UNUSED { break; }
            let doubted = route.doubted.swap(false, Ordering::Relaxed);
            if missed == 0 && !doubted && route.silence() < SILENT && checked.elapsed() < KEEP { continue; }
            checked = Instant::now();
            while events.try_recv().is_ok() {}
            let nonce = random();
            let _ = route.socket.send_to(&self.probe(PING, &nonce), route.to).await;
            let patience = (rtt * 4).clamp(Duration::from_millis(300), Duration::from_secs(1));
            let answer = timeout(patience, async {
                while let Some(event) = events.recv().await {
                    if event.kind == PONG && event.nonce == nonce { return true; }
                }
                false
            }).await;
            if answer == Ok(true) {
                (missed, rtt) = (0, checked.elapsed());
                if route.silence() > Duration::ZERO { route.received.store(route.now(), Ordering::Relaxed); }
            } else { missed += 1; }
        }
        self.net.retire(self.peer, &route);
        readers.tasks.shutdown().await;
    }
}

/// How to meet a router whose port cannot be known. At most one is set.
#[derive(Default)]
struct Plan {
    spread: Vec<SocketAddr>,
    extra: Option<Ipv4Addr>,
}

#[derive(Default)]
struct Readers {
    tasks: JoinSet<()>,
    handles: Vec<(usize, tokio::task::AbortHandle)>,
}

impl Readers {
    fn spawn(&mut self, index: usize, reader: impl std::future::Future<Output = ()> + Send + 'static) {
        self.handles.push((index, self.tasks.spawn(reader)));
    }
    /// A finished reader closes its socket.
    fn keep(&mut self, used: &HashSet<usize>) {
        self.handles.retain(|(index, handle)| used.contains(index) || { handle.abort(); false });
        while self.tasks.try_join_next().is_some() {}
    }
}

fn pairs<'a>(sockets: &'a [Arc<UdpSocket>], targets: &'a [SocketAddr])
    -> impl Iterator<Item = (&'a Arc<UdpSocket>, SocketAddr)> {
    sockets.iter().flat_map(move |socket| targets.iter().map(move |to| (socket, *to)))
}

fn open_socket(ip: Ipv4Addr) -> io::Result<Arc<UdpSocket>> {
    Ok(Arc::new(UdpSocket::from_std(bound(ip, true)?.into())?))
}

fn bound(ip: Ipv4Addr, bulk: bool) -> io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    // The default on Windows holds only a few milliseconds of a fast transfer.
    if bulk {
        let _ = socket.set_recv_buffer_size(4 << 20);
        let _ = socket.set_send_buffer_size(2 << 20);
    }
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((ip, 0)).into())?;
    Ok(socket)
}

fn dns_query(id: [u8; 2], name: &str) -> Vec<u8> {
    let mut out = vec![id[0], id[1], 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        out.push(label.len() as u8);
        out.extend(label.as_bytes());
    }
    out.extend([0, 0, 1, 0, 1]);
    out
}

fn dns_answers(data: &[u8]) -> Option<Vec<Ipv4Addr>> {
    fn skip(data: &[u8], mut at: usize) -> Option<usize> {
        loop {
            let size = *data.get(at)? as usize;
            if size >= 0xc0 { return Some(at + 2); }
            at += 1 + size;
            if size == 0 { return Some(at); }
        }
    }
    let word = |at: usize| Some(u16::from_be_bytes([*data.get(at)?, *data.get(at + 1)?]) as usize);
    if word(2)? & 0x800f != 0x8000 { return None; }
    let mut at = 12;
    for _ in 0..word(4)? { at = skip(data, at)? + 4; }
    let mut found = Vec::new();
    for _ in 0..word(6)?.min(32) {
        at = skip(data, at)?;
        let (kind, size) = (word(at)?, word(at + 8)?);
        if kind == 1 && size == 4 {
            let ip: [u8; 4] = data.get(at + 10..at + 14)?.try_into().ok()?;
            found.push(ip.into());
        }
        at += 10 + size;
    }
    Some(found)
}

fn stun_answer(data: &[u8]) -> Option<([u8; 12], SocketAddr)> {
    if data.len() < 20 || data[..2] != [1, 1] || data[4..8] != [0x21, 0x12, 0xa4, 0x42] { return None; }
    let id = data[8..20].try_into().ok()?;
    let (mut at, mut plain) = (20, None);
    while let Some(head) = data.get(at..at + 4) {
        let (kind, size) = (u16::from_be_bytes([head[0], head[1]]), u16::from_be_bytes([head[2], head[3]]) as usize);
        let value = data.get(at + 4..at + 4 + size)?;
        if matches!(kind, 0x20 | 1) && size == 8 && value[1] == 1 {
            let mask = if kind == 0x20 { [0x21, 0x12, 0xa4, 0x42] } else { [0; 4] };
            let port = u16::from_be_bytes([value[2] ^ mask[0], value[3] ^ mask[1]]);
            let ip: [u8; 4] = std::array::from_fn(|i| value[4 + i] ^ mask[i]);
            let address = SocketAddr::from((ip, port));
            if kind == 0x20 { return Some((id, address)); }
            plain = Some(address);
        }
        at += 4 + size.div_ceil(4) * 4;
    }
    Some((id, plain?))
}

/// The public addresses of one interface, or none if it leads nowhere.
async fn mappings(socket: Arc<UdpSocket>, discovery: Discovery) -> Vec<SocketAddr> {
    let mut names: HashMap<[u8; 2], usize> = HashMap::new();
    let mut servers: Vec<(usize, SocketAddr)> = Vec::new();
    let mut unresolved: HashSet<usize> = HashSet::new();
    for (index, (name, port)) in discovery.stun.iter().enumerate() {
        match name.parse::<Ipv4Addr>() {
            Ok(ip) => servers.push((index, (ip, *port).into())),
            Err(_) => { names.insert(random(), index); unresolved.insert(index); }
        }
    }
    let id: [u8; 12] = random();
    let mut request = vec![0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42];
    request.extend(id);
    let (mut found, mut answered) = (Vec::new(), HashSet::new());
    let mut buffer = [0u8; 1500];
    let mut end = tokio::time::Instant::now() + GATHER;
    while tokio::time::Instant::now() < end && answered.len() < discovery.stun.len() {
        for (query, index) in &names {
            if !unresolved.contains(index) { continue; }
            for to in &discovery.resolvers {
                let _ = socket.send_to(&dns_query(*query, &discovery.stun[*index].0), to).await;
            }
        }
        for (index, to) in &servers {
            if !answered.contains(index) { let _ = socket.send_to(&request, to).await; }
        }
        let deadline = end.min(tokio::time::Instant::now() + ASK);
        while answered.len() < discovery.stun.len() {
            let Ok(received) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buffer)).await else { break };
            let Ok((size, from)) = received else { sleep(Duration::from_millis(2)).await; continue };
            let data = &buffer[..size];
            if let Some((_, address)) = stun_answer(data).filter(|(got, _)| *got == id) {
                let Some((index, _)) = servers.iter().find(|(_, to)| *to == from) else { continue };
                if answered.is_empty() { end = end.min(tokio::time::Instant::now() + OTHERS); }
                answered.insert(*index);
                if !found.contains(&address) { found.push(address); }
            } else if discovery.resolvers.contains(&from) && size > 12 {
                let Some(index) = names.get(&data[..2]).copied().filter(|i| unresolved.contains(i)) else { continue };
                for ip in dns_answers(data).unwrap_or_default().into_iter().take(2) {
                    unresolved.remove(&index);
                    let to = SocketAddr::from((ip, discovery.stun[index].1));
                    servers.push((index, to));
                    let _ = socket.send_to(&request, to).await;
                }
            }
        }
    }
    found
}

fn encode(addresses: &[SocketAddr]) -> Vec<u8> {
    let mut out = vec![addresses.len().min(MAX_ADDRESSES) as u8];
    for address in addresses.iter().take(MAX_ADDRESSES) {
        if let IpAddr::V4(ip) = address.ip() {
            out.extend(ip.octets());
            out.extend(address.port().to_be_bytes());
        }
    }
    out
}

fn decode(data: &[u8]) -> Result<Vec<SocketAddr>> {
    let (count, rest) = data.split_first().context("empty address list")?;
    ensure!(*count as usize <= MAX_ADDRESSES && rest.len() == *count as usize * 6, "invalid address list");
    Ok(rest.chunks_exact(6).map(|a| {
        SocketAddr::from(([a[0], a[1], a[2], a[3]], u16::from_be_bytes([a[4], a[5]])))
    }).collect())
}

/// How many addresses a side offered, and whether its router assigns a port
/// per destination. Two such routers cannot be connected directly.
type Seen = (usize, bool);

fn seen(addresses: &[SocketAddr]) -> Seen { (addresses.len(), shifting(addresses).is_some()) }

/// Names no address.
#[derive(Clone)]
#[allow(dead_code, reason = "the broker has no report")]
pub(crate) struct Outcome {
    pub(crate) at: Instant,
    pub(crate) started: bool,
    pub(crate) local: Option<Seen>,
    pub(crate) remote: Option<Seen>,
    pub(crate) error: Option<String>,
}

/// One negotiation, from whichever side it began.
struct Round {
    network: u64,
    begun: Instant,
    started: bool,
    local: Option<Seen>,
    remote: Option<Seen>,
    /// The peer does not know the protocol.
    unsupported: bool,
    /// Our public address, once many ports are about to be used.
    wide: Option<IpAddr>,
    /// Given up at once, because those of the last round may still be open.
    held: Duration,
}

impl Round {
    fn new(started: bool, network: u64) -> Self {
        Self { network, begun: Instant::now(), started, local: None, remote: None, unsupported: false, wide: None,
            held: Duration::ZERO }
    }
}

/// After consecutive failures, regardless of who began them.
struct Pause {
    /// When the last of them ended.
    since: Option<Instant>,
    until: Instant,
    failures: u32,
}

#[derive(Default)]
struct Attempts {
    busy: HashSet<EndpointId>,
    serving: HashSet<EndpointId>,
    /// This side begins nothing earlier. A peer may still ask: it has paused
    /// as well, or has moved to a network where the outcome can differ.
    after: HashMap<EndpointId, Pause>,
    /// Neither role uses many ports again earlier, from that public address.
    wide: HashMap<EndpointId, (Instant, IpAddr)>,
    last: HashMap<EndpointId, Outcome>,
}

pub(crate) struct Direct {
    ordinary: Endpoint,
    carrier: Endpoint,
    net: Arc<Net>,
    discovery: Discovery,
    attempts: Mutex<Attempts>,
    network_epoch: tokio::sync::watch::Sender<u64>,
    accepting: Semaphore,
}

struct Busy<'a> { direct: &'a Direct, peer: EndpointId, inbound: bool }
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        let mut attempts=self.direct.attempts.lock().unwrap();
        if self.inbound {attempts.serving.remove(&self.peer);}
        else {attempts.busy.remove(&self.peer);}
    }
}

impl Direct {
    /// `ordinary` carries the negotiation. The caller serves `carrier()` with
    /// the same handlers, and passes connections for `ALPN` to `serve`.
    pub(crate) async fn bind(ordinary: Endpoint, key: SecretKey, protocols: Vec<Vec<u8>>,
        transport: QuicTransportConfig, discovery: Discovery) -> Result<Arc<Self>>
    {
        let net = Arc::new(Net { local: n0_watcher::Watchable::new(vec![custom(key.public())]), key: key.clone(),
            routes: Default::default(), inbound: Default::default() });
        let carrier = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).clear_ip_transports()
            .add_custom_transport(Arc::new(Factory(net.clone()))).transport_config(transport)
            .secret_key(key).alpns(protocols).bind().await?;
        Ok(Arc::new(Self { ordinary, carrier, net, discovery, attempts: Default::default(), network_epoch: tokio::sync::watch::channel(0).0,
            accepting: Semaphore::new(4) }))
    }

    pub(crate) fn enabled() -> bool {
        !std::env::var("WEVIAR_DIRECT").is_ok_and(|value| value.eq_ignore_ascii_case("off"))
    }

    pub(crate) fn carrier(&self) -> &Endpoint { &self.carrier }

    pub(crate) fn available(&self, peer: EndpointId) -> bool { self.net.route(peer).is_some() }

    /// When another attempt is worthwhile.
    pub(crate) fn wait(&self, peer: EndpointId) -> Duration {
        self.attempts.lock().unwrap().after.get(&peer)
            .map_or(Duration::ZERO, |pause| pause.until.saturating_duration_since(Instant::now()))
    }

    /// How long the routers may still hold the many entries of a failed round
    /// with this peer. Zero after this side has moved to another network.
    fn crowded(&self, peer: EndpointId, ours: &[SocketAddr]) -> Duration {
        self.attempts.lock().unwrap().wide.get(&peer).filter(|(_, from)| ours.iter().any(|a| a.ip() == *from))
            .map_or(Duration::ZERO, |(until, _)| until.saturating_duration_since(Instant::now()))
    }

    fn loopback(&self) -> bool { self.discovery.local.is_some() }

    fn interfaces(&self) -> Vec<Ipv4Addr> {
        if let Some(local) = &self.discovery.local { return local.clone(); }
        // Some systems do not let an application list its interfaces. The one
        // that leads to the Internet can always be found from a route.
        let routed = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).and_then(|socket| {
            socket.connect(self.discovery.resolvers.first().ok_or(io::ErrorKind::NotFound)?)?;
            socket.local_addr()
        }).ok();
        let mut local: Vec<_> = self.ordinary.addr().ip_addrs().copied().chain(routed)
            .filter_map(|a| match a.ip() { IpAddr::V4(ip) => Some(ip), _ => None })
            // A proxy TUN would send from its own socket and drop the TTL.
            .filter(|ip| !ip.is_loopback() && !ip.is_link_local() && !matches!(ip.octets(), [198, 18..=19, ..]))
            .collect();
        local.sort();
        local.dedup();
        local
    }

    async fn gather(&self) -> Result<Offer> {
        // Addresses learned from outside cannot be bound and are skipped here.
        let open: Vec<_> = self.interfaces().into_iter().filter_map(|ip| Some((ip, open_socket(ip).ok()?))).take(8).collect();
        let mut running = JoinSet::new();
        for (index, (_, socket)) in open.iter().enumerate() {
            let asked = mappings(socket.clone(), self.discovery.clone());
            running.spawn(async move { (index, asked.await) });
        }
        // Virtual adapters never answer. Do not wait for them once one has.
        let mut results = Vec::new();
        let mut end = tokio::time::Instant::now() + GATHER + OTHERS;
        while let Ok(Some(done)) = tokio::time::timeout_at(end, running.join_next()).await {
            let Ok((index, found)) = done else { continue };
            if found.is_empty() { continue; }
            if results.is_empty() { end = end.min(tokio::time::Instant::now() + OTHERS); }
            results.push((index, found));
        }
        running.shutdown().await;
        results.sort_by_key(|(index, _)| *index);
        results.truncate(MAX_INTERFACES);
        ensure!(!results.is_empty(), "no interface has a public address");
        let sockets: Vec<_> = results.iter().map(|(index, _)| open[*index].1.clone()).collect();
        let interfaces = results.into_iter().zip(&sockets)
            .map(|((_, found), socket)| Ok((socket.local_addr()?, found))).collect::<Result<Vec<_>>>()?;
        let (addresses, shifting) = announce(&interfaces);
        Ok(Offer { sockets, addresses, shifting })
    }

    async fn meet(self: &Arc<Self>, peer: EndpointId, session: [u8; 16], offer: Offer,
        theirs: Vec<SocketAddr>) -> Result<()>
    {
        let targets = reachable(&theirs, &offer.addresses, self.loopback());
        ensure!(!targets.is_empty(), "the peer has no usable address");
        let plan = match (offer.shifting, shifting(&theirs)) {
            (Some(ip), None) => Plan { extra: Some(ip), ..Default::default() },
            (None, Some(ip)) if targets.iter().any(|a| a.ip() == ip) =>
                Plan { spread: spread(&targets, ip), ..Default::default() },
            _ => Plan::default(),
        };
        let meeting = Arc::new(Meeting { net: self.net.clone(), peer, session, trusted: Default::default(),
            used: Default::default(), heard: AtomicBool::new(false), started: Instant::now() });
        let (sender, mut events) = mpsc::channel(256);
        let mut readers = Readers::default();
        for (index, socket) in offer.sockets.iter().enumerate() {
            readers.spawn(index, meeting.clone().read(index, socket.clone(), sender.clone()));
        }
        let route = meeting.punch(offer.sockets, targets, plan, (sender, &mut events), &mut readers).await?;
        tokio::spawn(meeting.hold(route, events, readers));
        Ok(())
    }

    /// The last negotiation with each peer, for a connection report.
    #[allow(dead_code, reason = "the broker has no report")]
    pub(crate) fn report(&self) -> Vec<(EndpointId, bool, Outcome)> {
        let last = self.attempts.lock().unwrap().last.clone();
        last.into_iter().map(|(peer, outcome)| (peer, self.available(peer), outcome)).collect()
    }

    /// End a round. Both roles pause alike, or the peers would take turns.
    fn settle(&self, peer: EndpointId, round: Round, result: &Result<()>) {
        let error = result.as_ref().err().map(|e| format!("{e:#}").chars().take(200).collect());
        let now = Instant::now();
        let outcome = Outcome { at: now, started: round.started, local: round.local, remote: round.remote, error };
        let open = result.is_ok() || self.available(peer);
        let mut attempts = self.attempts.lock().unwrap();
        if attempts.last.len() >= 32 && !attempts.last.contains_key(&peer) {
            let oldest = attempts.last.iter().min_by_key(|(_, last)| last.at).map(|(id, _)| *id);
            if let Some(oldest) = oldest { attempts.last.remove(&oldest); }
        }
        attempts.last.insert(peer, outcome);
        if open {
            attempts.after.remove(&peer);
            return;
        }
        if let Some(from) = round.wide {
            attempts.wide.retain(|_, (until, _)| *until > now);
            attempts.wide.insert(peer, (now + RELEASE, from));
        }
        // A late failure belongs to the old network. Keep the router budget
        // above, but never reinstate a long backoff after a network change.
        if round.network != *self.network_epoch.borrow() { return; }
        if attempts.after.len() >= 256 { attempts.after.retain(|_, pause| pause.until > now); }
        let pause = attempts.after.entry(peer).or_insert(Pause { since: None, until: now, failures: 0 });
        if !round.held.is_zero() {
            // Nothing was tried. A longer pause stays as it is.
            pause.until = pause.until.max(now + round.held);
            return;
        }
        // Both sides can begin at once, which is one failure and not two.
        if pause.since.is_none_or(|at| at < round.begun) { pause.failures += 1; }
        // Hundreds of router entries need time to expire; one pair does not,
        // because the next attempt has new ports.
        let base = if round.wide.is_some() { 45u64 } else { 5 };
        let seconds = if round.unsupported { 3600 } else { (base << pause.failures.min(9)).min(1800) };
        (pause.since, pause.until) = (Some(now), now + Duration::from_secs(seconds));
    }

    /// Open a path to a peer reachable through the ordinary endpoint.
    pub(crate) async fn establish(self: &Arc<Self>, peer: EndpointId) -> Result<()> {
        ensure!(self.wait(peer).is_zero(), "a recent attempt failed");
        {
            let mut attempts=self.attempts.lock().unwrap();
            ensure!(!attempts.serving.contains(&peer) && attempts.busy.insert(peer), "already negotiating");
        }
        let _busy = Busy {direct:self,peer,inbound:false};
        let mut round = Round::new(true, *self.network_epoch.borrow());
        let result = async {
            let (offer, connected) = tokio::join!(self.gather(),
                timeout(Duration::from_secs(10), self.ordinary.connect(peer, ALPN)));
            let connection = match connected? {
                Ok(connection) => connection,
                Err(error) => {
                    // Older nodes refuse the protocol during the handshake.
                    round.unsupported = refused(&error);
                    return Err(error.into());
                }
            };
            let offer = offer?;
            round.local = Some(seen(&offer.addresses));
            // The peer opens its ports as it answers, so decide before asking.
            round.held = self.crowded(peer, &offer.addresses);
            ensure!(round.held.is_zero(), CROWDED);
            let session = random();
            let answer = timeout(Duration::from_secs(8), async {
                let (mut send, mut recv) = connection.open_bi().await?;
                send.write_all(&[MAGIC.as_slice(), &session, &encode(&offer.addresses)].concat()).await?;
                send.finish()?;
                decode(&recv.read_to_end(1 + 6 * MAX_ADDRESSES).await?)
            }).await??;
            // Begin now: the peer started as it answered.
            connection.close(0u32.into(), b"");
            round.remote = Some(seen(&answer));
            // An empty answer is a refusal, which opens nothing.
            if !answer.is_empty() && uneven(&offer.addresses, &answer) { round.wide = Some(offer.addresses[0].ip()); }
            self.meet(peer, session, offer, answer).await
        }.await;
        self.settle(peer, round, &result);
        result
    }

    /// Answer a negotiation. The path it opens grants nothing by itself.
    pub(crate) async fn serve(self: &Arc<Self>, connection: Connection) -> Result<()> {
        let peer = connection.remote_id();
        let _permit = self.accepting.try_acquire()?;
        let (mut send, mut recv) = timeout(Duration::from_secs(5), connection.accept_bi()).await??;
        let offer = timeout(Duration::from_secs(5), recv.read_to_end(21 + 6 * MAX_ADDRESSES)).await??;
        ensure!(offer.len() > 20 && offer[..4] == *MAGIC, "invalid direct offer");
        let session = offer[4..20].try_into()?;
        let theirs = decode(&offer[20..])?;
        let mut round = Round::new(false, *self.network_epoch.borrow());
        round.remote = Some(seen(&theirs));
        // When both sides start at once, the smaller identity keeps its attempt.
        let admitted = {
            let mut attempts = self.attempts.lock().unwrap();
            let own = attempts.busy.contains(&peer);
            (!own || peer < self.net.key.public()) && attempts.serving.insert(peer)
        };
        let busy = admitted.then(|| Busy {direct:self,peer,inbound:true});
        let gathered = if admitted { Some(self.gather().await) } else { None };
        let mine = gathered.as_ref().and_then(|offer| offer.as_ref().ok()).map_or(&[][..], |offer| &offer.addresses);
        if let Some(first) = mine.first() {
            round.local = Some(seen(mine));
            if uneven(mine, &theirs) {
                round.held = self.crowded(peer, mine);
                if round.held.is_zero() { round.wide = Some(first.ip()); }
            }
        }
        // Without an address the peer opens nothing either.
        send.write_all(&encode(if round.held.is_zero() { mine } else { &[] })).await?;
        send.finish()?;
        let offer = match gathered {
            Some(offer) if round.held.is_zero() => offer,
            refused => {
                let result = if refused.is_some() { Err(anyhow!(CROWDED)) } else { Ok(()) };
                if result.is_err() { self.settle(peer, round, &result); }
                drop(busy);
                // Dropping the connection now could overtake the answer.
                let _ = timeout(Duration::from_secs(3), connection.closed()).await;
                return result;
            }
        };
        let result = match offer { Ok(offer) => self.meet(peer, session, offer, theirs).await, Err(error) => Err(error) };
        self.settle(peer, round, &result);
        result
    }

    /// A shorter path was found in the meantime.
    pub(crate) fn forget(&self, peer: EndpointId) {
        self.net.routes.write().unwrap().remove(&peer);
    }

    /// An ordinary authenticated connection over the established path.
    pub(crate) async fn connect(&self, peer: EndpointId, protocol: &[u8], options: ConnectOptions)
        -> Result<Connection>
    {
        let address = EndpointAddr::from_parts(peer, [TransportAddr::Custom(custom(peer))]);
        let route = self.net.route(peer).context("no direct path")?;
        let connection = timeout(Duration::from_secs(5), async {
            anyhow::Ok(self.carrier.connect_with_opts(address, protocol, options).await?.await?)
        }).await??;
        // Close as soon as the path is withdrawn, so that callers move to the
        // ordinary connection instead of waiting for an idle timeout.
        let (net, watched) = (self.net.clone(), connection.clone());
        tokio::spawn(async move {
            while watched.close_reason().is_none() {
                if net.route(peer).is_none_or(|now| !Arc::ptr_eq(&now, &route)) {
                    watched.close(1u32.into(), b"direct path lost");
                    break;
                }
                sleep(Duration::from_millis(250)).await;
            }
        });
        Ok(connection)
    }

    /// Improve a distant connection in the background, for a caller that will
    /// ask for a new connection by itself. At most one attempt per peer runs.
    #[allow(dead_code, reason = "the broker adopts connections itself")]
    pub(crate) fn prepare(self: &Arc<Self>, connection: &Connection) {
        let peer = connection.remote_id();
        if self.available(peer) || !self.wait(peer).is_zero() || carried(connection) { return; }
        let (direct, connection) = (self.clone(), connection.clone());
        tokio::spawn(async move {
            sleep(SETTLE).await;
            if connection.close_reason().is_none() && distant(&connection) && !direct.available(peer) {
                // Iroh can still find a path inside the same network.
                if direct.establish(peer).await.is_ok() && !distant(&connection) { direct.forget(peer); }
            }
        });
    }

    /// Addresses changed. Earlier failures say nothing about the new network,
    /// and paths in use are asked at once instead of being discarded. Entries
    /// in a router stay: this is also reported while its address is the same.
    #[allow(dead_code, reason = "only the desktop broker waits for network changes")]
    pub(crate) fn network_updates(&self) -> tokio::sync::watch::Receiver<u64> {
        self.network_epoch.subscribe()
    }

    pub(crate) fn network_changed(&self) {
        for route in self.net.routes.read().unwrap().values() { route.doubted.store(true, Ordering::Relaxed); }
        let mut attempts = self.attempts.lock().unwrap();
        attempts.after.clear();
        self.network_epoch.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::{TcpListener, TcpStream}};

    /// A STUN server for loopback and for the NAT laboratory.
    pub(crate) async fn stun(ip: Ipv4Addr, port: u16) -> SocketAddr {
        let socket = UdpSocket::bind((ip, port)).await.unwrap();
        let address = socket.local_addr().unwrap();
        tokio::spawn(async move {
            let mut buffer = [0u8; 1500];
            while let Ok((size, SocketAddr::V4(from))) = socket.recv_from(&mut buffer).await {
                if size != 20 { continue; }
                let mut out = vec![1, 1, 0, 12, 0x21, 0x12, 0xa4, 0x42];
                out.extend(&buffer[8..20]);
                out.extend([0, 0x20, 0, 8, 0, 1]);
                out.extend((from.port() ^ 0x2112).to_be_bytes());
                out.extend(from.ip().octets().iter().zip([0x21, 0x12, 0xa4, 0x42]).map(|(a, b)| a ^ b));
                let _ = socket.send_to(&out, from).await;
            }
        });
        address
    }

    /// Make a path fail as an unplugged cable would, without any notice.
    pub(crate) fn sever(direct: &Direct, peer: EndpointId) {
        if let Some(route) = direct.net.route(peer) { direct.net.retire(peer, &route); }
    }

    pub(crate) async fn local_discovery() -> Discovery {
        let server = stun(Ipv4Addr::LOCALHOST, 0).await;
        Discovery { resolvers: vec![], stun: vec![(server.ip().to_string(), server.port())],
            local: Some(vec![Ipv4Addr::LOCALHOST]) }
    }

    async fn node(protocols: &[&[u8]], discovery: Discovery) -> (Endpoint, Arc<Direct>) {
        let key = SecretKey::generate();
        let ordinary = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).secret_key(key.clone())
            .alpns(protocols.iter().map(|p| p.to_vec()).collect()).bind().await.unwrap();
        let direct = Direct::bind(ordinary.clone(), key, vec![b"echo".to_vec()], Default::default(), discovery).await.unwrap();
        (ordinary, direct)
    }

    async fn echo(connection: Connection) {
        while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            tokio::spawn(async move { let _ = tokio::io::copy(&mut recv, &mut send).await; let _ = send.finish(); });
        }
    }

    async fn verify(connection: &Connection, size: usize) {
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        let data: Vec<u8> = (0..size).map(|i| (i * 31 >> 3) as u8).collect();
        let sent = data.clone();
        let writer = tokio::spawn(async move { send.write_all(&sent).await.unwrap(); send.finish().unwrap(); });
        assert!(recv.read_to_end(size).await.unwrap() == data);
        writer.await.unwrap();
    }

    #[tokio::test]
    async fn a_negotiated_path_carries_the_same_identity_and_is_withdrawn_when_lost() {
        let discovery = local_discovery().await;
        let (one, left) = node(&[], discovery.clone()).await;
        let (two, right) = node(&[ALPN], discovery).await;
        let peer = two.id();
        let served = right.clone();
        tokio::spawn(async move {
            while let Some(incoming) = two.accept().await {
                if let Ok(connection) = incoming.await { let _ = served.serve(connection).await; }
            }
        });
        let carrier = right.carrier().clone();
        tokio::spawn(async move {
            while let Some(incoming) = carrier.accept().await {
                if let Ok(connection) = incoming.await { tokio::spawn(echo(connection)); }
            }
        });
        // An ordinary connection first, as a broker would already have.
        let known = right.ordinary.addr();
        let _ordinary = one.connect(known, ALPN).await.unwrap();
        assert!(left.connect(peer, b"echo", Default::default()).await.is_err());
        left.establish(peer).await.unwrap();
        let connection = left.connect(peer, b"echo", Default::default()).await.unwrap();
        assert_eq!(connection.remote_id(), peer);
        assert!(connection.paths().iter().all(|p| matches!(p.remote_addr(), TransportAddr::Custom(_))));
        verify(&connection, 3 << 20).await;
        // The other side disappears without a word.
        sever(&right, one.id());
        let begun = Instant::now();
        let (mut send, _recv) = connection.open_bi().await.unwrap();
        send.write_all(b"typed into a dead path").await.unwrap();
        timeout(Duration::from_secs(6), connection.closed()).await.expect("a silent path must be withdrawn");
        eprintln!("withdrawn after {:?}", begun.elapsed());
        assert!(!left.available(peer));
        assert!(left.wait(peer).is_zero());
    }

    #[tokio::test]
    async fn older_nodes_are_not_asked_again_soon() {
        let discovery = local_discovery().await;
        let (one, left) = node(&[], discovery.clone()).await;
        let (two, _) = node(&[b"other"], discovery).await;
        tokio::spawn({ let two = two.clone(); async move {
            while let Some(incoming) = two.accept().await { let _ = incoming.await; }
        }});
        let _known = one.connect(two.addr(), b"other").await.unwrap();
        assert!(left.establish(two.id()).await.is_err());
        assert!(left.wait(two.id()) > Duration::from_secs(3000), "{:?}", left.wait(two.id()));
        assert!(!left.available(two.id()));

        let mut updates = left.network_updates();
        let mut prior = Round::new(true, *updates.borrow());
        prior.unsupported = true;
        left.network_changed();
        timeout(Duration::from_secs(1), updates.changed()).await.unwrap().unwrap();
        left.settle(two.id(), prior, &Err(anyhow!("late refusal")));
        assert!(left.wait(two.id()).is_zero());
    }

    #[tokio::test]
    async fn ending_outbound_does_not_release_an_inbound_negotiation() {
        let (_, direct) = node(&[], local_discovery().await).await;
        let peer = SecretKey::generate().public();
        {
            let mut attempts = direct.attempts.lock().unwrap();
            attempts.busy.insert(peer);
            attempts.serving.insert(peer);
        }
        let inbound = Busy {direct:&direct, peer, inbound:true};
        drop(Busy {direct:&direct, peer, inbound:false});
        assert_eq!(direct.establish(peer).await.unwrap_err().to_string(), "already negotiating");
        drop(inbound);
        let attempts = direct.attempts.lock().unwrap();
        assert!(attempts.busy.is_empty() && attempts.serving.is_empty());
    }

    #[test]
    fn probes_are_bound_to_session_kind_and_both_identities() {
        let (a, b, c) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        let meeting = |key: &SecretKey, peer: EndpointId, session| Meeting {
            net: Arc::new(Net { key: key.clone(), local: n0_watcher::Watchable::new(vec![]),
                routes: Default::default(), inbound: Default::default() }),
            peer, session, trusted: Default::default(), used: Default::default(), heard: AtomicBool::new(false), started: Instant::now() };
        let probe = meeting(&a, b.public(), [7; 16]).probe(PING, &[1; 8]);
        assert_eq!(meeting(&b, a.public(), [7; 16]).parse(&probe), Some((PING, [1; 8])));
        assert_eq!(meeting(&b, a.public(), [8; 16]).parse(&probe), None);
        assert_eq!(meeting(&b, c.public(), [7; 16]).parse(&probe), None);
        assert_eq!(meeting(&c, a.public(), [7; 16]).parse(&probe), None);
        for at in 0..probe.len() {
            let mut changed = probe.clone();
            changed[at] ^= 1;
            assert_eq!(meeting(&b, a.public(), [7; 16]).parse(&changed), None, "{at}");
        }
    }

    #[test]
    fn answers_and_offered_addresses_are_bounded() {
        let id = [9, 9];
        let mut answer = dns_query(id, "stun.example.org");
        answer[2..4].copy_from_slice(&[0x81, 0x80]);
        answer[7] = 2;
        answer.extend([0xc0, 12, 0, 5, 0, 1, 0, 0, 0, 1, 0, 2, 0xc0, 12]);
        answer.extend([0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 1, 0, 4, 192, 0, 2, 7]);
        assert_eq!(dns_answers(&answer), Some(vec![Ipv4Addr::new(192, 0, 2, 7)]));
        for end in 0..answer.len() { let _ = dns_answers(&answer[..end]); }
        assert!(stun_answer(&[1, 1, 0, 8, 0x21, 0x12, 0xa4, 0x42, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x20, 0, 9]).is_none());
        let list = vec![SocketAddr::from(([192, 0, 2, 1], 4000)); 9];
        assert_eq!(decode(&encode(&list)).unwrap().len(), MAX_ADDRESSES);
        assert!(decode(&[9]).is_err() && decode(&[1, 0]).is_err() && decode(&[]).is_err());
        for blocked in ["10.0.0.1:4000", "127.0.0.1:4000", "192.168.1.1:4000", "198.18.0.9:4000",
            "100.64.0.1:4000", "224.0.0.1:4000", "255.255.255.255:4000", "0.0.0.0:4000", "192.0.2.1:53"] {
            assert!(!usable(blocked.parse().unwrap(), false), "{blocked}");
        }
        assert!(usable("192.0.2.1:4000".parse().unwrap(), false));
    }

    #[test]
    fn only_a_port_per_destination_is_answered_with_many_ports() {
        let at = |list: &[&str]| list.iter().map(|a| a.parse().unwrap()).collect::<Vec<SocketAddr>>();
        // A line with several public addresses is not such a router.
        assert_eq!(shifting(&at(&["192.0.2.1:4000", "192.0.2.2:4100"])), None);
        let carrier = at(&["192.0.2.1:4000", "192.0.2.1:4007"]);
        let ports = spread(&carrier, shifting(&carrier).unwrap());
        assert_eq!(ports.iter().collect::<HashSet<_>>().len(), SPREAD);
        assert!(ports.iter().all(|a| a.port() >= 1024 && a.ip() == carrier[0].ip()));
        assert!((4007..4100).all(|port| ports.contains(&(carrier[0].ip(), port).into())));
        assert_eq!(spread(&at(&["192.0.2.1:65535", "192.0.2.1:1024"]), carrier[0].ip()).len(), SPREAD);
    }

    // The peer sees only the list, so one router must look the same from there.
    #[test]
    fn two_interfaces_behind_one_router_do_not_look_like_a_port_per_destination() {
        let at = |list: &[&str]| list.iter().map(|a| a.parse().unwrap()).collect::<Vec<SocketAddr>>();
        let on = |own: &str, found: &[&str]| (own.parse::<SocketAddr>().unwrap(), at(found));
        let other = at(&["198.51.100.9:7000"]);
        let agreed = |interfaces: &[(SocketAddr, Vec<SocketAddr>)]| {
            let (addresses, from) = announce(interfaces);
            let received = decode(&encode(&addresses)).unwrap();
            assert_eq!(received, addresses);
            assert_eq!(from.is_some(), shifting(&received).is_some());
            assert_eq!(uneven(&addresses, &other), uneven(&other, &received));
            (addresses, from)
        };
        let wired = on("10.0.0.2:5000", &["192.0.2.1:4000"]);
        let wireless = on("10.0.0.3:5001", &["192.0.2.1:4100"]);
        assert_eq!(agreed(&[wired.clone(), wireless.clone()]),
            (at(&["192.0.2.1:4000", "10.0.0.2:5000", "10.0.0.3:5001"]), None));
        // Another line keeps its address, and so does a second one of a line.
        let phone = on("172.16.0.4:5002", &["192.0.2.7:4200", "192.0.2.8:4200"]);
        assert_eq!(agreed(&[wired.clone(), wireless, phone]).0[..3],
            at(&["192.0.2.1:4000", "192.0.2.7:4200", "192.0.2.8:4200"]));
        // One socket with several ports still does, wherever it is listed.
        let carrier = on("10.0.0.4:5003", &["192.0.2.1:4300", "192.0.2.1:4307"]);
        for interfaces in [[wired.clone(), carrier.clone()], [carrier.clone(), wired.clone()]] {
            assert_eq!(agreed(&interfaces).1, Some(Ipv4Addr::new(10, 0, 0, 4)));
        }
        // The same holds for a list that had to be shortened.
        let many: Vec<_> = (0..7).map(|i| format!("192.0.2.{}:4000", 20 + i)).collect();
        let mut long = on("10.0.0.5:5004", &many.iter().map(String::as_str).collect::<Vec<_>>());
        for port in [4400, 4407] { long.1.push(([192, 0, 2, 40], port).into()); }
        assert_eq!(agreed(&[long]).0.len(), MAX_ADDRESSES);
    }

    /// Asks a member for a path as its peer would, but never probes.
    async fn ask(from: &Endpoint, to: EndpointAddr, list: &[SocketAddr]) -> Vec<SocketAddr> {
        let connection = from.connect(to, ALPN).await.unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(&[MAGIC.as_slice(), &[5; 16], &encode(list)].concat()).await.unwrap();
        send.finish().unwrap();
        decode(&recv.read_to_end(1 + 6 * MAX_ADDRESSES).await.unwrap()).unwrap()
    }

    // The two sides once took turns: only the one that had begun would pause.
    #[tokio::test]
    async fn both_roles_wait_before_many_ports_are_opened_again() {
        async fn scenario(begins: bool) {
            let discovery = local_discovery().await;
            let (one, member) = node(&[ALPN], discovery.clone()).await;
            let (two, _) = node(&[ALPN], discovery).await;
            let peer = two.id();
            let moving: Vec<SocketAddr> = [4000, 4007].map(|port| ([127, 0, 0, 77], port).into()).to_vec();
            tokio::spawn({ let (one, member) = (one.clone(), member.clone()); async move {
                while let Some(incoming) = one.accept().await {
                    let member = member.clone();
                    tokio::spawn(async move { let _ = member.serve(incoming.await?).await; anyhow::Ok(()) });
                }
            }});
            let asked = Arc::new(AtomicU64::new(0));
            let answer = |connection: Connection, asked: Arc<AtomicU64>, list: Vec<u8>| async move {
                let (mut send, mut recv) = connection.accept_bi().await?;
                recv.read_to_end(21 + 6 * MAX_ADDRESSES).await?;
                asked.fetch_add(1, Ordering::SeqCst);
                send.write_all(&list).await?;
                send.finish()?;
                connection.closed().await;
                anyhow::Ok(())
            };
            tokio::spawn({ let (two, asked, list) = (two.clone(), asked.clone(), encode(&moving)); async move {
                while let Some(incoming) = two.accept().await {
                    if let Ok(connection) = incoming.await { tokio::spawn(answer(connection, asked.clone(), list.clone())); }
                }
            }});
            let _known = one.connect(two.addr(), ALPN).await.unwrap();
            if begins {
                assert!(member.establish(peer).await.is_err());
            } else {
                assert_eq!(ask(&two, one.addr(), &moving).await.len(), 1);
                while member.wait(peer).is_zero() { sleep(Duration::from_millis(100)).await; }
            }
            let sent = asked.load(Ordering::SeqCst);
            assert_eq!(sent, u64::from(begins));
            assert!(member.wait(peer) > RELEASE, "{:?}", member.wait(peer));
            assert!(member.establish(peer).await.is_err());
            assert!(ask(&two, one.addr(), &moving).await.is_empty(), "many ports for a peer that asks again");
            assert!(member.wait(peer) > RELEASE, "turning a peer away must not shorten the pause");
            // An address change that leaves the router as it was ends the
            // pause, but does not empty the router.
            member.network_changed();
            assert!(member.wait(peer).is_zero());
            assert!(member.establish(peer).await.unwrap_err().to_string().contains(CROWDED));
            assert_eq!(asked.load(Ordering::SeqCst), sent, "the peer must not be made to open its ports");
            assert!(member.wait(peer) > Duration::from_secs(60));
            assert_eq!(member.attempts.lock().unwrap().after[&peer].failures, 0);
            // A peer that has moved to an ordinary router is served at once.
            let fixed = [([127, 0, 0, 77], 4000).into()];
            assert_eq!(ask(&two, one.addr(), &fixed).await.len(), 1);
        }
        timeout(Duration::from_secs(60), async { tokio::join!(scenario(true), scenario(false)) }).await.unwrap();
    }

    #[test]
    fn local_addresses_are_tried_only_behind_the_same_public_address() {
        let at = |list: &[&str]| list.iter().map(|a| a.parse().unwrap()).collect::<Vec<SocketAddr>>();
        let theirs = at(&["192.0.2.1:4000", "192.168.1.9:4000", "192.168.1.9:53", "127.0.0.1:4000"]);
        assert_eq!(reachable(&theirs, &at(&["192.0.2.9:5000", "192.168.1.9:5000"]), false), theirs[..1]);
        assert_eq!(reachable(&theirs, &at(&["192.0.2.1:5000"]), false), theirs[..2]);
    }

    /// Run by tests/nat_lab.sh in separate network namespaces, with a real
    /// Linux NAT in front of each side. It never leaves the machine.
    #[tokio::test]
    #[ignore = "needs the namespaces of tests/nat_lab.sh"]
    async fn nat_laboratory() {
        let role = std::env::var("WEVIAR_LAB").unwrap();
        let hub: Ipv4Addr = std::env::var("WEVIAR_LAB_HUB").unwrap().parse().unwrap();
        if role == "hub" {
            stun(hub, 3478).await;
            stun(hub, 3479).await;
            let listener = TcpListener::bind((hub, 4000)).await.unwrap();
            let (mut a, _) = listener.accept().await.unwrap();
            let (mut b, _) = listener.accept().await.unwrap();
            for forward in [true, false] {
                let (from, to) = if forward { (&mut a, &mut b) } else { (&mut b, &mut a) };
                let size = from.read_u16().await.unwrap();
                let mut data = vec![0; size as usize];
                from.read_exact(&mut data).await.unwrap();
                // One side learns the other's address well before it does.
                sleep(Duration::from_millis(400)).await;
                to.write_u16(size).await.unwrap();
                to.write_all(&data).await.unwrap();
            }
            sleep(Duration::from_secs(12)).await;
            return;
        }
        let discovery = Discovery { resolvers: vec![], stun: vec![(hub.to_string(), 3478), (hub.to_string(), 3479)],
            local: Some(vec![std::env::var("WEVIAR_LAB_IP").unwrap().parse().unwrap()]) };
        let (_, direct) = node(&[], discovery).await;
        let offer = direct.gather().await.unwrap();
        let carrier = std::env::var("WEVIAR_LAB_CARRIER").unwrap();
        assert!(matches!(role.as_str(), "a" | "b"));
        assert!(matches!(carrier.as_str(), "none" | "a" | "b"));
        println!("port per destination: {}", offer.shifting.is_some());
        assert_eq!(offer.shifting.is_some(), role == carrier,
            "unexpected port mapping for role {role}, carrier {carrier}");
        let mut link = TcpStream::connect((hub, 4000)).await.unwrap();
        let message = [direct.net.key.public().as_bytes().as_slice(), &encode(&offer.addresses)].concat();
        link.write_u16(message.len() as u16).await.unwrap();
        link.write_all(&message).await.unwrap();
        let mut theirs = vec![0; link.read_u16().await.unwrap() as usize];
        link.read_exact(&mut theirs).await.unwrap();
        let peer = EndpointId::from_bytes(theirs[..32].try_into().unwrap()).unwrap();
        let begun = Instant::now();
        direct.meet(peer, [3; 16], offer, decode(&theirs[32..]).unwrap()).await.unwrap();
        println!("path after {:?}", begun.elapsed());
        if role == "a" {
            let connection = direct.connect(peer, b"echo", Default::default()).await.unwrap();
            let begun = Instant::now();
            verify(&connection, 8 << 20).await;
            println!("8 MiB echoed in {:?}, rtt {:?}", begun.elapsed(),
                connection.paths().iter().next().unwrap().rtt());
            connection.close(0u32.into(), b"done");
            direct.carrier().close().await;
        } else {
            echo(direct.carrier().accept().await.unwrap().await.unwrap()).await;
        }
    }
}
