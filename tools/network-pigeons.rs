//! Weviar's resident Pigeons-compatible transport. Built inside the pinned
//! Pigeons v0.2.4 package so the upstream Iroh dependency graph stays locked.
//! Every stream is still an independent byte tunnel to the existing Weviar
//! gateway. Neither QUIC identity nor connection reuse grants member access.
use anyhow::{bail, ensure, Context, Result};
use iroh::{Watcher, Endpoint, EndpointAddr, EndpointId, RelayMap, SecretKey, TransportAddr,
    endpoint::{presets, Connection, RecvStream, RelayMode, SendStream},
    protocol::{AcceptError, ProtocolHandler, Router}};
use std::{collections::HashMap, io::{self, Write}, net::Ipv4Addr, path::{Path, PathBuf},
    pin::Pin, sync::{Arc, atomic::{AtomicUsize, Ordering}}, task::{Context as TaskContext, Poll},
    time::{Duration, Instant}};
use tokio::{io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{TcpListener, TcpStream}, sync::{Mutex, Semaphore}};
use tokio_stream::StreamExt as LanStreamExt;

#[path = "../weviar_lan_hints.rs"]
mod lan_hints;
#[path = "../weviar_session.rs"]
mod session;

const LEGACY: &[u8] = b"/pigeons/0";
// Only mutually negotiated v3 peers retain a session across connections.
const SESSION: &[u8] = b"/weviar/pigeons/3";
const READY: &[u8] = b"/weviar/pigeons/2";
const MULTI: &[u8] = b"/weviar/pigeons/1";
const MAGIC: &[u8; 4] = b"WVN1";
const MAX_PEERS: usize = 128;
const MAX_STREAMS: usize = 96;
const DIAL_TIMEOUT: Duration = Duration::from_secs(23);
const LEGACY_HINT: Duration = Duration::from_secs(60);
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

    fn reuse_budget(&self, connection:&Connection) -> Option<Duration> {
        if connection.alpn() != READY && connection.alpn() != SESSION {
            // Older receivers have no readiness frame. Do not indefinitely
            // extend their reuse lifetime on a successful local open_bi.
            if self.confirmed?.elapsed() > Duration::from_secs(20)
                || self.route != route(connection) || connection.stats().lost_packets > self.lost {
                return None;
            }
        }
        Some((self.rtt.saturating_mul(5) + self.jitter.saturating_mul(4))
            .clamp(Duration::from_secs(1),Duration::from_secs(4)))
    }
}

#[derive(Default)]
struct Slot {
    peer: Mutex<Peer>,
    repairing: Mutex<Option<session::PathProof>>,
    failed_dials: AtomicUsize,
}
struct Pool {
    endpoint: lan_hints::Dialer,
    peers: Mutex<HashMap<EndpointId, (Instant, Arc<Slot>)>>,
    paths: session::BulkPaths,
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
        Self { endpoint: endpoint.into(), peers: Mutex::new(HashMap::new()), paths: session::BulkPaths::default() }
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
                let budget = peer.health.reuse_budget(&connection);
                drop(peer);
                // Waiting for stream credit must not lock out sibling opens.
                let id = connection.stable_id();
                if let Some(wait) = budget.filter(|_| connection.close_reason().is_none()) {
                    if let Ok(Ok(opened)) = tokio::time::timeout(wait,
                        Opened::start(connection, target, true, class)).await {
                        if matches!(opened.connection.alpn(), READY | SESSION) {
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
        let opts = iroh::endpoint::ConnectOptions::new()
            .with_additional_alpns(vec![READY.to_vec(), MULTI.to_vec(), LEGACY.to_vec()]);
        let connection = self.endpoint.begin(address, SESSION, opts).await?.await?;
        let multi = matches!(connection.alpn(), SESSION | READY | MULTI);
        Ok((connection, multi))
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
            TransportAddr::Ip(_) => b'D',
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
    let class = match &header[..4] {
        b"WVH1" => 1, b"WVB1" => 2, m if m == MAGIC => 0,
        _ => bail!("invalid local broker request"),
    };
    let target: EndpointId = std::str::from_utf8(&header[36..100])?.parse()?;
    ensure!(target != pool.endpoint.id(), "local broker target is self");
    let millis = u32::from_be_bytes(header[100..].try_into().unwrap());
    ensure!(millis > 0, "empty broker deadline");
    let budget = Duration::from_millis(u64::from(millis)).min(DIAL_TIMEOUT);
    // A caller with a shorter relay deadline or a closed local connection
    // must not leave an abandoned network dial running in the broker.
    let mut early = [0u8; 1];
    let result = tokio::select! {
        result = tokio::time::timeout(budget, pool.open_class(EndpointAddr::new(target), class)) => result,
        _ = socket.read(&mut early) => bail!("local broker client closed or sent early bytes"),
    };
    let opened = match result {
        Ok(Ok(opened)) => opened,
        _ => {
            let _ = socket.write_all(b"E??").await;
            bail!("peer connection failed");
        }
    };
    socket.write_all(&[b'O', route(&opened.connection), if opened.reused { b'1' } else { b'0' }]).await?;
    // Retain connection ownership until forwarding completes, even if the
    // cached reference was evicted in the meantime.
    if let Some(ticket) = opened.ticket {
        return session::outgoing(socket, pool, opened.connection, opened.stream, ticket, class).await;
    }
    let _connection = opened.connection;
    bridge(socket, opened.stream).await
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
    let endpoint = lan_hints::bind(broker.parent().context("broker parent missing")?,
        secret.public(), || network_builder(secret.clone())).await?;
    let connections = Arc::new(Semaphore::new(MAX_PEERS));
    let streams = Arc::new(Semaphore::new(MAX_STREAMS));
    let old = Ingress { port, multi: false, connections, streams };
    let new = Ingress { multi: true, ..old.clone() };
    let sessions = session::Ingress::new(port, new.connections.clone(), new.streams.clone());
    let router = Router::builder(endpoint.endpoint.clone()).accept(SESSION, sessions)
        .accept(READY, new.clone()).accept(MULTI, new).accept(LEGACY, old).spawn();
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
                    // Do not close active streams on a network change.
                    pool.peers.lock().await.clear();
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
}
