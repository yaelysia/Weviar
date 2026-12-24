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

fn request(input: &mut impl Write, path: &str, id: u32) -> Option<()> {
    let mut request = vec![16];
    request.extend(id.to_be_bytes());
    request.extend(u32::try_from(path.len()).ok()?.to_be_bytes());
    request.extend(path.as_bytes());
    frame(input, &request).ok()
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
        request(input, path, first + i as u32)?;
    }
    let mut seen = vec![false; paths.len()];
    let mut parents = Vec::new();
    for _ in paths {
        let packet = reply(output)?;
        let id = u32::from_be_bytes(packet.get(1..5)?.try_into().ok()?);
        let i = id.checked_sub(first)? as usize;
        if i >= paths.len() || seen[i] { return None; }
        seen[i] = true;
        match name(&packet) {
            Some(Ok(path)) => result[i] = Some(path),
            Some(Err(())) => {
                let (parent, child) = match paths[i].rsplit_once('/') {
                    Some(("", name)) => ("/", name),
                    Some(pair) => pair,
                    None => (".", paths[i].as_str()),
                };
                if !matches!(child, "" | "." | "..") {
                    parents.push((i, parent.to_owned(), child.to_owned()));
                }
            }
            None => {}
        }
    }
    let parent_id = first + paths.len() as u32;
    for (i, (_, parent, _)) in parents.iter().enumerate() {
        request(input, parent, parent_id + i as u32)?;
    }
    let mut seen = vec![false; parents.len()];
    for _ in &parents {
        let packet = reply(output)?;
        let id = u32::from_be_bytes(packet.get(1..5)?.try_into().ok()?);
        let i = id.checked_sub(parent_id)? as usize;
        if i >= parents.len() || seen[i] { return None; }
        seen[i] = true;
        if let Some(Ok(parent)) = name(&packet) {
            let (target, _, child) = &parents[i];
            result[*target] = Some(super::locations::join(&parent, child, false));
        }
    }
    Some(result)
}

type Paths = Vec<Option<String>>;

// Read exactly one new owner witness. Do not return file data or retain a
// handle across requests. A match requires the 32 bytes AND EOF at byte 32.
fn witness(input: &mut impl Write, output: &mut impl Read, path: &str, expected: &[u8; 32],
    serial: &mut u32) -> Option<bool> {
    let first = serial.checked_add(1)?;
    *serial = serial.checked_add(4)?;
    let mut open = vec![3]; // SSH_FXP_OPEN, SSH_FXF_READ, no attributes
    open.extend(first.to_be_bytes());
    open.extend(u32::try_from(path.len()).ok()?.to_be_bytes());
    open.extend(path.as_bytes());
    open.extend(1u32.to_be_bytes());
    open.extend(0u32.to_be_bytes());
    frame(input, &open).ok()?;
    let handle = reply(output)?;
    if handle[1..5] != first.to_be_bytes() { return None; }
    if handle[0] == 101 { return Some(false); }
    let length = u32::from_be_bytes(handle.get(5..9)?.try_into().ok()?) as usize;
    if handle[0] != 102 || length > 256 || length + 9 != handle.len() { return None; }

    // Pipeline the two independent reads. CLOSE follows them on this handle.
    // Replies may arrive out of order. A missing or duplicate id retires it.
    for (index, offset, count) in [(1, 0u64, 32u32), (2, 32, 1), (3, 0, 0)] {
        let mut packet = vec![if count == 0 { 4 } else { 5 }];
        packet.extend((first + index).to_be_bytes());
        packet.extend(&handle[5..]);
        if count != 0 {
            packet.extend(offset.to_be_bytes());
            packet.extend(count.to_be_bytes());
        }
        frame(input, &packet).ok()?;
    }
    let mut answers = [None; 3];
    for _ in 0..3 {
        let packet = reply(output)?;
        let id = u32::from_be_bytes(packet[1..5].try_into().ok()?);
        let slot = id.checked_sub(first + 1)? as usize;
        let item = answers.get_mut(slot)?;
        if item.is_some() { return None; }
        let field = u32::from_be_bytes(packet.get(5..9)?.try_into().ok()?);
        *item = Some(match (slot, packet[0]) {
            (0, 103) => field == 32 && &packet[9..] == expected,
            (1, 101) => field == 1, // SSH_FX_EOF
            (2, 101) if field == 0 => true,
            (0, 101) | (1, 103) => false,
            _ => return None,
        });
    }
    Some(answers == [Some(true); 3])
}

/// Create the answer to an owner's write challenge. An existing file is never
/// touched. `false` means that no file of ours is left behind.
fn place(input: &mut impl Write, output: &mut impl Read, path: &str, content: &[u8; 32],
    serial: &mut u32) -> Option<bool> {
    let first = serial.checked_add(1)?;
    *serial = serial.checked_add(4)?;
    let length = u32::try_from(path.len()).ok()?.to_be_bytes();
    let mut open = vec![3]; // SSH_FXP_OPEN, WRITE | CREAT | EXCL, no attributes
    open.extend(first.to_be_bytes());
    open.extend(length);
    open.extend(path.as_bytes());
    open.extend(0x2au32.to_be_bytes());
    open.extend(0u32.to_be_bytes());
    frame(input, &open).ok()?;
    let handle = reply(output)?;
    if handle[1..5] != first.to_be_bytes() { return None; }
    if handle[0] == 101 { return Some(false); }
    if handle[0] != 102 { return None; }

    let mut write = vec![6];
    write.extend((first + 1).to_be_bytes());
    write.extend(&handle[5..]);
    write.extend(0u64.to_be_bytes());
    write.extend(32u32.to_be_bytes());
    write.extend(content);
    frame(input, &write).ok()?;
    let mut close = vec![4];
    close.extend((first + 2).to_be_bytes());
    close.extend(&handle[5..]);
    frame(input, &close).ok()?;
    let mut status = [None; 2];
    for _ in 0..2 {
        let packet = reply(output)?;
        let slot = u32::from_be_bytes(packet[1..5].try_into().ok()?).checked_sub(first + 1)? as usize;
        let item = status.get_mut(slot)?;
        if packet[0] != 101 || item.is_some() { return None; }
        *item = Some(packet.get(5..9)? == [0; 4]);
    }
    if status == [Some(true); 2] { return Some(true); }
    let mut remove = vec![13];
    remove.extend((first + 3).to_be_bytes());
    remove.extend(length);
    remove.extend(path.as_bytes());
    frame(input, &remove).ok()?;
    (reply(output)?[1..5] == (first + 3).to_be_bytes()).then_some(false)
}

enum Request {
    Paths(Vec<String>, mpsc::SyncSender<Option<Paths>>),
    Witness(String, [u8; 32], mpsc::SyncSender<Option<bool>>),
    Place(String, [u8; 32], mpsc::SyncSender<Option<bool>>),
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
                    Request::Witness(path, expected, response) => {
                        let result = witness(&mut input, &mut output, &path, &expected, &mut serial);
                        if response.send(result).is_err() || result.is_none() { break; }
                    }
                    Request::Place(path, content, response) => {
                        let result = place(&mut input, &mut output, &path, &content, &mut serial);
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
            if entry.binding != binding || super::locations::sftp_command(entry.ssh.clone()).ok()? != *ssh {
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
        self.proof(loc, env, alias, wire, |send| Request::Witness(wire.to_owned(), expected, send))
            .map(|answer| answer.unwrap_or(false))
    }

    /// Answer the write challenge that belongs to a witness. Without a
    /// confirmation the caller falls back to Rclone, which reports the reason.
    pub(super) fn place_witness(&self, loc: &super::locations::Location, env: &super::rclone::Env,
        alias: &str, wire: &str, content: &str) -> bool {
        let Ok(bytes) = content.as_bytes().try_into() else { return false; };
        self.proof(loc, env, alias, wire, |send| Request::Place(format!("{wire}.write"), bytes, send)) == Some(Some(true))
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

    fn named(id: u32, path: &str) -> Vec<u8> {
        let mut packet = vec![104];
        packet.extend(id.to_be_bytes());
        packet.extend(1u32.to_be_bytes());
        packet.extend((path.len() as u32).to_be_bytes());
        packet.extend(path.as_bytes());
        packet
    }

    #[test]
    fn witness_requires_matching_content_exact_eof_and_current_request_ids() {
        let expected = [b'a'; 32];
        let check = |data: &[u8], eof: bool, second_id: u32| {
            let mut responses = Vec::new();
            let mut packet = |kind, id: u32, size: u32, bytes: &[u8]| {
                let mut buf = vec![kind];
                buf.extend(id.to_be_bytes());
                buf.extend(size.to_be_bytes());
                buf.extend(bytes);
                frame(&mut responses, &buf).unwrap();
            };
            packet(102, 11, 1, b"h");
            // Even a valid EOF can arrive before the body.
            if eof { packet(101, second_id, 1, b""); } else { packet(103, second_id, 1, b"x"); }
            packet(103, 12, data.len() as u32, data);
            packet(101, 14, 0, b"");
            let mut serial = 10;
            let result = witness(&mut Vec::new(), &mut responses.as_slice(), "/test", &expected, &mut serial);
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
        let mut answer = |path: &std::path::Path, byte| place(&mut input, &mut output, path.to_str().unwrap(), &[byte; 32], &mut serial);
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
        let mut responses = Vec::new();
        for (kind, id, field) in [(102u8, 1u32, 1u32), (101, 3, 0), (101, 2, 4), (101, 4, 0)] {
            let mut packet = vec![kind];
            packet.extend(id.to_be_bytes());
            packet.extend(field.to_be_bytes());
            if kind == 102 { packet.push(b'h'); }
            frame(&mut responses, &packet).unwrap();
        }
        let mut sent = Vec::new();
        assert_eq!(place(&mut sent, &mut responses.as_slice(), "/proof", &[b'a'; 32], &mut 0), Some(false));
        let mut packets = sent.as_slice();
        let kinds: Vec<u8> = std::iter::from_fn(|| reply(&mut packets).map(|packet| packet[0])).collect();
        assert_eq!(kinds, [3, 6, 4, 13]);
        // A connection lost after OPEN leaves the outcome open.
        assert_eq!(place(&mut Vec::new(), &mut &responses[..14], "/proof", &[b'a'; 32], &mut 0), None);
    }

    #[test]
    fn batch_accepts_out_of_order_replies_and_resolves_absent_parent_once() {
        let mut output=Vec::new();
        frame(&mut output,&[2,0,0,0,3]).unwrap();
        let mut absent=vec![101];absent.extend(2u32.to_be_bytes());absent.extend(2u32.to_be_bytes());
        frame(&mut output,&absent).unwrap();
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
