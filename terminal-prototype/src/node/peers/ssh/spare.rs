//! Idle SSH exec channels for the structured terminal RPC. The remote helper
//! reads one request up to EOF before acting, so a channel opened ahead of time
//! has executed nothing and ends harmlessly when it is discarded. Every request
//! still owns one channel, one remote process and the original account.
use super::*;
use std::collections::VecDeque;
use std::process::ChildStdin;

/// How long after the last request a target keeps channels ready.
const WARM: Duration = Duration::from_secs(300);
/// Requests this close together are a burst and may overtake one handshake.
const BURST: Duration = Duration::from_secs(20);
const BURST_DEPTH: usize = 3;
/// A channel that ended sooner than this was refused, not lost.
const REFUSED: Duration = Duration::from_secs(30);
/// The node ticks every second or so. A larger gap means the host slept, and
/// channels from before that may look alive long after the peer dropped them.
const SLEPT: Duration = Duration::from_secs(30);

pub(super) struct Channel {
    child: Process,
    input: ChildStdin,
    stdout: File,
    stderr: File,
    started: Instant,
}

impl Channel {
    pub(super) fn start(argv: &[String], wrapper: &str) -> Result<Self> {
        let stdout = tempfile::tempfile()?;
        let stderr = tempfile::tempfile()?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..argv.len() - 2])
            .args(["-T", "-o", "StrictHostKeyChecking=yes", "peer", wrapper])
            .env("WEVIAR_TRAFFIC", "interactive")
            .stdin(Stdio::piped()).stdout(stdout.try_clone()?).stderr(stderr.try_clone()?);
        let mut child = Process::spawn(&mut cmd)?;
        let input = child.0.inner().stdin.take().context("SSH 通道缺少输入。")?;
        Ok(Self { child, input, stdout, stderr, started: Instant::now() })
    }

    fn alive(&mut self) -> bool {
        matches!(self.child.0.try_wait(), Ok(None))
    }

    /// Submit the only request of this channel. SSH may accept bytes slower
    /// than the caller's deadline, hence a separate writer; ending the child
    /// breaks its pipe.
    pub(super) fn submit(self, request: Vec<u8>) -> Result<Submitted> {
        let Self { child, mut input, stdout, stderr, .. } = self;
        thread::Builder::new().name("terminal-rpc-input".into()).spawn(move || {
            let _ = input.write_all(&request).and_then(|_| input.flush());
        })?;
        Ok(Submitted { child, stdout, stderr })
    }
}

pub(super) struct Submitted {
    child: Process,
    stdout: File,
    stderr: File,
}

impl Submitted {
    pub(super) fn wait(self, deadline: Instant, stopping: impl Fn() -> bool) -> Result<(ExitStatus, Vec<u8>)> {
        let (status, output, _) = collect(self.child, self.stdout, self.stderr, deadline, stopping)?;
        Ok((status, output))
    }
}

#[derive(Default)]
struct Lane {
    wrapper: String,
    idle: VecDeque<Channel>,
    used: Option<Instant>,
    depth: usize,
}

#[derive(Default)]
struct Table {
    closed: bool,
    ticked: Option<SystemTime>,
    lanes: HashMap<Credential, Lane>,
}

#[derive(Default)]
pub(in crate::node::peers) struct Spares(Mutex<Table>);

impl Spares {
    /// Record a request and hand out the channel that has been ready longest.
    pub(super) fn take(&self, key: &Credential, wrapper: &str) -> Option<Channel> {
        let mut dead = Vec::new();
        let mut table = lock(&self.0);
        if table.closed { return None; }
        if table.slept() { dead.extend(table.drain()); }
        let lane = table.lanes.entry(key.clone()).or_default();
        let burst = lane.used.replace(Instant::now()).is_some_and(|at| at.elapsed() < BURST);
        lane.depth = if burst { BURST_DEPTH } else { 1 };
        if lane.wrapper != wrapper {
            lane.wrapper = wrapper.to_owned();
            dead.extend(lane.idle.drain(..));
        }
        let found = loop {
            let Some(mut channel) = lane.idle.pop_front() else { break None };
            if channel.alive() { break Some(channel); }
            dead.push(channel);
        };
        // Reaping an SSH process must not hold up other targets.
        drop(table);
        drop(dead);
        found
    }

    fn missing(&self, key: &Credential) -> usize {
        lock(&self.0).lanes.get(key).map_or(0, |lane| lane.depth.saturating_sub(lane.idle.len()))
    }

    /// A lane that was forgotten meanwhile does not accept its old channel.
    fn offer(&self, key: &Credential, channel: Channel) {
        let mut table = lock(&self.0);
        let refused = match table.lanes.get_mut(key) {
            Some(lane) if lane.idle.len() < lane.depth => { lane.idle.push_back(channel); None }
            _ => Some(channel),
        };
        drop(table);
        drop(refused);
    }

    /// Drop unused and broken channels. Returns recently used targets that
    /// lost a working one, e.g. because the network changed.
    fn sweep(&self) -> Vec<(Credential, String)> {
        let mut dead = Vec::new();
        let mut lost = Vec::new();
        let mut table = lock(&self.0);
        if table.slept() { dead.extend(table.drain()); }
        table.ticked = Some(SystemTime::now());
        table.lanes.retain(|key, lane| {
            if lane.used.is_none_or(|at| at.elapsed() > WARM) {
                dead.extend(lane.idle.drain(..));
                return false;
            }
            if lane.used.is_some_and(|at| at.elapsed() > BURST) { lane.depth = 1; }
            for _ in 0..lane.idle.len() {
                let Some(mut channel) = lane.idle.pop_front() else { break };
                if channel.alive() && lane.idle.len() < lane.depth {
                    lane.idle.push_back(channel);
                    continue;
                }
                if channel.started.elapsed() > REFUSED { lost.push((key.clone(), lane.wrapper.clone())); }
                dead.push(channel);
            }
            true
        });
        drop(table);
        drop(dead);
        lost
    }

    pub(in crate::node::peers) fn forget(&self, endpoint: Option<&str>) {
        let mut dead = Vec::new();
        lock(&self.0).lanes.retain(|key, lane| {
            if endpoint.is_some_and(|id| id != key.0) { return true; }
            dead.extend(lane.idle.drain(..));
            false
        });
        drop(dead);
    }

    pub(in crate::node::peers) fn close(&self) {
        lock(&self.0).closed = true;
        self.forget(None);
    }
}

impl Table {
    fn slept(&self) -> bool {
        self.ticked.is_some_and(|at| at.elapsed().is_ok_and(|gap| gap > SLEPT))
    }
    fn drain(&mut self) -> Vec<Channel> {
        self.lanes.values_mut().flat_map(|lane| lane.idle.drain(..)).collect()
    }
}

impl Peers {
    /// Starting SSH is quick; its handshake proceeds in the child. A failure
    /// here only means that the next request connects by itself.
    pub(super) fn warm(&self, key: &Credential, wrapper: &str) {
        for _ in 0..self.spares.missing(key) {
            let next = self.ssh(&key.0, &key.1, &key.2).and_then(|argv| Channel::start(&argv, wrapper));
            let Ok(next) = next else { break };
            self.spares.offer(key, next);
        }
        // Revocation changes the registry before it forgets channels. Do not
        // leave one behind that was started between those two steps.
        if self.checked(&lock(&self.inner), &key.0, &key.1, &key.2).is_err() {
            self.spares.forget(Some(&key.0));
        }
    }

    pub(in crate::node::peers) fn tend_spares(&self) {
        for (key, wrapper) in self.spares.sweep() { self.warm(&key, &wrapper); }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine};

    // Stands in for ssh and the remote helper: one line per started channel,
    // one per executed request, and a reply naming the serving process.
    fn fixture() -> (tempfile::TempDir, Arc<Peers>, String, String) {
        let temp = tempfile::tempdir().unwrap();
        let id = "b".repeat(64);
        write_json(&temp.path().join("nodes.json"), &json!([{"endpoint":id,"ssh_user":"fixture"}])).unwrap();
        let script = temp.path().join("ssh.py");
        fs::write(&script, r#"
import base64, json, os, sys
root = os.path.dirname(sys.argv[0])
def log(name):
    with open(os.path.join(root, name), 'a') as f: f.write(f'{os.getpid()}\n')
log('started')
data = sys.stdin.buffer.read()
if not data: sys.exit(1)
request = json.loads(base64.b64decode(data))
log('executed')
if request.get('fail'): sys.exit(255)
print(base64.b64encode(json.dumps({'value': {'pid': os.getpid(), 'size': len(request.get('pad', ''))}}).encode()).decode())
"#).unwrap();
        let argv = vec!["python3".into(), script.to_string_lossy().into_owned(), "-tt".into(), "peer".into()];
        let peers = Peers::open(temp.path().into(), 18769, Arc::new(move |_, _| Ok(argv.clone()))).unwrap();
        let (token, _) = peers.pairing(&id).unwrap();
        (temp, peers, id, token)
    }

    fn lines(temp: &tempfile::TempDir, name: &str, count: usize) -> Vec<String> {
        let end = Instant::now() + Duration::from_secs(5);
        loop {
            let rows: Vec<_> = fs::read_to_string(temp.path().join(name)).unwrap_or_default()
                .lines().map(str::to_owned).collect();
            if rows.len() >= count || Instant::now() > end { return rows; }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn next_request_uses_a_ready_channel_and_an_unused_one_executes_nothing() {
        let (temp, peers, id, token) = fixture();
        let call = |body: Value| peers.terminal_rpc(&id, "fixture", &token, "linux", &body);
        let first = call(json!({})).unwrap();
        let started = lines(&temp, "started", 2);
        assert_eq!(started.len(), 2);
        // Larger than any pipe buffer, on the channel opened in advance.
        let second = call(json!({"pad":"x".repeat(1 << 20)})).unwrap();
        assert_eq!(second["size"], 1 << 20);
        assert_ne!(first["pid"], second["pid"]);
        assert!(started.contains(&second["pid"].to_string()));
        // Losing the reply is reported once and never submitted again.
        assert!(call(json!({"fail":true})).is_err());
        assert_eq!(lines(&temp, "executed", 3).len(), 3);
        peers.spares.forget(Some(&id));
        assert!(lock(&peers.spares.0).lanes.is_empty());
        assert_eq!(lines(&temp, "executed", 0).len(), 3);
    }

    #[test]
    fn revoked_or_closed_peers_keep_no_channel() {
        let (temp, peers, id, token) = fixture();
        let key = (id.clone(), "fixture".to_owned(), token.clone());
        peers.terminal_rpc(&id, "fixture", &token, "linux", &json!({})).unwrap();
        lines(&temp, "started", 2);
        assert_eq!(lock(&peers.spares.0).lanes[&key].idle.len(), 1);
        lock(&peers.inner).pairs.get_mut(&id).unwrap().generation = "changed".into();
        assert!(peers.terminal_rpc(&id, "fixture", &token, "linux", &json!({})).is_err());
        assert_eq!(lines(&temp, "executed", 0).len(), 1);
        peers.warm(&key, "ignored");
        assert!(lock(&peers.spares.0).lanes.is_empty());
        peers.close();
        assert!(peers.spares.take(&key, "ignored").is_none());
        assert!(lock(&peers.spares.0).lanes.is_empty());
    }

    #[test]
    fn dead_and_expired_channels_are_not_handed_out() {
        let (temp, peers, id, token) = fixture();
        let key = (id.clone(), "fixture".to_owned(), token.clone());
        let call = || peers.terminal_rpc(&id, "fixture", &token, "linux", &json!({})).unwrap();
        call();
        lines(&temp, "started", 2);
        {
            let mut table = lock(&peers.spares.0);
            let channel = &mut table.lanes.get_mut(&key).unwrap().idle[0];
            channel.child.0.kill().unwrap();
            while channel.alive() { thread::sleep(Duration::from_millis(5)); }
        }
        call();
        // After a suspend an apparently live channel is stale as well.
        let stale = lock(&peers.spares.0).lanes[&key].idle.len();
        assert!(stale > 0);
        lock(&peers.spares.0).ticked = SystemTime::now().checked_sub(SLEPT * 2);
        assert!(peers.spares.sweep().is_empty());
        assert!(lock(&peers.spares.0).lanes[&key].idle.is_empty());
        call();
        lock(&peers.spares.0).lanes.get_mut(&key).unwrap().used = Instant::now().checked_sub(WARM * 2);
        peers.tend_spares();
        assert!(lock(&peers.spares.0).lanes.is_empty());
    }
}
