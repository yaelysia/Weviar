//! Account-local access to the resident Pigeons/Iroh transport.
//! An absent or stale broker is an availability hint only. The remote gateway
//! still authenticates the member and authorizes every independent stream.
use anyhow::{bail, ensure, Context, Result};
use std::{fs::File, io::{Read, Write}, net::{Ipv4Addr, TcpStream}, path::{Path, PathBuf},
    time::{Duration, Instant}};

pub(in crate::node) fn descriptor_path(state: &Path) -> PathBuf {
    state.join("network-broker-v1")
}

fn parse(text: &str) -> Option<(u16, [u8; 32])> {
    let mut fields = text.split_whitespace();
    if fields.next()? != "WVN1" { return None; }
    let port: u16 = fields.next()?.parse().ok()?;
    let token = fields.next()?;
    if port == 0 || token.len() != 64 || fields.next().is_some() ||
        !token.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) { return None; }
    let mut bytes = [0u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&token[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some((port, bytes))
}

fn descriptor(state: &Path) -> Option<(u16, [u8; 32])> {
    let mut text = String::new();
    File::open(descriptor_path(state)).ok()?.take(257).read_to_string(&mut text).ok()?;
    if text.len() > 256 { return None; }
    parse(&text)
}

pub(in crate::node) fn remaining(deadline: Instant) -> Result<Duration> {
    deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
        .context("织域连接已超时。")
}

fn begin(state: &Path, target: &str, deadline: Instant) -> Result<Option<TcpStream>> {
    let Some((port, token)) = descriptor(state) else { return Ok(None); };
    ensure!(target.len() == 64 && target.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "织域设备地址无效。");
    let Ok(mut stream) = TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(),
        remaining(deadline)?.min(Duration::from_millis(250))) else { return Ok(None); };
    // Never send the broker secret to another account's listener, even if a
    // stale marker points at a reused local port.
    if crate::system::verify_socket_server(&stream, Some(deadline)).is_err() { return Ok(None); }
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(remaining(deadline)?))?;
    let mut header = [0u8; 104];
    header[..4].copy_from_slice(b"WVN1");
    header[4..36].copy_from_slice(&token);
    header[36..100].copy_from_slice(target.as_bytes());
    let millis = remaining(deadline)?.as_millis().clamp(1, u32::MAX as u128) as u32;
    header[100..].copy_from_slice(&millis.to_be_bytes());
    stream.write_all(&header).context("常驻网络端点未受理连接。")?;
    stream.set_write_timeout(None)?;
    Ok(Some(stream))
}

fn accepted(ack: [u8; 3]) -> Result<(u8, bool)> {
    if ack[0] == b'E' { bail!("常驻网络端点无法连接目标。"); }
    ensure!(ack[0] == b'O' && matches!(ack[1], b'D' | b'R' | b'?') && matches!(ack[2], b'0' | b'1'),
        "常驻网络端点响应无效。");
    Ok((ack[1], ack[2] == b'1'))
}

pub(in crate::node) fn open(state: &Path, target: &str, deadline: Instant)
    -> Result<Option<(TcpStream, u8, bool)>> {
    let Some(mut stream) = begin(state, target, deadline)? else { return Ok(None) };
    stream.set_read_timeout(Some(remaining(deadline)?))?;
    let mut ack = [0u8; 3];
    stream.read_exact(&mut ack).context("常驻网络端点未完成连接。")?;
    let (path, reused) = accepted(ack)?;
    stream.set_read_timeout(None)?;
    Ok(Some((stream, path, reused)))
}

/// Only local file, socket ownership and header setup run on a blocking thread.
/// Dropping the async ACK wait closes the socket and cancels the broker dial.
pub(crate) async fn open_native(state: &Path, target: &str, deadline: tokio::time::Instant)
    -> Result<Option<(tokio::net::TcpStream, u8, bool)>> {
    use tokio::io::AsyncReadExt;
    let (state, target) = (state.to_owned(), target.to_owned());
    let start = tokio::task::spawn_blocking(move || begin(&state, &target, deadline.into_std()));
    let Some(stream) = tokio::time::timeout_at(deadline, start).await??? else { return Ok(None) };
    stream.set_nonblocking(true)?;
    let mut stream = tokio::net::TcpStream::from_std(stream)?;
    let mut ack = [0u8; 3];
    tokio::time::timeout_at(deadline, stream.read_exact(&mut ack)).await??;
    let (path, reused) = accepted(ack)?;
    Ok(Some((stream, path, reused)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptor_is_versioned_and_bounded() {
        let token = "ab".repeat(32);
        assert_eq!(parse(&format!("WVN1 1234 {token}\n")), Some((1234, [0xab; 32])));
        assert!(parse(&format!("WVN2 1234 {token}")).is_none());
        assert!(parse(&format!("WVN1 0 {token}")).is_none());
        assert!(parse(&format!("WVN1 1234 {token} extra")).is_none());
        assert!(parse(&format!("WVN1 1234 {}", "g".repeat(64))).is_none());
    }

    #[test]
    fn same_account_broker_keeps_application_bytes_separate() -> Result<()> {
        use std::net::{Shutdown, TcpListener};
        let temp = tempfile::tempdir()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = listener.local_addr()?.port();
        std::fs::write(descriptor_path(temp.path()), format!("WVN1 {port} {}\n", "ab".repeat(32)))?;
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut socket, _) = listener.accept()?;
            socket.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut request = [0u8; 104];
            socket.read_exact(&mut request)?;
            assert_eq!(&request[..4], b"WVN1");
            assert_eq!(&request[4..36], &[0xab; 32]);
            assert_eq!(&request[36..100], "a".repeat(64).as_bytes());
            assert!(u32::from_be_bytes(request[100..].try_into().unwrap()) <= 3000);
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
                Instant::now() + Duration::from_secs(3))?.context("broker not available")?;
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
    fn missing_broker_keeps_legacy_path() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert!(open(temp.path(), &"a".repeat(64), Instant::now() + Duration::from_secs(1))?.is_none());
        Ok(())
    }
}
