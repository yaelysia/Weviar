//! Pigeons-compatible Iroh 1.5 byte transport. Member admission, NativeTunnel
//! headers and end-to-end TLS are handled above this layer; no TCP proxy lives
//! here. Address hints are never reported as observed connection paths.
use anyhow::{ensure, Context, Result};
use iroh::{endpoint::{presets, Connection, RecvStream, SendStream},
    Endpoint, EndpointAddr, EndpointId, RelayMode, SecretKey, TransportAddr};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{io, net::SocketAddr, pin::Pin, task::{Context as TaskContext, Poll},
    time::{SystemTime, UNIX_EPOCH}};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub const PIGEONS_ALPN: &[u8] = b"/pigeons/0";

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
    let builder = if direct_only {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    } else {
        Endpoint::builder(presets::N0)
    };
    Ok(builder.secret_key(SecretKey::from_bytes(&secret)).alpns(vec![PIGEONS_ALPN.to_vec()])
        .bind().await?)
}

/// Open exactly one bidirectional stream, matching Pigeons v0.2.4's byte
/// forwarding contract. The caller supplies the operation/connection deadline.
pub async fn connect(endpoint: &Endpoint, hint: &DialHint) -> Result<(Connection, BiStream)> {
    let address = hint.endpoint_addr()?;
    let expected = address.id;
    let connection = endpoint.connect(address, PIGEONS_ALPN).await?;
    ensure!(connection.remote_id() == expected, "Iroh 远端身份与目标不匹配。");
    let (send, recv) = connection.open_bi().await?;
    Ok((connection, BiStream { send, recv }))
}

pub async fn accept_stream(connection: &Connection) -> Result<BiStream> {
    let (send, recv) = connection.accept_bi().await?;
    Ok(BiStream { send, recv })
}

/// Owned Tokio duplex adapter; read/write errors retain the native stream's
/// standard io::Error mapping. TLS shutdown finishes the outgoing QUIC stream.
pub struct BiStream { send: SendStream, recv: RecvStream }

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
            TransportAddr::Relay(url) => ("relay", url.to_string()),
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
    let relay_url = address.relay_urls().next().map(ToString::to_string);
    json!({"endpoint_id": address.id.to_string(), "direct_addrs": direct_addrs,
        "relay_url": relay_url, "observed_at_unix_ms": observed_at()})
}
