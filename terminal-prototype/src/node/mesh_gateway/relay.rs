//! A current desktop member forwards authenticated SSH or native TLS bytes.
//! Inner encryption and peer authentication remain between the actual endpoints.
use super::{client::Flight, mesh, wire, Gateway, ProjectStream, Stream};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub(super) const MAGIC: [u8; 4] = *b"WVR1";
pub(super) const HANDSHAKE: Duration = Duration::from_secs(5);
const RECENT_RELAY: Duration = Duration::from_secs(20);

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Member {
    endpoint: String,
    member: String,
    incarnation: String,
}

impl From<&mesh::Profile> for Member {
    fn from(profile: &mesh::Profile) -> Self {
        Self { endpoint: profile.endpoint.clone(), member: profile.member.clone(), incarnation: profile.incarnation.clone() }
    }
}

impl Member {
    fn matches(&self, profile: &mesh::Profile) -> bool {
        self.endpoint == profile.endpoint && self.member == profile.member && self.incarnation == profile.incarnation
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Route {
    source: Member,
    relay: Member,
    destination: Member,
    nonce: String,
}

#[derive(Deserialize, Serialize)]
struct Challenge {
    nonce: String,
    signature: String,
}

fn transcript(role: &str, route: &Route, nonce: &str) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec(&("wevia-ssh-relay-v1", role, route, nonce))?)
}

fn forward_frame(input: &mut impl Read, output: &mut impl Write, limit: usize) -> Result<()> {
    let mut prefix = [0; 4];
    input.read_exact(&mut prefix)?;
    let length = u32::from_be_bytes(prefix) as u64;
    ensure!((1..=limit as u64).contains(&length), "中转握手消息长度无效。");
    output.write_all(&prefix)?;
    ensure!(io::copy(&mut input.take(length), output)? == length, "中转握手消息已断开。");
    output.flush()?;
    Ok(())
}

fn hint_path(state: &Path, target: &mesh::Profile) -> PathBuf {
    state.join("mesh").join(format!("relay-{}-{}.json", target.endpoint, target.incarnation))
}

pub(super) fn remember(state: &Path, target: &mesh::Profile, relay: &mesh::Profile) {
    let _ = crate::node::write_json(&hint_path(state, target), &serde_json::json!(Member::from(relay)));
}

pub(super) fn candidates<'a>(state: &Path, local: &mesh::Profile, target: &mesh::Profile,
    profiles: &'a [mesh::Profile]) -> (Vec<&'a mesh::Profile>, bool) {
    let path = hint_path(state, target);
    let hint = crate::node::json_file(&path).ok()
        .and_then(|record| serde_json::from_value::<Member>(record).ok());
    // In this compatibility phase only desktop SSH profiles host the WVR1
    // gateway. Native-only Android members do not advertise relay service.
    let mut candidates: Vec<_> = profiles.iter().filter(|p| p.ssh_access.is_some()
        && p.endpoint != local.endpoint && p.endpoint != target.endpoint).collect();
    candidates.sort_by_key(|p| !hint.as_ref().is_some_and(|hint| hint.matches(p)));
    let recent = candidates.first().is_some_and(|p| hint.as_ref().is_some_and(|hint| hint.matches(p)))
        && std::fs::metadata(path).and_then(|metadata| metadata.modified()).ok()
            .and_then(|modified| modified.elapsed().ok()).is_some_and(|age| age < RECENT_RELAY);
    (candidates, recent)
}

pub(super) fn open(state: &Path, source: &mesh::Profile, relay: &mesh::Profile, target: &mesh::Profile) -> Result<Flight> {
    open_for(state, source, relay, target, HANDSHAKE, None)
}

pub(super) fn open_for(state: &Path, source: &mesh::Profile, relay: &mesh::Profile, target: &mesh::Profile,
    timeout: Duration, until: Option<Instant>) -> Result<Flight> {
    let mut flight = Flight::connect_before(state, &relay.endpoint, timeout.min(HANDSHAKE), until)?;
    let route = Route { source: source.into(), relay: relay.into(), destination: target.into(), nonce: wire::nonce()? };
    let input = flight.input.as_mut().context("中转连接缺少输入。")?;
    input.write_all(&MAGIC)?;
    wire::write(input, &route, wire::HEADER_LIMIT)?;
    let challenge: Challenge = wire::read(&mut flight.output, wire::HEADER_LIMIT)?;
    ensure!(wire::hex(&challenge.nonce, 64), "中转挑战无效。");
    mesh::verify(&relay.member, &transcript("relay", &route, &challenge.nonce)?, &challenge.signature)?;
    let signed = wire::sign_for(state, source, &transcript("source", &route, &challenge.nonce)?)?;
    wire::write(input, &signed, wire::HEADER_LIMIT)?;
    ensure!(wire::read::<bool>(&mut flight.output, 16)?, "候选设备未受理中转。");
    flight.relay = Some(relay.clone());
    Ok(flight)
}

// Validate the entire routing frame before opening any target connection.
// The following TLS/SSH authentication still belongs to the actual target.
fn validate_inner(prefix: [u8; 4], frame: &serde_json::Value,
    source: &mesh::Profile, target: &mesh::Profile) -> Result<bool> {
    use weviar_core::{identity::MemberRef, tunnel::{NativeTunnel, NATIVE_MAGIC}};
    let native = prefix == NATIVE_MAGIC;
    ensure!(native || &prefix == wire::MAGIC, "中转仅接受成员 SSH 或原生通道。");
    if native {
        let hello: NativeTunnel = serde_json::from_value(frame.clone())?;
        hello.validate()?;
        ensure!(hello.source == MemberRef::from(source) && hello.target == MemberRef::from(target)
            && source.native_access.is_some() && target.native_access.is_some(),
            "原生中转身份与已授权路径不一致。");
    } else {
        let hello: wire::Hello = serde_json::from_value(frame.clone())?;
        ensure!(hello.action == wire::Action::Ssh && hello.from == source.endpoint && hello.member == source.member
            && hello.incarnation == source.incarnation && hello.to == target.endpoint && hello.target_incarnation == target.incarnation,
            "中转内层 SSH 身份与已授权路径不一致。");
    }
    Ok(native)
}

struct Permit<'a>(&'a AtomicUsize);

impl Drop for Permit<'_> {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::AcqRel); }
}

impl Gateway {
    pub(super) fn serve_relay(&self, mut socket: TcpStream) -> Result<()> {
        let route: Route = wire::read(&mut socket, wire::HEADER_LIMIT)?;
        ensure!(route.source.endpoint != route.destination.endpoint && route.relay.endpoint != route.source.endpoint
            && route.relay.endpoint != route.destination.endpoint && wire::hex(&route.nonce, 64), "中转路径无效。");
        let local = mesh::current_profile(&self.state)?.context("本机没有织域身份。")?;
        let active = mesh::active(&self.state)?;
        ensure!(route.relay.matches(&local) && active.iter().any(|p| p.same_enrollment(&local)), "中转成员身份已变化。");
        let source = active.iter().find(|p| route.source.matches(p)).context("中转来源已离开织域。")?;
        let target = active.iter().find(|p| route.destination.matches(p)).context("中转目标已离开织域。")?;
        let nonce = wire::nonce()?;
        let signature = wire::sign_for(&self.state, &local, &transcript("relay", &route, &nonce)?)?;
        wire::write(&mut socket, &Challenge { nonce: nonce.clone(), signature }, wire::HEADER_LIMIT)?;
        let signature: String = wire::read(&mut socket, wire::HEADER_LIMIT)?;
        mesh::verify(&source.member, &transcript("source", &route, &nonce)?, &signature)?;
        let count = self.relaying.fetch_add(1, Ordering::AcqRel);
        let _permit = Permit(&self.relaying);
        ensure!(count < 12 && !self.closed.load(Ordering::Acquire), "中转设备暂时没有空闲连接。");
        wire::write(&mut socket, &true, 16)?;

        let mut prefix = [0; 4];
        socket.read_exact(&mut prefix)?;
        ensure!(prefix == weviar_core::tunnel::NATIVE_MAGIC || &prefix == wire::MAGIC,
            "中转仅接受成员 SSH 或原生通道。");
        let frame: serde_json::Value = wire::read(&mut socket, wire::HEADER_LIMIT)?;
        let native = validate_inner(prefix, &frame, source, target)?;
        let mut flight = Flight::connect_for(&self.state, &target.endpoint, HANDSHAKE)?;
        let input = flight.input.as_mut().context("中转目标缺少输入。")?;
        input.write_all(&prefix)?;
        wire::write(input, &frame, wire::HEADER_LIMIT)?;
        if !native {
            forward_frame(&mut flight.output, &mut socket, wire::HEADER_LIMIT)?;
            forward_frame(&mut socket, input, wire::PROOF_LIMIT)?;
            forward_frame(&mut flight.output, &mut socket, wire::PROOF_LIMIT)?;
        }
        // Native traffic now consists entirely of endpoint-to-endpoint TLS.
        // The relay neither terminates that TLS nor selects a local account.
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        {
            let mut streams = self.streams.lock().unwrap();
            ensure!(!self.closed.load(Ordering::Acquire) && mesh::enrollments_active(&self.state, &local, source)?
                && mesh::enrollments_active(&self.state, &local, target)?, "中转授权已变化。");
            streams.insert(id, Stream { endpoint: source.endpoint.clone(), member: source.member.clone(),
                incarnation: source.incarnation.clone(), socket: socket.try_clone()?, sshd: None, member_relay: true, native: false });
        }
        let _stream = ProjectStream { gateway: self, id };
        flight.watch_members(&self.state, &local, target, Some(source));
        flight.forward(socket)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use weviar_core::{identity::{MemberRef, NativeAccess}, tunnel::{NativeTunnel, NATIVE_MAGIC, RelayRoute}};

    fn profile(id: u8) -> mesh::Profile {
        mesh::Profile { endpoint: format!("{id:02x}").repeat(32),
            member: format!("{:02x}", id + 10).repeat(32), incarnation: format!("{id:02x}").repeat(16),
            name: "synthetic route".into(), ssh_access: None,
            native_access: Some(NativeAccess {protocol:1, ca_der:"route-only-fixture".into()}) }
    }

    #[test]
    fn native_route_is_exact_and_preserves_the_existing_relay_transcript() {
        let (source, relay, target) = (profile(1), profile(2), profile(3));
        let route = Route {source:(&source).into(), relay:(&relay).into(), destination:(&target).into(), nonce:"41".repeat(32)};
        let portable = RelayRoute {source:MemberRef::from(&source), relay:MemberRef::from(&relay),
            destination:MemberRef::from(&target), nonce:route.nonce.clone()};
        assert_eq!(transcript("source", &route, "challenge").unwrap(),
            weviar_core::tunnel::relay_transcript("source", &portable, "challenge").unwrap());
        let header=NativeTunnel {version:1, source:MemberRef::from(&source), target:MemberRef::from(&target)};
        let frame=serde_json::to_value(&header).unwrap();
        assert!(validate_inner(NATIVE_MAGIC, &frame, &source, &target).unwrap());
        assert!(validate_inner(NATIVE_MAGIC, &frame, &relay, &target).is_err());
        assert!(validate_inner(NATIVE_MAGIC, &frame, &source, &relay).is_err());
        let mut changed=frame.clone(); changed["target"]["incarnation"]=json!("ff".repeat(16));
        assert!(validate_inner(NATIVE_MAGIC, &changed, &source, &target).is_err());
        let mut extra=frame; extra["account"]=json!("root");
        assert!(validate_inner(NATIVE_MAGIC, &extra, &source, &target).is_err());
        assert!(validate_inner(*b"GET ", &json!({}), &source, &target).is_err());
        let mut no_native=target.clone(); no_native.native_access=None;
        assert!(validate_inner(NATIVE_MAGIC, &serde_json::to_value(header).unwrap(), &source, &no_native).is_err());
    }
}
