//! Completion notices for background commands. The access node waits for the
//! task on its owner and hands one message to the queue that already delivers
//! GitHub events to a Claude session. It survives restarts of either node.
use super::{manage::Host, mcp, Node};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Mutex, Weak},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_PENDING: usize = 64;
/// One remote wait. A finished command is reported at once, a silent
/// connection is noticed after this.
const REMOTE_WAIT: u64 = 240;
/// Background commands end after at most seven days when they have a limit.
const KEEP: u64 = 8 * 24 * 60 * 60;

pub(super) struct Notices {
    directory: PathBuf,
    /// `None` until the records of an earlier process were taken over.
    pending: Mutex<Option<HashSet<String>>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// The first words of a script identify it well enough.
fn excerpt(command: &str) -> String {
    let line = command.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
    let mut text: String = line.chars().take(160).collect();
    if text.len() < command.trim().len() { text.push('…'); }
    text
}

impl Notices {
    pub(super) fn new(directory: PathBuf) -> Self {
        Self { directory, pending: Mutex::new(None) }
    }

    pub(super) fn resume(&self, node: &Node) {
        let mut pending = self.pending.lock().unwrap();
        if pending.is_some() { return; }
        let mut found = HashSet::new();
        for entry in fs::read_dir(&self.directory).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                if let Some(id) = path.file_stem().and_then(|name| name.to_str()) {
                    if watch(node.this.clone(), path.clone()).is_ok() { found.insert(id.to_owned()); }
                }
            }
        }
        *pending = Some(found);
    }

    /// Registering the same task again keeps the first notice.
    pub(super) fn add(&self, node: &Node, task: &Value, args: &Value) -> Result<()> {
        self.resume(node);
        let id = task["id"].as_str().context("任务缺少 ID")?.to_owned();
        let mut pending = self.pending.lock().unwrap();
        let pending = pending.as_mut().context("完成通知尚未就绪")?;
        if pending.contains(&id) { return Ok(()); }
        ensure!(pending.len() < MAX_PENDING, "等待完成通知的任务过多");
        crate::node::private_directory(&self.directory)?;
        let path = self.directory.join(format!("{id}.json"));
        crate::node::write_json(&path, &json!({"task":task,"session":args["notify_session"],"created":now(),
            "command":excerpt(args["command"].as_str().unwrap_or("")),"note":args["notify_note"].as_str().unwrap_or("")}))?;
        watch(node.this.clone(), path)?;
        pending.insert(id);
        Ok(())
    }

    fn done(&self, path: &Path) {
        let _ = fs::remove_file(path);
        if let (Some(pending), Some(id)) = (self.pending.lock().unwrap().as_mut(), path.file_stem().and_then(|v| v.to_str())) {
            pending.remove(id);
        }
    }
}

fn watch(node: Weak<Node>, path: PathBuf) -> Result<()> {
    thread::Builder::new().name("task-notice".into()).spawn(move || {
        let mut pause = Duration::from_secs(1);
        let mut finished = None;
        loop {
            {
                let Some(node) = node.upgrade() else { return };
                if stopping(&node) { return; }
                let mut step = || -> Result<bool> {
                    let notice = crate::node::json_file(&path)?;
                    if finished.is_none() { finished = outcome(&node, &notice)?; }
                    let Some(event) = &finished else { return Ok(false) };
                    node.github_owner(&json!({"operation":"task_notice","arguments":{
                        "session":notice["session"],"note":notice["note"],"event":event}}))?;
                    Ok(true)
                };
                match step() {
                    Ok(true) => return node.notices.done(&path),
                    // Still running. The wait itself was the pause.
                    Ok(false) => { pause = Duration::from_secs(1); continue; }
                    Err(_) if expired(&path) => return node.notices.done(&path),
                    Err(_) => {}
                }
            }
            // The owner or the console is unavailable. Neither loses the task.
            let end = Instant::now() + pause;
            while Instant::now() < end {
                thread::sleep(Duration::from_millis(250));
                if node.upgrade().is_none_or(|node| stopping(&node)) { return; }
            }
            pause = (pause * 2).min(Duration::from_secs(60));
        }
    })?;
    Ok(())
}

/// A session that was deleted meanwhile cannot take the notice anymore.
fn expired(path: &Path) -> bool {
    fs::metadata(path).and_then(|file| file.modified()).ok()
        .and_then(|created| created.elapsed().ok()).is_none_or(|age| age.as_secs() > KEEP * 2)
}

fn stopping(node: &Node) -> bool {
    node.exit.load(Ordering::Acquire) || node.stopping.load(Ordering::Acquire)
}

/// `None` while the command is still running.
fn outcome(node: &Node, notice: &Value) -> Result<Option<Value>> {
    let task = &notice["task"];
    let age = now().saturating_sub(notice["created"].as_u64().unwrap_or(0));
    let reply = match mcp::wait_command(node, task, REMOTE_WAIT) {
        Err(_) if age > KEEP => json!({"record":{"phase":"unknown","message":"长时间无法联系任务所在设备，请查询原任务"}}),
        // The submission can still be on its way.
        Ok(reply) if reply["missing"] == true && age < 60 => anyhow::bail!("任务尚未出现"),
        Ok(reply) if reply["missing"] == true =>
            json!({"record":{"phase":"unknown","message":"目标设备没有此任务的记录，命令可能没有启动"}}),
        other => other?,
    };
    let record = &reply["record"];
    if matches!(record["phase"].as_str(), Some("queued" | "running")) { return Ok(None); }
    Ok(Some(event(notice, &reply)))
}

/// Everything a session usually asks for next: outcome, duration and the end
/// of the output. The task reference leads to the rest.
fn event(notice: &Value, reply: &Value) -> Value {
    let record = &reply["record"];
    let mut event = json!({"task":notice["task"],"command":notice["command"],"phase":record["phase"]});
    for key in ["exit_code", "message"] {
        if !record[key].is_null() { event[key] = record[key].clone(); }
    }
    if let (Some(start), Some(end)) = (record["started"].as_f64(), record["finished"].as_f64()) {
        event["seconds"] = ((end - start).max(0.0).round() as u64).into();
    }
    for stream in ["stdout", "stderr"] {
        let (tail, bytes) = (reply[stream]["tail"].as_str().unwrap_or(""), reply[stream]["bytes"].as_u64().unwrap_or(0));
        if !tail.trim().is_empty() { event[format!("{stream}_tail")] = tail.into(); }
        if bytes > tail.len() as u64 { event[format!("{stream}_bytes")] = bytes.into(); }
    }
    event
}

impl Node {
    /// Only sessions of this node's own account can be notified.
    pub(super) fn notice_session(&self, session: &Value) -> Result<()> {
        self.github_owner(&json!({"operation":"task_session","arguments":{"session":session}}))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_reports_the_outcome_without_empty_or_repeated_fields() {
        let notice = json!({"task":{"id":"t"},"command":excerpt("\n  cargo test -j 4\necho done\n")});
        let reply = json!({"record":{"phase":"error","exit_code":101,"started":10.2,"finished":75.9,"cancel_requested":false},
            "stdout":{"tail":"tail","bytes":90000},"stderr":{"tail":"","bytes":0}});
        assert_eq!(event(&notice, &reply), json!({"task":{"id":"t"},"command":"cargo test -j 4…","phase":"error",
            "exit_code":101,"seconds":66,"stdout_tail":"tail","stdout_bytes":90000}));
        assert_eq!(excerpt("exit 0"), "exit 0");
    }
}
