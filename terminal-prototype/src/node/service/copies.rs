//! Copies that need longer than one MCP call to start. The ID is fixed before
//! the first check. When the caller has to leave, this node finishes the checks
//! by itself and keeps the outcome under that ID, wherever the copy will run.
use super::{storage, Node};
use crate::storage::{dispatch_receipt as receipts, reservation::MemberRef, starts::{Stage, Starts}};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::Duration,
};

/// MCP clients drop a call after 60 seconds and then know nothing about it.
const HOLD: Duration = Duration::from_secs(45);
const MAX_ACTIVE: usize = 32;
/// The panel shows a copy that never started for a day, its ID lasts longer.
const SHOW: i64 = 24 * 60 * 60;
const KEEP: i64 = 3 * SHOW;

pub(super) struct Copies {
    directory: PathBuf,
    hold: Duration,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    active: HashMap<String, Arc<Entry>>,
    /// Only copies whose caller left. `None` until the files were read.
    records: Option<HashMap<String, Value>>,
}

struct Entry {
    request: Value,
    created: i64,
    outcome: Mutex<Outcome>,
    changed: Condvar,
}

#[derive(Default)]
struct Outcome {
    result: Option<Result<Value, String>>,
    /// The first caller gets the original error with its type.
    error: Option<anyhow::Error>,
    announced: bool,
}

enum Found { Pending(Value), Ended(Value), Started }

/// What starting a copy needs from the node.
pub(super) trait Starter: Send + Sync + 'static {
    fn copies(&self) -> &Copies;
    fn starts(&self) -> &Arc<Starts>;
    fn run(&self, request: &Value) -> Result<Value>;
    /// Whether a job or a receipt exists under this ID.
    fn exists(&self, id: &str) -> Result<bool>;
    fn stop(&self, id: &str);
}

/// The last part of the selected path. Phone objects have no path.
pub(super) fn name(location: &Value) -> &str {
    location["path"].as_str().unwrap_or("").trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or("")
}

fn record(id: &str, entry: &Entry, phase: &str) -> Value {
    json!({"id":id,"name":name(&entry.request["source"]),"created":entry.created,"phase":phase,
        "source":entry.request["source"],"destination":entry.request["destination"],"directory":entry.request["directory"]})
}

impl Copies {
    pub(super) fn new(directory: PathBuf) -> Self {
        Self { directory, hold: HOLD, state: Mutex::default() }
    }

    fn save(&self, state: &mut State, row: Value) {
        let id = row["id"].as_str().unwrap_or("").to_owned();
        // This process still answers for the copy if the disk is full.
        if crate::node::private_directory(&self.directory).is_ok() {
            let _ = crate::node::write_json(&self.directory.join(format!("{id}.json")), &row);
        }
        state.records.get_or_insert_default().insert(id, row);
    }

    /// Take over the records of an earlier process. Whether an interrupted copy
    /// started is a fact: the receipt or the job exists before any worker does.
    fn load(&self, node: &impl Starter) -> Result<MutexGuard<'_, State>> {
        let mut state = self.state.lock().unwrap();
        if state.records.is_some() { return Ok(state); }
        let mut rows = Vec::new();
        for entry in fs::read_dir(&self.directory).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") { continue; }
            let Ok(row) = crate::node::json_file(&path) else { continue };
            if !row["id"].as_str().is_some_and(receipts::valid_id) { continue; }
            rows.push(row);
        }
        let mut loaded = State { records: Some(HashMap::new()), ..State::default() };
        for mut row in rows {
            if row["phase"] == "preparing" {
                if node.exists(row["id"].as_str().unwrap_or(""))? {
                    row["phase"] = "started".into();
                } else {
                    row["phase"] = "error".into();
                    row["error"] = "节点在检查期间重启，复制没有开始，可以重新提交。".into();
                }
                self.save(&mut loaded, row);
            } else if let Some(records) = &mut loaded.records {
                records.insert(row["id"].as_str().unwrap_or("").to_owned(), row);
            }
        }
        state.records = loaded.records;
        Ok(state)
    }

    pub(super) fn maintain(&self, node: &impl Starter) -> Result<()> {
        let mut state = self.load(node)?;
        let now = receipts::clock();
        let State { active, records } = &mut *state;
        if let Some(records) = records {
            records.retain(|id, row| {
                let keep = active.contains_key(id) || row["created"].as_i64().unwrap_or(0) + KEEP > now;
                if !keep { let _ = fs::remove_file(self.directory.join(format!("{id}.json"))); }
                keep
            });
        }
        Ok(())
    }

    pub(super) fn busy(&self) -> bool {
        !self.state.lock().unwrap().active.is_empty()
    }

    /// Run the checks and wait for them as long as the caller can.
    pub(super) fn start<S: Starter>(&self, node: &Arc<S>, mut request: Value) -> Result<Value> {
        let id = match request["request_id"].as_str() {
            Some(id) if receipts::valid_id(id) => id.to_owned(),
            Some(_) => return node.run(&request),
            None => {
                let id = storage::rclone::token()?;
                request["assigned_id"] = id.clone().into();
                id
            }
        };
        let entry = {
            let mut state = self.load(&**node)?;
            if let Some(entry) = state.active.get(&id) {
                ensure!(entry.request == request, "此 request_id 的复制仍在准备，参数与原请求不同。");
                Arc::clone(entry)
            } else {
                ensure!(state.active.len() < MAX_ACTIVE, "正在准备的复制过多，请稍后重试。");
                let announced = state.records.as_ref().is_some_and(|rows| rows.contains_key(&id));
                let entry = Arc::new(Entry { request, created: receipts::clock(),
                    outcome: Mutex::new(Outcome { announced, ..Outcome::default() }), changed: Condvar::new() });
                let (stage, task, job, node) = (node.starts().enter(&id), Arc::clone(&entry), id.clone(), Arc::clone(node));
                thread::Builder::new().name("copy-start".into())
                    .spawn(move || node.copies().finish(&*node, &job, &task, stage))?;
                state.active.insert(id.clone(), Arc::clone(&entry));
                entry
            }
        };
        let waiting = entry.outcome.lock().unwrap();
        drop(entry.changed.wait_timeout_while(waiting, self.hold, |outcome| outcome.result.is_none()).unwrap());
        let mut state = self.load(&**node)?;
        let mut outcome = entry.outcome.lock().unwrap();
        match &outcome.result {
            Some(Ok(reply)) => return Ok(reply.clone()),
            Some(Err(message)) => {
                let message = message.clone();
                return Err(outcome.error.take().unwrap_or_else(|| anyhow!(message)));
            }
            None => {}
        }
        outcome.announced = true;
        self.save(&mut state, record(&id, &entry, "preparing"));
        Ok(json!({"job":id,"phase":"running","lifecycle":"preparing","preparing":node.starts().current(&id),
            "message":"仍在检查，复制尚未开始。节点会继续完成，成功或失败都记在此任务，用 get_task 查询，不要重复提交。"}))
    }

    fn finish(&self, node: &impl Starter, id: &str, entry: &Entry, stage: Stage) {
        let mut result = catch_unwind(AssertUnwindSafe(|| node.run(&entry.request)))
            .unwrap_or_else(|_| Err(anyhow!("复制准备意外中断。")));
        // Serialize the last cancellation check with find() and removal from
        // active. Later cancellations must go to the actual job. Never hold
        // the state lock across a potentially remote stop.
        let mut state = self.state.lock().unwrap();
        if let Ok(reply) = &mut result {
            if stage.cancelled() {
                drop(state);
                node.stop(id);
                state = self.state.lock().unwrap();
            }
            if let Some(times) = stage.slow() { reply["prepare_ms"] = times; }
        }
        state.active.remove(id);
        let mut outcome = entry.outcome.lock().unwrap();
        if outcome.announced {
            // A job that could not be launched, or an earlier use of the same
            // request, has its own record.
            let started = result.is_ok() || node.exists(id).unwrap_or(false);
            let mut row = record(id, entry, if started { "started" } else if stage.cancelled() { "cancelled" } else { "error" });
            if let Err(error) = &result { row["error"] = error.to_string().into(); }
            if let Some(times) = stage.slow() { row["prepare_ms"] = times; }
            self.save(&mut state, row);
        }
        outcome.result = Some(match result {
            Ok(reply) => Ok(reply),
            Err(error) => { let message = error.to_string(); outcome.error = Some(error); Err(message) }
        });
        entry.changed.notify_all();
    }

    fn pending(node: &impl Starter, id: &str, entry: &Entry) -> Value {
        let mut row = record(id, entry, "running");
        row["lifecycle"] = "preparing".into();
        row["preparing"] = json!(node.starts().current(id));
        row
    }

    fn ended(row: &Value) -> Value {
        let mut row = row.clone();
        row["lifecycle"] = "not_started".into();
        row
    }

    fn find(&self, node: &impl Starter, id: &str, cancel: bool) -> Result<Option<Found>> {
        let state = self.load(node)?;
        if let Some(entry) = state.active.get(id) {
            if cancel { node.starts().cancel(id); }
            return Ok(Some(Found::Pending(Self::pending(node, id, entry))));
        }
        Ok(state.records.as_ref().and_then(|rows| rows.get(id)).map(|row| match row["phase"].as_str() {
            Some("error" | "cancelled") => Found::Ended(Self::ended(row)),
            _ => Found::Started,
        }))
    }

    /// Started copies are listed by their job or their receipt.
    fn rows(&self, node: &impl Starter) -> Result<Vec<Value>> {
        let state = self.load(node)?;
        let now = receipts::clock();
        let ended = state.records.iter().flatten()
            .filter(|(id, row)| !state.active.contains_key(*id) && matches!(row["phase"].as_str(), Some("error" | "cancelled"))
                && row["created"].as_i64().unwrap_or(0) + SHOW > now)
            .map(|(_, row)| Self::ended(row));
        Ok(state.active.iter().map(|(id, entry)| Self::pending(node, id, entry)).chain(ended).collect())
    }
}

impl Starter for Node {
    fn copies(&self) -> &Copies { &self.copies }
    fn starts(&self) -> &Arc<Starts> { &self.storage.starts }
    fn run(&self, request: &Value) -> Result<Value> { self.operate(request) }
    fn exists(&self, id: &str) -> Result<bool> {
        Ok(self.dispatched_copy(id)?.is_some() || self.storage.task_snapshot(id)?.is_some())
    }
    fn stop(&self, id: &str) { let _ = self.dispatch_access("storage-cancel", &json!({"action":"storage-cancel","job":id})); }
}

impl Node {
    pub(super) fn start_copy(&self, mut request: Value) -> Result<Value> {
        request["action"] = "storage-copy".into();
        self.copies.start(&self.this.upgrade().context("节点正在退出。")?, request)
    }

    pub(super) fn copying(&self) -> Result<bool> {
        Ok(self.copies.busy() || self.storage.copying()?)
    }

    pub(super) fn with_starting_copies(&self, mut status: Value) -> Result<Value> {
        let jobs = status["jobs"].as_array_mut().context("复制状态格式无效。")?;
        for row in self.copies.rows(self)? {
            // A receipt can exist while its submission is still on the way.
            if !jobs.iter().any(|job| job["id"] == row["id"]) { jobs.push(row); }
        }
        Ok(status)
    }

    /// Answer for a copy that this node accepted before it had an executor.
    /// `None` leaves every other copy to its usual path.
    pub(super) fn copy_access(&self, v: &Value) -> Result<Option<Value>> {
        let Some(id) = v["job"].as_str().filter(|id| receipts::valid_id(id)) else { return Ok(None) };
        if !v["owner"].is_null() && MemberRef::local(&self.state).ok().and_then(|own| serde_json::to_value(own).ok()).as_ref() != Some(&v["owner"]) {
            return Ok(None);
        }
        let operation = v["action"].as_str().unwrap_or("");
        // A panel stop for a published local attempt must never cancel a
        // subsequent preflight that happens to share this request ID.
        if operation == "storage-cancel" && v["task_scope"] == "local" && !v["attempt"].is_null() {
            return Ok(None);
        }
        let Some(found) = self.copies.find(self, id, operation == "storage-cancel")? else { return Ok(None) };
        Ok(match (operation, found) {
            ("storage-transfer-record", Found::Pending(row) | Found::Ended(row)) => Some(row),
            ("storage-cancel", Found::Pending(_)) => Some(json!({"accepted":true})),
            ("storage-cancel", Found::Ended(_)) => Some(json!({"accepted":false,"message":"复制没有开始，无需取消。"})),
            ("storage-results", Found::Pending(_) | Found::Ended(_)) => Some(json!({"entries":[],"next":null})),
            (_, Found::Started) => match self.dispatched_copy(id)? {
                None => None,
                record if operation == "storage-transfer-record" => record,
                _ => Some(self.dispatch_access(operation, &json!({"job":id,"task_scope":"remote","offset":v["offset"]}))?),
            },
            _ => None,
        })
    }

    /// What this node knows about a copy without asking another device.
    pub(super) fn copy_record(&self, id: &str) -> Result<Option<Value>> {
        let asked = self.copy_access(&json!({"action":"storage-transfer-record","job":id}))?;
        if asked.is_some() { return Ok(asked); }
        match self.dispatched_copy(id)? { None => self.storage.task_snapshot(id), record => Ok(record) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::{AtomicBool, Ordering}, mpsc};

    struct Fixture {
        copies: Copies,
        starts: Arc<Starts>,
        answers: Mutex<mpsc::Receiver<Result<Value>>>,
        exists: AtomicBool,
        stopped: AtomicBool,
    }
    impl Starter for Fixture {
        fn copies(&self) -> &Copies { &self.copies }
        fn starts(&self) -> &Arc<Starts> { &self.starts }
        fn run(&self, request: &Value) -> Result<Value> {
            let id = request["request_id"].as_str().or(request["assigned_id"].as_str()).unwrap();
            self.starts.enter(id).at("检查来源和目标");
            let answer = self.answers.lock().unwrap().recv().unwrap()?;
            Ok(json!({"job":id,"reply":answer}))
        }
        fn exists(&self, _: &str) -> Result<bool> { Ok(self.exists.load(Ordering::Acquire)) }
        fn stop(&self, _: &str) { self.stopped.store(true, Ordering::Release); }
    }
    fn fixture(directory: &std::path::Path, hold: u64) -> (Arc<Fixture>, mpsc::Sender<Result<Value>>) {
        let (send, answers) = mpsc::channel();
        let mut copies = Copies::new(directory.join("copy-starts"));
        copies.hold = Duration::from_millis(hold);
        (Arc::new(Fixture { copies, starts: Default::default(), answers: Mutex::new(answers),
            exists: false.into(), stopped: false.into() }), send)
    }
    fn request() -> Value {
        json!({"source":{"source":"local","path":"/data/样本.bin"},"destination":{"source":"local","path":"/target"},"directory":false})
    }
    fn settled(node: &Fixture, id: &str) -> Found {
        for _ in 0..500 {
            match node.copies.find(node, id, false).unwrap().unwrap() {
                Found::Pending(_) => thread::sleep(Duration::from_millis(10)),
                found => return found,
            }
        }
        panic!("the copy is still being prepared")
    }

    #[test]
    fn a_quick_start_answers_directly_and_leaves_no_record() {
        let temp = tempfile::tempdir().unwrap();
        let (node, answers) = fixture(temp.path(), 10_000);
        answers.send(Ok(json!("accepted"))).unwrap();
        let reply = node.copies.start(&node, request()).unwrap();
        assert_eq!(reply["reply"], "accepted");
        assert!(node.copies.find(&*node, reply["job"].as_str().unwrap(), false).unwrap().is_none());
        // The caller still receives the original error type.
        answers.send(Err(std::io::Error::from(std::io::ErrorKind::NotFound).into())).unwrap();
        assert!(node.copies.start(&node, request()).unwrap_err().is::<std::io::Error>());
        assert!(!temp.path().join("copy-starts").exists() && !node.copies.busy());
    }

    #[test]
    fn a_slow_start_keeps_its_id_and_reports_the_outcome_there() {
        let temp = tempfile::tempdir().unwrap();
        let (node, answers) = fixture(temp.path(), 30);
        let reply = node.copies.start(&node, request()).unwrap();
        let id = reply["job"].as_str().unwrap();
        assert_eq!((&reply["phase"], &reply["lifecycle"]), (&json!("running"), &json!("preparing")));
        let rows = node.copies.rows(&*node).unwrap();
        assert_eq!((rows.len(), &rows[0]["id"], &rows[0]["name"], &rows[0]["preparing"]),
            (1, &json!(id), &json!("样本.bin"), &json!("检查来源和目标")));
        answers.send(Err(anyhow!("目标目录不存在"))).unwrap();
        let Found::Ended(row) = settled(&node, id) else { panic!("a refused copy did not start") };
        assert_eq!((&row["phase"], &row["error"], &row["lifecycle"]), (&json!("error"), &json!("目标目录不存在"), &json!("not_started")));

        // The same request may be submitted again, and joins itself meanwhile.
        let mut again = request();
        again["request_id"] = json!(id);
        assert_eq!(node.copies.start(&node, again.clone()).unwrap()["job"], id);
        assert_eq!(node.copies.start(&node, again.clone()).unwrap()["job"], id);
        again["directory"] = json!(true);
        assert!(node.copies.start(&node, again).unwrap_err().to_string().contains("参数与原请求不同"));
        answers.send(Ok(json!("accepted"))).unwrap();
        assert!(matches!(settled(&node, id), Found::Started));
        assert!(node.copies.rows(&*node).unwrap().is_empty());
    }

    #[test]
    fn cancelling_reaches_a_copy_that_started_at_the_same_moment() {
        let temp = tempfile::tempdir().unwrap();
        let (node, answers) = fixture(temp.path(), 10);
        for (answer, stopped) in [(Err(anyhow!("复制已在准备期间取消")), false), (Ok(json!("accepted")), true)] {
            let reply = node.copies.start(&node, request()).unwrap();
            let id = reply["job"].as_str().unwrap();
            assert!(matches!(node.copies.find(&*node, id, true).unwrap(), Some(Found::Pending(_))));
            answers.send(answer).unwrap();
            match settled(&node, id) {
                Found::Ended(row) => assert!(!stopped && row["phase"] == "cancelled"),
                _ => assert!(stopped),
            }
            assert_eq!(node.stopped.load(Ordering::Acquire), stopped);
        }
    }

    #[test]
    fn a_restart_tells_whether_an_interrupted_copy_started() {
        for exists in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let (node, _answers) = fixture(temp.path(), 10);
            let id = node.copies.start(&node, request()).unwrap()["job"].as_str().unwrap().to_owned();
            let (node, _next) = fixture(temp.path(), 10);
            node.exists.store(exists, Ordering::Release);
            node.copies.maintain(&*node).unwrap();
            match node.copies.find(&*node, &id, false).unwrap().unwrap() {
                Found::Ended(row) => assert!(!exists && row["error"].as_str().unwrap().contains("没有开始")),
                Found::Started => assert!(exists),
                Found::Pending(_) => panic!("nothing prepares this copy anymore"),
            }
        }
    }
}
