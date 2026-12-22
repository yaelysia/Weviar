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
use anyhow::{bail, ensure, Context as _, Result};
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
const GATHER: Duration = Duration::from_millis(1200);
const KEEP: Duration = Duration::from_secs(15);
const SILENT: Duration = Duration::from_millis(1500);
const UNUSED: Duration = Duration::from_secs(120);
const MISSES: u32 = 4;
/// Leave Iroh time to find a local path of its own before opening ours.
pub(crate) const SETTLE: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 1500 });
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

/// Peers choose these addresses. Only ordinary Internet hosts are probed.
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
        let mut buffer = vec![0u8; 65536];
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
        sockets: &[Arc<UdpSocket>],
        mut targets: Vec<SocketAddr>,
        events: &mut mpsc::Receiver<Event>,
    ) -> Result<Arc<Route>> {
        for socket in sockets { let _ = socket.set_ttl(OPEN_TTL); }
        while self.started.elapsed() < OPEN && !self.heard.load(Ordering::Relaxed) {
            for (socket, to) in pairs(sockets, &targets) { let _ = socket.send_to(&[0], to).await; }
            sleep(Duration::from_millis(100)).await;
        }
        for socket in sockets { let _ = socket.set_ttl(TTL); }
        let begun = Instant::now();
        let mut waiting: HashMap<[u8; 8], (usize, SocketAddr)> = HashMap::new();
        while begun.elapsed() < PUNCH {
            for (index, socket) in sockets.iter().enumerate() {
                for to in &targets {
                    let nonce = random();
                    waiting.insert(nonce, (index, *to));
                    let _ = socket.send_to(&self.probe(PING, &nonce), to).await;
                }
            }
            let pause = Duration::from_millis(if begun.elapsed() < Duration::from_secs(1) { 60 } else { 250 });
            let deadline = tokio::time::Instant::now() + pause;
            while let Ok(Some(event)) = tokio::time::timeout_at(deadline, events.recv()).await {
                if event.kind == PONG && waiting.get(&event.nonce) == Some(&(event.socket, event.from)) {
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
    async fn hold(self: Arc<Self>, route: Arc<Route>, mut events: mpsc::Receiver<Event>, mut readers: JoinSet<()>) {
        let (mut missed, mut checked, mut rtt) = (0, Instant::now(), Duration::from_millis(100));
        while missed < MISSES {
            sleep(Duration::from_millis(250)).await;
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
        readers.shutdown().await;
    }
}

fn pairs<'a>(sockets: &'a [Arc<UdpSocket>], targets: &'a [SocketAddr])
    -> impl Iterator<Item = (&'a Arc<UdpSocket>, SocketAddr)> {
    sockets.iter().flat_map(move |socket| targets.iter().map(move |to| (socket, *to)))
}

fn open_socket(ip: Ipv4Addr) -> io::Result<Arc<UdpSocket>> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    // The default on Windows holds only a few milliseconds of a fast transfer.
    let _ = socket.set_recv_buffer_size(4 << 20);
    let _ = socket.set_send_buffer_size(2 << 20);
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((ip, 0)).into())?;
    Ok(Arc::new(UdpSocket::from_std(socket.into())?))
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
async fn mappings(socket: &UdpSocket, discovery: &Discovery) -> Vec<SocketAddr> {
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
    let begun = tokio::time::Instant::now();
    for round in 0..4u32 {
        for (query, index) in &names {
            if !unresolved.contains(index) { continue; }
            for to in &discovery.resolvers {
                let _ = socket.send_to(&dns_query(*query, &discovery.stun[*index].0), to).await;
            }
        }
        for (index, to) in &servers {
            if !answered.contains(index) { let _ = socket.send_to(&request, to).await; }
        }
        let deadline = begun + GATHER * (round + 1) / 4;
        while answered.len() < discovery.stun.len() {
            let Ok(received) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buffer)).await else { break };
            let Ok((size, from)) = received else { sleep(Duration::from_millis(2)).await; continue };
            let data = &buffer[..size];
            if let Some((_, address)) = stun_answer(data).filter(|(got, _)| *got == id) {
                let Some((index, _)) = servers.iter().find(|(_, to)| *to == from) else { continue };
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

#[derive(Default)]
struct Attempts {
    busy: HashSet<EndpointId>,
    /// No earlier than this, after that many consecutive failures.
    after: HashMap<EndpointId, (Instant, u32)>,
}

pub(crate) struct Direct {
    ordinary: Endpoint,
    carrier: Endpoint,
    net: Arc<Net>,
    discovery: Discovery,
    attempts: Mutex<Attempts>,
    accepting: Semaphore,
}

struct Busy<'a>(&'a Direct, EndpointId);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.attempts.lock().unwrap().busy.remove(&self.1);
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
        Ok(Arc::new(Self { ordinary, carrier, net, discovery, attempts: Default::default(),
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
            .map_or(Duration::ZERO, |(at, _)| at.saturating_duration_since(Instant::now()))
    }

    fn loopback(&self) -> bool { self.discovery.local.is_some() }

    async fn gather(&self) -> Result<(Vec<Arc<UdpSocket>>, Vec<SocketAddr>)> {
        let mut local = self.discovery.local.clone().unwrap_or_else(|| {
            self.ordinary.addr().ip_addrs().filter_map(|a| match a.ip() { IpAddr::V4(ip) => Some(ip), _ => None })
                // A proxy TUN would send from its own socket and drop the TTL.
                .filter(|ip| !ip.is_loopback() && !ip.is_link_local() && !matches!(ip.octets(), [198, 18..=19, ..]))
                .collect()
        });
        local.sort();
        local.dedup();
        // Addresses learned from outside cannot be bound and are skipped here.
        let open: Vec<_> = local.into_iter().filter_map(|ip| open_socket(ip).ok()).take(8).collect();
        let results = futures_join(open.iter().map(|socket| mappings(socket, &self.discovery)).collect()).await;
        let (mut sockets, mut addresses) = (Vec::new(), Vec::new());
        for (socket, found) in open.into_iter().zip(results) {
            if found.is_empty() || sockets.len() >= MAX_INTERFACES { continue; }
            sockets.push(socket);
            for address in found { if !addresses.contains(&address) { addresses.push(address); } }
        }
        addresses.truncate(MAX_ADDRESSES);
        ensure!(!sockets.is_empty(), "no interface has a public address");
        Ok((sockets, addresses))
    }

    async fn meet(self: &Arc<Self>, peer: EndpointId, session: [u8; 16], sockets: Vec<Arc<UdpSocket>>,
        targets: Vec<SocketAddr>) -> Result<()>
    {
        let targets: Vec<_> = targets.into_iter().filter(|a| usable(*a, self.loopback())).collect();
        ensure!(!targets.is_empty(), "the peer has no usable address");
        let meeting = Arc::new(Meeting { net: self.net.clone(), peer, session, trusted: Default::default(),
            heard: AtomicBool::new(false), started: Instant::now() });
        let (sender, mut events) = mpsc::channel(256);
        let mut readers = JoinSet::new();
        for (index, socket) in sockets.iter().enumerate() {
            readers.spawn(meeting.clone().read(index, socket.clone(), sender.clone()));
        }
        let route = meeting.punch(&sockets, targets, &mut events).await?;
        tokio::spawn(meeting.hold(route, events, readers));
        Ok(())
    }

    /// Open a path to a peer reachable through the ordinary endpoint.
    pub(crate) async fn establish(self: &Arc<Self>, peer: EndpointId) -> Result<()> {
        ensure!(self.wait(peer).is_zero(), "a recent attempt failed");
        ensure!(self.attempts.lock().unwrap().busy.insert(peer), "already negotiating");
        let _busy = Busy(self, peer);
        let mut unsupported = false;
        let result = async {
            let (sockets, mine) = self.gather().await?;
            let connection = match timeout(Duration::from_secs(10), self.ordinary.connect(peer, ALPN)).await? {
                Ok(connection) => connection,
                Err(error) => {
                    // Older nodes refuse the protocol during the handshake.
                    unsupported = refused(&error);
                    return Err(error.into());
                }
            };
            let session = random();
            let theirs = timeout(Duration::from_secs(8), async {
                let (mut send, mut recv) = connection.open_bi().await?;
                send.write_all(&[MAGIC.as_slice(), &session, &encode(&mine)].concat()).await?;
                send.finish()?;
                decode(&recv.read_to_end(1 + 6 * MAX_ADDRESSES).await?)
            }).await??;
            // Begin now: the peer started as it answered.
            connection.close(0u32.into(), b"");
            self.meet(peer, session, sockets, theirs).await
        }.await;
        let mut attempts = self.attempts.lock().unwrap();
        if result.is_ok() { attempts.after.remove(&peer); } else {
            let failures = attempts.after.get(&peer).map_or(0, |(_, count)| *count) + 1;
            // Leave routers time to forget the attempted pair of ports.
            let pause = if unsupported { 3600 } else { (45u64 << failures.min(6)).min(1800) };
            if attempts.after.len() >= 256 { attempts.after.retain(|_, (at, _)| *at > Instant::now()); }
            attempts.after.insert(peer, (Instant::now() + Duration::from_secs(pause), failures));
        }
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
        // When both sides start at once, the smaller identity keeps its attempt.
        let admitted = {
            let mut attempts = self.attempts.lock().unwrap();
            let own = attempts.busy.contains(&peer);
            if !own { attempts.busy.insert(peer); }
            !own || peer < self.net.key.public()
        };
        let _busy = admitted.then(|| Busy(self, peer));
        let gathered = if admitted { self.gather().await.ok() } else { None };
        let mine = gathered.as_ref().map_or(&[][..], |(_, addresses)| addresses);
        send.write_all(&encode(mine)).await?;
        send.finish()?;
        let Some((sockets, _)) = gathered else { return Ok(()) };
        self.meet(peer, session, sockets, theirs).await?;
        self.attempts.lock().unwrap().after.remove(&peer);
        Ok(())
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
                drop(connection);
                let _ = direct.establish(peer).await;
            }
        });
    }

    /// Addresses changed. Earlier failures say nothing about the new network,
    /// and paths in use are asked at once instead of being discarded.
    pub(crate) fn network_changed(&self) {
        for route in self.net.routes.read().unwrap().values() { route.doubted.store(true, Ordering::Relaxed); }
        self.attempts.lock().unwrap().after.clear();
    }
}

/// Run a few futures together without another dependency.
async fn futures_join<F: std::future::Future>(futures: Vec<F>) -> Vec<F::Output> {
    let mut running: Vec<_> = futures.into_iter().map(Box::pin).collect();
    let mut done: Vec<Option<F::Output>> = running.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        for (future, slot) in running.iter_mut().zip(&mut done) {
            if slot.is_none() {
                if let Poll::Ready(value) = future.as_mut().poll(cx) { *slot = Some(value); }
            }
        }
        if done.iter().all(Option::is_some) { Poll::Ready(()) } else { Poll::Pending }
    }).await;
    done.into_iter().flatten().collect()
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
    }

    #[test]
    fn probes_are_bound_to_session_kind_and_both_identities() {
        let (a, b, c) = (SecretKey::generate(), SecretKey::generate(), SecretKey::generate());
        let meeting = |key: &SecretKey, peer: EndpointId, session| Meeting {
            net: Arc::new(Net { key: key.clone(), local: n0_watcher::Watchable::new(vec![]),
                routes: Default::default(), inbound: Default::default() }),
            peer, session, trusted: Default::default(), heard: AtomicBool::new(false), started: Instant::now() };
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

    /// Run by tests/nat_lab.sh in separate network namespaces, with a real
    /// Linux NAT in front of each side. It never leaves the machine.
    #[tokio::test]
    #[ignore = "needs the namespaces of tests/nat_lab.sh"]
    async fn nat_laboratory() {
        let role = std::env::var("WEVIAR_LAB").unwrap();
        let hub: Ipv4Addr = std::env::var("WEVIAR_LAB_HUB").unwrap().parse().unwrap();
        if role == "hub" {
            stun(hub, 3478).await;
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
        let discovery = Discovery { resolvers: vec![], stun: vec![(hub.to_string(), 3478)],
            local: Some(vec![std::env::var("WEVIAR_LAB_IP").unwrap().parse().unwrap()]) };
        let (_, direct) = node(&[], discovery).await;
        let (sockets, mine) = direct.gather().await.unwrap();
        let mut link = TcpStream::connect((hub, 4000)).await.unwrap();
        let message = [direct.net.key.public().as_bytes().as_slice(), &encode(&mine)].concat();
        link.write_u16(message.len() as u16).await.unwrap();
        link.write_all(&message).await.unwrap();
        let mut theirs = vec![0; link.read_u16().await.unwrap() as usize];
        link.read_exact(&mut theirs).await.unwrap();
        let peer = EndpointId::from_bytes(theirs[..32].try_into().unwrap()).unwrap();
        let begun = Instant::now();
        direct.meet(peer, [3; 16], sockets, decode(&theirs[32..]).unwrap()).await.unwrap();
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
