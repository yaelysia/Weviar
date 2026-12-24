//! Completion notices for background commands and copies. The access node waits
//! for the task on its owner and hands one message to the queue that already delivers
//! GitHub events to a Claude session. It survives restarts of either node.
use super::{dispatch::terminal_record, manage::Host, mcp, Node};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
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
/// Copies are read from this node's own records, which follow the executor.
const COPY_POLL: Duration = Duration::from_secs(2);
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
pub(super) fn excerpt(command: &str) -> String {
    let line = command.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
    let mut text: String = line.chars().take(160).collect();
    if text.len() < command.trim().len() { text.push('…'); }
    text
}

/// Whether the caller wants a notice. An unknown session must fail before the
/// task starts.
pub(super) fn requested(node: &Node, args: &Value) -> Result<bool> {
    if args.get("notify_session").is_none() { return Ok(false); }
    ensure!(args["notify_note"].as_str().unwrap_or("").chars().count() <= 500, "notify_note 过长，请控制在 500 字内");
    node.notice_session(&args["notify_session"])?;
    Ok(true)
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

    /// The task is running either way. Report a lost notice as such.
    pub(super) fn register(&self, node: &Node, result: &mut Value, args: &Value, subject: Value) {
        match self.add(node, &result["task"], args, subject) {
            Ok(()) => result["notify"] = "registered".into(),
            Err(e) => result["notify_error"] = format!("任务已启动，未能登记完成通知：{e}").into(),
        }
    }

    /// Registering the same task again keeps the first notice.
    fn add(&self, node: &Node, task: &Value, args: &Value, subject: Value) -> Result<()> {
        self.resume(node);
        task["id"].as_str().context("任务缺少 ID")?;
        // The same request ID can belong to unrelated devices or task kinds.
        let id = format!("{:x}", Sha256::digest(serde_json::to_vec(task)?));
        let mut pending = self.pending.lock().unwrap();
        let pending = pending.as_mut().context("完成通知尚未就绪")?;
        let path = self.directory.join(format!("{id}.json"));
        if pending.contains(&id) {
            let saved = crate::node::json_file(&path)?;
            ensure!(saved["session"] == args["notify_session"], "该任务已登记到其他会话");
            return Ok(());
        }
        ensure!(pending.len() < MAX_PENDING, "等待完成通知的任务过多");
        crate::node::private_directory(&self.directory)?;
        crate::node::write_json(&path, &json!({"task":task,"session":args["notify_session"],"created":now(),
            "subject":subject,"note":args["notify_note"].as_str().unwrap_or("")}))?;
        watch(node.this.clone(), path)?;
        pending.insert(id);
        Ok(())
    }

    fn done(&self, path: &Path) {
        let mut pending = self.pending.lock().unwrap();
        let _ = fs::remove_file(path);
        if let (Some(pending), Some(id)) = (pending.as_mut(), path.file_stem().and_then(|v| v.to_str())) {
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
    if task["kind"] == "transfer" {
        let record = match node.copy_record(task["id"].as_str().unwrap_or(""))? {
            Some(row) if terminal_record(&row) => row,
            _ if age > KEEP => json!({"phase":"unknown","error":"长时间没有确认结果，请查询原任务"}),
            None => json!({"phase":"unknown","error":"找不到复制记录，请查询目标目录"}),
            Some(_) => { thread::sleep(COPY_POLL); return Ok(None); }
        };
        return Ok(Some(copy_event(notice, &record, age)));
    }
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

fn opening(notice: &Value, record: &Value) -> Value {
    let mut event = json!({"task":notice["task"],"phase":record["phase"]});
    for (key, value) in notice["subject"].as_object().into_iter().flatten() { event[key] = value.clone(); }
    event
}

/// The executor may have been chosen after the notice was registered.
fn copy_event(notice: &Value, record: &Value, seconds: u64) -> Value {
    let mut event = opening(notice, record);
    event["seconds"] = seconds.into();
    let owner = &record["task_owner"];
    if owner.is_object() {
        for (field, key) in [("owner_device","device"),("owner_account","account"),("owner_member","member"),("owner_incarnation","incarnation")] {
            event["task"][field] = owner[key].clone();
        }
    }
    for reason in [&record["failure"]["message"], &record["error"]] {
        if reason.is_string() { event["error"] = reason.clone(); break; }
    }
    if record["lifecycle"] == "not_started" { event["not_started"] = true.into(); }
    event
}

/// Everything a session usually asks for next: outcome, duration and the end
/// of the output. The task reference leads to the rest.
fn event(notice: &Value, reply: &Value) -> Value {
    let record = &reply["record"];
    let mut event = opening(notice, record);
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
        let notice = json!({"task":{"id":"t"},"subject":{"command":excerpt("\n  cargo test -j 4\necho done\n")}});
        let reply = json!({"record":{"phase":"error","exit_code":101,"started":10.2,"finished":75.9,"cancel_requested":false},
            "stdout":{"tail":"tail","bytes":90000},"stderr":{"tail":"","bytes":0}});
        assert_eq!(event(&notice, &reply), json!({"task":{"id":"t"},"command":"cargo test -j 4…","phase":"error",
            "exit_code":101,"seconds":66,"stdout_tail":"tail","stdout_bytes":90000}));
        assert_eq!(excerpt("exit 0"), "exit 0");
    }

    #[test]
    fn copy_event_names_the_executor_and_the_reason() {
        let notice = json!({"task":{"id":"t","kind":"transfer","owner_device":"access","owner_account":"a"},"subject":{"copy":"a.bin → /dir"}});
        let owner = json!({"device":"executor","account":"b","member":"m","incarnation":"i"});
        assert_eq!(copy_event(&notice, &json!({"phase":"complete","task_owner":owner,"error":null}), 75),
            json!({"task":{"id":"t","kind":"transfer","owner_device":"executor","owner_account":"b","owner_member":"m","owner_incarnation":"i"},
                "copy":"a.bin → /dir","phase":"complete","seconds":75}));
        let failed = copy_event(&notice, &json!({"phase":"error","lifecycle":"not_started","error":"目标不存在"}), 60);
        assert_eq!((&failed["error"], &failed["not_started"], &failed["task"]), (&json!("目标不存在"), &json!(true), &notice["task"]));
    }
}
