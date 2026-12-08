//! Authenticate the process on the connected socket before sending an
//! account or session credential to a local component.
use super::Failure;
use serde_json::Value;
use std::io::{self, BufReader, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream};
use std::time::{Duration, Instant};

pub(super) fn post(
    base: &str, path: &str, header: &str, credential: &str,
    payload: &Value, timeout: Duration,
) -> Result<Value, Failure> {
    let port = base.strip_prefix("http://127.0.0.1:")
        .and_then(|value| value.parse::<u16>().ok()).filter(|p| *p != 0)
        .ok_or_else(|| Failure::Invalid("本机组件地址无效".into()))?;
    if !credential.is_ascii() || credential.bytes().any(|b| b.is_ascii_control()) {
        return Err(Failure::Unauthorized);
    }
    let remote = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let invalid = |e: io::Error| Failure::Invalid(e.to_string());
    let mut stream = TcpStream::connect_timeout(&remote.into(), timeout).map_err(invalid)?;
    stream.set_read_timeout(Some(timeout)).map_err(invalid)?;
    stream.set_write_timeout(Some(timeout)).map_err(invalid)?;
    let SocketAddr::V4(local) = stream.local_addr().map_err(invalid)? else {
        return Err(Failure::Unauthorized);
    };
    // The listening process may not yet have accepted the connection.
    let deadline = Instant::now() + Duration::from_secs(1);
    while !crate::system::socket_owner(remote, local) {
        if Instant::now() >= deadline { return Err(Failure::Unauthorized); }
        std::thread::sleep(Duration::from_millis(10));
    }
    let body = serde_json::to_vec(payload).map_err(|e| Failure::Invalid(e.to_string()))?;
    let origin = if header == "X-Workspace-Token" {format!("Origin: {base}\r\n")} else {String::new()};
    write!(stream, "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: keep-alive\r\nContent-Type: application/json\r\n{origin}{header}: {credential}\r\nContent-Length: {}\r\n\r\n", body.len()).map_err(invalid)?;
    stream.write_all(&body).map_err(invalid)?;
    let (status, raw, _) = crate::peer_control::read_reply(&mut BufReader::new(stream)).map_err(invalid)?;
    let value: Value = serde_json::from_str(raw.get()).map_err(|e| Failure::Invalid(e.to_string()))?;
    if !(200..300).contains(&status) {
        return Err(Failure::Http(status, value["error"].as_str().unwrap_or("组件拒绝请求").into()));
    }
    Ok(value)
}
