//! One public endpoint per account. Only the active server accepts starts.
//! Earlier servers own their children until exit, even across several updates.
use super::{error, read_frame, terminal, write_frame};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env,
    fs::{self, File, OpenOptions},
    io,
    net::{Shutdown, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use workbench_terminal_prototype::{node, system};

const IDLE: Duration = Duration::from_secs(30 * 60);
const HISTORY: &str = "draining.json";

pub fn program(_home: &Path) -> io::Result<PathBuf> {
    let exe = env::current_exe()?;
    #[cfg(windows)]
    {
        // A running image cannot be overwritten on Windows. Leave the
        // stable CLI path and the release slot free for the next update.
        let path = _home.join(format!(
            "server-{}-{}.exe",
            terminal::VERSION,
            terminal::BUILD
        ));
        node::components::install_binary(&exe, &path).map_err(io::Error::other)?;
        Ok(path)
    }
    #[cfg(unix)]
    Ok(exe)
}

#[derive(Clone, Serialize, Deserialize)]
struct Owner {
    endpoint: String,
    pid: u32,
    legacy: bool,
}

impl Owner {
    fn call(&self, op: &str, id: &str) -> io::Result<Value> {
        let (_, bytes) = terminal::previous(&self.endpoint, op, id, None)?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }

    fn sessions(&self) -> io::Result<Vec<Value>> {
        let (_, bytes) = terminal::previous(&self.endpoint, "list", "", None)?;
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }
}

pub struct Service {
    home: PathBuf,
    endpoint: String,
    previous: Mutex<Vec<Owner>>,
    idle: Mutex<HashMap<String, Idle>>,
}

pub(super) fn switch_lock(home: &Path) -> io::Result<File> {
    // Legacy daemons hold server.lock for their entire lifetime.
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(home.join("switch.lock"))
}

fn publish(path: &Path, bytes: &[u8]) -> io::Result<()> {
    node::transport::atomic(path, bytes, false).map_err(io::Error::other)
}

impl Service {
    pub fn activate(home: &Path, port: u16, token: &str) -> io::Result<Option<Arc<Self>>> {
        let lock = switch_lock(home)?;
        lock.lock()?;
        let mut previous: Vec<Owner> = match fs::read(home.join(HISTORY)) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => vec![],
            Err(e) => return Err(e),
        };
        // A stale port can be reassigned to the new listener after reboot.
        // Never issue a blocking RPC to our own unpublished server.
        let local = format!("{port} ");
        previous.retain(|owner| !owner.endpoint.starts_with(&local));
        match terminal::endpoint(home) {
            Ok(endpoint) if endpoint.starts_with(&local) => (),
            Ok(endpoint) => {
                // A concurrent launcher may have already finished the switch.
                match terminal::previous(&endpoint, "service-info", "", None) {
                    Ok((_, bytes)) if terminal::compatible(&serde_json::from_slice(&bytes)?) => {
                        return Ok(None)
                    }
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => (),
                    result => {
                        // Never treat an authentication or transport failure as
                        // permission to forget a live owner.
                        terminal::previous(&endpoint, "ping", "", None)?;
                        // A missing PID prevents automatic legacy termination,
                        // but need not block new work or existing connections.
                        let pid = fs::read_to_string(home.join("server.pid"))
                            .ok()
                            .and_then(|s| s.trim().parse().ok())
                            .unwrap_or(0);
                        if !previous.iter().any(|o| o.endpoint == endpoint) {
                            previous.push(Owner {
                                endpoint,
                                pid,
                                legacy: result.is_err(),
                            });
                        }
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let endpoint = format!("{port} {token}\n");
        // Persist the complete owner set before publishing the new credential.
        publish(&home.join(HISTORY), &serde_json::to_vec(&previous)?)?;
        publish(
            &home.join("server.pid"),
            format!("{}\n", std::process::id()).as_bytes(),
        )?;
        publish(&home.join("server.info"), endpoint.as_bytes())?;
        let service = Arc::new(Self {
            home: home.to_owned(),
            endpoint,
            previous: Mutex::new(previous),
            idle: Mutex::default(),
        });
        let monitor = service.clone();
        thread::spawn(move || monitor.monitor());
        Ok(Some(service))
    }

    pub fn retired(&self) -> bool {
        terminal::endpoint(&self.home).is_ok_and(|info| info != self.endpoint)
    }

    pub fn start_guard(&self) -> io::Result<File> {
        let guard = switch_lock(&self.home)?;
        guard.lock_shared()?;
        if terminal::endpoint(&self.home)? != self.endpoint {
            return Err(error("终端服务已升级，请在当前版本发起新任务"));
        }
        Ok(guard)
    }

    pub fn has_previous(&self) -> bool {
        !self.previous.lock().unwrap().is_empty()
    }

    fn owners(&self) -> Vec<Owner> {
        self.previous.lock().unwrap().clone()
    }

    pub fn append_sessions(&self, rows: &mut Vec<Value>) -> io::Result<()> {
        for owner in self.owners() {
            match owner.sessions() {
                Ok(sessions) => rows.extend(sessions),
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => (),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    // Lookup before mutation: never broadcast input, stop, or replay a start.
    pub fn forward(&self, op: &str, id: &str, stream: &mut TcpStream) -> io::Result<bool> {
        let process = matches!(op, "process-start" | "process-status" | "process-stop");
        if !process
            && !matches!(
                op,
                "cc-open"
                    | "cc-screen"
                    | "cc-write"
                    | "cc-size"
                    | "cc-stop"
                    | "agent-read"
                    | "agent-write"
                    | "agent-resize"
                    | "close"
                    | "attach"
            )
        {
            return Ok(false);
        }
        for owner in self.owners() {
            let found = if process {
                owner
                    .call("process-status", id)
                    .map(|value| (value["running"] == true).then_some(value))
            } else {
                let field = if op == "cc-open" { "claude_key" } else { "id" };
                owner
                    .sessions()
                    .map(|rows| rows.into_iter().find(|row| row[field] == id))
            };
            let record = match found {
                Ok(Some(record)) => record,
                Ok(None) => continue,
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => continue,
                Err(e) => return Err(e),
            };
            let body = matches!(
                op,
                "cc-open"
                    | "cc-screen"
                    | "cc-write"
                    | "cc-size"
                    | "agent-write"
                    | "agent-resize"
                    | "process-start"
            )
            .then(|| read_frame(stream))
            .transpose()?;
            if matches!(op, "process-status" | "process-start" | "cc-open") {
                let result = if process {
                    record
                } else {
                    json!({"id":record["id"],"pid":record["pid"]})
                };
                write_frame(stream, format!("+{result}").as_bytes())?;
                return Ok(true);
            }
            // Passive screen polling must not keep a detached shell alive.
            if op != "agent-read" {
                self.idle.lock().unwrap().remove(id);
            }
            let (remote, bytes) = terminal::previous(&owner.endpoint, op, id, body.as_deref())?;
            write_frame(stream, &[b"+".as_slice(), &bytes].concat())?;
            if op == "attach" {
                relay(stream, remote)?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    fn monitor(&self) {
        let mut empty_since: HashMap<u32, Instant> = HashMap::new();
        #[cfg(windows)]
        if let Ok(_guard) = self.start_guard() {
            self.clean_images();
        }
        while self.has_previous() && !self.retired() {
            thread::sleep(Duration::from_secs(3));
            for owner in self.owners() {
                let rows = owner.sessions();
                if self.retired() {
                    return;
                }
                match rows {
                    Ok(rows) if rows.is_empty() && owner.legacy => {
                        // Old protocol 1 has no shutdown or worker enumeration.
                        // Allow pending clients to finish the request body first.
                        let since = empty_since.entry(owner.pid).or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_secs(6) {
                            if let Some(port) = owner
                                .endpoint
                                .split_whitespace()
                                .next()
                                .and_then(|p| p.parse().ok())
                            {
                                system::retire_legacy_terminal(owner.pid, port);
                            }
                        }
                    }
                    Ok(rows) => {
                        empty_since.remove(&owner.pid);
                        if !rows.is_empty() {
                            self.check_shells(&owner, rows);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                        let Ok(_guard) = self.start_guard() else {
                            return;
                        };
                        let mut previous = self.previous.lock().unwrap();
                        previous.retain(|o| o.endpoint != owner.endpoint);
                        if let Err(e) = publish(
                            &self.home.join(HISTORY),
                            &serde_json::to_vec(&*previous).unwrap(),
                        ) {
                            eprintln!("Terminal owner cleanup: {e}");
                        }
                        #[cfg(windows)]
                        self.clean_images();
                    }
                    Err(_) => {
                        self.idle.lock().unwrap().clear();
                    }
                }
            }
        }
    }

    fn check_shells(&self, owner: &Owner, rows: Vec<Value>) {
        let mut shells = None;
        for row in rows {
            let (Some(id), Some(pid)) = (row["id"].as_str(), row["pid"].as_u64()) else {
                continue;
            };
            if !row["claude_key"].is_null() || !row["wsl_distribution"].is_null() {
                continue;
            }
            let sample = |shells: &mut Option<HashMap<u32, u64>>| {
                if row["attached"] != false {
                    return None;
                }
                let cpu = *shells
                    .get_or_insert_with(|| system::childless_shells(owner.pid))
                    .get(&u32::try_from(pid).ok()?)?;
                let state = owner.call("agent-read", id).ok()?;
                if !at_prompt(&state) {
                    return None;
                }
                Some((cpu, state["revision"].as_u64()?))
            };
            let Some(activity) = sample(&mut shells) else {
                self.idle.lock().unwrap().remove(id);
                continue;
            };
            let mut idle = self.idle.lock().unwrap();
            let now = Instant::now();
            let timer = idle.entry(id.to_owned()).or_insert(Idle {
                activity,
                since: now,
            });
            if timer.expired(activity, now) {
                // Recheck attachment and children immediately before closing.
                let Ok(_guard) = self.start_guard() else {
                    return;
                };
                if sample(&mut None) == Some(activity) {
                    let _ = terminal::previous(&owner.endpoint, "close", id, None);
                }
                idle.remove(id);
            }
        }
    }

    #[cfg(windows)]
    fn clean_images(&self) {
        let Ok(files) = fs::read_dir(&self.home) else {
            return;
        };
        let Ok(exe) = env::current_exe() else { return };
        for file in files.flatten() {
            let name = file.file_name();
            let Some((version, build)) = name
                .to_str()
                .and_then(|s| s.strip_prefix("server-"))
                .and_then(|s| s.strip_suffix(".exe"))
                .and_then(|s| s.rsplit_once('-'))
            else {
                continue;
            };
            if node::update::version_key(version).is_ok()
                && super::valid_id(build)
                && file.path() != exe
            {
                // Running images remain locked until their last session exits.
                let _ = fs::remove_file(file.path());
            }
        }
    }
}

struct Idle {
    activity: (u64, u64),
    since: Instant,
}

// A quiet terminal can still be running a shell builtin (e.g. Start-Sleep).
// Require an ordinary prompt on the cursor row as well as a quiet process.
fn at_prompt(state: &Value) -> bool {
    if state["attached"] != false
        || state["output_closed"] != false
        || !state["output_error"].is_null()
    {
        return false;
    }
    let Some(row) = state["cursor"]["row"].as_u64() else {
        return false;
    };
    let Some(line) = state["text"]
        .as_str()
        .and_then(|s| s.lines().nth(row as usize))
    else {
        return false;
    };
    let prompt = line.trim_end();
    prompt.ends_with(['$', '#', '%', '❯']) || (prompt.ends_with('>') && !prompt.ends_with(">>"))
}

impl Idle {
    fn expired(&mut self, activity: (u64, u64), now: Instant) -> bool {
        // Idle PowerShell periodically consumes a scheduler tick even
        // while waiting at an unchanged prompt.
        let (cpu, revision) = activity;
        let (last_cpu, last_revision) = self.activity;
        self.activity = activity;
        if revision != last_revision || cpu < last_cpu || cpu - last_cpu > 50_000_000 {
            self.since = now;
        }
        now.duration_since(self.since) >= IDLE
    }
}

fn relay(client: &mut TcpStream, mut owner: TcpStream) -> io::Result<()> {
    client.set_read_timeout(None)?;
    owner.set_read_timeout(None)?;
    let mut input = client.try_clone()?;
    let mut writer = owner.try_clone()?;
    thread::spawn(move || {
        let _ = io::copy(&mut input, &mut writer);
        let _ = writer.shutdown(Shutdown::Both);
    });
    let _ = io::copy(&mut owner, client);
    let _ = client.shutdown(Shutdown::Both);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quiet_command_or_attached_viewer_is_not_an_idle_prompt() {
        let mut state = json!({"cursor":{"row":1},"text":"done\nPS C:\\> ","attached":false,"output_closed":false});
        assert!(at_prompt(&state));
        state["attached"] = json!(true);
        assert!(!at_prompt(&state));
        state["attached"] = json!(false);
        state["text"] = json!("$ sleep 3600\n");
        assert!(!at_prompt(&state));
        state["text"] = json!("done\n$ pending input");
        assert!(!at_prompt(&state));
    }

    #[test]
    fn detached_shell_needs_a_full_idle_period_after_cpu_or_output_changes() {
        let now = Instant::now();
        let mut timer = Idle {
            activity: (0, 0),
            since: now,
        };
        let busy = 100_000_000;
        assert!(!timer.expired((busy, 0), now + IDLE));
        assert!(!timer.expired((busy, 1), now + IDLE * 2));
        assert!(!timer.expired((busy, 1), now + IDLE * 3 - Duration::from_secs(1)));
        assert!(timer.expired((busy + 15_625_000, 1), now + IDLE * 3));
    }
}
