//! Account-local hints for reconnecting known endpoints after a restart.
//! Shared with the desktop broker. No discovery broadcasts or background dials.
//! Iroh still verifies the requested endpoint. Membership and account checks
//! are always performed above this transport, independently of these hints.
use super::LanStreamExt;
use anyhow::Result;
use iroh::{
    address_lookup::memory::MemoryLookup,
    endpoint::{
        AfterHandshakeOutcome, BeforeConnectOutcome, Builder, ConnectOptions, Connection, EndpointHooks,
        LocalTransportAddr, PathEvent, Side,
    },
    Endpoint, EndpointAddr, EndpointId, TransportAddr, Watcher,
};
use std::{
    collections::BTreeMap,
    future::Future,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::watch;

const TTL: u64 = 24 * 3600;
const LIMIT: usize = 128;
const RETURN_TTL: u64 = 60;
const FILE: &str = "lan-hints-v1";

// Use the same flow-control envelope on both kinds of endpoint. The stock
// 1,250,000-byte stream window limits a single direction to ~8 MB/s at 150 ms
// even with spare capacity. Credits grow with consumption, not preallocation.
// Bound aggregate credit as well, so stalled streams cannot each fill a
// whole connection's worth of memory.
pub(super) fn transport() -> iroh::endpoint::QuicTransportConfig {
    const MIB: u32 = 1 << 20;
    let stream = if cfg!(target_os = "android") { 4 } else { 8 } * MIB;
    iroh::endpoint::QuicTransportConfig::builder()
        .stream_receive_window(stream.into())
        .receive_window((4 * stream).into())
        .send_window(u64::from(2 * stream))
        .build()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_private() || a.is_loopback(),
        IpAddr::V6(a) => a.is_unique_local() || a.is_loopback(),
    }
}

#[derive(Clone, Copy)]
struct Hint {
    local: IpAddr,
    remote: SocketAddr,
    seen: u64,
}

impl Hint {
    fn valid(self, time: u64) -> bool {
        local_ip(self.local)
            && local_ip(self.remote.ip())
            && self.local.is_ipv4() == self.remote.is_ipv4()
            && self.local.is_loopback() == self.remote.ip().is_loopback()
            && self.remote.port() >= 1024
            && time.checked_sub(self.seen).is_some_and(|age| age < TTL)
    }

    fn recent_return(self, time: u64) -> bool {
        time.checked_sub(self.seen).is_some_and(|age| age < RETURN_TTL)
    }
}

#[derive(Clone, Default)]
struct Book {
    ports: [u16; 2],
    peers: BTreeMap<EndpointId, Hint>,
}

impl Book {
    fn load(path: &Path, owner: EndpointId) -> Option<Self> {
        if !path.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let mut raw = String::new();
        std::fs::File::open(path)
            .ok()?
            .take(32769)
            .read_to_string(&mut raw)
            .ok()?;
        if raw.len() > 32768 {
            return None;
        }
        let mut lines = raw.lines();
        let mut header = lines.next()?.split_whitespace();
        if header.next()? != owner.to_string() {
            return None;
        }
        let mut book = Book::default();
        for port in &mut book.ports {
            *port = header.next()?.parse().ok()?;
            if *port < 1024 {
                *port = 0;
            }
        }
        let time = now();
        for line in lines.take(LIMIT) {
            let mut fields = line.split_whitespace();
            let id = fields.next()?.parse().ok()?;
            let hint = Hint {
                local: fields.next()?.parse().ok()?,
                remote: fields.next()?.parse().ok()?,
                seen: fields.next()?.parse().ok()?,
            };
            if id != owner && hint.valid(time) {
                book.peers.insert(id, hint);
            }
        }
        Some(book)
    }

    fn record(&mut self, id: EndpointId, hint: Hint) -> bool {
        if !hint.valid(hint.seen) {
            return false;
        }
        if self.peers.get(&id).is_some_and(|h| h.seen > hint.seen) {
            return false;
        }
        self.peers.retain(|_, h| h.valid(now()));
        if self.peers.get(&id).is_some_and(|old| {
            old.local == hint.local
                && old.remote == hint.remote
                && hint.seen.saturating_sub(old.seen) < TTL / 4
        }) {
            return false;
        }
        self.peers.insert(id, hint);
        if self.peers.len() > LIMIT {
            let oldest = *self.peers.iter().min_by_key(|(_, h)| h.seen).unwrap().0;
            self.peers.remove(&oldest);
        }
        true
    }

    fn save(&self, path: &Path, owner: EndpointId) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        writeln!(file, "{} {} {}", owner, self.ports[0], self.ports[1])?;
        for (id, h) in &self.peers {
            writeln!(file, "{id} {} {} {}", h.local, h.remote, h.seen)?;
        }
        file.persist(path)?;
        Ok(())
    }
}

struct State {
    book: Mutex<Book>,
    // The accepting side of a first join can receive a connection *before*
    // the roster permits the initial outbound sync. Keep that location in RAM
    // only, and only promote it when the node asks for this exact peer.
    incoming: Mutex<BTreeMap<EndpointId, Hint>>,
    changed: watch::Sender<()>,
    writer: Mutex<()>,
    saves: Mutex<Option<tokio::task::JoinSet<()>>>,
    owner: EndpointId,
    path: PathBuf,
    addresses: OnceLock<Box<dyn Fn() -> EndpointAddr + Send + Sync>>,
    lookup: MemoryLookup,
}

impl State {
    fn new(path: PathBuf, owner: EndpointId, book: Book) -> Self {
        Self {
            book: Mutex::new(book),
            incoming: Mutex::new(BTreeMap::new()),
            changed: watch::channel(()).0,
            writer: Mutex::new(()),
            saves: Mutex::new(Some(tokio::task::JoinSet::new())),
            owner,
            path,
            addresses: OnceLock::new(),
            lookup: MemoryLookup::with_provenance("weviar-lan"),
        }
    }

    fn remember(self: &Arc<Self>, id: EndpointId, hint: Hint) {
        if self.book.lock().is_ok_and(|mut b| b.record(id, hint)) {
            let _ = self.changed.send(());
            if let Ok(mut pending) = self.saves.lock() {
                if let Some(saves) = pending.as_mut() {
                    while saves.try_join_next().is_some() {}
                    let state = self.clone();
                    saves.spawn_blocking(move || state.save());
                }
            }
        }
    }

    // A successful first connection can be shorter than the asynchronous
    // file replacement. Do not let a retiring endpoint overwrite the next
    // owner's hints after a normal restart. No disk wait on a live dial.
    async fn finish_saves(&self) {
        let pending = self.saves.lock().ok().and_then(|mut slot| slot.take());
        if let Some(mut saves) = pending {
            while saves.join_next().await.is_some() {}
        }
    }

    fn known(&self, id: EndpointId, time: u64) -> Option<Hint> {
        self.book
            .lock()
            .ok()?
            .peers
            .get(&id)
            .copied()
            .filter(|h| h.valid(time))
    }

    fn on_interface(&self, h: Hint) -> bool {
        self.addresses
            .get()
            .is_some_and(|current| current().ip_addrs().any(|a| a.ip() == h.local))
    }

    fn candidate(self: &Arc<Self>, target: &EndpointAddr) -> Option<Hint> {
        if !target.addrs.is_empty() {
            return None;
        }
        let time = now();
        if let Some(known) = self.known(target.id, time) {
            return self.on_interface(known).then_some(known);
        }
        let hint = {
            let mut incoming = self.incoming.lock().ok()?;
            incoming.retain(|_, h| h.recent_return(time));
            let hint = *incoming.get(&target.id)?;
            if !self.on_interface(hint) {
                return None;
            }
            incoming.remove(&target.id);
            hint
        };
        self.remember(target.id, hint);
        Some(hint)
    }

    // Serialize atomic replacements without holding the lookup lock on disk I/O.
    fn save(&self) {
        let Ok(_guard) = self.writer.lock() else { return };
        let Ok(snapshot) = self.book.lock().map(|book| book.clone()) else {
            return;
        };
        let _ = snapshot.save(&self.path, self.owner);
    }

    fn selected(
        self: &Arc<Self>,
        id: EndpointId,
        local: &LocalTransportAddr,
        remote: &TransportAddr,
        inbound: bool,
    ) {
        let (LocalTransportAddr::Ip(Some(from)), TransportAddr::Ip(to)) = (local, remote) else {
            return;
        };
        let hint = Hint {
            local: *from,
            remote: *to,
            seen: now(),
        };
        if !hint.valid(hint.seen) {
            return;
        }
        if inbound && self.known(id, hint.seen).is_none() {
            let Ok(mut pending) = self.incoming.lock() else {
                return;
            };
            pending.retain(|_, h| h.recent_return(hint.seen));
            if pending.len() < LIMIT || pending.contains_key(&id) {
                pending.insert(id, hint);
            }
        } else {
            if let Ok(mut pending) = self.incoming.lock() {
                pending.remove(&id);
            }
            self.remember(id, hint);
        }
    }
}

struct Hooks(Arc<State>);
impl std::fmt::Debug for Hooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LanHints")
    }
}

impl EndpointHooks for Hooks {
    async fn before_connect(&self, target: &EndpointAddr, _: &[u8]) -> BeforeConnectOutcome {
        // Explicit destinations take precedence. Never wait behind a cache write.
        let s = &self.0;
        if let Some(h) = s.candidate(target) {
            s.lookup
                .set_endpoint_info(EndpointAddr::new(target.id).with_ip_addr(h.remote));
        } else {
            s.lookup.remove_endpoint_info(target.id);
        }
        BeforeConnectOutcome::Accept
    }

    async fn after_handshake(&self, conn: &Connection) -> AfterHandshakeOutcome {
        // After an address change the other endpoint may reach us first.
        // Key strictly by the Iroh peer, never by a forwarded tunnel's sender.
        let inbound = conn.side() == Side::Server;
        let id = conn.remote_id();
        let mut events = conn.path_events();
        for path in conn.paths().iter().filter(|p| p.is_selected()) {
            self.0
                .selected(id, path.local_addr(), path.remote_addr(), inbound);
        }
        // The first path may be a relay. The event stream owns no connection.
        let cache = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            while let Some(event) = events.next().await {
                let Some(state) = cache.upgrade() else { break };
                if let PathEvent::Selected {
                    local_addr,
                    remote_addr,
                    ..
                } = event
                {
                    state.selected(id, &local_addr, &remote_addr, inbound);
                }
            }
        });
        AfterHandshakeOutcome::accept()
    }
}

/// Keep change notifications scoped to this endpoint and its lifetime.
#[derive(Clone)]
pub(crate) struct Dialer {
    pub(crate) endpoint: Endpoint,
    /// Our own path to peers that Iroh reaches only from afar.
    pub(crate) direct: Option<Arc<super::direct::Direct>>,
    hints: Option<Arc<State>>,
}

impl From<Endpoint> for Dialer {
    fn from(endpoint: Endpoint) -> Self {
        Self {
            endpoint,
            direct: None,
            hints: None,
        }
    }
}

impl std::ops::Deref for Dialer {
    type Target = Endpoint;
    fn deref(&self) -> &Endpoint {
        &self.endpoint
    }
}

impl Dialer {
    pub(crate) async fn close(&self) {
        if let Some(direct) = &self.direct {
            direct.carrier().close().await;
        }
        self.endpoint.close().await;
        if let Some(state) = &self.hints {
            state.finish_saves().await;
        }
    }

    /// Preserve the distinction between resolution and handshake in diagnostics.
    /// An inbound QUIC connection can prove that a peer has moved while our
    /// first packet is still awaiting retransmission to its old port. Compete
    /// once on that new address, before either attempt has any application data.
    pub(crate) async fn begin(
        &self,
        target: EndpointAddr,
        protocol: &'static [u8],
        options: ConnectOptions,
    ) -> Result<impl Future<Output = Result<Connection>> + '_> {
        let id = target.id;
        let watch = self
            .hints
            .as_ref()
            .filter(|_| target.addrs.is_empty())
            .and_then(|state| {
                let changed = state.changed.subscribe();
                Some((state, changed, state.known(id, now())?.remote))
            });
        let mut initial = self
            .endpoint
            .connect_with_opts(target, protocol, options.clone())
            .await?;
        Ok(async move {
            let Some((state, mut changed, previous)) = watch else {
                return Ok(initial.await?);
            };
            let fresh = async {
                loop {
                    changed.changed().await?;
                    if let Some(h) = state
                        .known(id, now())
                        .filter(|h| h.remote != previous && state.on_interface(*h))
                    {
                        let next = EndpointAddr::new(id).with_ip_addr(h.remote);
                        return Ok::<_, anyhow::Error>(
                            self.endpoint
                                .connect_with_opts(next, protocol, options)
                                .await?
                                .await?,
                        );
                    }
                }
            };
            tokio::select! {
                biased;
                first = &mut initial => Ok(first?),
                other = fresh => match other {
                    Ok(connection) => Ok(connection),
                    Err(_) => Ok(initial.await?),
                },
            }
        })
    }
}

pub(super) async fn bind(
    dir: &Path,
    owner: EndpointId,
    build: impl Fn() -> Result<Builder>,
) -> Result<Dialer> {
    let path = dir.join(FILE);
    let file = path.clone();
    let book = tokio::task::spawn_blocking(move || Book::load(&file, owner))
        .await
        .ok()
        .flatten()
        .unwrap_or_default();
    let ports = book.ports;
    let state = Arc::new(State::new(path, owner, book));
    let builder = || {
        Ok::<_, anyhow::Error>(
            build()?
                .address_lookup(state.lookup.clone())
                .hooks(Hooks(state.clone())),
        )
    };
    let mut requested = builder()?;
    if ports[0] != 0 {
        requested = requested.bind_addr((Ipv4Addr::UNSPECIFIED, ports[0]))?;
    }
    if ports[1] != 0 {
        requested = requested.bind_addr((Ipv6Addr::UNSPECIFIED, ports[1]))?;
    }
    let ep = match requested.bind().await {
        Ok(ep) => ep,
        // A port preference must never keep a node from starting.
        Err(_) if ports != [0, 0] => builder()?.bind().await?,
        Err(e) => return Err(e.into()),
    };
    let watcher = ep.watch_addr();
    let _ = state.addresses.set(Box::new(move || watcher.clone().get()));
    let mut actual = [0; 2];
    for addr in ep.bound_sockets() {
        actual[usize::from(addr.is_ipv6())] = addr.port();
    }
    if ports != actual {
        if let Ok(mut book) = state.book.lock() {
            book.ports = actual;
        }
        let write = state.clone();
        let _ = tokio::task::spawn_blocking(move || write.save()).await;
    }
    Ok(Dialer {
        endpoint: ep,
        direct: None,
        hints: Some(state),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{endpoint::presets, RelayMode, SecretKey};

    // Pause the actual writer after a successful observation. A restart
    // must wait for it, and retired callbacks cannot overwrite the book.
    #[tokio::test]
    async fn shutdown_drains_the_last_known_address_before_rebind() {
        let dir = tempfile::tempdir().unwrap();
        let owner = SecretKey::generate().public();
        let peer = SecretKey::generate().public();
        let path = dir.path().join(FILE);
        let state = Arc::new(State::new(path.clone(), owner, Book::default()));
        let hint = Hint {
            local: Ipv4Addr::LOCALHOST.into(),
            remote: (Ipv4Addr::LOCALHOST, 16000).into(),
            seen: now(),
        };
        let guard = state.writer.lock().unwrap();
        state.remember(peer, hint);
        let closing = state.clone();
        let drain = tokio::spawn(async move { closing.finish_saves().await });
        while state.saves.lock().unwrap().is_some() {
            tokio::task::yield_now().await;
        }
        assert!(!drain.is_finished());
        drop(guard);
        drain.await.unwrap();
        state.remember(peer, Hint { remote: (Ipv4Addr::LOCALHOST, 16001).into(), ..hint });
        assert_eq!(Book::load(&path, owner).unwrap().peers[&peer].remote, hint.remote);
    }

    // A stale file or another endpoint's profile must not seed a local lookup.
    #[test]
    fn only_recent_local_routes_survive_reload() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join(FILE);
        let owner = SecretKey::generate().public();
        let peer = SecretKey::generate().public();
        let hint = Hint {
            local: Ipv4Addr::LOCALHOST.into(),
            remote: (Ipv4Addr::LOCALHOST, 16000).into(),
            seen: now(),
        };
        let mut book = Book::default();
        assert!(book.record(peer, hint));
        assert!(!book.record(peer, hint));
        book.save(&path, owner)?;
        assert!(Book::load(&path, owner).unwrap().peers.contains_key(&peer));
        assert!(Book::load(&path, peer).is_none());
        assert!(!hint.valid(hint.seen + TTL));
        assert!(!hint.valid(hint.seen - 1));
        let public = Hint {
            remote: (Ipv4Addr::new(192, 0, 2, 1), 16000).into(),
            ..hint
        };
        assert!(!book.record(peer, public));
        book.peers.get_mut(&peer).unwrap().seen -= TTL;
        book.save(&path, owner)?;
        assert!(Book::load(&path, owner).unwrap().peers.is_empty());
        Ok(())
    }

    // A lost port or broken cache must leave a functioning endpoint.
    #[tokio::test]
    async fn occupied_preference_and_corrupt_file_do_not_block_start() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join(FILE);
        let key = SecretKey::generate();
        let held = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        let port = held.local_addr()?.port();
        let open = || {
            bind(tmp.path(), key.public(), || {
                Ok(Endpoint::builder(presets::Minimal)
                    .relay_mode(RelayMode::Disabled)
                    .secret_key(key.clone()))
            })
        };
        let cached = Book {
            ports: [port, 0],
            ..Book::default()
        };
        cached.save(&path, key.public())?;
        let node = open().await?;
        assert!(node
            .bound_sockets()
            .iter()
            .any(|addr| addr.is_ipv4() && addr.port() != port));
        node.close().await;
        std::fs::write(&path, b"incomplete")?;
        let recovered = open().await?;
        assert_eq!(recovered.id(), key.public());
        recovered.close().await;
        Ok(())
    }

    // An unknown inbound connection can only supply a return address to a
    // local, identity-only dial for that exact peer during the join window.
    #[tokio::test]
    async fn return_addresses_require_local_intent_and_expire() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let owner = SecretKey::generate().public();
        let peer = SecretKey::generate().public();
        let other = SecretKey::generate().public();
        let state = Arc::new(State::new(tmp.path().join(FILE), owner, Book::default()));
        let local = Ipv4Addr::LOCALHOST;
        let _ = state.addresses.set(Box::new(move || {
            EndpointAddr::new(owner).with_ip_addr((local, 18000).into())
        }));
        let incoming = |id, port| {
            state.selected(
                id,
                &LocalTransportAddr::Ip(Some(local.into())),
                &TransportAddr::Ip((local, port).into()),
                true,
            )
        };
        incoming(peer, 16000);
        incoming(other, 16001);
        let target = EndpointAddr::new(peer);
        assert!(state
            .candidate(&target.clone().with_ip_addr((local, 17000).into()))
            .is_none());
        assert!(state.known(peer, now()).is_none());
        assert!(!state.path.exists());
        state.incoming.lock().unwrap().get_mut(&other).unwrap().seen -= RETURN_TTL;
        assert!(state.candidate(&EndpointAddr::new(other)).is_none());
        assert_eq!(state.candidate(&target).unwrap().remote.port(), 16000);
        incoming(peer, 16002);
        state.save();
        let book = Book::load(&state.path, owner).unwrap();
        assert_eq!(book.peers.len(), 1);
        assert_eq!(book.peers[&peer].remote.port(), 16002);
        Ok(())
    }

    // An explicit address or a change of the local interface must withdraw
    // the LAN candidate even if it was used on the preceding dial.
    #[tokio::test]
    async fn explicit_address_and_network_change_clear_lookup() {
        let owner = SecretKey::generate().public();
        let peer = SecretKey::generate().public();
        let local = Ipv4Addr::LOCALHOST;
        let hint = Hint {
            local: local.into(),
            remote: (local, 16000).into(),
            seen: now(),
        };
        let mut book = Book::default();
        book.record(peer, hint);
        let state = Arc::new(State::new(PathBuf::new(), owner, book));
        let addresses = Arc::new(Mutex::new(
            EndpointAddr::new(owner).with_ip_addr((local, 18000).into()),
        ));
        let routes = addresses.clone();
        let _ = state
            .addresses
            .set(Box::new(move || routes.lock().unwrap().clone()));
        let hooks = Hooks(state.clone());
        let target = EndpointAddr::new(peer);
        let explicit = target.clone().with_ip_addr((local, 17000).into());
        for (addr, expected) in [(&target, true), (&explicit, false), (&target, true)] {
            let _ = hooks.before_connect(addr, b"test").await;
            assert_eq!(state.lookup.get_endpoint_info(peer).is_some(), expected);
        }
        *addresses.lock().unwrap() = EndpointAddr::new(owner);
        let _ = hooks.before_connect(&target, b"test").await;
        assert!(state.lookup.get_endpoint_info(peer).is_none());
    }
}
