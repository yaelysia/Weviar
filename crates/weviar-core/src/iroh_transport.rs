//! Pigeons-compatible Iroh 1.5 byte transport. Member admission, NativeTunnel
//! headers and end-to-end TLS are handled above this layer; no TCP proxy lives
//! here. Address hints are never reported as observed connection paths.
use anyhow::{anyhow, ensure, Context, Result};
use iroh::{endpoint::{presets, Connection, Incoming, LocalTransportAddr, RecvStream,
        SendStream, StoppedError, TransportAddrUsage, VarInt},
    Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, TransportAddr, Watcher};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{io, net::SocketAddr, pin::Pin, task::{Context as TaskContext, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH}};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use futures_util::StreamExt as LanStreamExt;

#[path = "lan_hints.rs"]
mod lan_hints;
#[path = "direct.rs"]
pub(crate) mod direct;
pub(crate) use lan_hints::Dialer;

pub const MULTI_ALPN: &[u8] = b"/weviar/pigeons/1";
pub const PIGEONS_ALPN: &[u8] = b"/pigeons/0";

const DIAGNOSTIC_ADDRESS_LIMIT: usize = 16;

pub(crate) enum DialObservation {
    Phase(&'static str),
    Hint(Value),
    KnownAddresses(Value),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DialHint {
    pub endpoint: String,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub direct_addresses: Vec<String>,
}

impl DialHint {
    fn endpoint_addr(&self) -> Result<EndpointAddr> {
        ensure!(crate::identity::hex_id(&self.endpoint, 64), "Iroh 目标标识无效。");
        ensure!(self.direct_addresses.len() <= 8, "Iroh 地址候选超过限制。");
        let id: EndpointId = self.endpoint.parse().context("Iroh 目标标识无效。")?;
        let mut address = EndpointAddr::new(id);
        if let Some(url) = &self.relay_url {
            ensure!(!url.is_empty() && url.len() <= 2048, "Iroh 中继地址无效。");
            address = address.with_relay_url(url.parse().context("Iroh 中继地址无效。")?);
        }
        for value in &self.direct_addresses {
            ensure!(value.len() <= 128, "Iroh 直连地址无效。");
            let socket: SocketAddr = value.parse().context("Iroh 直连地址必须是 IP 与端口。")?;
            ensure!(socket.port() != 0 && !socket.ip().is_unspecified(), "Iroh 直连地址无效。");
            address = address.with_ip_addr(socket);
        }
        Ok(address)
    }
}

/// The caller owns this endpoint and persists the supplied seed. Tests use the
/// minimal preset as well as disabled relays: disabling relays alone on N0 would
/// still publish/resolve addresses using external lookup services.
pub async fn bind(secret: [u8; 32], direct_only: bool) -> Result<Endpoint> {
    Ok(configured(secret, direct_only)?.bind().await?)
}

pub(crate) async fn bind_node(secret: [u8; 32], direct_only: bool, dir: &std::path::Path) -> Result<Dialer> {
    let key = SecretKey::from_bytes(&secret);
    let mut dialer = lan_hints::bind(dir, key.public(), || configured(secret,direct_only)).await?;
    if !direct_only && direct::Direct::enabled() {
        // Optional: without it every ordinary connection works as before.
        if let Ok(path) = direct::Direct::bind(dialer.endpoint.clone(), key, vec![MULTI_ALPN.to_vec()],
            lan_hints::transport(), Default::default()).await {
            dialer.endpoint.set_alpns(vec![MULTI_ALPN.to_vec(), PIGEONS_ALPN.to_vec(), direct::ALPN.to_vec()]);
            dialer.direct = Some(path);
        }
    }
    Ok(dialer)
}

fn configured(secret: [u8; 32], direct_only: bool) -> Result<iroh::endpoint::Builder> {
    let builder = if direct_only {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    } else {
        relay_proxy(Endpoint::builder(presets::N0), std::env::var_os("WEVIAR_RELAY_PROXY"))?
    };
    Ok(builder.transport_config(lan_hints::transport())
        .secret_key(SecretKey::from_bytes(&secret)).alpns(vec![MULTI_ALPN.to_vec(), PIGEONS_ALPN.to_vec()]))
}

// Explicit opt-in: generic HTTP_PROXY settings do not change node connectivity.
// Keep parsing errors independent of the URL, which can contain credentials.
fn relay_proxy(builder: iroh::endpoint::Builder, value: Option<std::ffi::OsString>)
    -> Result<iroh::endpoint::Builder>
{
    let Some(value) = value else { return Ok(builder); };
    let invalid = || anyhow!("WEVIAR_RELAY_PROXY 必须是有效的 HTTP(S) 代理 URL。");
    let value = value.into_string().map_err(|_| invalid())?;
    let value = value.trim();
    ensure!(value.split_once("://").is_some_and(|(scheme, _)|
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")),
        "WEVIAR_RELAY_PROXY 仅支持 HTTP(S) 代理 URL。");
    Ok(builder.proxy_url(value.parse().map_err(|_| invalid())?))
}

/// Open exactly one bidirectional stream, matching Pigeons v0.2.4's byte
/// forwarding contract. The caller supplies the operation/connection deadline.
pub async fn connect(endpoint: &Endpoint, hint: &DialHint) -> Result<(Connection, BiStream)> {
    let connection = dial(endpoint, hint).await?;
    let stream = open_stream(&connection).await?;
    Ok((connection, stream))
}

/// Keep QUIC establishment separate from opening a stream so failures in the
/// native header/TLS stages retain the actual authenticated connection paths.
pub async fn dial(endpoint: &Endpoint, hint: &DialHint) -> Result<Connection> {
    dial_observed(&Dialer::from(endpoint.clone()), hint, |_| {}).await
}

pub(crate) async fn dial_observed<F>(endpoint: &Dialer, hint: &DialHint,
    observe: F) -> Result<Connection>
where F: FnMut(DialObservation)
{
    dial_protocol(endpoint, hint, false, observe).await
}

pub(crate) async fn dial_protocol(endpoint: &Dialer, hint: &DialHint, multi: bool,
    mut observe: impl FnMut(DialObservation)) -> Result<Connection>
{
    let address = hint.endpoint_addr()?;
    let expected = address.id;
    observe(DialObservation::Hint(json!({
        "endpoint":expected.to_string(),
        "direct_addresses":address.ip_addrs().take(8).map(ToString::to_string).collect::<Vec<_>>(),
        "relay_url":address.relay_urls().next().map(public_relay_url),
    })));
    // In Iroh 1.5 this first future resolves/installs addresses and returns a
    // Connecting handle. Awaiting that handle performs the QUIC handshake.
    // A stalled lookup must not be reported as a completed network handshake.
    observe(DialObservation::Phase("address_resolve"));
    // Membership remains single-stream. For native RPC, negotiate both
    // protocols in one handshake; the receiver selects the first match.
    let (protocol, options) = if multi {
        (MULTI_ALPN, iroh::endpoint::ConnectOptions::new().with_additional_alpns(vec![PIGEONS_ALPN.to_vec()]))
    } else { (PIGEONS_ALPN, Default::default()) };
    let improvable = multi && address.addrs.is_empty();
    if let Some(path) = endpoint.direct.as_ref().filter(|path| improvable && path.available(expected)) {
        if let Ok(connection) = path.connect(expected, MULTI_ALPN, Default::default()).await {
            observe(DialObservation::Phase("weviar_direct"));
            return Ok(connection);
        }
    }
    let connecting = endpoint.begin(address, protocol, options).await?;
    observe(DialObservation::Phase("iroh_handshake"));
    observe(DialObservation::KnownAddresses(
        known_addresses(endpoint, expected, "before_handshake").await));
    let result = connecting.await;
    observe(DialObservation::KnownAddresses(
        known_addresses(endpoint, expected, "after_handshake").await));
    let connection = result?;
    ensure!(connection.remote_id() == expected, "Iroh 远端身份与目标不匹配。");
    if let Some(path) = endpoint.direct.as_ref().filter(|_| improvable && connection.alpn() == MULTI_ALPN) {
        path.prepare(&connection);
    }
    Ok(connection)
}

/// Candidate data is deliberately separate from authenticated Connection paths.
/// A remote_info address may be stale; Active means in use, not selected.
async fn known_addresses(endpoint: &Endpoint, target: EndpointId, phase: &'static str) -> Value {
    let sample = tokio::time::timeout(Duration::from_millis(25), endpoint.remote_info(target)).await;
    let (status, addresses, truncated) = match sample {
        Ok(Some(info)) => {
            let addresses: Vec<_> = info.addrs().take(DIAGNOSTIC_ADDRESS_LIMIT).map(|item| {
                let mut value = diagnostic_address(item.addr());
                value["usage"] = match item.usage() {
                    TransportAddrUsage::Active => "active",
                    TransportAddrUsage::Inactive => "inactive",
                    _ => "other",
                }.into();
                value
            }).collect();
            ("ok", addresses, info.addrs().count() > DIAGNOSTIC_ADDRESS_LIMIT)
        }
        Ok(None) => ("unknown", Vec::new(), false),
        Err(_) => ("timed_out", Vec::new(), false),
    };
    json!({"target_endpoint":target.to_string(), "phase":phase, "sample_status":status,
        "addresses":addresses, "truncated":truncated, "observed_at_unix_ms":observed_at()})
}

fn public_relay_url(url: &iroh::RelayUrl) -> String {
    let mut public = std::ops::Deref::deref(url).clone();
    let _ = public.set_username("");
    let _ = public.set_password(None);
    public.set_query(None);
    public.set_fragment(None);
    public.as_str().chars().take(1024).collect()
}

fn diagnostic_address(address: &TransportAddr) -> Value {
    match address {
        TransportAddr::Ip(address) => json!({"kind":"direct", "address":address.to_string()}),
        TransportAddr::Relay(url) => json!({"kind":"relay", "address":public_relay_url(url)}),
        TransportAddr::Custom(_) => json!({"kind":"direct", "address":"weviar"}),
        _ => json!({"kind":"other"}),
    }
}

/// The first packet's path is available before the incoming handshake finishes.
/// It is not an authenticated peer identity or a later selected path.
pub(crate) fn incoming_path(incoming: &Incoming) -> Value {
    let remote: TransportAddr = incoming.remote_addr().into();
    let local = match incoming.local_addr() {
        LocalTransportAddr::Ip(address) => json!({"kind":"direct", "address":address.map(|a|a.to_string())}),
        LocalTransportAddr::Relay(url) => json!({"kind":"relay", "address":public_relay_url(&url)}),
        _ => json!({"kind":"other"}),
    };
    json!({"remote":diagnostic_address(&remote), "local":local,
        "remote_addr_validated":incoming.remote_addr_validated(),
        "observed_at_unix_ms":observed_at()})
}

pub async fn open_stream(connection: &Connection) -> Result<BiStream> {
    let (send, recv) = connection.open_bi().await?;
    Ok(BiStream { send, recv })
}

pub async fn accept_stream(connection: &Connection) -> Result<BiStream> {
    let (send, recv) = connection.accept_bi().await?;
    Ok(BiStream { send, recv })
}

/// Owned Tokio duplex adapter; read/write errors retain the native stream's
/// standard io::Error mapping. TLS shutdown finishes the outgoing QUIC stream.
pub struct BiStream { send: SendStream, recv: RecvStream }

impl BiStream {
    /// Capture the owned completion future before TLS/HTTP takes the stream.
    /// HTTP shutdown queues FIN; it does not wait for acknowledged delivery.
    pub fn delivery(&self) -> impl std::future::Future<Output=std::result::Result<Option<VarInt>,StoppedError>> + Send + 'static {
        self.send.stopped()
    }

    /// A one-shot protocol must not close its QUIC connection immediately
    /// after flush: that only queues bytes. Wait for delivery before releasing
    /// the connection; the caller supplies its existing operation deadline.
    pub async fn finish_delivery(&mut self) -> Result<()> {
        self.send.finish()?;
        ensure!(self.send.stopped().await?.is_none(), "远端停止接收原生响应。");
        Ok(())
    }
}

impl AsyncRead for BiStream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buffer: &mut ReadBuf<'_>)
        -> Poll<io::Result<()>>
    {
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buffer)
    }
}

impl AsyncWrite for BiStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, bytes: &[u8])
        -> Poll<io::Result<usize>>
    {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

fn observed_at() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
        .as_millis().min(u64::MAX as u128) as u64
}

/// Samples current open paths on every call. Iroh 1.5's paths() is a snapshot,
/// not a watcher or a permanent connection label. Runtime may also subscribe to
/// Connection::paths_stream() when publishing change events.
pub fn paths(connection: &Connection) -> Value {
    let observed = observed_at();
    let snapshot = connection.paths();
    Value::Array(snapshot.iter().map(|path| {
        let (kind, remote_addr) = match path.remote_addr() {
            TransportAddr::Ip(address) => ("direct", address.to_string()),
            TransportAddr::Relay(url) => ("relay", public_relay_url(url)),
            TransportAddr::Custom(_) => ("direct", "weviar".to_owned()),
            address => ("other", format!("{address:?}")),
        };
        json!({"selected": path.is_selected(), "kind": kind,
            "rtt_ms": path.rtt().as_secs_f64() * 1000.0,
            "remote_addr": remote_addr, "observed_at_unix_ms": observed})
    }).collect())
}

/// Endpoint-owned advertised addresses, not the last dial hint and not proof
/// that another member can reach any of them.
pub fn address(endpoint: &Endpoint) -> Value {
    let address = endpoint.addr();
    let direct_addrs: Vec<_> = address.ip_addrs().map(ToString::to_string).collect();
    let relay_url = address.relay_urls().next().map(public_relay_url);
    json!({"endpoint_id": address.id.to_string(), "direct_addrs": direct_addrs,
        "relay_url": relay_url, "observed_at_unix_ms": observed_at()})
}

/// An advertised home relay is not proof of a live relay connection. Do not
/// await Endpoint::online unconditionally: direct-only/LAN operation is valid
/// and that future has no timeout when relays are disabled or unavailable.
pub fn relay_status(endpoint: &Endpoint) -> Value {
    let snapshot = endpoint.home_relay_status().get();
    let entries: Vec<_> = snapshot.iter().map(|status| {
        let last_error = status.last_error().map(|error|
            error.to_string().chars().take(1024).collect::<String>());
        json!({"url":public_relay_url(&status.url()), "connected":status.is_connected(),
            "last_error":last_error, "auth_denied_reason":status.auth_denied_reason()})
    }).collect();
    json!({"connected":snapshot.iter().any(|status| status.is_connected()),
        "entries":entries, "observed_at_unix_ms":observed_at()})
}

#[cfg(test)]
mod diagnostic_tests {
    use super::*;

    #[tokio::test]
    async fn native_alpn_negotiates_legacy_in_both_directions() -> Result<()> {
        let old = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
            .alpns(vec![PIGEONS_ALPN.to_vec()]).bind().await?;
        let new = bind([77; 32], true).await?;
        for (sender, receiver, offer_multi) in [(&new,&old,true),(&old,&new,false)] {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let hint = DialHint { endpoint: receiver.id().to_string(), relay_url: None,
                    direct_addresses: receiver.addr().ip_addrs().map(ToString::to_string).collect() };
                let accept = async { receiver.accept().await.unwrap().await.unwrap() };
                let dialer = Dialer::from(sender.clone());
                let (client,server) = tokio::join!(dial_protocol(&dialer,&hint,offer_multi,|_|{}),accept);
                assert_eq!(client.unwrap().alpn(), PIGEONS_ALPN);
                assert_eq!(server.alpn(), PIGEONS_ALPN);
            }).await?;
        }
        Ok(())
    }

    #[test]
    fn relay_proxy_is_explicit_and_errors_do_not_echo_credentials() {
        let builder = || Endpoint::builder(presets::Minimal);
        assert!(relay_proxy(builder(), None).is_ok());
        for value in ["http://127.0.0.1:8080", "https://user:secret@proxy.invalid:8443"] {
            assert!(relay_proxy(builder(), Some(value.into())).is_ok());
        }
        for value in ["", "socks5://user:secret@proxy.invalid:1080", "https://user:secret@"] {
            let error = relay_proxy(builder(), Some(value.into())).unwrap_err();
            let message = format!("{error:#}");
            assert!(message.contains("WEVIAR_RELAY_PROXY"));
            assert!(!message.contains("secret") && !message.contains("user:"));
        }
    }

    #[test]
    fn relay_observation_excludes_url_credentials_and_query() {
        let relay: iroh::RelayUrl = "https://user:password@relay.invalid/prefix?token=secret#private".parse().unwrap();
        let observed = diagnostic_address(&TransportAddr::Relay(relay));
        assert_eq!(observed, json!({"kind":"relay", "address":"https://relay.invalid/prefix/"}));
    }
}
