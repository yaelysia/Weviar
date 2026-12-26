//! Idle SSH exec channels for the structured terminal RPC. The remote helper
//! reads one request up to EOF before acting, so a channel opened ahead of time
//! has executed nothing and ends harmlessly when it is discarded. Every request
//! still owns one channel, one remote process and the original account.
use super::*;
use std::collections::VecDeque;
use std::process::{ChildStdin, ChildStdout};
use std::sync::mpsc::Sender;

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
    output: ChildStdout,
    stderr: File,
    started: Instant,
}

impl Channel {
    pub(super) fn start(argv: &[String], wrapper: &str) -> Result<Self> {
        let stderr = tempfile::tempfile()?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..argv.len() - 2])
            .args(["-T", "-o", "StrictHostKeyChecking=yes", "peer", wrapper])
            .env("WEVIAR_TRAFFIC", "interactive")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(stderr.try_clone()?);
        let mut child = Process::spawn(&mut cmd)?;
        let input = child.0.inner().stdin.take().context("SSH 通道缺少输入。")?;
        let output = child.0.inner().stdout.take().context("SSH 通道缺少输出。")?;
        Ok(Self { child, input, output, stderr, started: Instant::now() })
    }

    pub(super) fn age(&self) -> Duration { self.started.elapsed() }

    fn alive(&mut self) -> bool {
        matches!(self.child.0.try_wait(), Ok(None))
    }

    /// Submit the only request of this channel. SSH may accept bytes slower
    /// than the caller's deadline, hence a separate thread; ending the child
    /// breaks its pipes. The reply arrives only after the request ended.
    pub(super) fn submit(self, request: Vec<u8>, index: usize, events: Sender<Event>) -> Result<Submitted> {
        let Self { child, mut input, mut output, stderr, .. } = self;
        thread::Builder::new().name("terminal-rpc".into()).spawn(move || {
            let _ = input.write_all(&request).and_then(|_| input.flush());
            drop(input);
            let mut chunk = [0; 16 * 1024];
            loop {
                match output.read(&mut chunk) {
                    Ok(n) if n > 0 => if events.send(Event(index, Some(chunk[..n].to_vec()))).is_err() { return; },
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    _ => break,
                }
            }
            let _ = events.send(Event(index, None));
        })?;
        Ok(Submitted { child, stderr })
    }
}

/// Output of one submitted channel, `None` when it ended.
pub(super) struct Event(pub usize, pub Option<Vec<u8>>);

pub(super) struct Submitted {
    child: Process,
    stderr: File,
}

impl Submitted {
    /// Its output has ended, so the process is about to exit.
    pub(super) fn finish(&mut self) -> Result<(Option<ExitStatus>, Vec<u8>)> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let status = loop {
            let status = self.child.0.try_wait()?;
            if status.is_some() || Instant::now() >= deadline { break status; }
            thread::sleep(Duration::from_millis(5));
        };
        self.stderr.rewind()?;
        let mut errors = Vec::new();
        (&self.stderr).take(64 * 1024).read_to_end(&mut errors)?;
        Ok((status, errors))
    }
}

#[derive(Default)]
struct Lane {
    generation: Arc<()>,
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
            lane.generation = Arc::new(());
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

    fn pending(&self, key: &Credential, wrapper:&str) -> Option<(Arc<()>,usize)> {
        let table=lock(&self.0);
        let lane=table.lanes.get(key).filter(|lane|lane.wrapper==wrapper)?;
        Some((lane.generation.clone(), lane.depth.saturating_sub(lane.idle.len())))
    }

    /// A lane that was forgotten meanwhile does not accept its old channel.
    fn offer(&self, key: &Credential, generation:&Arc<()>, channel: Channel) {
        let mut table = lock(&self.0);
        let refused = match table.lanes.get_mut(key) {
            Some(lane) if Arc::ptr_eq(&lane.generation,generation) && lane.idle.len() < lane.depth => { lane.idle.push_back(channel); None }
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
        let Some((epoch, missing))=self.spares.pending(key,wrapper) else {return};
        for _ in 0..missing {
            let next = self.ssh(&key.0, &key.1, &key.2).and_then(|argv| Channel::start(&argv, wrapper));
            let Ok(next) = next else { break };
            self.spares.offer(key,&epoch,next);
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

    const PLAN: Plan = Plan { budget: Duration::from_secs(20), repeatable: false, acknowledged: false };
    const REPEATABLE: Plan = Plan { repeatable: true, acknowledged: true, ..PLAN };

    // Stands in for ssh and the remote helper: one line per started channel,
    // one per executed request, and a reply naming the serving process.
    fn fixture() -> (tempfile::TempDir, Arc<Peers>, String, String) {
        let temp = tempfile::tempdir().unwrap();
        let id = "b".repeat(64);
        write_json(&temp.path().join("nodes.json"), &json!([{"endpoint":id,"ssh_user":"fixture"}])).unwrap();
        let script = temp.path().join("ssh.py");
        fs::write(&script, r#"
import base64, json, os, sys, time
root = os.path.dirname(sys.argv[0])
def log(name):
    with open(os.path.join(root, name), 'a') as f: f.write(f'{os.getpid()}\n')
log('started')
data = sys.stdin.buffer.read()
if not data: sys.exit(1)
request = json.loads(base64.b64decode(data))
log('executed')
if request.get('fail'): sys.exit(255)
if trouble := request.get('trouble'):
    log(trouble)
    first = len(open(os.path.join(root, trouble)).readlines()) == 1
    if first and trouble == 'mute': time.sleep(60)
    print(flush=True)
    if first and trouble == 'drop': sys.exit(255)
    if trouble == 'stall': time.sleep(60)
print(base64.b64encode(json.dumps({'value': {'pid': os.getpid(), 'size': len(request.get('pad', ''))}}).encode()).decode(), flush=True)
if request.get('trouble') == 'linger': time.sleep(60)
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
        let call = |body: Value| peers.terminal_rpc(&id, "fixture", &token, "linux", &body, PLAN);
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
    fn late_warmup_cannot_reenter_a_rebuilt_lane() {
        let (_temp, peers, id, token)=fixture();
        let key=(id.clone(),"fixture".to_owned(),token);
        let pool=&peers.spares;
        assert!(pool.take(&key,"shell").is_none());
        let (epoch,_)=pool.pending(&key,"shell").unwrap();
        let channel=Channel::start(&peers.ssh(&key.0,&key.1,&key.2).unwrap(),"shell").unwrap();
        pool.forget(Some(&id));
        assert!(pool.take(&key,"shell").is_none());
        pool.offer(&key,&epoch,channel);
        assert!(lock(&pool.0).lanes[&key].idle.is_empty());
    }

    #[test]
    fn a_recognizable_request_outlives_silent_and_broken_channels() {
        let (temp, peers, id, token) = fixture();
        let call = |trouble: &str, plan: Plan| peers.terminal_rpc(&id, "fixture", &token, "linux", &json!({"trouble":trouble}), plan);
        let count = |trouble: &str| lines(&temp, trouble, 1).len();
        // No confirmation: the request also goes through a second channel.
        assert!(call("mute", REPEATABLE).is_ok());
        assert_eq!(count("mute"), 2);
        // Confirmed, then the connection broke: fetch the outcome again.
        assert!(call("drop", REPEATABLE).is_ok());
        assert_eq!(count("drop"), 2);
        // Confirmed and still open means the command is running. Report that.
        let lost = call("stall", Plan { budget: Duration::from_secs(4), ..REPEATABLE }).unwrap_err();
        assert!(lost.downcast_ref::<Lost>().unwrap().received);
        assert_eq!(count("stall"), 1);
        // A complete reply counts even while the remote side keeps the channel.
        let started = Instant::now();
        assert!(call("linger", PLAN).is_ok());
        assert!(started.elapsed() < Duration::from_secs(15));
        // The target could not recognize this one, so it is never repeated.
        fs::remove_file(temp.path().join("drop")).unwrap();
        assert!(call("drop", PLAN).is_err());
        assert_eq!(count("drop"), 1);
    }

    #[test]
    fn revoked_or_closed_peers_keep_no_channel() {
        let (temp, peers, id, token) = fixture();
        let key = (id.clone(), "fixture".to_owned(), token.clone());
        peers.terminal_rpc(&id, "fixture", &token, "linux", &json!({}), PLAN).unwrap();
        lines(&temp, "started", 2);
        assert_eq!(lock(&peers.spares.0).lanes[&key].idle.len(), 1);
        lock(&peers.inner).pairs.get_mut(&id).unwrap().generation = "changed".into();
        assert!(peers.terminal_rpc(&id, "fixture", &token, "linux", &json!({}), PLAN).is_err());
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
        let call = || peers.terminal_rpc(&id, "fixture", &token, "linux", &json!({}), PLAN).unwrap();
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
