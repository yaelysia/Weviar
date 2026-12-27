//! Account-local access to the resident Pigeons/Iroh transport.
//! An absent or stale broker is an availability hint only. The remote gateway
//! still authenticates the member and authorizes every independent stream.
use anyhow::{bail, ensure, Context, Result};
use std::{fs::File, io::{Read, Write}, net::{Ipv4Addr, TcpStream}, path::{Path, PathBuf},
    time::{Duration, Instant}};

pub(in crate::node) fn descriptor_path(state: &Path) -> PathBuf {
    state.join("network-broker-v1")
}

fn parse(text: &str) -> Option<(u16, [u8; 32], bool)> {
    let mut fields = text.split_whitespace();
    let priorities = match fields.next()? { "WVN1" => false, "WVN2" => true, _ => return None };
    let port: u16 = fields.next()?.parse().ok()?;
    let token = fields.next()?;
    if port == 0 || !weviar_core::identity::hex_id(token, 64) || fields.next().is_some() { return None; }
    let mut bytes = [0u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&token[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some((port, bytes, priorities))
}

fn descriptor(state: &Path) -> Option<(u16, [u8; 32], bool)> {
    let mut text = String::new();
    File::open(descriptor_path(state)).ok()?.take(257).read_to_string(&mut text).ok()?;
    if text.len() > 256 { return None; }
    parse(&text)
}

pub(in crate::node) fn remaining(deadline: Instant) -> Result<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
        .context("织域连接已超时。")
}

#[derive(Clone,Copy)]
pub(crate) enum Class { Interactive, Normal, Bulk }

impl Class {
    fn magic(self) -> &'static [u8;4] {
        match self { Self::Interactive => b"WVH1", Self::Normal => b"WVN1", Self::Bulk => b"WVB1" }
    }

    pub(crate) fn ssh() -> Self {
        match std::env::var("WEVIAR_TRAFFIC").as_deref() {
            Ok("bulk") => Self::Bulk,
            Ok("interactive") => Self::Interactive,
            _ => Self::Normal,
        }
    }
}

/// A path explicitly chosen for one connection. New brokers acknowledge the
/// requested path; an older broker must fail instead of silently degrading it.
#[derive(Clone, Debug)]
pub(crate) enum Force {
    Direct,
    Relay,
    Proxy(String),
    Public(crate::node::mesh_gateway::public::PublicRoute),
}

impl Force {
    fn magic(&self) -> &'static [u8; 4] {
        match self { Self::Direct => b"WVD1", Self::Relay => b"WVR1", Self::Proxy(_) => b"WVP1",
            Self::Public(_) => unreachable!("public SSH does not use the broker") }
    }

    fn path(&self) -> u8 {
        match self { Self::Direct => b'D', Self::Relay => b'R', Self::Proxy(_) => b'P', Self::Public(_) => b'S' }
    }
}

const MAX_PROXY_URL: usize = 512;

fn proxy_bytes(url: &str) -> Result<Vec<u8>> {
    let url = url.trim();
    let bytes = url.as_bytes();
    ensure!(!bytes.is_empty() && bytes.len() <= MAX_PROXY_URL, "HTTP(S) 代理地址长度无效。");
    ensure!(!bytes.iter().any(|b| *b <= b' ' || *b == 0x7f), "HTTP(S) 代理地址无效。");
    let (scheme, rest) = url.split_once("://").context("HTTP(S) 代理地址无效。")?;
    ensure!(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"),
        "仅支持 HTTP(S) 代理地址。");
    ensure!(!rest.is_empty() && !rest.contains(['@','/','?','#','\\']),
        "HTTP(S) 代理地址无效。");
    // Keep the extension length and value in one write after the fixed header.
    Ok([&(bytes.len() as u16).to_be_bytes()[..], bytes].concat())
}

/// Set in the deadline to learn whether a stream runs on the broker's own
/// direct path. An older broker takes it for a long deadline and answers as
/// before; closing the socket still cancels its dial in time.
const ASKS_PATH: u32 = 1 << 31;
// Forced routes reserve two high bits for priority. Legacy brokers cap
// the deadline and cancel when the local caller closes, ignoring the class.
const FORCE_CLASS_SHIFT: u32 = 29;
const FORCE_CLASS_MASK: u32 = 3 << FORCE_CLASS_SHIFT;

fn request(state: &Path, target: &str, deadline: Instant, magic: &[u8; 4], flags: u32,
    force: Option<&Force>) -> Result<Option<TcpStream>> {
    let proxy = match force {Some(Force::Proxy(url))=>Some(proxy_bytes(url)?),_=>None};
    let Some((port, token, supports_class)) = descriptor(state) else { return Ok(None); };
    ensure!(weviar_core::identity::hex_id(target, 64),
        "织域设备地址无效。");
    let Ok(mut stream) = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(),
        remaining(deadline)?.min(Duration::from_millis(250))) else { return Ok(None); };
    // Never send the broker secret to another account's listener, even if a
    // stale marker points at a reused local port.
    if crate::system::verify_socket_server(&stream, Some(deadline)).is_err() { return Ok(None); }
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(remaining(deadline)?))?;
    let mut header = [0u8; 104];
    header[..4].copy_from_slice(if force.is_some() || supports_class { magic } else { b"WVN1" });
    header[4..36].copy_from_slice(&token);
    header[36..100].copy_from_slice(target.as_bytes());
    let max_millis = if force.is_some() { (1 << FORCE_CLASS_SHIFT) - 1 } else { ASKS_PATH - 1 };
    let millis = remaining(deadline)?.as_millis().clamp(1, u128::from(max_millis)) as u32;
    header[100..].copy_from_slice(&(millis | flags).to_be_bytes());
    stream.write_all(&header).context("常驻网络端点未受理连接。")?;
    if let Some(extension) = proxy {
        stream.write_all(&extension).context("常驻网络端点未受理代理设置。")?;
    }
    stream.set_write_timeout(None)?;
    Ok(Some(stream))
}

/// The path of the connection in use: direct, a relay, a proxy or unknown,
/// and `W` for the broker's own direct path if the request asked for that.
fn accepted(ack: [u8; 3]) -> Result<(u8, bool)> {
    if ack[0] == b'E' { bail!("常驻网络端点无法连接目标。"); }
    ensure!(ack[0] == b'O' && matches!(ack[1], b'D' | b'R' | b'W' | b'P' | b'?') && matches!(ack[2], b'0' | b'1'),
        "常驻网络端点响应无效。");
    Ok((ack[1], ack[2] == b'1'))
}

fn ready(mut stream: TcpStream, deadline: Instant, force: Option<&Force>,
    observe: impl FnOnce(&TcpStream) -> Result<()>) -> Result<(TcpStream, u8, bool)> {
    observe(&stream)?;
    stream.set_read_timeout(Some(remaining(deadline)?))?;
    let mut ack = [0u8; 3];
    stream.read_exact(&mut ack).context(if force.is_some() {
        "常驻网络端点未完成指定线路连接。"
    } else { "常驻网络端点未完成连接。" })?;
    let (path, reused) = accepted(ack)?;
    if let Some(force) = force {
        ensure!(path == force.path(), "常驻网络端点未按指定线路连接。");
    }
    stream.set_read_timeout(None)?;
    Ok((stream, path, reused))
}

pub(in crate::node) fn open(state: &Path, target: &str, deadline: Instant, class: Class,
    observe: impl FnOnce(&TcpStream) -> Result<()>) -> Result<Option<(TcpStream, u8, bool)>> {
    request(state, target, deadline, class.magic(), 0, None)?
        .map(|stream| ready(stream, deadline, None, observe)).transpose()
}

/// Opens one explicit path. Unlike `open`, there is no independent-dialer
/// fallback: a missing or incompatible broker is reported immediately.
pub(in crate::node) fn open_forced(state: &Path, target: &str, deadline: Instant, class: Class, force: &Force,
    observe: impl FnOnce(&TcpStream) -> Result<()>) -> Result<(TcpStream, u8, bool)> {
    ensure!(!matches!(force,Force::Public(_)), "公网 SSH 不通过常驻端点。");
    let flags = match class { Class::Interactive => 1, Class::Normal => 0, Class::Bulk => 2 } << FORCE_CLASS_SHIFT;
    let stream = request(state, target, deadline, force.magic(), flags & FORCE_CLASS_MASK, Some(force))?
        .context("常驻网络端点不可用，无法按指定线路连接。")?;
    ready(stream, deadline, Some(force), observe)
}

/// Whether a stream opened now would run on the broker's own direct path. This
/// opens no connection. An older broker refuses the question, which means no.
pub(crate) async fn nearby(state: &Path, target: &str) -> bool {
    let (state, target) = (state.to_owned(), target.to_owned());
    tokio::task::spawn_blocking(move || -> Result<bool> {
        ensure!(descriptor(&state).is_some_and(|(_, _, versioned)| versioned), "older broker");
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut stream = request(&state, &target, deadline, b"WVQ1", 0, None)?.context("no broker")?;
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        let mut answer = [0u8; 3];
        stream.read_exact(&mut answer)?;
        Ok(&answer == b"OW0")
    }).await.is_ok_and(|answer| answer.unwrap_or(false))
}

/// Only local file, socket ownership and header setup run on a blocking thread.
/// Dropping the async ACK wait closes the socket and cancels the broker dial.
pub(crate) async fn open_native(state: &Path, target: &str, deadline: tokio::time::Instant, class: Class)
    -> Result<Option<(tokio::net::TcpStream, u8, bool)>> {
    use tokio::io::AsyncReadExt;
    let (state, target) = (state.to_owned(), target.to_owned());
    let start = tokio::task::spawn_blocking(move ||
        request(&state, &target, deadline.into_std(), class.magic(), ASKS_PATH, None));
    let Some(stream) = tokio::time::timeout_at(deadline, start).await??? else { return Ok(None) };
    stream.set_nonblocking(true)?;
    let mut stream = tokio::net::TcpStream::from_std(stream)?;
    let mut ack = [0u8; 3];
    tokio::time::timeout_at(deadline, stream.read_exact(&mut ack)).await??;
    let (path, reused) = accepted(ack)?;
    Ok(Some((stream, path, reused)))
}

#[cfg(test)]
pub(in crate::node) mod fixture {
    use super::*;
    use std::net::TcpListener;

    pub const PROXY: &str = "http://127.0.0.1:8080";

    pub fn listen(version: &str) -> Result<(tempfile::TempDir, TcpListener)> {
        let temp = tempfile::tempdir()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        std::fs::write(descriptor_path(temp.path()),
            format!("{version} {} {}\n", listener.local_addr()?.port(), "ab".repeat(32)))?;
        Ok((temp, listener))
    }

    pub fn receive(listener: &TcpListener, magic: &[u8]) -> Result<(TcpStream, u32)> {
        let (mut socket, _) = listener.accept()?;
        socket.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut header = [0u8; 104];
        socket.read_exact(&mut header)?;
        assert_eq!(&header[..4], magic);
        assert_eq!(&header[4..36], &[0xab; 32]);
        assert_eq!(&header[36..100], &[b'a'; 64]);
        if magic == b"WVP1" {
            let mut size = [0; 2];
            socket.read_exact(&mut size)?;
            assert_eq!(u16::from_be_bytes(size) as usize, PROXY.len());
            let mut url = [0; PROXY.len()];
            socket.read_exact(&mut url)?;
            assert_eq!(url, PROXY.as_bytes());
        }
        Ok((socket, u32::from_be_bytes(header[100..].try_into().unwrap())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fixture::{listen, receive, PROXY};

    #[test]
    fn descriptor_is_versioned_and_bounded() {
        let token = "ab".repeat(32);
        assert_eq!(parse(&format!("WVN1 1234 {token}\n")), Some((1234, [0xab; 32], false)));
        assert_eq!(parse(&format!("WVN2 1234 {token}")), Some((1234,[0xab;32],true)));
        assert!(parse(&format!("WVN3 1234 {token}")).is_none());
        assert!(parse(&format!("WVN1 0 {token}")).is_none());
        assert!(parse(&format!("WVN1 1234 {token} extra")).is_none());
        assert!(parse(&format!("WVN1 1234 {}", "g".repeat(64))).is_none());
    }

    #[test]
    fn same_account_broker_keeps_application_bytes_separate() -> Result<()> {
        broker_roundtrip("WVN1",Class::Bulk,b"WVN1")?;
        broker_roundtrip("WVN2",Class::Interactive,b"WVH1")?;
        broker_roundtrip("WVN2",Class::Bulk,b"WVB1")
    }

    fn broker_roundtrip(version:&str,class:Class,magic:&'static [u8;4]) -> Result<()> {
        use std::net::Shutdown;
        let (temp, listener) = listen(version)?;
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut socket, deadline) = receive(&listener, magic)?;
            assert!(deadline <= 3000);
            socket.write_all(b"OD1")?;
            let mut payload = Vec::new();
            socket.read_to_end(&mut payload)?;
            assert_eq!(payload, b"application");
            socket.write_all(b"response")?;
            socket.shutdown(Shutdown::Write)?;
            Ok(())
        });
        let result = (|| -> Result<()> {
            let (mut socket, route, reused) = open(temp.path(), &"a".repeat(64),
                Instant::now() + Duration::from_secs(3), class, |_| Ok(()))?.context("broker not available")?;
            assert_eq!(route, b'D');
            assert!(reused);
            socket.set_read_timeout(Some(Duration::from_secs(3)))?;
            socket.write_all(b"application")?;
            socket.shutdown(Shutdown::Write)?;
            let mut reply = Vec::new();
            socket.read_to_end(&mut reply)?;
            assert_eq!(reply, b"response");
            Ok(())
        })();
        let server_result = server.join().expect("broker fixture panicked");
        result?;
        server_result
    }

    #[test]
    fn only_a_caller_that_asks_is_told_about_the_own_direct_path() -> Result<()> {
        let (temp, listener) = listen("WVN2")?;
        let server = std::thread::spawn(move || -> Result<Vec<u32>> {
            // The last one answers like a broker from before this question.
            [(b"WVN1", b"OD1"), (b"WVH1", b"OW1"), (b"WVH1", b"OR0")].into_iter().map(|(magic, ack)| {
                let (mut socket, deadline) = receive(&listener, magic)?;
                socket.write_all(ack)?;
                Ok(deadline)
            }).collect()
        });
        let (target, limit) = ("a".repeat(64), Duration::from_secs(3));
        let plain = open(temp.path(), &target, Instant::now() + limit, Class::Normal, |_| Ok(()))?.context("no broker")?;
        assert_eq!((plain.1, plain.2), (b'D', true));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        for expected in [(b'W', true), (b'R', false)] {
            let asked = runtime.block_on(open_native(temp.path(), &target, tokio::time::Instant::now() + limit,
                Class::Interactive))?.context("no broker")?;
            assert_eq!((asked.1, asked.2), expected);
        }
        let deadlines = server.join().expect("broker fixture panicked")?;
        assert!(deadlines[0] <= 3000);
        assert!(deadlines[1..].iter().all(|d| d & ASKS_PATH != 0 && (1..=3000).contains(&(d & !ASKS_PATH))));
        Ok(())
    }

    #[test]
    fn missing_broker_keeps_legacy_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert!(open(temp.path(), &"a".repeat(64), Instant::now() + Duration::from_secs(1), Class::Bulk, |_| Ok(()))?.is_none());
        Ok(())
    }

    #[test]
    fn forced_direct_and_relay_use_their_magic_and_ack() -> Result<()> {
        let (temp, listener) = listen("WVN2")?;
        let server = std::thread::spawn(move || -> Result<()> {
            for (magic, ack, class) in [(&b"WVD1"[..], &b"OD1"[..], 1), (&b"WVR1"[..], &b"OR0"[..], 2)] {
                let (mut socket, deadline) = receive(&listener, magic)?;
                assert_eq!(deadline & ASKS_PATH, 0);
                assert_eq!((deadline & FORCE_CLASS_MASK) >> FORCE_CLASS_SHIFT, class);
                assert!((1..=3000).contains(&(deadline & !FORCE_CLASS_MASK)));
                socket.write_all(ack)?;
            }
            Ok(())
        });
        let target = "a".repeat(64);
        let (_, path, reused) = open_forced(temp.path(), &target,
            Instant::now() + Duration::from_secs(3), Class::Interactive, &Force::Direct, |_| Ok(()))?;
        assert_eq!((path, reused), (b'D', true));
        let (_, path, reused) = open_forced(temp.path(), &target,
            Instant::now() + Duration::from_secs(3), Class::Bulk, &Force::Relay, |_| Ok(()))?;
        assert_eq!((path, reused), (b'R', false));
        server.join().expect("broker fixture panicked")?;
        Ok(())
    }

    #[test]
    fn forced_proxy_sends_length_prefixed_http_url() -> Result<()> {
        let (temp, listener) = listen("WVN2")?;
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut socket, _) = receive(&listener, b"WVP1")?;
            socket.write_all(b"OP1")?;
            Ok(())
        });
        let (_, path, reused) = open_forced(temp.path(), &"a".repeat(64),
            Instant::now() + Duration::from_secs(3), Class::Normal, &Force::Proxy(PROXY.into()), |_| Ok(()))?;
        assert_eq!((path, reused), (b'P', true));
        server.join().expect("broker fixture panicked")?;
        Ok(())
    }

    #[test]
    fn forced_route_rejects_silent_degradation_and_old_broker_promptly() -> Result<()> {
        let (temp, listener) = listen("WVN2")?;
        let server = std::thread::spawn(move || -> Result<()> {
            // A mismatched ACK must not be accepted as the requested path.
            let (mut socket, _) = receive(&listener, b"WVR1")?;
            socket.write_all(b"OD1")?;
            // An older broker reads the entire proxy block and closes without an ACK.
            let _ = receive(&listener, b"WVP1")?;
            Ok(())
        });
        let target = "a".repeat(64);
        let error = open_forced(temp.path(), &target, Instant::now() + Duration::from_secs(3),
            Class::Normal, &Force::Relay, |_| Ok(())).unwrap_err();
        assert!(error.to_string().contains("指定线路"), "{error:#}");
        let started = Instant::now();
        let error = open_forced(temp.path(), &target, Instant::now() + Duration::from_secs(3),
            Class::Normal, &Force::Proxy(PROXY.into()), |_| Ok(())).unwrap_err();
        assert!(!error.to_string().is_empty());
        assert!(started.elapsed() < Duration::from_secs(2));
        server.join().expect("broker fixture panicked")?;
        Ok(())
    }

    #[test]
    fn proxy_urls_are_http_s_only_and_at_most_512_bytes() {
        assert!(proxy_bytes("http://127.0.0.1:8080").is_ok());
        assert!(proxy_bytes("HTTPS://proxy.example:443").is_ok());
        assert!(proxy_bytes("").is_err());
        assert!(proxy_bytes("socks5://127.0.0.1:1080").is_err());
        assert!(proxy_bytes("http://bad host").is_err());
        assert!(proxy_bytes("http://user:pass@127.0.0.1:8080").is_err());
        assert!(proxy_bytes("http://").is_err());
        assert!(proxy_bytes(&format!("http://{}", "a".repeat(505))).is_ok());
        assert!(proxy_bytes(&format!("http://{}", "a".repeat(506))).is_err());
    }

    #[test]
    fn forced_route_requires_broker_instead_of_silent_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let error = open_forced(temp.path(), &"a".repeat(64),
            Instant::now() + Duration::from_secs(1), Class::Normal, &Force::Direct, |_| Ok(())).unwrap_err();
        assert!(error.to_string().contains("常驻网络端点"), "{error:#}");
    }
}
