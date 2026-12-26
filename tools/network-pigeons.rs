//! Weviar's resident Pigeons-compatible transport. Built inside the pinned
//! Pigeons v0.2.4 package so the upstream Iroh dependency graph stays locked.
//! Every stream is still an independent byte tunnel to the existing Weviar
//! gateway. Neither QUIC identity nor connection reuse grants member access.
use anyhow::{bail, ensure, Context, Result};
use iroh::{Watcher, Endpoint, EndpointAddr, EndpointId, RelayMap, SecretKey, TransportAddr,
    endpoint::{presets, Connection, PortmapperConfig, ReadError, RecvStream, RelayMode, SendStream},
    protocol::{AcceptError, ProtocolHandler, Router}};
use std::{collections::{BTreeSet, HashMap}, io::{self, Write}, net::{Ipv4Addr, SocketAddr}, path::{Path, PathBuf},
    pin::Pin, sync::{Arc, Mutex as SyncMutex, Weak, atomic::{AtomicBool, AtomicUsize, Ordering}}, task::{Context as TaskContext, Poll},
    time::{Duration, Instant}};
use tokio::{io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream}, sync::{Mutex, Semaphore}};
use tokio_stream::StreamExt as LanStreamExt;

#[path = "../weviar_lan_hints.rs"]
mod lan_hints;
#[path = "../weviar_direct.rs"]
mod direct;
#[path = "../weviar_session.rs"]
mod session;
use direct::{carried, distant, SETTLE};

const LEGACY: &[u8] = b"/pigeons/0";
// Only mutually negotiated v3 peers retain a session across connections.
const SESSION: &[u8] = b"/weviar/pigeons/3";
const READY: &[u8] = b"/weviar/pigeons/2";
const MULTI: &[u8] = b"/weviar/pigeons/1";
const MAGIC: &[u8; 4] = b"WVN1";
// Isolated egress requests: forced HTTP(S) proxy, forced public relay, and
// forced direct. They never share the ordinary pool or its endpoint identity.
const PROXY_MAGIC: &[u8; 4] = b"WVP1";
const RELAY_MAGIC: &[u8; 4] = b"WVR1";
const DIRECT_MAGIC: &[u8; 4] = b"WVD1";
const MAX_PROXY_URL: usize = 512;
const PROXY_READ: Duration = Duration::from_secs(2);
const MAX_ROUTE_POOLS: usize = 8;
/// Set in the deadline by a caller that also wants to know whether the stream
/// runs on our own direct path. An older broker takes it for a long deadline.
const ASKS_PATH: u32 = 1 << 31;
const FORCE_CLASS_SHIFT: u32 = 29;
const FORCE_CLASS_MASK: u32 = 3 << FORCE_CLASS_SHIFT;
const MAX_PEERS: usize = 128;
const MAX_STREAMS: usize = 96;
const DIAL_TIMEOUT: Duration = Duration::from_secs(23);
const DIRECT_WAIT: Duration = Duration::from_secs(2);
const SEEK_AGAIN: Duration = Duration::from_secs(30);
const LEGACY_HINT: Duration = Duration::from_secs(60);
// v1 receivers (native phones) cannot acknowledge a new stream, and close a
// connection after 30 idle seconds. While somebody is actually using such a
// peer, check it well within both limits so the next operation need not dial.
const TRUST: Duration = Duration::from_secs(20);
const BEAT: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 10_000 });
const CHECK_WAIT: Duration = Duration::from_millis(if cfg!(test) { 500 } else { 5_000 });
const WARM_CONTROL: Duration = Duration::from_secs(180);
// The node samples a phone every 40 s with its screen on and every 80 s with
// it off. Only the former counts as use, so an unused phone may still sleep.
const WARM_REPEAT: Duration = Duration::from_secs(50);
// Same relay map as Pigeons v0.2.4, not a new paid relay service.
const RELAYS: [&str; 4] = [
    "https://ee92s2vncvnx9k0vd.euc1.relay.iroh-svc.com/",
    "https://ee92s2vncvnx9k0vd.use1.relay.iroh-svc.com/",
    "https://ee92s2vncvnx9k0vd.usw1.relay.iroh-svc.com/",
    "https://ee92s2vncvnx9k0vd.aps1.relay.iroh-svc.com/",
];

#[derive(Default)]
struct Peer {
    connection: Option<Connection>,
    health: Health,
    legacy_until: Option<Instant>,
}
// Observations are connection-local and never confer membership. Sampling
// at stream boundaries keeps idle nodes free of timer-driven probe traffic.
#[derive(Default)]
struct Health {
    confirmed: Option<Instant>,
    route: u8,
    rtt: Duration,
    jitter: Duration,
    lost: u64,
}

impl Health {
    fn observed(&mut self, connection:&Connection) {
        let rtt = connection.paths().iter().find(|p| p.is_selected()).map(|p| p.rtt()).unwrap_or_default();
        if !self.rtt.is_zero() { self.jitter = (self.jitter * 3 + self.rtt.abs_diff(rtt)) / 4; }
        self.rtt = rtt;
        self.route = route(connection);
        self.lost = connection.stats().lost_packets;
        self.confirmed = Some(Instant::now());
    }

    /// Older receivers have no readiness frame, so a successful local open_bi
    /// says nothing about the peer. Loss or a new route on such a connection
    /// asks for one check; neither is a reason to discard a working path.
    fn trusted(&self, connection:&Connection) -> bool {
        matches!(connection.alpn(), READY | SESSION)
            || (self.confirmed.is_some_and(|at| at.elapsed() <= TRUST)
                && self.route == route(connection) && connection.stats().lost_packets <= self.lost)
    }

    fn reuse_budget(&self) -> Duration {
        (self.rtt.saturating_mul(5) + self.jitter.saturating_mul(4))
            .clamp(Duration::from_secs(1),Duration::from_secs(4))
    }
}

/// Every receiver refuses a stream that ends before its header, without
/// reaching an application. Any answer proves the path and its accept loop.
async fn answers(connection: &Connection, wait: Duration) -> bool {
    let check = async {
        let (mut send, mut recv) = connection.open_bi().await.ok()?;
        send.finish().ok()?;
        matches!(recv.read(&mut [0]).await, Ok(_) | Err(ReadError::Reset(_))).then_some(())
    };
    matches!(tokio::time::timeout(wait, check).await, Ok(Some(())))
}

#[derive(Default)]
struct Slot {
    peer: Mutex<Peer>,
    repairing: Mutex<Option<session::PathProof>>,
    failed_dials: AtomicUsize,
    demand: SyncMutex<Demand>,
    improving: AtomicBool,
    sought: SyncMutex<Option<Instant>>,
}

impl Slot {
    async fn adopt(&self, direct: &Connection) {
        let mut peer = self.peer.lock().await;
        peer.health = Health::default();
        peer.health.observed(direct);
        peer.connection = Some(direct.clone());
    }

    /// Keep a newer connection that a caller has dialled in the meantime.
    async fn fall_back(&self, lost: &Connection, ordinary: Connection) {
        let mut peer = self.peer.lock().await;
        if peer.connection.as_ref().is_some_and(|c| c.stable_id() != lost.stable_id() && c.close_reason().is_none()) { return; }
        peer.health = Health::default();
        peer.connection = Some(ordinary).filter(|c| c.close_reason().is_none());
    }
}

/// Recent local use of a peer. Expired demand ends its only keeper task.
#[derive(Default)]
struct Demand {
    last: Option<Instant>,
    until: Option<Instant>,
    kept: bool,
}

impl Demand {
    /// Returns whether the caller must start a keeper.
    fn note(&mut self, class: u8, now: Instant) -> bool {
        let repeated = self.last.replace(now).is_some_and(|at| now.duration_since(at) <= WARM_REPEAT);
        let until = match class {
            1 => now + WARM_CONTROL,
            _ if repeated => now + WARM_REPEAT,
            _ => return false,
        };
        self.until = self.until.max(Some(until));
        !std::mem::replace(&mut self.kept, true)
    }

    fn active(&mut self) -> bool {
        self.kept = self.until.is_some_and(|at| at > Instant::now());
        self.kept
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RouteKind { Proxy, Relay, Direct }

impl RouteKind {
    fn label(self) -> u8 {
        match self {
            Self::Proxy => b'P',
            Self::Relay => b'R',
            Self::Direct => b'D',
        }
    }

    /// The transport path a request on this route is allowed to use.
    fn selected(self) -> u8 {
        match self {
            Self::Proxy | Self::Relay => b'R',
            Self::Direct => b'D',
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum RouteKey {
    Proxy(String),
    Relay,
    Direct,
}

struct RouteEntry {
    last: Instant,
    pool: Arc<Pool>,
}

struct RoutePools {
    entries: Mutex<HashMap<RouteKey, RouteEntry>>,
    limit: usize,
}

impl Default for RoutePools {
    fn default() -> Self {
        Self { entries: Mutex::new(HashMap::new()), limit: MAX_ROUTE_POOLS }
    }
}

impl RoutePools {
    #[cfg(test)]
    fn with_limit(limit: usize) -> Self {
        Self { entries: Mutex::new(HashMap::new()), limit }
    }

    /// Return the reusable isolated pool for this egress. Each created pool
    /// owns a fresh random endpoint key. Eviction only drops idle pools, so
    /// an active stream keeps its endpoint alive until its bridge ends.
    async fn pool(&self, kind: RouteKind, proxy: Option<&str>) -> Result<Arc<Pool>> {
        let proxy = match kind {
            RouteKind::Proxy => Some(parse_proxy_url(proxy.context("missing proxy URL")?.as_bytes())?),
            RouteKind::Relay | RouteKind::Direct => None,
        };
        let key = match kind {
            RouteKind::Proxy => RouteKey::Proxy(proxy.clone().context("missing proxy URL")?),
            RouteKind::Relay => RouteKey::Relay,
            RouteKind::Direct => RouteKey::Direct,
        };
        let mut entries = self.entries.lock().await;
        if let Some(entry) = entries.get_mut(&key) {
            entry.last = Instant::now();
            return Ok(entry.pool.clone());
        }
        if entries.len() >= self.limit {
            let victim = entries.iter()
                .filter(|(_, entry)| Arc::strong_count(&entry.pool) == 1)
                .min_by_key(|(_, entry)| entry.last)
                .map(|(key, _)| key.clone())
                .context("all isolated route pools are busy")?;
            if let Some(old) = entries.remove(&victim) {
                let endpoint = old.pool.endpoint.endpoint.clone();
                tokio::spawn(async move { endpoint.close().await });
            }
        }
        let relay_map = matches!(kind, RouteKind::Proxy | RouteKind::Relay)
            .then(|| RelayMap::try_from_iter(RELAYS).context("invalid Pigeons relay map"))
            .transpose()?;
        let endpoint = route_endpoint(kind, proxy.as_deref(), relay_map.as_ref()).await?;
        let pool = Arc::new(Pool::isolated(endpoint));
        entries.insert(key, RouteEntry { last: Instant::now(), pool: pool.clone() });
        Ok(pool)
    }
}

struct Pool {
    endpoint: lan_hints::Dialer,
    peers: Mutex<HashMap<EndpointId, (Instant, Arc<Slot>)>>,
    paths: session::BulkPaths,
    // Only the ordinary resident endpoint negotiates v3 sessions. Isolated
    // route endpoints use independent identities and direct ALPNs, whose
    // replacement logic would need address lookup they intentionally lack.
    session: bool,
    routes: RoutePools,
}
struct Opened {
    connection: Connection,
    stream: BiStream,
    reused: bool,
    ticket: Option<session::Ticket>,
}

impl Opened {
    async fn start(connection: Connection, target: EndpointId, reused: bool, class: u8) -> Result<Self> {
        ensure!(connection.remote_id() == target, "transport peer mismatch");
        let (mut send, mut recv) = connection.open_bi().await?;
        send.set_priority(priority(class)?)?;
        let ticket = if connection.alpn() == SESSION {
            Some(session::create(&mut send, &mut recv, class, reused).await?)
        } else { None };
        if connection.alpn() == READY {
            // A new connection has just completed a handshake. On reuse prove
            // that the peer can answer before exposing the stream to a caller.
            send.write_all(&[class | if reused { 4 } else { 0 }]).await?;
            if reused {
                let mut ack = [0];
                recv.read_exact(&mut ack).await?;
                ensure!(ack == [class], "invalid readiness acknowledgement");
            }
        }
        Ok(Self { connection, stream: BiStream { send, recv }, reused, ticket })
    }
}

fn priority(class: u8) -> Result<i32> {
    match class { 0 => Ok(0), 1 => Ok(8), 2 => Ok(-8), _ => bail!("invalid stream class") }
}

impl Pool {
    fn new(endpoint: impl Into<lan_hints::Dialer>) -> Self {
        Self { endpoint: endpoint.into(), peers: Mutex::new(HashMap::new()), paths: session::BulkPaths::default(),
            session: true, routes: RoutePools::default() }
    }

    fn isolated(endpoint: Endpoint) -> Self {
        Self { endpoint: endpoint.into(), peers: Mutex::new(HashMap::new()), paths: session::BulkPaths::default(),
            session: false, routes: RoutePools::default() }
    }

    async fn open_route(self:&Arc<Self>, kind: RouteKind, proxy: Option<&str>, target: EndpointId, class: u8)
        -> Result<(Arc<Pool>, Opened)>
    {
        // A fresh UDP socket cannot necessarily reproduce a punched NAT path.
        // Use the resident stream if already direct. Never redirect it to a
        // different path or tear it down on behalf of a comparison request.
        if kind == RouteKind::Direct {
            let slot = self.peers.lock().await.get(&target).map(|(_,s)|s.clone());
            if let Some(slot) = slot {
                let current = slot.peer.lock().await.connection.clone();
                if let Some(conn) = current.filter(|c| c.close_reason().is_none() && route(c)==b'D') {
                    if let Ok(opened) = Opened::start(conn, target, true, class).await {
                        return Ok((self.clone(), opened));
                    }
                }
            }
        }
        let route = self.routes.pool(kind, proxy).await?;
        let address = match kind {
            RouteKind::Proxy | RouteKind::Relay => {
                let relay_map = RelayMap::try_from_iter(RELAYS).context("invalid Pigeons relay map")?;
                EndpointAddr::from_parts(target,
                    relay_map.urls::<Vec<_>>().into_iter().map(TransportAddr::Relay))
            }
            RouteKind::Direct => {
                let mut ips = BTreeSet::new();
                direct_ips(&self.endpoint.endpoint, target, &mut ips).await;
                direct_ips(&route.endpoint.endpoint, target, &mut ips).await;
                direct_connection_ips(self, target, &mut ips).await;
                direct_connection_ips(&route, target, &mut ips).await;
                if ips.is_empty() {
                    lookup_ips(&self.endpoint.endpoint, target, &mut ips).await;
                }
                EndpointAddr::from_parts(target, ips.into_iter().map(TransportAddr::Ip))
            }
        };
        let opened = route.open_class(address, class).await?;
        Ok((route, opened))
    }
    async fn slot(&self, target: EndpointId) -> Result<Arc<Slot>> {
        let mut peers = self.peers.lock().await;
        if let Some((at, slot)) = peers.get_mut(&target) {
            *at = Instant::now();
            return Ok(slot.clone());
        }
        if peers.len() >= MAX_PEERS {
            // Dropping a cached reference never closes active streams; their
            // bridge owns a separate Connection clone.
            let victim = peers.iter().filter(|(_, (_, slot))| Arc::strong_count(slot) == 1)
                .min_by_key(|(_, (at, _))| *at).map(|(id, _)| *id)
                .context("all connection slots are busy")?;
            peers.remove(&victim);
        }
        let slot = Arc::new(Slot::default());
        peers.insert(target, (Instant::now(), slot.clone()));
        Ok(slot)
    }

    #[cfg(test)]
    async fn open(&self, address: EndpointAddr) -> Result<Opened> {
        self.open_class(address, 0).await
    }

    async fn open_class(&self, address: EndpointAddr, class: u8) -> Result<Opened> {
        let target = address.id;
        let slot = self.slot(target).await?;
        // Only callers already queued for a failed negotiation share that
        // failure. A later request can retry immediately. A cancelled dial
        // (e.g. a shorter caller deadline) never publishes a failure.
        let round = slot.failed_dials.load(Ordering::Acquire);
        let mut peer = slot.peer.lock().await;
        loop {
            ensure!(slot.failed_dials.load(Ordering::Acquire) == round, "shared peer dial failed");
            if let Some(connection) = peer.connection.clone() {
                let budget = peer.health.reuse_budget();
                let trusted = peer.health.trusted(&connection);
                drop(peer);
                // Waiting for stream credit must not lock out sibling opens.
                let id = connection.stable_id();
                if connection.close_reason().is_none() && (trusted || answers(&connection, budget).await) {
                    if let Ok(Ok(opened)) = tokio::time::timeout(budget,
                        Opened::start(connection, target, true, class)).await {
                        if !trusted || matches!(opened.connection.alpn(), READY | SESSION) {
                            if let Ok(mut live) = slot.peer.try_lock() {
                                if live.connection.as_ref().is_some_and(|c| c.stable_id() == id) {
                                    live.health.observed(&opened.connection);
                                }
                            }
                        }
                        return Ok(opened);
                    }
                }
                peer = slot.peer.lock().await;
                // Another caller may have replaced this connection already.
                if peer.connection.as_ref().is_some_and(|c| c.stable_id() == id) {
                    peer.connection = None;
                }
                continue;
            }
            if peer.legacy_until.is_some_and(|at| at > Instant::now()) {
                // Each legacy stream needs its own connection. Do not queue
                // these dials or renew the hint if a dial crosses its expiry.
                drop(peer);
                let connection = self.endpoint.begin(address, LEGACY, Default::default()).await?.await?;
                return Opened::start(connection, target, false, class).await;
            }
            return self.dial(address, &mut peer, class).await.inspect_err(|_| {
                slot.failed_dials.fetch_add(1, Ordering::Release);
            });
        }
    }

    /// Whether a stream opened now would run on our own direct path. The path
    /// alone does not decide that: until `improve` has checked a connection on
    /// it, streams still share the ordinary one.
    async fn near(&self, target: EndpointId) -> bool {
        let Some(direct) = &self.endpoint.direct else { return false };
        let Some(slot) = self.peers.lock().await.get(&target).map(|(_, slot)| slot.clone()) else {
            return direct.available(target);
        };
        // Being dialled. The caller will ask again.
        let Ok(peer) = slot.peer.try_lock() else { return false };
        match peer.connection.as_ref().filter(|c| c.close_reason().is_none()) {
            Some(connection) => carried(connection),
            None => direct.available(target),
        }
    }

    /// Follow a successful open by a local caller. Newer peers acknowledge
    /// every stream and never close an idle connection; they need no keeper.
    async fn note_use(self: &Arc<Self>, opened: &Opened, class: u8) {
        let target = opened.connection.remote_id();
        let Some(slot) = self.peers.lock().await.get(&target).map(|(_, slot)| slot.clone()) else { return };
        if self.endpoint.direct.is_some() && opened.connection.alpn() != LEGACY && distant(&opened.connection)
            && !slot.improving.swap(true, Ordering::AcqRel) {
            tokio::spawn(improve(Arc::downgrade(self), Arc::downgrade(&slot), target));
        }
        if opened.connection.alpn() != MULTI { return; }
        if slot.demand.lock().unwrap().note(class, Instant::now()) {
            tokio::spawn(keep(Arc::downgrade(self), Arc::downgrade(&slot), target));
        }
    }

    /// Check a cached connection. Retiring it never closes streams in use.
    async fn verify(slot: &Slot, connection: Connection) -> bool {
        let live = answers(&connection, CHECK_WAIT).await;
        let mut peer = slot.peer.lock().await;
        if peer.connection.as_ref().is_some_and(|c| c.stable_id() == connection.stable_id()) {
            if live { peer.health.observed(&connection); } else { peer.connection = None; }
        }
        live
    }

    /// An address change can leave every existing path intact, for example when
    /// a relay or a virtual adapter comes and goes. Iroh migrates connections
    /// itself, so ask each peer instead of dialling all of them again.
    async fn recheck(&self) {
        let slots: Vec<_> = self.peers.lock().await.values().map(|(_, slot)| slot.clone()).collect();
        for slot in slots {
            tokio::spawn(async move {
                let connection = {
                    let mut peer = slot.peer.lock().await;
                    peer.health.confirmed = None;
                    peer.connection.clone()
                };
                if let Some(connection) = connection { Self::verify(&slot, connection).await; }
            });
        }
    }

    /// A caller has taken a detour through another member. Finish its dial for
    /// the next one: without any connection no direct path is ever negotiated.
    async fn seek(self: Arc<Self>, target: EndpointId) {
        let Some(direct) = self.endpoint.direct.clone() else { return };
        let Ok(slot) = self.slot(target).await else { return };
        if direct.available(target) { return; }
        {
            let mut sought = slot.sought.lock().unwrap();
            if sought.is_some_and(|at| at.elapsed() < SEEK_AGAIN) { return; }
            *sought = Some(Instant::now());
        }
        let mut peer = slot.peer.lock().await;
        if peer.connection.as_ref().is_none_or(|c| c.close_reason().is_some()) {
            let dialled = tokio::time::timeout(DIAL_TIMEOUT, self.negotiate(EndpointAddr::new(target))).await;
            let Ok(Ok((connection, true))) = dialled else { return };
            peer.health = Health::default();
            peer.health.observed(&connection);
            peer.connection = Some(connection);
        }
        let connection = peer.connection.clone();
        drop(peer);
        if connection.is_some_and(|c| distant(&c)) && !slot.improving.swap(true, Ordering::AcqRel) {
            tokio::spawn(improve(Arc::downgrade(&self), Arc::downgrade(&slot), target));
        }
    }

    async fn dial(&self, address: EndpointAddr, peer: &mut Peer, class: u8) -> Result<Opened> {
        let target = address.id;
        let (connection, multi) = self.negotiate(address).await?;
        let opened = Opened::start(connection, target, false, class).await?;
        if multi {
            peer.legacy_until = None;
            peer.health = Health::default();
            peer.health.observed(&opened.connection);
            peer.connection = Some(opened.connection.clone());
        } else {
            peer.legacy_until = Some(Instant::now() + LEGACY_HINT);
        }
        Ok(opened)
    }

    async fn negotiate(&self, address: EndpointAddr) -> Result<(Connection, bool)> {
        // Offer all protocols in a single Iroh handshake. A slow path must
        // not spin up a second dial or accidentally cache a legacy-only hint.
        // An idle phone ends its connections long before the path itself.
        if let Some(direct) = self.endpoint.direct.as_ref()
            .filter(|direct| address.addrs.is_empty() && direct.available(address.id)) {
            let dial = direct.connect(address.id, SESSION, iroh::endpoint::ConnectOptions::new()
                .with_additional_alpns(vec![READY.to_vec(), MULTI.to_vec()]));
            if let Ok(Ok(connection)) = tokio::time::timeout(DIRECT_WAIT, dial).await { return Ok((connection, true)); }
        }
        let (protocol, additional): (&'static [u8], Vec<Vec<u8>>) = if self.session {
            (SESSION, vec![READY.to_vec(), MULTI.to_vec(), LEGACY.to_vec()])
        } else {
            (READY, vec![MULTI.to_vec(), LEGACY.to_vec()])
        };
        let opts = iroh::endpoint::ConnectOptions::new()
            .with_additional_alpns(additional);
        let connection = self.endpoint.begin(address, protocol, opts).await?.await?;
        let multi = matches!(connection.alpn(), SESSION | READY | MULTI);
        Ok((connection, multi))
    }
}

/// Builds an HTTP(S) proxy URL value without ever logging or echoing it.
fn proxy_builder(value: &str) -> Result<iroh::endpoint::Builder> {
    let parsed = value.parse().map_err(|_| anyhow::anyhow!("invalid HTTP(S) proxy URL"))?;
    Ok(Endpoint::builder(presets::Minimal).proxy_url(parsed))
}

fn parse_proxy_url(raw: &[u8]) -> Result<String> {
    let text = std::str::from_utf8(raw).context("invalid proxy URL")?;
    ensure!(!text.is_empty() && text.len() <= MAX_PROXY_URL, "invalid proxy URL length");
    ensure!(!text.chars().any(|c| c.is_control() || c.is_whitespace()), "invalid proxy URL");
    let (scheme, rest) = text.split_once("://").context("invalid proxy URL")?;
    ensure!(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"),
        "proxy URL must use HTTP(S)");
    let authority = rest.split(|c| matches!(c, '/' | '?' | '#')).next().unwrap_or("");
    ensure!(!authority.is_empty(), "invalid proxy URL");
    ensure!(!authority.contains('@'), "proxy URL credentials are not accepted");
    let value = format!("{}://{rest}", scheme.to_ascii_lowercase());
    let _ = proxy_builder(&value)?;
    Ok(value)
}

async fn route_endpoint(kind: RouteKind, proxy: Option<&str>, relay_map: Option<&RelayMap>)
    -> Result<Endpoint>
{
    let mut builder = match kind {
        RouteKind::Proxy => proxy_builder(proxy.context("missing proxy URL")?)?,
        RouteKind::Relay | RouteKind::Direct => Endpoint::builder(presets::Minimal),
    };
    builder = builder
        .secret_key(SecretKey::generate())
        .transport_config(lan_hints::transport())
        .portmapper_config(PortmapperConfig::Disabled);
    builder = match kind {
        RouteKind::Proxy => {
            let relay_map = relay_map.context("missing relay map")?;
            // Clearing IP transports removes every UDP/direct path; the proxy
            // endpoint can then reach peers only through a relay over HTTPS
            // CONNECT. Iroh's proxy setting alone would still permit UDP.
            builder.relay_mode(RelayMode::Custom(relay_map.clone())).clear_ip_transports()
        }
        RouteKind::Relay => {
            let relay_map = relay_map.context("missing relay map")?;
            builder.relay_mode(RelayMode::Custom(relay_map.clone())).clear_ip_transports()
        }
        RouteKind::Direct => builder.relay_mode(RelayMode::Disabled),
    };
    Ok(builder.bind().await?)
}

async fn direct_ips(endpoint: &Endpoint, target: EndpointId, ips: &mut BTreeSet<SocketAddr>) {
    if let Some(info) = endpoint.remote_info(target).await {
        for item in info.addrs() {
            if let TransportAddr::Ip(addr) = item.addr() { ips.insert(*addr); }
        }
    }
}

/// Ask the ordinary endpoint's address lookups for direct candidates without
/// opening a connection on it. Proxy and relay routes intentionally skip this:
/// their egress must stay on the configured relay/proxy path.
async fn lookup_ips(endpoint: &Endpoint, target: EndpointId, ips: &mut BTreeSet<SocketAddr>) {
    let Ok(services) = endpoint.address_lookup() else { return };
    let stream = services.resolve(target);
    tokio::pin!(stream);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(Ok(item)))) => {
                let before = ips.len();
                for addr in item.to_endpoint_addr().addrs {
                    if let TransportAddr::Ip(addr) = addr { ips.insert(addr); }
                }
                if ips.len() > before { return; }
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return,
        }
    }
}

async fn direct_connection_ips(pool: &Pool, target: EndpointId, ips: &mut BTreeSet<SocketAddr>) {
    let slot = pool.peers.lock().await.get(&target).map(|(_, slot)| slot.clone());
    let Some(slot) = slot else { return };
    let connection = slot.peer.lock().await.connection.clone();
    if let Some(connection) = connection {
        for path in connection.paths().iter() {
            if let TransportAddr::Ip(addr) = path.remote_addr() { ips.insert(*addr); }
        }
    }
}

/// Keep one v1 connection usable while its peer is in use, and replace a lost
/// one before the next caller needs it. A failed dial ends the task: an absent
/// phone is not polled, and the next local request starts over.
async fn keep(pool: Weak<Pool>, slot: Weak<Slot>, target: EndpointId) {
    loop {
        tokio::time::sleep(BEAT).await;
        let (Some(pool), Some(slot)) = (pool.upgrade(), slot.upgrade()) else { return };
        if !slot.demand.lock().unwrap().active() { return; }
        let connection = slot.peer.lock().await.connection.clone();
        if let Some(connection) = connection.filter(|c| c.close_reason().is_none()) {
            if connection.alpn() == MULTI && Pool::verify(&slot, connection).await { continue; }
        }
        // Callers arriving now wait for this dial rather than starting another.
        let mut peer = slot.peer.lock().await;
        if peer.connection.as_ref().is_some_and(|c| c.close_reason().is_none()) { continue; }
        let dialled = tokio::time::timeout(DIAL_TIMEOUT, pool.negotiate(EndpointAddr::new(target))).await;
        if let Ok(Ok((connection, true))) = dialled {
            peer.health = Health::default();
            peer.health.observed(&connection);
            peer.connection = Some(connection);
        } else {
            *slot.demand.lock().unwrap() = Demand::default();
            return;
        }
    }
}

/// Replace a distant connection with our own direct path while the peer is in
/// use. The ordinary connection stays open and takes over if that path fails.
async fn improve(pool_ref: Weak<Pool>, slot_ref: Weak<Slot>, target: EndpointId) {
    let Some(mut updates)=pool_ref.upgrade().and_then(|p|p.endpoint.direct.as_ref().map(|d|d.network_updates())) else {return};
    let mut pause = SETTLE;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(pause) => {},
            changed = updates.changed() => if changed.is_err() {return},
        }
        let (Some(pool), Some(slot)) = (pool_ref.upgrade(), slot_ref.upgrade()) else { return };
        let ordinary = slot.peer.lock().await.connection.clone().filter(|c| c.close_reason().is_none());
        let (Some(direct), Some(ordinary)) = (pool.endpoint.direct.clone(), ordinary.filter(distant)) else {
            slot.improving.store(false, Ordering::Release);
            return;
        };
        let better = async {
            if !direct.available(target) { direct.establish(target).await?; }
            let opts = iroh::endpoint::ConnectOptions::new()
                .with_additional_alpns(vec![READY.to_vec(), MULTI.to_vec()]);
            let connection = direct.connect(target, SESSION, opts).await?;
            ensure!(answers(&connection, CHECK_WAIT).await, "direct path does not answer");
            anyhow::Ok(connection)
        }.await;
        let Ok(connection) = better else {
            drop((pool, slot));
            pause = direct.wait(target).max(Duration::from_secs(5));
            continue;
        };
        if !distant(&ordinary) {
            // Iroh found a path inside the same network in the meantime.
            connection.close(0u32.into(), b"");
            direct.forget(target);
            slot.improving.store(false, Ordering::Release);
            return;
        }
        slot.adopt(&connection).await;
        drop((pool, slot));
        connection.closed().await;
        // Sessions notice as well and resume on the ordinary connection.
        let Some(slot) = slot_ref.upgrade() else { return };
        slot.fall_back(&connection, ordinary).await;
        pause = SETTLE;
    }
}

struct BiStream { send: SendStream, recv: RecvStream }
impl AsyncRead for BiStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &mut ReadBuf<'_>)
        -> Poll<io::Result<()>> {
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}
impl AsyncWrite for BiStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, data: &[u8])
        -> Poll<io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

async fn bridge(mut socket: TcpStream, mut stream: BiStream) -> Result<()> {
    socket.set_nodelay(true)?;
    // Preserve independent EOF in both directions. A closed stream does not
    // close the shared QUIC connection or any sibling stream.
    tokio::io::copy_bidirectional_with_sizes(&mut socket, &mut stream, 32768, 32768).await?;
    // In the single-stream compatibility case the last Connection can be
    // dropped immediately after this call. Wait briefly for delivery of FIN
    // and queued bytes rather than equating flush with delivery.
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.send.stopped()).await;
    Ok(())
}

#[derive(Debug, Clone)]
struct Ingress {
    port: u16,
    multi: bool,
    connections: Arc<Semaphore>,
    streams: Arc<Semaphore>,
}
impl ProtocolHandler for Ingress {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let Ok(_connection_slot) = self.connections.clone().try_acquire_owned() else {
            connection.close(1u32.into(), b"busy");
            return Ok(());
        };
        loop {
            let Ok((mut send, mut recv)) = connection.accept_bi().await else { break; };
            let Ok(permit) = self.streams.clone().try_acquire_owned() else {
                let _ = send.reset(1u32.into());
                let _ = recv.stop(1u32.into());
                if !self.multi { break; }
                continue;
            };
            let port = self.port;
            let framed = connection.alpn() == READY;
            let task = async move {
                let _permit = permit;
                let mut header = [0u8];
                if framed {
                    if !matches!(tokio::time::timeout(Duration::from_secs(3), recv.read_exact(&mut header)).await, Ok(Ok(_))) { return; }
                    let Ok(value) = priority(header[0] & !4) else { return; };
                    if send.set_priority(value).is_err() { return; }
                }
                if let Ok(socket) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
                    if framed && header[0] & 4 != 0 && send.write_all(&[header[0] & !4]).await.is_err() { return; }
                    let _ = bridge(socket, BiStream { send, recv }).await;
                }
            };
            if self.multi {
                tokio::spawn(task);
            } else {
                task.await;
                break;
            }
        }
        Ok(())
    }
}

fn route(connection: &Connection) -> u8 {
    connection.paths().iter().find(|path| path.is_selected())
        .map_or(b'?', |path| match path.remote_addr() {
            TransportAddr::Ip(_) | TransportAddr::Custom(_) => b'D',
            TransportAddr::Relay(_) => b'R',
            _ => b'?',
        })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn publish_broker(path: &Path, port: u16, secret: &[u8; 32]) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("broker parent missing")?)?;
    // tempfile creates an owner-only file on Unix. The state directory is
    // the same account-owned trust boundary as the existing SSH identity.
    writeln!(file, "WVN2 {port} {}", hex(secret))?;
    file.flush()?;
    file.persist(path)?;
    Ok(())
}

async fn local_stream(mut socket: TcpStream, pool: Arc<Pool>, secret: [u8; 32]) -> Result<()> {
    socket.set_nodelay(true)?;
    let mut header = [0u8; 104];
    tokio::time::timeout(Duration::from_secs(2), socket.read_exact(&mut header)).await??;
    let different = header[4..36].iter().zip(secret).fold(0u8, |a, (b, s)| a | (*b ^ s));
    ensure!(different == 0, "invalid local broker request");
    let requested = match &header[..4] {
        m if m == PROXY_MAGIC => Some(RouteKind::Proxy),
        m if m == RELAY_MAGIC => Some(RouteKind::Relay),
        m if m == DIRECT_MAGIC => Some(RouteKind::Direct),
        _ => None,
    };
    if let Some(kind) = requested {
        return isolated_stream(socket, pool, kind, &header).await;
    }
    let class = match &header[..4] {
        b"WVQ1" => 3, b"WVH1" => 1, b"WVB1" => 2, m if m == MAGIC => 0,
        _ => bail!("invalid local broker request"),
    };
    let target: EndpointId = std::str::from_utf8(&header[36..100])?.parse()?;
    ensure!(target != pool.endpoint.id(), "local broker target is self");
    if class == 3 {
        // Lets a caller leave a session that began on a longer path.
        let near = pool.near(target).await;
        return Ok(socket.write_all(&[b'O', if near { b'W' } else { b'?' }, b'0']).await?);
    }
    let deadline = u32::from_be_bytes(header[100..].try_into().unwrap());
    let millis = deadline & !ASKS_PATH;
    ensure!(millis > 0, "empty broker deadline");
    let budget = Duration::from_millis(u64::from(millis)).min(DIAL_TIMEOUT);
    // A caller with a shorter relay deadline or a closed local connection
    // must not leave an abandoned network dial running in the broker, except
    // for one that can lead to a direct path.
    let mut early = [0u8; 1];
    let result = tokio::select! {
        result = tokio::time::timeout(budget, pool.open_class(EndpointAddr::new(target), class)) => result,
        _ = socket.read(&mut early) => {
            tokio::spawn(pool.clone().seek(target));
            bail!("local broker client closed or sent early bytes")
        }
    };
    let opened = match result {
        Ok(Ok(opened)) => opened,
        _ => {
            let _ = socket.write_all(b"E??").await;
            bail!("peer connection failed");
        }
    };
    let path = if deadline & ASKS_PATH != 0 && carried(&opened.connection) { b'W' } else { route(&opened.connection) };
    socket.write_all(&[b'O', path, if opened.reused { b'1' } else { b'0' }]).await?;
    pool.note_use(&opened, class).await;
    // Retain connection ownership until forwarding completes, even if the
    // cached reference was evicted in the meantime.
    if let Some(ticket) = opened.ticket {
        return session::outgoing(socket, pool, opened.connection, opened.stream, ticket, class).await;
    }
    let _connection = opened.connection;
    bridge(socket, opened.stream).await
}

// Existing forced-route headers, with no class bits, remain normal priority.
fn forced_deadline(deadline: u32) -> Result<(u8, Duration)> {
    let class = ((deadline & FORCE_CLASS_MASK) >> FORCE_CLASS_SHIFT) as u8;
    ensure!(class <= 2, "invalid forced route class");
    let millis = deadline & !(ASKS_PATH | FORCE_CLASS_MASK);
    ensure!(millis > 0, "empty broker deadline");
    Ok((class, Duration::from_millis(u64::from(millis)).min(DIAL_TIMEOUT)))
}

#[test]
fn forced_route_deadline_preserves_priority_and_timeout() {
    for class in 0..=2u32 {
        assert_eq!(forced_deadline(2000 | (class << FORCE_CLASS_SHIFT)).unwrap(),
                   (class as u8, Duration::from_millis(2000)));
    }
    assert!(forced_deadline(2000 | FORCE_CLASS_MASK).is_err());
    assert!(forced_deadline(1 << FORCE_CLASS_SHIFT).is_err());
    assert_eq!(forced_deadline(60_000).unwrap().1, DIAL_TIMEOUT);
}

async fn isolated_stream(mut socket: TcpStream, pool: Arc<Pool>, kind: RouteKind,
    header: &[u8; 104]) -> Result<()> {
    let target: EndpointId = std::str::from_utf8(&header[36..100])?.parse()?;
    ensure!(target != pool.endpoint.id(), "local broker target is self");
    let proxy = if kind == RouteKind::Proxy {
        let mut size = [0u8; 2];
        tokio::time::timeout(PROXY_READ, socket.read_exact(&mut size)).await??;
        let size = usize::from(u16::from_be_bytes(size));
        ensure!((1..=MAX_PROXY_URL).contains(&size), "invalid proxy URL length");
        let mut raw = vec![0u8; size];
        tokio::time::timeout(PROXY_READ, socket.read_exact(&mut raw)).await??;
        Some(parse_proxy_url(&raw)?)
    } else { None };
    let deadline = u32::from_be_bytes(header[100..].try_into().unwrap());
    let (class, budget) = forced_deadline(deadline)?;
    // As with ordinary requests, a closed local caller or early application
    // bytes cancel the dial instead of letting it run unattended.
    let mut early = [0u8; 1];
    let result = tokio::select! {
        result = tokio::time::timeout(budget, pool.open_route(kind, proxy.as_deref(), target, class)) => result,
        _ = socket.read(&mut early) => {
            bail!("local broker client closed or sent early bytes")
        }
    };
    let (route_pool, opened) = match result {
        Ok(Ok(pair)) => pair,
        _ => {
            let _ = socket.write_all(b"E??").await;
            bail!("peer connection failed");
        }
    };
    if route(&opened.connection) != kind.selected() {
        let _ = socket.write_all(b"E??").await;
        bail!("isolated route left its selected transport");
    }
    socket.write_all(&[b'O', kind.label(), if opened.reused { b'1' } else { b'0' }]).await?;
    // Keep the isolated endpoint and connection alive for the whole bridge,
    // even if the route cache evicts this entry in the meantime.
    if let Some(ticket) = opened.ticket {
        return session::outgoing(socket, route_pool, opened.connection, opened.stream, ticket, class).await;
    }
    let _route_pool = route_pool;
    let _connection = opened.connection;
    bridge(socket, opened.stream).await
}

/// Only negotiates a path. The members' own handlers serve what runs on it.
#[derive(Clone)]
struct Meet(Arc<direct::Direct>);
impl std::fmt::Debug for Meet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("Meet") }
}
impl ProtocolHandler for Meet {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        let _ = self.0.serve(connection).await;
        Ok(())
    }
}

fn network_builder(secret: SecretKey) -> Result<iroh::endpoint::Builder> {
    let relay_map = RelayMap::try_from_iter(RELAYS).context("invalid Pigeons relay map")?;
    let builder = Endpoint::builder(presets::N0).secret_key(secret)
        .transport_config(lan_hints::transport())
        .relay_mode(RelayMode::Custom(relay_map));
    // Match the legacy transport's explicit exit setting, without leaking
    // a proxy URL that may include credentials or inheriting HTTP_PROXY.
    let builder = match std::env::var_os("WEVIAR_RELAY_PROXY") {
        None => builder,
        Some(value) => {
            let invalid = || anyhow::anyhow!("WEVIAR_RELAY_PROXY must be a valid HTTP(S) proxy URL");
            let value = value.into_string().map_err(|_| invalid())?;
            let value = value.trim();
            ensure!(value.split_once("://").is_some_and(|(scheme, _)|
                scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")),
                "WEVIAR_RELAY_PROXY only supports HTTP(S) proxy URLs");
            builder.proxy_url(value.parse().map_err(|_| invalid())?)
        }
    };
    Ok(builder)
}

async fn run(port: u16, broker: PathBuf) -> Result<()> {
    ensure!(port != 0, "invalid gateway port");
    let ssh_dir = iroh_pigeons::home_ssh_dir()?;
    let secret = iroh_pigeons::dot_ssh_secret_key(ssh_dir).await?;
    let mut endpoint = lan_hints::bind(broker.parent().context("broker parent missing")?,
        secret.public(), || network_builder(secret.clone())).await?;
    let connections = Arc::new(Semaphore::new(MAX_PEERS));
    let streams = Arc::new(Semaphore::new(MAX_STREAMS));
    let old = Ingress { port, multi: false, connections, streams };
    let new = Ingress { multi: true, ..old.clone() };
    let sessions = session::Ingress::new(port, new.connections.clone(), new.streams.clone());
    // A node without this path keeps every ordinary connection.
    endpoint.direct = if direct::Direct::enabled() {
        direct::Direct::bind(endpoint.endpoint.clone(), secret, vec![SESSION.to_vec(), READY.to_vec(), MULTI.to_vec()],
            lan_hints::transport(), Default::default()).await.ok()
    } else { None };
    let mut router = Router::builder(endpoint.endpoint.clone()).accept(SESSION, sessions.clone())
        .accept(READY, new.clone()).accept(MULTI, new.clone()).accept(LEGACY, old);
    if let Some(direct) = &endpoint.direct { router = router.accept(direct::ALPN, Meet(direct.clone())); }
    let router = router.spawn();
    let carrier = endpoint.direct.as_ref().map(|direct| Router::builder(direct.carrier().clone())
        .accept(SESSION, sessions).accept(READY, new.clone()).accept(MULTI, new).spawn());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let token = SecretKey::generate().to_bytes();
    let listener_port = listener.local_addr()?.port();
    publish_broker(&broker, listener_port, &token)?;
    // Keep the existing Receiver readiness/identity format.
    println!("roost is running! id: {}", endpoint.id());
    io::stdout().flush()?;
    let mut addresses = endpoint.watch_addr();
    let mut previous = addresses.get();
    let pool = Arc::new(Pool::new(endpoint));
    let local = Arc::new(Semaphore::new(MAX_STREAMS));
    loop {
        tokio::select! {
            result = addresses.updated() => {
                let Ok(current) = result else { break; };
                if current != previous {
                    previous = current;
                    pool.recheck().await;
                    if let Some(direct) = &pool.endpoint.direct { direct.network_changed(); }
                    let _ = publish_broker(&broker, listener_port, &token);
                }
            }
            result = listener.accept() => {
                let (socket, _) = result?;
                let Ok(permit) = local.clone().try_acquire_owned() else { continue; };
                let pool = pool.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    let _ = local_stream(socket, pool, token).await;
                });
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    let _ = std::fs::remove_file(broker);
    if let Some(carrier) = carrier { let _ = carrier.shutdown().await; }
    router.shutdown().await?;
    pool.endpoint.close().await;
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    ensure!(args.len() == 5 && args[0] == "roost" && args[1] == "--ssh-port" &&
        args[3] == "--broker", "usage: weviar-pigeons roost --ssh-port PORT --broker PATH");
    run(args[2].to_str().context("invalid port")?.parse()?, PathBuf::from(&args[4])).await
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) async fn endpoint() -> Endpoint {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled).bind().await.unwrap()
    }

    // Real QUIC over local UDP. No public network or production identity.
    async fn fixture(multi: bool) -> (Router, Endpoint, tokio::task::JoinHandle<()>) {
        let tcp = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = tcp.local_addr().unwrap().port();
        let echo = tokio::spawn(async move {
            while let Ok((mut socket, _)) = tcp.accept().await {
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    socket.read_to_end(&mut data).await.unwrap();
                    socket.write_all(&data).await.unwrap();
                    socket.shutdown().await.unwrap();
                });
            }
        });
        let server = endpoint().await;
        let old = Ingress { port, multi: false,
            connections: Arc::new(Semaphore::new(MAX_PEERS)),
            streams: Arc::new(Semaphore::new(MAX_STREAMS)) };
        let builder = Router::builder(server.clone());
        let router = if multi {
            builder.accept(READY, Ingress { multi: true, ..old.clone() }).accept(MULTI, Ingress { multi: true, ..old.clone() }).accept(LEGACY,old).spawn()
        } else { builder.accept(LEGACY,old).spawn() };
        (router, server, echo)
    }

    async fn roundtrip(mut opened: Opened, bytes: &[u8]) {
        opened.stream.write_all(bytes).await.unwrap();
        opened.stream.shutdown().await.unwrap();
        let mut reply = Vec::new();
        opened.stream.read_to_end(&mut reply).await.unwrap();
        assert_eq!(reply, bytes);
    }

    // An ID-only broker request after process replacement has no connection
    // pool or public address lookup to rescue it. Verify actual stream bytes.
    #[tokio::test]
    async fn restarted_broker_opens_known_local_peer_by_identity() {
        // Measure each broker lifetime separately. A Windows endpoint bind
        // can otherwise consume the next broker's entire dial budget.
        let limit = Duration::from_secs(12);
        let tmp = tempfile::tempdir().unwrap();
        let key = SecretKey::generate();
        let (router, server, echo) = tokio::time::timeout(limit, fixture(true)).await.unwrap();
        let local = server.addr().ip_addrs().copied().find(|addr| match addr.ip() {
            std::net::IpAddr::V4(ip) => ip.is_private() || ip.is_loopback(),
            std::net::IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
        }).expect("local test interface");
        let initial = EndpointAddr::new(server.id()).with_ip_addr(local);
        for (addr, message) in [(initial, b"initial"), (EndpointAddr::new(server.id()), b"resumed")] {
            tokio::time::timeout(limit, async {
                let client = lan_hints::bind(tmp.path(), key.public(), || Ok(
                    Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
                        .secret_key(key.clone()))).await.unwrap();
                let pool = Pool::new(client.clone());
                let opened = pool.open(addr).await.unwrap();
                assert!(!opened.reused);
                roundtrip(opened,message).await;
                drop(pool);
                client.close().await;
            }).await.unwrap();
        }
        tokio::time::timeout(limit, router.shutdown()).await.unwrap().unwrap();
        echo.abort();
    }

    #[tokio::test]
    async fn concurrent_streams_share_connection_and_survive_sibling_close() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let (router, server, echo) = fixture(true).await;
            let client = endpoint().await;
            let pool = Pool::new(client.clone());
            let (a, b) = tokio::join!(pool.open(server.addr()), pool.open(server.addr()));
            let (a, b) = (a.unwrap(), b.unwrap());
            assert_eq!(a.connection.stable_id(), b.connection.stable_id());
            assert_ne!(a.reused, b.reused);
            roundtrip(a, b"first").await;
            roundtrip(b, b"second").await;
            let third = pool.open_class(server.addr(), 1).await.unwrap();
            assert_eq!(third.connection.alpn(), READY);
            assert_eq!(third.stream.send.priority().unwrap(), 8);
            assert!(third.reused);
            roundtrip(third, b"third").await;
            // A closed cached connection is replaced, without replaying bytes.
            let active = pool.open_class(server.addr(), 2).await.unwrap();
            assert_eq!(active.stream.send.priority().unwrap(), -8);
            pool.peers.lock().await.clear();
            let closed = pool.open(server.addr()).await.unwrap();
            assert_ne!(active.connection.stable_id(), closed.connection.stable_id());
            roundtrip(active, b"still running").await;
            let old = closed.connection.stable_id();
            closed.connection.close(0u32.into(), b"test reconnect");
            drop(closed);
            let (fresh, sibling) = tokio::join!(pool.open(server.addr()), pool.open(server.addr()));
            let (fresh, sibling) = (fresh.unwrap(), sibling.unwrap());
            assert_ne!(fresh.connection.stable_id(), old);
            assert_eq!(fresh.connection.stable_id(), sibling.connection.stable_id());
            assert_ne!(fresh.reused, sibling.reused);
            tokio::join!(roundtrip(fresh, b"fresh"), roundtrip(sibling, b"sibling"));
            client.close().await;
            router.shutdown().await.unwrap();
            echo.abort();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn silent_cached_peer_is_replaced_before_application_data() {
        #[derive(Debug)]
        struct Silent;
        impl ProtocolHandler for Silent {
            async fn accept(&self, connection:Connection) -> Result<(), AcceptError> {
                // Keep the connection alive and never answer the readiness frame.
                connection.closed().await;
                Ok(())
            }
        }
        tokio::time::timeout(Duration::from_secs(12),async {
            let server=endpoint().await;
            let router=Router::builder(server.clone()).accept(READY,Silent).spawn();
            let client=endpoint().await;
            let pool=Pool::new(client.clone());
            let first=pool.open(server.addr()).await.unwrap();
            let next=pool.open(server.addr()).await.unwrap();
            assert!(!next.reused);
            assert_ne!(first.connection.stable_id(),next.connection.stable_id());
            assert!(first.connection.close_reason().is_none());
            client.close().await;
            router.shutdown().await.unwrap();
        }).await.unwrap();
    }

    // The native phone core: v1 only, refuses a stream without a header, and
    // closes a connection that has had no streams for a while.
    #[derive(Debug, Clone)]
    struct Phone { idle: Duration, silent: Arc<std::sync::atomic::AtomicBool>, accepted: Arc<AtomicUsize> }
    impl ProtocolHandler for Phone {
        async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
            self.accepted.fetch_add(1, Ordering::SeqCst);
            let mut held = vec![];
            while let Ok(next) = tokio::time::timeout(self.idle, connection.accept_bi()).await {
                let Ok((mut send, mut recv)) = next else { return Ok(()) };
                if self.silent.load(Ordering::SeqCst) { held.push((send, recv)); continue; }
                tokio::spawn(async move {
                    let mut header = [0; 4];
                    if recv.read_exact(&mut header).await.is_err() { return; }
                    let rest = recv.read_to_end(1024).await.unwrap();
                    send.write_all(&[&header[..], &rest].concat()).await.unwrap();
                    send.finish().unwrap();
                    let _ = send.stopped().await;
                });
            }
            connection.close(0u32.into(), b"idle native transport");
            Ok(())
        }
    }

    async fn phone(idle: Duration) -> (Router, Phone, Arc<Pool>, EndpointAddr) {
        use iroh::address_lookup::memory::MemoryLookup;
        let server = endpoint().await;
        let phone = Phone { idle, silent: Default::default(), accepted: Default::default() };
        let address = server.addr();
        let router = Router::builder(server).accept(MULTI, phone.clone()).spawn();
        let client = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
            .address_lookup(MemoryLookup::from_endpoint_info([address.clone()])).bind().await.unwrap();
        (router, phone, Arc::new(Pool::new(client)), address)
    }

    #[tokio::test]
    async fn aged_or_lossy_phone_connection_is_checked_instead_of_redialled() {
        tokio::time::timeout(Duration::from_secs(12), async {
            let (router, phone, pool, address) = phone(Duration::from_secs(10)).await;
            let first = pool.open(address.clone()).await.unwrap();
            let id = first.connection.stable_id();
            roundtrip(first, b"first").await;
            let slot = pool.slot(address.id).await.unwrap();
            for lossy in [false, true] {
                {
                    let mut peer = slot.peer.lock().await;
                    if lossy { peer.health.route = b'?'; }
                    else { peer.health.confirmed = Instant::now().checked_sub(TRUST * 2); }
                }
                let next = pool.open(address.clone()).await.unwrap();
                assert!(next.reused);
                assert_eq!(next.connection.stable_id(), id);
                assert!(slot.peer.lock().await.health.trusted(&next.connection));
                roundtrip(next, b"still here").await;
            }
            // Without an answer the same suspicion must still lead to a dial.
            phone.silent.store(true, Ordering::SeqCst);
            slot.peer.lock().await.health.confirmed = None;
            let next = pool.open(address).await.unwrap();
            assert!(!next.reused);
            assert_ne!(next.connection.stable_id(), id);
            pool.endpoint.close().await;
            router.shutdown().await.unwrap();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn phone_in_use_stays_connected_and_a_lost_connection_is_replaced_early() {
        tokio::time::timeout(Duration::from_secs(12), async {
            let (router, phone, pool, address) = phone(BEAT * 5).await;
            let opened = pool.open_class(address.clone(), 1).await.unwrap();
            let id = opened.connection.stable_id();
            pool.note_use(&opened, 1).await;
            pool.note_use(&opened, 1).await;
            roundtrip(opened, b"taps").await;
            tokio::time::sleep(BEAT * 12).await;
            let opened = pool.open_class(address.clone(), 1).await.unwrap();
            assert!(opened.reused);
            assert_eq!(opened.connection.stable_id(), id);
            assert_eq!(phone.accepted.load(Ordering::SeqCst), 1);
            opened.connection.close(0u32.into(), b"test loss");
            drop(opened);
            tokio::time::sleep(BEAT * 4).await;
            let opened = pool.open_class(address.clone(), 1).await.unwrap();
            assert!(opened.reused, "the keeper should have dialled already");
            assert_eq!(phone.accepted.load(Ordering::SeqCst), 2);
            roundtrip(opened, b"tap again").await;
            // Demand over: the phone closes the idle connection and may sleep.
            let slot = pool.slot(address.id).await.unwrap();
            slot.demand.lock().unwrap().until = None;
            tokio::time::sleep(BEAT * 12).await;
            assert!(slot.peer.lock().await.connection.as_ref().unwrap().close_reason().is_some());
            assert!(!slot.demand.lock().unwrap().kept);
            assert_eq!(phone.accepted.load(Ordering::SeqCst), 2);
            pool.endpoint.close().await;
            router.shutdown().await.unwrap();
        }).await.unwrap();
    }

    /// A phone that can be reached on a direct path of ours as well.
    struct Reachable { pool: Arc<Pool>, ours: Arc<direct::Direct>, target: EndpointId, listener: TcpListener, _phone: [Router; 2] }

    impl Reachable {
        async fn new(idle: Duration) -> Self {
            use iroh::address_lookup::memory::MemoryLookup;
            let discovery = direct::tests::local_discovery().await;
            let (far, near) = (SecretKey::generate(), SecretKey::generate());
            let open = |key: &SecretKey, lookup| Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
                .address_lookup(lookup).secret_key(key.clone()).bind();
            let server = open(&far, MemoryLookup::new()).await.unwrap();
            let client = open(&near, MemoryLookup::from_endpoint_info([server.addr()])).await.unwrap();
            let attach = |endpoint: &Endpoint, key| direct::Direct::bind(endpoint.clone(), key, vec![MULTI.to_vec()],
                lan_hints::transport(), discovery.clone());
            let theirs = attach(&server, far).await.unwrap();
            let ours = attach(&client, near).await.unwrap();
            let phone = Phone { idle, silent: Default::default(), accepted: Default::default() };
            let ordinary = Router::builder(server.clone()).accept(MULTI, phone.clone())
                .accept(direct::ALPN, Meet(theirs.clone())).spawn();
            let carrier = Router::builder(theirs.carrier().clone()).accept(MULTI, phone).spawn();
            let mut dialer = lan_hints::Dialer::from(client);
            dialer.direct = Some(ours.clone());
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            Self { pool: Arc::new(Pool::new(dialer)), ours, target: server.id(), listener, _phone: [ordinary, carrier] }
        }

        async fn ask(&self, magic: &[u8; 4], flags: u32) -> (TcpStream, tokio::task::JoinHandle<Result<()>>) {
            let mut caller = TcpStream::connect(self.listener.local_addr().unwrap()).await.unwrap();
            let (socket, _) = self.listener.accept().await.unwrap();
            let mut request = [0u8; 104];
            request[..4].copy_from_slice(magic);
            request[4..36].fill(7);
            request[36..100].copy_from_slice(self.target.to_string().as_bytes());
            request[100..].copy_from_slice(&(5000 | flags).to_be_bytes());
            caller.write_all(&request).await.unwrap();
            (caller, tokio::spawn(local_stream(socket, self.pool.clone(), [7; 32])))
        }

        async fn answer(&self, magic: &[u8; 4], flags: u32) -> String {
            let (mut caller, _task) = self.ask(magic, flags).await;
            let mut answer = [0u8; 3];
            caller.read_exact(&mut answer).await.unwrap();
            String::from_utf8(answer.to_vec()).unwrap()
        }

        async fn nearby(&self) -> String { self.answer(b"WVQ1", 0).await }
    }

    // The caller took a detour and gave up on this dial. That must still lead
    // to a direct path, and a phone whose idle connection has ended must be
    // dialled on it again.
    #[tokio::test]
    async fn an_abandoned_dial_leads_to_a_direct_path_that_later_dials_use() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let phone = Reachable::new(Duration::from_millis(300)).await;
            let pool = &phone.pool;
            assert_eq!(phone.nearby().await, "O?0");
            assert!(pool.peers.lock().await.is_empty(), "a question must not dial");
            let slot = pool.slot(phone.target).await.unwrap();
            let busy = slot.peer.lock().await;
            let (caller, task) = phone.ask(b"WVH1", 0).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(caller);
            assert!(task.await.unwrap().is_err());
            drop(busy);
            while phone.nearby().await != "OW0" { tokio::time::sleep(Duration::from_millis(50)).await; }
            // Long enough for the phone to end every connection.
            tokio::time::sleep(Duration::from_millis(1200)).await;
            assert!(slot.peer.lock().await.connection.as_ref().is_none_or(|c| c.close_reason().is_some()));
            assert_eq!(phone.nearby().await, "OW0");
            let opened = pool.open_class(EndpointAddr::new(phone.target), 1).await.unwrap();
            assert!(!opened.reused && carried(&opened.connection));
            roundtrip(opened, b"taps").await;
        }).await.unwrap();
    }

    // A path exists for a while before streams use it. A caller told otherwise
    // would keep its session on the longer connection.
    #[tokio::test]
    async fn callers_learn_which_connection_carries_them_and_not_which_path_exists() {
        tokio::time::timeout(Duration::from_secs(20), async {
            let phone = Reachable::new(Duration::from_secs(15)).await;
            let slot = phone.pool.slot(phone.target).await.unwrap();
            // Keep the change-over back that the first stream would start.
            slot.improving.store(true, Ordering::SeqCst);
            assert_eq!(phone.answer(b"WVH1", ASKS_PATH).await, "OD0");
            phone.ours.establish(phone.target).await.unwrap();
            assert!(phone.ours.available(phone.target));
            assert_eq!(phone.nearby().await, "O?0");
            assert_eq!(phone.answer(b"WVH1", ASKS_PATH).await, "OD1");
            let improving = tokio::spawn(improve(Arc::downgrade(&phone.pool), Arc::downgrade(&slot), phone.target));
            while phone.nearby().await != "OW0" { tokio::time::sleep(Duration::from_millis(20)).await; }
            assert_eq!(phone.answer(b"WVH1", ASKS_PATH).await, "OW1");
            // A caller from before this question knows no such answer.
            assert_eq!(phone.answer(b"WVH1", 0).await, "OD1");
            // The path is lost and streams are back on the ordinary connection.
            direct::tests::sever(&phone.ours, phone.target);
            while slot.peer.lock().await.connection.as_ref().is_some_and(carried) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(phone.answer(b"WVH1", ASKS_PATH).await, "OD1");
            improving.abort();
        }).await.unwrap();
    }

    #[test]
    fn occasional_status_samples_do_not_keep_a_phone_awake() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut demand = Demand::default();
        assert!(!demand.note(0, at(0)));
        assert!(!demand.note(0, at(80)));
        assert_eq!(demand.until, None);
        assert!(demand.note(0, at(120)));
        assert_eq!(demand.until, Some(at(120) + WARM_REPEAT));
        assert!(!demand.note(1, at(121)));
        assert!(!demand.note(0, at(122)));
        assert_eq!(demand.until, Some(at(121) + WARM_CONTROL));
    }

    // Losing one address must not discard connections that still work.
    #[tokio::test]
    async fn address_change_keeps_answering_peers_and_drops_silent_ones() {
        tokio::time::timeout(Duration::from_secs(12), async {
            let (router, phone, pool, address) = phone(Duration::from_secs(10)).await;
            let id = pool.open(address.clone()).await.unwrap().connection.stable_id();
            let slot = pool.slot(address.id).await.unwrap();
            pool.recheck().await;
            tokio::time::sleep(CHECK_WAIT / 2).await;
            assert_eq!(slot.peer.lock().await.connection.as_ref().unwrap().stable_id(), id);
            phone.silent.store(true, Ordering::SeqCst);
            pool.recheck().await;
            tokio::time::sleep(CHECK_WAIT * 2).await;
            assert!(slot.peer.lock().await.connection.is_none());
            pool.endpoint.close().await;
            router.shutdown().await.unwrap();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn old_receiver_uses_independent_connections() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let (router, server, echo) = fixture(false).await;
            let client = endpoint().await;
            let pool = Pool::new(client.clone());
            let a = pool.open(server.addr()).await.unwrap();
            let slot = pool.slot(server.id()).await.unwrap();
            let expiry = slot.peer.lock().await.legacy_until.unwrap();
            let next = || async {
                // A sibling's pending legacy handshake must not own the slot.
                assert!(slot.peer.try_lock().is_ok());
                pool.open(server.addr()).await.unwrap()
            };
            let (b, c) = tokio::join!(next(), next());
            assert_eq!(slot.peer.lock().await.legacy_until, Some(expiry));
            assert_ne!(a.connection.stable_id(), b.connection.stable_id());
            assert_ne!(b.connection.stable_id(), c.connection.stable_id());
            assert!(!a.reused && !b.reused && !c.reused);
            tokio::join!(roundtrip(a, b"one"), roundtrip(b, b"two"), roundtrip(c, b"three"));
            client.close().await;
            router.shutdown().await.unwrap();
            echo.abort();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn legacy_client_can_dial_a_dual_protocol_receiver() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let (router, server, echo) = fixture(true).await;
            let client = endpoint().await;
            let connection = client.connect(server.addr(), MULTI).await.unwrap();
            roundtrip(Opened::start(connection, server.id(), false, 0).await.unwrap(), b"v1 client").await;
            let connection = client.connect(server.addr(), LEGACY).await.unwrap();
            roundtrip(Opened::start(connection, server.id(), false, 0).await.unwrap(), b"old client").await;
            client.close().await;
            router.shutdown().await.unwrap();
            echo.abort();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn queued_opens_share_a_failed_dial_but_new_requests_can_retry() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let (router, server, echo) = fixture(true).await;
            let client = endpoint().await;
            let pool = Pool::new(client.clone());
            // Minimal endpoints have no discovery service. The first wave
            // lacks the address; the next caller supplies it explicitly.
            let missing = EndpointAddr::new(server.id());
            let (a, b) = tokio::join!(pool.open(missing.clone()), pool.open(missing));
            assert!(a.is_err() && b.is_err());
            let slot = pool.slot(server.id()).await.unwrap();
            assert_eq!(slot.failed_dials.load(Ordering::Acquire), 1);
            roundtrip(pool.open(server.addr()).await.unwrap(), b"retry").await;
            client.close().await;
            router.shutdown().await.unwrap();
            echo.abort();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn local_broker_roundtrip_reports_reuse() {
        use iroh::address_lookup::memory::MemoryLookup;
        tokio::time::timeout(Duration::from_secs(15), async {
            let (router, server, echo) = fixture(true).await;
            let lookup = MemoryLookup::from_endpoint_info([server.addr()]);
            let endpoint = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled).address_lookup(lookup).bind().await.unwrap();
            let pool = Arc::new(Pool::new(endpoint.clone()));
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            for reused in [b'0', b'1'] {
                let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
                let (socket, _) = listener.accept().await.unwrap();
                let task = tokio::spawn(local_stream(socket, pool.clone(), [7; 32]));
                let mut request = [0u8; 104];
                request[..4].copy_from_slice(MAGIC);
                request[4..36].fill(7);
                request[36..100].copy_from_slice(server.id().to_string().as_bytes());
                request[100..].copy_from_slice(&5000u32.to_be_bytes());
                let start = Instant::now();
                client.write_all(&request).await.unwrap();
                let mut ack = [0u8; 3];
                client.read_exact(&mut ack).await.unwrap();
                assert_eq!(ack[0], b'O');
                assert_eq!(ack[2], reused);
                println!("loopback broker reused={} open_us={}", reused == b'1', start.elapsed().as_micros());
                client.write_all(b"broker payload").await.unwrap();
                client.shutdown().await.unwrap();
                let mut reply = Vec::new();
                client.read_to_end(&mut reply).await.unwrap();
                assert_eq!(reply, b"broker payload");
                task.await.unwrap().unwrap();
            }
            endpoint.close().await;
            router.shutdown().await.unwrap();
            echo.abort();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn invalid_local_token_never_dials() {
        let endpoint = endpoint().await;
        let pool = Arc::new(Pool::new(endpoint.clone()));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (socket, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 104];
        request[..4].copy_from_slice(MAGIC);
        client.write_all(&request).await.unwrap();
        assert!(local_stream(socket, pool.clone(), [1; 32]).await.is_err());
        assert!(pool.peers.lock().await.is_empty());
        endpoint.close().await;
    }

    #[test]
    fn proxy_urls_are_http_only_and_never_accept_credentials() {
        for value in ["http://127.0.0.1:8080", "https://proxy.example:8443", "HTTP://[::1]:3128/"] {
            assert!(parse_proxy_url(value.as_bytes()).is_ok(), "{value}");
        }
        assert_eq!(parse_proxy_url(b"HTTP://127.0.0.1:8080").unwrap(), "http://127.0.0.1:8080");
        for value in ["", "socks5://127.0.0.1:1080", "http://user:secret@127.0.0.1:8080",
            "http://user@127.0.0.1:8080", "http://", "http:///proxy", "http://127.0.0.1:8080/ x"] {
            assert!(parse_proxy_url(value.as_bytes()).is_err(), "{value}");
        }
        let error = format!("{:#}", parse_proxy_url(b"http://user:secret@127.0.0.1:8080").unwrap_err());
        assert!(!error.contains("secret") && !error.contains("user"));
        assert!(parse_proxy_url(&vec![b'x'; MAX_PROXY_URL + 1]).is_err());
        let prefix = "http://127.0.0.1:8080/";
        let max = format!("{prefix}{}", "a".repeat(MAX_PROXY_URL - prefix.len()));
        assert_eq!(max.len(), MAX_PROXY_URL);
        assert!(parse_proxy_url(max.as_bytes()).is_ok());
    }

    #[tokio::test]
    async fn isolated_proxy_endpoint_uses_http_connect_and_has_no_direct_sockets() {
        tokio::time::timeout(Duration::from_secs(15), async {
            let direct = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let direct_addr = direct.local_addr().unwrap();
            let relay_text = format!("https://{direct_addr}/");
            let relay_map = RelayMap::try_from_iter([relay_text.as_str()]).unwrap();
            let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
            let endpoint = route_endpoint(RouteKind::Proxy, Some(&proxy_url), Some(&relay_map))
                .await.unwrap();
            assert!(endpoint.bound_sockets().is_empty(), "proxy route must not bind UDP sockets");
            let target = SecretKey::generate().public();
            let address = EndpointAddr::from_parts(target,
                relay_map.urls::<Vec<_>>().into_iter().map(TransportAddr::Relay));
            let dial = tokio::spawn({
                let endpoint = endpoint.clone();
                async move { endpoint.connect(address, READY).await }
            });
            let (mut proxy_client, _) = tokio::time::timeout(Duration::from_secs(8), proxy.accept())
                .await.unwrap().unwrap();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while request.len() < 4096 {
                tokio::time::timeout(Duration::from_secs(3), proxy_client.read_exact(&mut byte))
                    .await.unwrap().unwrap();
                request.push(byte[0]);
                if request.ends_with(b"\r\n\r\n") { break; }
            }
            let head = String::from_utf8_lossy(&request);
            assert!(head.starts_with(&format!("CONNECT {direct_addr} ")), "proxy saw {head:?}");
            assert!(matches!(tokio::time::timeout(Duration::from_millis(250), direct.accept()).await, Err(_)),
                "proxy route opened a direct TCP connection");
            drop(proxy_client);
            dial.abort();
            let _ = dial.await;
            assert!(matches!(tokio::time::timeout(Duration::from_millis(100), direct.accept()).await, Err(_)));
            assert!(endpoint.bound_sockets().is_empty());
            endpoint.close().await;
        }).await.unwrap();
    }

    #[tokio::test]
    async fn isolated_route_pools_are_bounded_reused_and_use_fresh_keys() {
        tokio::time::timeout(Duration::from_secs(40), async {
            let routes = RoutePools::with_limit(2);
            let first = routes.pool(RouteKind::Proxy, Some("http://127.0.0.1:1")).await.unwrap();
            let first_id = first.endpoint.id();
            drop(first);
            tokio::time::sleep(Duration::from_millis(10)).await;
            let relay = routes.pool(RouteKind::Relay, None).await.unwrap();
            let relay_id = relay.endpoint.id();
            assert_ne!(relay_id, first_id);
            drop(relay);
            let again = routes.pool(RouteKind::Relay, None).await.unwrap();
            assert_eq!(again.endpoint.id(), relay_id);
            drop(again);
            tokio::time::sleep(Duration::from_millis(10)).await;
            let direct = routes.pool(RouteKind::Direct, None).await.unwrap();
            let direct_id = direct.endpoint.id();
            assert_ne!(direct_id, first_id);
            assert_ne!(direct_id, relay_id);
            {
                let entries = routes.entries.lock().await;
                assert_eq!(entries.len(), 2);
                assert!(!entries.contains_key(&RouteKey::Proxy("http://127.0.0.1:1".into())));
                assert!(entries.contains_key(&RouteKey::Relay));
                assert!(entries.contains_key(&RouteKey::Direct));
            }
            // A held pool is busy and cannot be evicted; a new egress must fail
            // while every cached pool is in use.
            let relay_hold = routes.pool(RouteKind::Relay, None).await.unwrap();
            let direct_hold = direct.clone();
            drop(direct);
            assert!(routes.pool(RouteKind::Proxy, Some("http://127.0.0.1:2")).await.is_err());
            drop(relay_hold);
            drop(direct_hold);
            let second = routes.pool(RouteKind::Proxy, Some("http://127.0.0.1:2")).await.unwrap();
            assert_ne!(second.endpoint.id(), first_id);
            {
                let entries = routes.entries.lock().await;
                assert_eq!(entries.len(), 2);
                assert!(entries.contains_key(&RouteKey::Proxy("http://127.0.0.1:2".into())));
            }
            drop(second);
            let endpoints: Vec<_> = {
                let mut entries = routes.entries.lock().await;
                entries.drain().map(|(_, entry)| entry.pool.endpoint.endpoint.clone()).collect()
            };
            for endpoint in endpoints { endpoint.close().await; }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn forced_direct_route_reuses_isolated_connection_and_key() {
        use iroh::address_lookup::memory::MemoryLookup;
        tokio::time::timeout(Duration::from_secs(20), async {
            let (router, server, echo) = fixture(true).await;
            let lookup = MemoryLookup::from_endpoint_info([server.addr()]);
            let endpoint = Endpoint::builder(presets::Minimal)
                .relay_mode(RelayMode::Disabled).address_lookup(lookup).bind().await.unwrap();
            let main_id = endpoint.id();
            let pool = Arc::new(Pool::new(endpoint.clone()));
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            for expected in [b'0', b'1'] {
                let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
                let (socket, _) = listener.accept().await.unwrap();
                let task = tokio::spawn(local_stream(socket, pool.clone(), [7; 32]));
                let mut request = [0u8; 104];
                request[..4].copy_from_slice(DIRECT_MAGIC);
                request[4..36].fill(7);
                request[36..100].copy_from_slice(server.id().to_string().as_bytes());
                request[100..].copy_from_slice(&5000u32.to_be_bytes());
                client.write_all(&request).await.unwrap();
                let mut ack = [0u8; 3];
                client.read_exact(&mut ack).await.unwrap();
                assert_eq!(&ack, &[b'O', b'D', expected]);
                client.write_all(b"direct").await.unwrap();
                client.shutdown().await.unwrap();
                let mut reply = Vec::new();
                client.read_to_end(&mut reply).await.unwrap();
                assert_eq!(reply, b"direct");
                task.await.unwrap().unwrap();
            }
            let route_id = {
                let entries = pool.routes.entries.lock().await;
                let entry = entries.get(&RouteKey::Direct).expect("direct route pool");
                assert_eq!(entries.len(), 1);
                entry.pool.endpoint.id()
            };
            assert_ne!(route_id, main_id);
            let warm = pool.open(server.addr()).await.unwrap();
            let (selected, direct) = pool.open_route(RouteKind::Direct, None, server.id(), 0).await.unwrap();
            assert!(Arc::ptr_eq(&pool, &selected));
            assert!(direct.reused);
            assert_eq!(direct.connection.stable_id(), warm.connection.stable_id());
            endpoint.close().await;
            router.shutdown().await.unwrap();
            echo.abort();
        }).await.unwrap();
    }

    #[tokio::test]
    async fn new_route_magics_keep_auth_and_reject_invalid_proxy_urls_before_dialling() {
        let endpoint = endpoint().await;
        let pool = Arc::new(Pool::new(endpoint.clone()));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let target = SecretKey::generate().public().to_string();
        async fn rejected(pool: Arc<Pool>, listener: &TcpListener, magic: &[u8; 4],
            token: [u8; 32], target: &str, extension: Vec<u8>) -> bool {
            let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let mut header = [0u8; 104];
            header[..4].copy_from_slice(magic);
            header[4..36].copy_from_slice(&token);
            header[36..100].copy_from_slice(target.as_bytes());
            header[100..].copy_from_slice(&5000u32.to_be_bytes());
            client.write_all(&header).await.unwrap();
            if !extension.is_empty() { client.write_all(&extension).await.unwrap(); }
            let _ = client.shutdown().await;
            let task = tokio::spawn(local_stream(socket, pool.clone(), [7; 32]));
            let result = tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
            assert!(result.is_err());
            assert!(pool.routes.entries.lock().await.is_empty());
            assert!(pool.peers.lock().await.is_empty());
            true
        }
        fn framed(url: &str) -> Vec<u8> {
            let mut bytes = (url.len() as u16).to_be_bytes().to_vec();
            bytes.extend_from_slice(url.as_bytes());
            bytes
        }
        assert!(rejected(pool.clone(), &listener, PROXY_MAGIC, [9; 32], &target,
            framed("http://127.0.0.1:8080")).await);
        assert!(rejected(pool.clone(), &listener, PROXY_MAGIC, [7; 32], &target, [0, 0].to_vec()).await);
        assert!(rejected(pool.clone(), &listener, PROXY_MAGIC, [7; 32], &target, [2, 1].to_vec()).await);
        assert!(rejected(pool.clone(), &listener, PROXY_MAGIC, [7; 32], &target,
            framed("http://u:p@127.0.0.1:8080")).await);
        assert!(rejected(pool.clone(), &listener, RELAY_MAGIC, [9; 32], &target, Vec::new()).await);
        assert!(rejected(pool.clone(), &listener, DIRECT_MAGIC, [9; 32], &target, Vec::new()).await);
        assert!(pool.routes.entries.lock().await.is_empty());
        assert!(pool.peers.lock().await.is_empty());
        endpoint.close().await;
    }
}
