//! Resolve a reservation in the same authenticated SFTP filesystem Rclone uses.
use crate::agent::transport::ChildGroup;
use super::runtime::{Peer, Runtime};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_SESSIONS: usize = 6;
const IDLE: Duration = Duration::from_secs(120);

// SFTP v3, as used by OpenSSH. REALPATH and the small files of a path proof.
fn frame(input: &mut impl Write, payload: &[u8]) -> io::Result<()> {
    input.write_all(&(payload.len() as u32).to_be_bytes())?;
    input.write_all(payload)?;
    input.flush()
}

fn reply(output: &mut impl Read) -> Option<Vec<u8>> {
    let mut length = [0; 4];
    output.read_exact(&mut length).ok()?;
    let length = u32::from_be_bytes(length) as usize;
    if !(5..=65536).contains(&length) {
        return None;
    }
    let mut packet = vec![0; length];
    output.read_exact(&mut packet).ok()?;
    Some(packet)
}

// REALPATH, OPEN and REMOVE take a path. READ, WRITE and CLOSE take an
// opaque handle. Both are length-prefixed SFTP strings.
fn request(input: &mut impl Write, kind: u8, id: u32, key: &[u8], args: &[&[u8]]) -> Option<()> {
    let mut packet = Vec::with_capacity(9 + key.len() + args.iter().map(|v| v.len()).sum::<usize>());
    packet.push(kind);
    packet.extend(id.to_be_bytes());
    packet.extend(u32::try_from(key.len()).ok()?.to_be_bytes());
    packet.extend_from_slice(key);
    for bytes in args { packet.extend_from_slice(bytes); }
    frame(input, &packet).ok()
}

// At most two paths, or two reads followed by CLOSE. Replies may be out of
// order. Never let a stale or repeated ID serve as another operation's reply.
fn replies(output: &mut impl Read, first: u32, count: usize,
    mut accept: impl FnMut(usize, &[u8]) -> Option<()>) -> Option<()> {
    let mut seen = [false; 3];
    let slots = seen.get_mut(..count)?;
    for _ in 0..count {
        let packet = reply(output)?;
        let id = u32::from_be_bytes(packet[1..5].try_into().ok()?);
        let i = id.checked_sub(first)? as usize;
        if std::mem::replace(slots.get_mut(i)?, true) { return None; }
        accept(i, &packet)?;
    }
    Some(())
}

fn name(packet: &[u8]) -> Option<Result<String, ()>> {
    match packet[0] {
        104 if packet.get(5..9)? == 1u32.to_be_bytes() => {
            let len=u32::from_be_bytes(packet.get(9..13)?.try_into().ok()?) as usize;
            let value=std::str::from_utf8(packet.get(13..13usize.checked_add(len)?)?).ok()?;
            (value.starts_with('/') && !value.contains('\0')).then(||Ok(value.into()))
        }
        101 if packet.get(5..9)? == 2u32.to_be_bytes() => Some(Err(())),
        _ => None,
    }
}
fn initialize(input: &mut impl Write, output: &mut impl Read) -> Option<()> {
    frame(input, &[1, 0, 0, 0, 3]).ok()?;
    (reply(output)?.get(..5)? == [2, 0, 0, 0, 3]).then_some(())
}

fn canonical_many(input: &mut impl Write, output: &mut impl Read, paths: &[String],
    serial: &mut u32) -> Option<Vec<Option<String>>> {
    // IDs are never reused within a session, even after an absent-path
    // lookup. A partial or desynchronized reply retires the whole session.
    let first = serial.checked_add(1)?;
    *serial = serial.checked_add(2 * u32::try_from(paths.len()).ok()?)?;
    let mut result = vec![None; paths.len()];
    for (i, path) in paths.iter().enumerate() {
        request(input, 16, first + i as u32, path.as_bytes(), &[])?;
    }
    let mut parents = Vec::new();
    replies(output, first, paths.len(), |i, packet| {
        match name(packet) {
            Some(Ok(path)) => result[i] = Some(path),
            Some(Err(())) => {
                let (parent, child) = match paths[i].rsplit_once('/') {
                    Some(("", name)) => ("/", name),
                    Some(pair) => pair,
                    None => (".", paths[i].as_str()),
                };
                if !matches!(child, "" | "." | "..") {
                    parents.push((i, parent, child));
                }
            }
            None => {}
        }
        Some(())
    })?;
    let parent_id = first + paths.len() as u32;
    for (i, (_, parent, _)) in parents.iter().enumerate() {
        request(input, 16, parent_id + i as u32, parent.as_bytes(), &[])?;
    }
    replies(output, parent_id, parents.len(), |i, packet| {
        if let Some(Ok(parent)) = name(packet) {
            let (target, _, child) = parents[i];
            result[target] = Some(super::locations::join(&parent, child, false));
        }
        Some(())
    })?;
    Some(result)
}

type Paths = Vec<Option<String>>;

enum Proof {
    Read([u8; 32]),
    Create([u8; 32]),
}

// One new handle per challenge. A protocol failure retires the whole session.
fn prove(input: &mut impl Write, output: &mut impl Read, path: &str, proof: Proof,
    serial: &mut u32) -> Option<bool> {
    let first = serial.checked_add(1)?;
    *serial = serial.checked_add(4)?;
    let flags: u32 = match proof {
        Proof::Read(_) => 1,
        Proof::Create(_) => 0x2a, // WRITE | CREAT | EXCL
    };
    request(input, 3, first, path.as_bytes(), &[&flags.to_be_bytes(), &[0; 4]])?;
    let packet = reply(output)?;
    if packet[1..5] != first.to_be_bytes() { return None; }
    if packet[0] == 101 { return Some(false); }
    let length = u32::from_be_bytes(packet.get(5..9)?.try_into().ok()?) as usize;
    if packet[0] != 102 || length > 256 || packet.len() != 9 + length { return None; }
    let handle = &packet[9..];

    let mut ok = true;
    match proof {
        Proof::Read(expected) => {
            // Require both matching bytes and EOF exactly at offset 32.
            request(input, 5, first + 1, handle, &[&[0; 8], &32u32.to_be_bytes()])?;
            request(input, 5, first + 2, handle, &[&32u64.to_be_bytes(), &1u32.to_be_bytes()])?;
            request(input, 4, first + 3, handle, &[])?;
            replies(output, first + 1, 3, |i, packet| {
                let field = u32::from_be_bytes(packet.get(5..9)?.try_into().ok()?);
                ok &= match (i, packet[0]) {
                    (0, 103) => field == 32 && packet[9..] == expected,
                    (1, 101) => field == 1,
                    (2, 101) if field == 0 => true,
                    (0, 101) | (1, 103) => false,
                    _ => return None,
                };
                Some(())
            })?;
        }
        Proof::Create(content) => {
            request(input, 6, first + 1, handle, &[&[0; 8], &32u32.to_be_bytes(), &content])?;
            request(input, 4, first + 2, handle, &[])?;
            replies(output, first + 1, 2, |_, packet| {
                if packet[0] != 101 { return None; }
                ok &= packet.get(5..9)? == [0; 4];
                Some(())
            })?;
            if !ok {
                request(input, 13, first + 3, path.as_bytes(), &[])?;
                let removed = reply(output)?;
                if removed[0] != 101 || removed[1..5] != (first + 3).to_be_bytes()
                    || !matches!(u32::from_be_bytes(removed.get(5..9)?.try_into().ok()?), 0 | 2) {
                    return None;
                }
            }
        }
    }
    Some(ok)
}

enum Request {
    Paths(Vec<String>, mpsc::SyncSender<Option<Paths>>),
    Proof(String, Proof, mpsc::SyncSender<Option<bool>>),
}

enum Outcome<T = Paths> { Complete(T), Failed, Busy }

struct Session {
    child: Mutex<Option<ChildGroup>>,
    requests: Mutex<mpsc::Sender<Request>>,
}

impl Session {
    fn start(ssh: &[String]) -> Option<Self> {
        let mut command = Command::new(ssh.first()?);
        command.args(&ssh[1..ssh.len() - 2]).args([
            "-T", "-o", "StrictHostKeyChecking=yes", "-s", ssh.last()?, "sftp",
        ]);
        let mut child = ChildGroup::spawn(command.stdin(Stdio::piped())
            .stdout(Stdio::piped()).stderr(Stdio::null())).ok()?;
        let mut input = child.inner().stdin.take()?;
        let mut output = child.inner().stdout.take()?;
        let (send, receive) = mpsc::channel::<Request>();
        std::thread::spawn(move || {
            if initialize(&mut input, &mut output).is_none() { return; }
            let mut serial = 0;
            while let Ok(request) = receive.recv() {
                match request {
                    Request::Paths(paths, response) => {
                        let result = canonical_many(&mut input, &mut output, &paths, &mut serial);
                        let healthy = result.is_some();
                        if response.send(result).is_err() || !healthy { break; }
                    }
                    Request::Proof(path, proof, response) => {
                        let result = prove(&mut input, &mut output, &path, proof, &mut serial);
                        if response.send(result).is_err() || result.is_none() { break; }
                    }
                }
            }
        });
        Some(Self { child: Mutex::new(Some(child)), requests: Mutex::new(send) })
    }

    fn close(&self) {
        // Do not hold the request mutex: retirement must interrupt blocked
        // SFTP I/O and also terminate the corresponding ProxyCommand.
        drop(self.child.lock().unwrap().take());
    }

    fn query(&self, paths: &[String], deadline: Instant) -> Outcome {
        self.exchange(deadline, |send| Request::Paths(paths.to_vec(), send))
    }

    fn exchange<T>(&self, deadline: Instant, task: impl FnOnce(mpsc::SyncSender<Option<T>>) -> Request) -> Outcome<T> {
        let Ok(requests) = self.requests.try_lock() else { return Outcome::Busy; };
        if self.child.lock().unwrap().is_none() || Instant::now() >= deadline {
            return Outcome::Failed;
        }
        let (send, receive) = mpsc::sync_channel(1);
        if requests.send(task(send)).is_ok() {
            if let Ok(Some(result)) = receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                return Outcome::Complete(result);
            }
        }
        self.close();
        Outcome::Failed
    }
}

fn valid(ssh: &[String], paths: &[String]) -> bool {
    !paths.is_empty() && paths.len() <= 2 && paths.iter().all(|p| p.len() <= 32768)
        && ssh.len() >= 3 && ssh[ssh.len() - 2] == "-tt"
}

fn once(ssh: &[String], paths: &[String], deadline: Instant) -> Paths {
    if Instant::now() < deadline {
        if let Some(session) = Session::start(ssh) {
            if let Outcome::Complete(result) = session.query(paths, deadline) {
                return result;
            }
        }
    }
    vec![None; paths.len()]
}

struct Entry {
    binding: String,
    ssh: Vec<String>,
    used: Instant,
    session: Arc<Session>,
}

#[derive(Default)]
struct State {
    closed: bool,
    entries: HashMap<String, Entry>,
}

impl State {
    fn reap(&mut self) {
        self.entries.retain(|_, entry| {
            Arc::strong_count(&entry.session) > 1 || entry.used.elapsed() < IDLE
        });
    }

    fn remove(&mut self, endpoint: &str) {
        if let Some(entry) = self.entries.remove(endpoint) { entry.session.close(); }
    }

    fn current(&self, endpoint: &str, session: &Arc<Session>) -> bool {
        !self.closed && self.entries.get(endpoint)
            .is_some_and(|entry| Arc::ptr_eq(&entry.session, session))
    }

    fn start(&mut self, endpoint: &str, binding: &str, ssh: &[String]) -> Option<Arc<Session>> {
        let session = Arc::new(Session::start(ssh)?);
        self.entries.insert(endpoint.into(), Entry {
            binding: binding.into(), ssh: ssh.to_vec(), used: Instant::now(),
            session: Arc::clone(&session),
        });
        Some(session)
    }
}

#[derive(Default)]
pub(super) struct Pool(Mutex<State>);

impl Pool {
    pub(super) fn reap(&self) { self.0.lock().unwrap().reap(); }

    pub(super) fn forget(&self, endpoint: &str) {
        self.0.lock().unwrap().remove(endpoint);
    }

    pub(super) fn close(&self) {
        let mut state = self.0.lock().unwrap();
        state.closed = true;
        for (_, entry) in state.entries.drain() { entry.session.close(); }
    }

    fn resolve_many(&self, endpoint: &str, binding: Option<&str>, ssh: &[String], paths: &[String]) -> Paths {
        let fallback = || vec![None; paths.len()];
        if !valid(ssh, paths) { return fallback(); }
        let deadline = Instant::now() + Duration::from_secs(crate::node::mesh_gateway::SSH_PROBE_TIMEOUT_SECS);
        let mut state = self.0.lock().unwrap();
        if state.closed { return fallback(); }
        let Some(binding) = binding else {
            state.remove(endpoint);
            drop(state);
            return once(ssh, paths, deadline);
        };
        state.reap();
        if state.entries.get(endpoint).is_some_and(|e| e.binding != binding || e.ssh != ssh) {
            state.remove(endpoint);
        }
        let session = if let Some(entry) = state.entries.get_mut(endpoint) {
            entry.used = Instant::now();
            Arc::clone(&entry.session)
        } else {
            if state.entries.len() >= MAX_SESSIONS {
                let victim = state.entries.iter()
                    .filter(|(_, e)| Arc::strong_count(&e.session) == 1)
                    .min_by_key(|(_, e)| e.used).map(|(key, _)| key.clone());
                if let Some(victim) = victim { state.remove(&victim); }
                else {
                    // Do not queue behind unrelated peers or grow the pool.
                    drop(state);
                    return once(ssh, paths, deadline);
                }
            }
            let Some(session) = state.start(endpoint, binding, ssh) else { return fallback(); };
            session
        };
        drop(state);
        let mut active = session;
        let result = match active.query(paths, deadline) {
            Outcome::Complete(result) => result,
            // Concurrent preflights remain independent; their read-only
            // overflow uses the old one-shot path under the same deadline.
            Outcome::Busy => once(ssh, paths, deadline),
            Outcome::Failed => {
                let mut state = self.0.lock().unwrap();
                if !state.current(endpoint, &active) { return fallback(); }
                state.remove(endpoint);
                if Instant::now() >= deadline { return fallback(); }
                let Some(replacement) = state.start(endpoint, binding, ssh) else { return fallback(); };
                active = replacement;
                drop(state);
                match active.query(paths, deadline) {
                    Outcome::Complete(result) => result,
                    _ => {
                        let mut state = self.0.lock().unwrap();
                        if state.current(endpoint, &active) { state.remove(endpoint); }
                        return fallback();
                    }
                }
            }
        };
        // Forget/close or a replacement while the query was in progress
        // must not publish evidence from the retired binding.
        let mut state = self.0.lock().unwrap();
        if !state.current(endpoint, &active) { return fallback(); }
        state.entries.get_mut(endpoint).unwrap().used = Instant::now();
        result
    }
}

impl Runtime {
    // Only use the original SFTP connection that just resolved this path.
    // Missing or busy sessions leave the existing bounded Rclone path intact.
    // The inner `None` means that the binding was replaced meanwhile.
    fn proof(&self, loc: &super::locations::Location, env: &super::rclone::Env, alias: &str, wire: &str,
        task: impl FnOnce(mpsc::SyncSender<Option<bool>>) -> Request) -> Option<Option<bool>> {
        let peer = loc.peer.as_ref()?;
        if !wire.starts_with('/') || wire.starts_with("//") || wire.len() > 32768
            || !wire.rsplit('/').next()?.strip_prefix(".wevia-resource-").is_some_and(super::dispatch_receipt::valid_id)
            || !super::rclone::pool_allowed(env)
            || !super::copy::sftp_path(loc, &format!("{alias}:{wire}"), "").ok()?.1 {
            return None;
        }
        let ssh = env.get(&format!("RCLONE_CONFIG_{}_SSH", alias.to_ascii_uppercase()))?;
        let binding = self.peer_cache_key(peer, "sftp-realpath")?;
        let session = {
            let mut state = self.sftp_paths.0.lock().unwrap();
            state.reap();
            let entry = state.entries.get(&peer.endpoint)?;
            if entry.binding != binding || super::rclone::sftp_command(entry.ssh.clone()).ok()? != *ssh {
                return None;
            }
            entry.session.clone()
        };
        let deadline = Instant::now() + Duration::from_secs(crate::node::mesh_gateway::SSH_PROBE_TIMEOUT_SECS);
        let outcome = session.exchange(deadline, task);
        let mut state = self.sftp_paths.0.lock().unwrap();
        if !state.current(&peer.endpoint, &session) { return Some(None); }
        match outcome {
            Outcome::Complete(answer) => {
                state.entries.get_mut(&peer.endpoint)?.used = Instant::now();
                Some(Some(answer))
            }
            Outcome::Busy => None,
            Outcome::Failed => {
                state.remove(&peer.endpoint);
                None
            }
        }
    }

    pub(super) fn check_witness(&self, loc: &super::locations::Location, env: &super::rclone::Env,
        alias: &str, wire: &str, token: &str) -> Option<bool> {
        let expected = token.as_bytes().try_into().ok()?;
        self.proof(loc, env, alias, wire, |send| Request::Proof(wire.to_owned(), Proof::Read(expected), send))
            .map(|answer| answer.unwrap_or(false))
    }

    /// Answer the write challenge that belongs to a witness. Without a
    /// confirmation the caller falls back to Rclone, which reports the reason.
    pub(super) fn place_witness(&self, loc: &super::locations::Location, env: &super::rclone::Env,
        alias: &str, wire: &str, content: &str) -> bool {
        let Ok(bytes) = content.as_bytes().try_into() else { return false; };
        self.proof(loc, env, alias, wire, |send| Request::Proof(format!("{wire}.write"), Proof::Create(bytes), send)) == Some(Some(true))
    }

    pub(super) fn resolve_sftp_paths(&self, peer: &Peer, ssh: &[String], paths: &[String]) -> Paths {
        // A generation and the actual identity/host-pin file stamps are
        // checked for every reuse. The argv includes the selected account
        // and current proxy binding. No canonical path is retained here.
        let binding = self.peer_cache_key(peer, "sftp-realpath");
        self.sftp_paths.resolve_many(&peer.endpoint, binding.as_deref(), ssh, paths)
    }

    pub(super) fn resolve_sftp_path(&self, peer: &Peer, ssh: &[String], path: &str) -> Option<String> {
        self.resolve_sftp_paths(peer, ssh, &[path.to_owned()]).pop().flatten()
    }
}

#[cfg(test)]
fn canonical(input: &mut impl Write, output: &mut impl Read, path: &str) -> Option<String> {
    initialize(input, output)?;
    canonical_many(input, output, &[path.into()], &mut 0)?.pop().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(kind: u8, id: u32, field: u32, data: &[u8]) -> Vec<u8> {
        let mut packet = vec![kind];
        packet.extend(id.to_be_bytes());
        packet.extend(field.to_be_bytes());
        packet.extend_from_slice(data);
        packet
    }

    fn named(id: u32, path: &str) -> Vec<u8> {
        let mut value = packet(104, id, 1, &(path.len() as u32).to_be_bytes());
        value.extend_from_slice(path.as_bytes());
        value
    }

    #[test]
    fn witness_requires_matching_content_exact_eof_and_current_request_ids() {
        let expected = [b'a'; 32];
        let check = |data: &[u8], eof: bool, second_id: u32| {
            let mut responses = Vec::new();
            let mut send = |kind, id, size, bytes: &[u8]| {
                frame(&mut responses, &packet(kind, id, size, bytes)).unwrap();
            };
            send(102, 11, 1, b"h");
            // Even a valid EOF can arrive before the body.
            if eof { send(101, second_id, 1, b""); } else { send(103, second_id, 1, b"x"); }
            send(103, 12, data.len() as u32, data);
            send(101, 14, 0, b"");
            let mut serial = 10;
            let result = prove(&mut Vec::new(), &mut responses.as_slice(), "/test", Proof::Read(expected), &mut serial);
            assert_eq!(serial, 14);
            result
        };
        assert_eq!(check(&expected, true, 13), Some(true));
        assert_eq!(check(&expected, false, 13), Some(false));
        assert_eq!(check(&[b'b'; 32], true, 13), Some(false));
        assert_eq!(check(&expected[..31], true, 13), Some(false));
        assert_eq!(check(&expected, true, 9), None);
        assert_eq!(check(&expected, true, 12), None);
    }

    #[cfg(unix)]
    #[test]
    fn write_answer_is_created_once_and_never_replaces_a_file() {
        let Some(server) = ["/usr/lib/openssh/sftp-server", "/usr/libexec/sftp-server", "/usr/lib/ssh/sftp-server"]
            .into_iter().find(|path| std::path::Path::new(path).is_file()) else { return };
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("证明 file.write");
        let mut child = Command::new(server).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (mut input, mut output) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        initialize(&mut input, &mut output).unwrap();
        let mut serial = 0;
        let mut answer = |path: &std::path::Path, byte| {
            prove(&mut input, &mut output, path.to_str().unwrap(), Proof::Create([byte; 32]), &mut serial)
        };
        assert_eq!(answer(&path, b'a'), Some(true));
        assert_eq!(answer(&path, b'b'), Some(false));
        assert_eq!(std::fs::read(&path).unwrap(), [b'a'; 32]);
        assert_eq!(answer(&temp.path().join("missing/file"), b'a'), Some(false));
        // The session stays usable after a refusal.
        assert_eq!(answer(&temp.path().join("next"), b'c'), Some(true));
        drop(input);
        child.wait().unwrap();
    }

    #[test]
    fn a_failed_write_answer_is_removed_before_the_fallback() {
        let prove_write = |responses: &[u8]| {
            let mut sent = Vec::new();
            let result = prove(&mut sent, &mut &responses[..], "/proof", Proof::Create([b'a'; 32]), &mut 0);
            let mut packets = sent.as_slice();
            let kinds: Vec<u8> = std::iter::from_fn(|| reply(&mut packets).map(|p| p[0])).collect();
            (result, kinds)
        };
        let mut responses = Vec::new();
        frame(&mut responses, &packet(102, 1, 2, b"h")).unwrap();
        // A malformed handle must never be echoed in WRITE, CLOSE or REMOVE.
        assert_eq!(prove_write(&responses), (None, vec![3]));
        responses.clear();
        frame(&mut responses, &packet(102, 1, 1, b"h")).unwrap();
        assert_eq!(prove_write(&responses).0, None); // disconnected after OPEN
        for (id, status) in [(3, 0), (2, 4), (4, 0)] {
            frame(&mut responses, &packet(101, id, status, &[])).unwrap();
        }
        assert_eq!(prove_write(&responses), (Some(false), vec![3, 6, 4, 13]));
        *responses.last_mut().unwrap() = 3; // failed removal is not a clean refusal
        assert_eq!(prove_write(&responses), (None, vec![3, 6, 4, 13]));
    }

    #[test]
    fn batch_accepts_out_of_order_replies_and_resolves_absent_parent_once() {
        let mut output=Vec::new();
        frame(&mut output,&[2,0,0,0,3]).unwrap();
        frame(&mut output, &packet(101, 2, 2, &[])).unwrap();
        frame(&mut output,&named(1,"/actual/source")).unwrap();
        frame(&mut output,&named(3,"/actual/parent")).unwrap();
        let mut input=Vec::new();
        let mut responses = output.as_slice();
        initialize(&mut input, &mut responses).unwrap();
        assert_eq!(canonical_many(&mut input, &mut responses, &["/link/source".into(),"/link/target".into()], &mut 0),
            Some(vec![Some("/actual/source".into()),Some("/actual/parent/target".into())]));
        let mut packets=input.as_slice();
        assert_eq!(reply(&mut packets).unwrap(),[1,0,0,0,3]);
        assert_eq!(&reply(&mut packets).unwrap()[1..5],1u32.to_be_bytes());
        assert_eq!(&reply(&mut packets).unwrap()[1..5],2u32.to_be_bytes());
        assert_eq!(&reply(&mut packets).unwrap()[1..5],3u32.to_be_bytes());
        assert!(packets.is_empty());
    }

    #[test]
    fn repeated_queries_use_fresh_ids_and_discard_partial_protocol_failure() {
        let mut output = Vec::new();
        frame(&mut output, &named(1, "/actual/one")).unwrap();
        frame(&mut output, &named(3, "/actual/two")).unwrap();
        frame(&mut output, &named(5, "/actual/three")).unwrap();
        frame(&mut output, &named(5, "/stale/duplicate")).unwrap();
        let mut output = output.as_slice();
        let mut input = Vec::new();
        let mut serial = 0;
        let path = ["/file".into()];
        assert_eq!(canonical_many(&mut input, &mut output, &path, &mut serial),
            Some(vec![Some("/actual/one".into())]));
        assert_eq!(canonical_many(&mut input, &mut output, &path, &mut serial),
            Some(vec![Some("/actual/two".into())]));
        assert_eq!(canonical_many(&mut input, &mut output, &["/a".into(), "/b".into()], &mut serial), None);
    }

    #[cfg(unix)]
    #[test]
    fn session_reuse_refreshes_path_and_reopens_after_retirement_or_eof() -> io::Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};
        let temp = tempfile::tempdir()?;
        let ssh = temp.path().join("ssh");
        let mut first = Vec::new();
        let mut second = Vec::new();
        frame(&mut first, &named(1, "/actual/one"))?;
        frame(&mut second, &named(3, "/actual/two"))?;
        fs::write(ssh.with_extension("first"), first)?;
        fs::write(ssh.with_extension("second"), second)?;
        fs::write(&ssh, r#"#!/bin/sh
printf x >> "$0.count"
dd bs=1 count=9 of=/dev/null 2>/dev/null
printf '\000\000\000\005\002\000\000\000\003'
dd bs=1 count=18 of=/dev/null 2>/dev/null
cat "$0.first"
dd bs=1 count=18 of=/dev/null 2>/dev/null
cat "$0.second"
"#)?;
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
        let args = [ssh.to_string_lossy().into_owned(), "-tt".into(), "peer".into()];
        let pool = Pool::default();
        let resolve = |binding| pool.resolve_many("peer", Some(binding), &args, &["/file".into()]);
        assert_eq!(resolve("generation-a"), vec![Some("/actual/one".into())]);
        assert_eq!(resolve("generation-a"), vec![Some("/actual/two".into())]);
        assert_eq!(fs::read(ssh.with_extension("count"))?, b"x");
        // The fixture exits after its second response. A read-only retry
        // creates exactly one new authenticated session.
        assert_eq!(resolve("generation-a"), vec![Some("/actual/one".into())]);
        assert_eq!(fs::read(ssh.with_extension("count"))?, b"xx");
        assert_eq!(resolve("generation-b"), vec![Some("/actual/one".into())]);
        assert_eq!(fs::read(ssh.with_extension("count"))?, b"xxx");
        pool.forget("peer");
        assert_eq!(resolve("generation-b"), vec![Some("/actual/one".into())]);
        assert_eq!(fs::read(ssh.with_extension("count"))?, b"xxxx");
        pool.close();
        assert_eq!(resolve("generation-b"), vec![None]);
        assert_eq!(fs::read(ssh.with_extension("count"))?, b"xxxx");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn slow_ssh_start_still_resolves_the_file() -> io::Result<()> {
        use std::{fs, os::unix::fs::PermissionsExt};

        let temp = tempfile::tempdir()?;
        let ssh = temp.path().join("ssh");
        let mut response = Vec::new();
        frame(&mut response, &named(1, "/actual/file"))?;
        fs::write(ssh.with_extension("reply"), response)?;
        fs::write(&ssh, r#"#!/bin/sh
dd bs=1 count=9 of=/dev/null 2>/dev/null
sleep 6
printf '\000\000\000\005\002\000\000\000\003'
dd bs=1 count=18 of=/dev/null 2>/dev/null
cat "$0.reply"
"#)?;
        fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700))?;
        let args = [ssh.to_string_lossy().into_owned(), "-tt".into(), "peer".into()];
        assert_eq!(Pool::default().resolve_many("peer", Some("binding"), &args, &["/file".into()]),
            vec![Some("/actual/file".into())]);
        Ok(())
    }

    #[test]
    fn unavailable_ssh_or_an_invalid_reply_leaves_the_path_unverified() {
        let temp = tempfile::tempdir().unwrap();
        let ssh = [
            temp.path()
                .join("missing-ssh")
                .to_string_lossy()
                .into_owned(),
            "-tt".into(),
            "peer".into(),
        ];
        assert_eq!(Pool::default().resolve_many("peer", Some("binding"), &ssh, &["/ordinary".into()]), vec![None]);
        assert!(reply(&mut u32::MAX.to_be_bytes().as_slice()).is_none());
        assert!(canonical(
            &mut Vec::new(),
            &mut [0, 0, 0, 5, 2, 0, 0, 0, 1].as_slice(),
            "/ordinary"
        )
        .is_none());
    }
}
