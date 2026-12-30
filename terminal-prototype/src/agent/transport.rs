use super::{questions::Questions, Event, Session};
use command_group::{CommandGroup, GroupChild};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

pub fn error(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}
pub fn cancelled(target: &Path) -> io::Result<()> {
    if target.join("cancel").exists() {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}

pub(crate) struct ChildGroup {
    child: GroupChild,
    reaped: bool,
    #[cfg(unix)]
    observed_exit: Option<std::process::ExitStatus>,
}
impl ChildGroup {
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        let mut builder = command.group();
        #[cfg(windows)]
        builder.kill_on_drop(true);
        #[cfg(windows)]
        builder.creation_flags(0x08000000);
        Ok(Self {
            child: builder.spawn()?,
            reaped: false,
            #[cfg(unix)]
            observed_exit: None,
        })
    }
    pub fn inner(&mut self) -> &mut std::process::Child {
        self.child.inner()
    }
    #[cfg(unix)]
    fn observe_exit(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        use std::os::unix::process::ExitStatusExt;
        if let Some(status) = self.observed_exit {
            return Ok(Some(status));
        }
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(libc::P_PID, self.child.id() as libc::id_t, &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT)
            };
            if result == -1 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted { continue; }
                if error.raw_os_error() == Some(libc::ECHILD) {
                    // Another waiter consumed the identity. Never signal a
                    // potentially reused PID/PGID on this error path.
                    self.reaped = true;
                }
                return Err(error);
            }
            if unsafe { info.si_pid() } == 0 { return Ok(None); }
            let code = unsafe { info.si_status() };
            let raw = match info.si_code {
                libc::CLD_EXITED => code << 8,
                libc::CLD_KILLED => code,
                libc::CLD_DUMPED => code | 0x80,
                _ => return Err(error("子进程退出状态无效")),
            };
            let status = std::process::ExitStatus::from_raw(raw);
            self.observed_exit = Some(status);
            return Ok(Some(status));
        }
    }
    #[cfg(windows)]
    fn observe_exit(&mut self) -> io::Result<Option<std::process::ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() { self.reaped = true; }
        Ok(status)
    }
    pub fn wait_for(&mut self, timeout: Duration) -> io::Result<Option<std::process::ExitStatus>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.observe_exit()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}
impl Drop for ChildGroup {
    fn drop(&mut self) {
        // Keep the leader unreaped until group termination when it may have
        // left children behind. A reaped PID must never be signalled again.
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.inner().wait();
            self.reaped = true;
        }
    }
}

/// Run the App Server on the selected execution device. Both directions
/// signal EOF: a disconnected SSH client must also stop a quiet provider.
pub fn relay(command: &mut Command, header: &[u8]) -> io::Result<i32> {
    let mut group = ChildGroup::spawn(command.stdin(Stdio::piped()).stdout(Stdio::piped()))?;
    let mut input = group.inner().stdin.take().unwrap();
    let mut output = group.inner().stdout.take().unwrap();
    {
        let mut target = io::stdout().lock();
        target.write_all(header)?;
        target.flush()?;
    }
    let (sender, events) = mpsc::channel();
    let inbound = sender.clone();
    thread::spawn(move || {
        let _ = io::copy(&mut io::stdin().lock(), &mut input);
        drop(input);
        let _ = inbound.send(None);
    });
    thread::spawn(move || {
        let mut dest = io::stdout().lock();
        let result = io::copy(&mut output, &mut dest).and_then(|_| dest.flush());
        let _ = sender.send(Some(result));
    });
    let first = events.recv().map_err(io::Error::other)?;
    let drained = match first {
        Some(result) => result,
        None => match events.recv_timeout(Duration::from_secs(2)) {
            Ok(Some(result)) => result,
            _ => return Err(error("Codex 客户端已断开。")),
        },
    };
    drained?;
    Ok(group
        .wait_for(Duration::from_secs(2))?
        .and_then(|c| c.code())
        .unwrap_or(1))
}

pub type Pipes = (ChildStdin, BufReader<ChildStdout>);

pub struct Transport {
    group: ChildGroup,
    input: Option<ChildStdin>,
    events: Receiver<io::Result<Vec<u8>>>,
    log: File,
    target: PathBuf,
    pub session: Session,
    pub thread: Option<String>,
    completed: std::collections::HashMap<String, Value>,
    questions: Questions,
    writable: bool,
    sequence: u64,
    check_at: Instant,
}

fn send(output: &mut ChildStdin, value: &Value) -> io::Result<()> {
    serde_json::to_writer(&mut *output, value)?;
    output.write_all(b"\n")?;
    output.flush()
}

pub fn spawn(command: &mut Command, errors: &File) -> io::Result<(ChildGroup, Pipes)> {
    let mut group = ChildGroup::spawn(
        command
            .stderr(errors.try_clone()?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
    )?;
    let child = group.inner();
    let input = child.stdin.take().unwrap();
    let output = BufReader::new(child.stdout.take().unwrap());
    Ok((group, (input, output)))
}

impl Transport {
    pub fn new(
        group: ChildGroup,
        (input, mut reader): Pipes,
        target: &Path,
        writable: bool,
    ) -> io::Result<Self> {
        let log = File::create(target.join("events.jsonl"))?;
        let (tx, events) = mpsc::sync_channel(256);
        thread::spawn(move || loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if tx.send(Ok(line)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            }
        });
        Ok(Self {
            group,
            input: Some(input),
            events,
            log,
            target: target.into(),
            session: Session::default(),
            thread: None,
            completed: Default::default(),
            questions: Questions::new(target),
            writable,
            sequence: 0,
            check_at: Instant::now(),
        })
    }

    pub fn send(&mut self, value: &Value) -> io::Result<()> {
        send(self.input.as_mut().unwrap(), value)
    }

    pub fn bind(&mut self, thread: String, fresh: bool) {
        self.session.bind(&thread, fresh);
        self.thread = Some(thread);
    }

    fn pump(&mut self) -> io::Result<(Option<Value>, bool)> {
        if Instant::now() >= self.check_at {
            cancelled(&self.target)?;
            let input = self.input.as_mut().unwrap();
            self.questions.answers(|value| send(input, &value))?;
            self.check_at = Instant::now() + Duration::from_millis(100);
        }
        let line = match self.events.recv_timeout(Duration::from_millis(100)) {
            Ok(v) => v?,
            Err(RecvTimeoutError::Timeout) => return Ok((None, false)),
            Err(_) => return Err(error("Codex App Server 提前关闭输出")),
        };
        self.log.write_all(&line)?;
        let event = self.session.ingest(&line).map_err(error)?;
        let mut active = true;
        match event {
            Event::Ignore => active = false,
            Event::Activity => {}
            Event::ItemCompleted => {
                // Use the thread-filtered completion offset, never a stream
                // heartbeat or a partial text delta, as progress evidence.
                if let Ok(meta) = self.log.metadata() {
                    let _ = super::store::save(&self.target.join("progress-offset.json"), &json!(meta.len()));
                }
            }
            Event::Response(value) => return Ok((Some(value), false)),
            Event::Request(value) => {
                active = self.thread.is_some()
                    && value["params"]["threadId"].as_str() == self.thread.as_deref();
                if let Some(reply) =
                    self.questions
                        .request(&value, self.thread.as_deref(), self.writable)?
                {
                    self.send(&reply)?;
                }
            }
            Event::Resolved(id) => self.questions.resolved(&id)?,
            Event::Completed(turn) => {
                self.completed
                    .insert(turn["id"].as_str().unwrap().into(), turn);
            }
        }
        Ok((None, active))
    }

    pub fn call(&mut self, method: &str, params: Value) -> io::Result<Value> {
        let mut value = self.rpc(method, params)?;
        if let Some(e) = value.get("error") {
            return Err(error(e["message"].as_str().unwrap_or(method)));
        }
        value.as_object_mut().and_then(|v| v.remove("result"))
            .ok_or_else(|| error("无效的 Codex RPC 响应"))
    }

    pub(super) fn rpc(&mut self, method: &str, params: Value) -> io::Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        self.send(&json!({"id":id,"method":method,"params":params}))?;
        let deadline = Instant::now() + Duration::from_secs(45);
        while Instant::now() < deadline {
            let Some(value) = self.pump()?.0 else {
                continue;
            };
            if value["id"].as_u64() != Some(id) {
                continue;
            }
            return Ok(value);
        }
        Err(error(format!("Codex App Server 响应超时：{method}")))
    }

    pub fn wait_turn(&mut self, turn: &str) -> io::Result<Value> {
        self.wait_with_idle(turn,Duration::from_secs(90))
    }

    pub fn wait_conversation(&mut self, first: &str) -> io::Result<Value> {
        let thread = self.thread.as_deref().ok_or_else(|| error("Codex 尚未绑定会话"))?;
        let mut channel = super::live::Channel::new(&self.target, thread);
        let mut turn = first.to_owned();
        loop {
            channel.open(&turn)?;
            let result = self.wait_active(&turn, Duration::from_secs(90), Some(&mut channel));
            channel.close(result.is_ok())?;
            let result = result?;
            if result["status"] != "completed" || !channel.has_queued() {
                return Ok(result);
            }
            // App Server starts queued turns itself. Never issue another
            // turn/start or consume input belonging to another client.
            let until = Instant::now() + Duration::from_secs(45);
            turn = loop {
                if let Some(next) = channel.next_turn(&mut self.session) { break next; }
                if Instant::now() >= until {
                    return Err(error("未确认 Codex 已开始排队消息，请核对原会话，勿重复发送"));
                }
                self.pump()?;
            };
        }
    }

    fn wait_with_idle(&mut self,turn:&str,idle:Duration) -> io::Result<Value> {
        self.wait_active(turn, idle, None)
    }

    fn wait_active(&mut self,turn:&str,idle:Duration,mut channel:Option<&mut super::live::Channel>) -> io::Result<Value> {
        let mut deadline = Instant::now() + idle;
        let mut next_input = Instant::now();
        loop {
            if let Some(result) = self.completed.remove(turn) {
                return Ok(result);
            }
            if let Some(live) = channel.as_deref_mut() {
                if Instant::now() >= next_input {
                    cancelled(&self.target)?;
                    live.poll(self)?;
                    next_input = Instant::now() + Duration::from_millis(100);
                    if self.completed.contains_key(turn) { continue; }
                }
            }
            let (_, active) = self.pump()?;
            if active {
                deadline = Instant::now() + idle;
            }
            if Instant::now() >= deadline {
                let thread = self.call(
                    "thread/read",
                    json!({"threadId":self.thread,"includeTurns":false}),
                )?;
                if !self.completed.contains_key(turn)
                    && matches!(
                        thread["thread"]["status"]["type"].as_str(),
                        Some("idle" | "systemError" | "notLoaded")
                    )
                {
                    let history = self.call(
                        "thread/read",
                        json!({"threadId":self.thread,"includeTurns":true}),
                    )?;
                    if let Some(entry) = history["thread"]["turns"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|v| {
                            v["id"] == turn
                                && matches!(
                                    v["status"].as_str(),
                                    Some("completed" | "interrupted" | "failed")
                                )
                        })
                    {
                        return Ok(entry.clone());
                    }
                    if !self.completed.contains_key(turn) {
                        return Err(error("Codex 原生会话已停止工作，未获得本轮的完成记录"));
                    }
                }
                deadline = Instant::now() + idle;
            }
        }
    }

    /// After the user turn has committed, consume only the native prediction.
    /// No tool dispatch, transcript logging or retries on this optional path.
    pub fn prediction(&mut self, thread: &str, turn: &str) -> Option<String> {
        self.sequence += 1;
        let id = self.sequence;
        self.send(&json!({"id":id,"method":"thread/prediction/request",
            "params":{"threadId":thread,"sourceTurnId":turn}})).ok()?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut accepted = false;
        let mut suggestion = None;
        loop {
            let left = deadline.checked_duration_since(Instant::now())?;
            let line = self.events.recv_timeout(left).ok()?.ok()?;
            let event: Value = serde_json::from_slice(&line).ok()?;
            if event["id"] == id && event.get("method").is_none() {
                if !event["result"].is_object() || event.get("error").is_some() { return None; }
                accepted = true;
            } else if event["method"] == "thread/prediction/updated" && event.get("id").is_none() {
                let params = &event["params"];
                if params["threadId"] != thread || params["sourceTurnId"] != turn { continue; }
                let result = &params["result"];
                if result["type"] != "completed" { return None; }
                let text = result["text"].as_str()?.trim();
                if text.is_empty() || text.chars().count() > 2048 { return None; }
                suggestion = Some(text.to_owned());
            }
            if accepted && suggestion.is_some() { return suggestion; }
        }
    }

    pub fn close(mut self) -> io::Result<()> {
        let result = self.questions.close();
        drop(self.input.take());
        self.group.wait_for(Duration::from_secs(2))?;
        result
    }
}

#[cfg(all(test, unix))]
mod group_tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    fn running(pid: i32) -> bool {
        let output = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()])
            .output().unwrap();
        output.status.success() && !String::from_utf8_lossy(&output.stdout).trim().is_empty()
            && !String::from_utf8_lossy(&output.stdout).trim().starts_with('Z')
    }

    #[test]
    fn silent_turn_recovers_from_history_and_eof_does_not_wait_for_process_exit() {
        let dir=tempfile::tempdir().unwrap();
        let script=r#"
            read query; echo '{"id":1,"result":{"thread":{"status":{"type":"idle"}}}}'
            read query; echo '{"id":2,"result":{"thread":{"turns":[{"id":"t","status":"completed"}]}}}'
            exec 1>&-
            sleep 10
        "#;
        let (group,pipes)=spawn(Command::new("sh").args(["-c",script]),&tempfile::tempfile().unwrap()).unwrap();
        let mut transport=Transport::new(group,pipes,dir.path(),false).unwrap();
        transport.bind("thread".into(),false);
        assert_eq!(transport.wait_with_idle("t",Duration::ZERO).unwrap()["status"],"completed");
        assert!(transport.wait_turn("missing").unwrap_err().to_string().contains("提前关闭输出"));
        assert!(transport.group.wait_for(Duration::ZERO).unwrap().is_none());
    }

    #[test]
    fn natural_leader_exit_still_stops_same_group_descendants() {
        let mut group = ChildGroup::spawn(Command::new("sh").args([
            "-c", r#"trap '' TERM; sleep 60 & printf '%s\n' "$!"; exit 7"#,
        ]).stdout(Stdio::piped())).unwrap();
        let mut line = String::new();
        BufReader::new(group.inner().stdout.take().unwrap()).read_line(&mut line).unwrap();
        let pid: i32 = line.trim().parse().unwrap();
        let result = (|| {
            assert_eq!(group.wait_for(Duration::from_secs(3)).unwrap().unwrap().code(), Some(7));
            assert_eq!(group.wait_for(Duration::ZERO).unwrap().unwrap().code(), Some(7));
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            assert_eq!(unsafe { libc::waitid(libc::P_PID, group.child.id() as libc::id_t, &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) }, 0);
            assert_eq!(unsafe { info.si_pid() } as u32, group.child.id());
            assert!(running(pid));
            drop(group);
            let deadline = Instant::now() + Duration::from_secs(3);
            while running(pid) && Instant::now() < deadline { thread::sleep(Duration::from_millis(20)); }
            !running(pid)
        })();
        if !result { unsafe { libc::kill(pid, libc::SIGKILL); } }
        assert!(result, "same-group descendant survived cleanup");
    }

    #[test]
    fn observes_signal_exit_and_running_child_without_reaping() {
        let mut group = ChildGroup::spawn(Command::new("sh").args(["-c", "read ready; kill -TERM $$"]).stdin(Stdio::piped())).unwrap();
        assert!(group.wait_for(Duration::ZERO).unwrap().is_none());
        group.inner().stdin.take().unwrap().write_all(b"ready\n").unwrap();
        assert_eq!(group.wait_for(Duration::from_secs(3)).unwrap().unwrap().signal(), Some(libc::SIGTERM));
    }

    #[test]
    fn an_external_waiter_disables_later_group_signals() {
        let mut group = ChildGroup::spawn(Command::new("sh").args(["-c", "exit 0"])).unwrap();
        group.inner().wait().unwrap();
        assert_eq!(group.wait_for(Duration::ZERO).unwrap_err().raw_os_error(), Some(libc::ECHILD));
        assert!(group.reaped);
    }
}
