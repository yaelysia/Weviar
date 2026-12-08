//! Caller-side access to the same durable tasks and answer locks as the worker.
//! Project selection and the authenticated caller session come from the adapter.
use super::store;
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

const MISSING: &str = "当前会话中没有该 Codex 任务";
const BAD_TASK: &str = "无效的 Codex 任务 ID";
const QUESTION_GONE: &str = "该问题已回答、取消或结束，请查看最新状态";
const ANSWER_CHANGED: &str = "该提问已过期或已有其他回答，请查看最新状态";

fn hex(id: &str, n: usize) -> bool {
    id.len() == n
        && id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

fn question_id(id: &Value) -> Result<&str> {
    id.as_str()
        .filter(|s| hex(s, 32))
        .context("无效的 Codex 提问 ID")
}

fn optional(file: &Path) -> Result<Option<Value>> {
    match store::read(file) {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

struct Task {
    dir: PathBuf,
    record: Value,
}

impl Task {
    fn open(base: &Path, id: &str, session: &Value) -> Result<Self> {
        ensure!(
            id.strip_prefix("codex_").is_some_and(|s| hex(s, 24)),
            BAD_TASK
        );
        let dir = base.join(id);
        ensure!(
            fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()),
            MISSING
        );
        let record = store::read(&dir.join("status.json")).map_err(|_| anyhow::anyhow!(MISSING))?;
        ensure!(
            record.is_object()
                && (record["caller_session_id"].is_null()
                    || record["caller_session_id"] == ""
                    || record["caller_session_id"] == *session),
            MISSING
        );
        Ok(Self { dir, record })
    }

    fn path(&self, prefix: &str, id: &str) -> PathBuf {
        self.dir.join(format!("{prefix}-{id}.json"))
    }

    fn reconcile(&mut self, running: &impl Fn(&Path) -> Result<bool>) -> Result<()> {
        if self.record["status"] != "working" {
            return Ok(());
        }
        let _lock = match store::lock(&self.dir.join("runner.lock"), false) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let status = self.dir.join("status.json");
        self.record = store::read(&status)?;
        if self.record["status"] == "working"
            && !(self.record["manager"] == "wevia" && running(&self.dir)?)
        {
            self.record["status"] = "failed".into();
            self.record["stage"] = "结束".into();
            self.record["error"] = "Codex 派单执行器已退出，未取得完整结果。".into();
            super::worker::store_status(&self.dir, &mut self.record)?;
        }
        Ok(())
    }

    fn pending(&self) -> Result<Vec<Value>> {
        let Some(rows) = optional(&self.dir.join("questions.json"))? else {
            return Ok(vec![]);
        };
        let mut pending = Vec::new();
        for row in rows.as_array().context("Codex 问题记录无效")? {
            let id = question_id(&row["id"])?;
            if !self.path("answer", id).try_exists()? {
                pending.push(row.clone());
            }
        }
        Ok(pending)
    }

    fn response(&self, ticket: &str, creation: bool) -> Value {
        let v = &self.record;
        let name = v["name"].as_str().unwrap_or("");
        let error = v["error"].as_str().filter(|s| !s.is_empty());
        let mut result = json!({"taskId":ticket,"resultType":if creation {"task"} else {"complete"},
            "status":v["status"],"statusMessage":error.map(str::to_owned).unwrap_or_else(||format!("{name} · {}",v["stage"].as_str().unwrap_or(""))),
            "createdAt":v["created_at"],"lastUpdatedAt":v["updated_at"],"ttlMs":null,"pollIntervalMs":3000});
        match v["status"].as_str() {
            Some("completed") => result["result"] = v["result"].clone(),
            Some("failed") => {
                result["error"] = json!({"code":-32603,"message":error.map(str::to_owned).unwrap_or_else(||format!("{name}失败"))})
            }
            _ => {}
        }
        result
    }

    fn ticket(&self, ticket: &str, stage: &str, creation: bool) -> Result<Value> {
        let mut result = self.response(ticket, creation);
        let _lock = store::lock(&self.dir.join("answers.lock"), true)?;
        let handoff = self.path("handoff", stage);
        let mut question = optional(&handoff)?;
        if question.is_none() && !creation && self.record["status"] == "working" {
            let pending = self.pending()?;
            let has_pending = !pending.is_empty();
            question = pending.into_iter().find(|q| !dashboard_only(q));
            if let Some(q) = &question {
                let id = question_id(&q["id"])?;
                let issued = self.path("issued", id);
                if !issued.try_exists()? {
                    store::save(&issued, &json!({"id":id}))?;
                }
                store::save(&handoff, q)?;
            } else if has_pending {
                result["statusMessage"] = "Codex 有待回答的问题，请在协作台的当前会话查看".into();
            }
        }
        if let Some(q) = question {
            let payload = json!({"state":"question","task_id":self.dir.file_name().unwrap().to_str(),"request_id":q["id"],"questions":q["questions"]});
            result.as_object_mut().unwrap().remove("error");
            result["status"] = "completed".into();
            result["statusMessage"] = "Codex 已提出问题".into();
            result["result"] = json!({"resultType":"complete","isError":false,"content":[{"type":"text","text":payload.to_string()}]});
        }
        Ok(result)
    }

    fn answer(&self, id: &str, answers: &Value, mcp: bool) -> Result<()> {
        self.answer_inner(id, answers, mcp, false)
    }

    fn answer_inner(&self, id: &str, answers: &Value, mcp: bool, owned: bool) -> Result<()> {
        let _lock = store::lock(&self.dir.join("answers.lock"), true)?;
        let receipt = self.path("issued", id);
        let issued = optional(&receipt)?;
        if mcp {
            ensure!(issued.is_some(), MISSING);
        }
        let key = answer_key(answers)?;
        if let Some(committed) = issued.as_ref().and_then(|r| r["answer_key"].as_str()) {
            ensure!(
                committed == key,
                if mcp { ANSWER_CHANGED } else { QUESTION_GONE }
            );
        }
        let question = self.pending()?.into_iter().find(|q| q["id"] == id);
        let status = store::read(&self.dir.join("status.json"))?;
        let Some(q) = question.filter(|_| status["status"] == "working") else {
            ensure!(
                (mcp || owned) && issued.as_ref().is_some_and(|r| r["answer_key"] == key),
                if mcp { ANSWER_CHANGED } else { QUESTION_GONE }
            );
            return Ok(());
        };
        ensure!(!mcp || !dashboard_only(&q), "此提问需要在协作台回答");
        let payload = answer_payload(&q, answers)?;
        // The worker consumes the answer as soon as its file appears. Persist
        // the receipt first, so a retry can always recognize a consumed answer.
        if issued.is_some() || owned {
            store::save(&receipt, &json!({"id":id,"answer_key":key}))?;
        }
        store::save(&self.path("answer", id), &payload)?;
        Ok(())
    }
}

fn dashboard_only(q: &Value) -> bool {
    q.get("approval").is_some()
        || q["questions"]
            .as_array()
            .is_some_and(|qs| qs.iter().any(|q| q["isSecret"] == true))
}

fn python_string(s: &str) -> String {
    let text = serde_json::to_string(s).expect("serializable string");
    let mut encoded = String::with_capacity(text.len());
    for c in text.chars() {
        if c < '\u{7f}' {
            encoded.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(encoded, "\\u{unit:04x}");
            }
        }
    }
    encoded
}

fn answer_key(answers: &Value) -> Result<String> {
    // Retain the exact Python json.dumps(sort_keys=True, ensure_ascii=True)
    // byte form used by already-issued receipts, including spaces after commas.
    let text = if answers.is_null() {
        "null".into()
    } else {
        let values = answers.as_object().context("请回答 Codex 提出的每个问题")?;
        let mut ordered = values.iter().collect::<Vec<_>>();
        ordered.sort_unstable_by_key(|(k, _)| *k);
        let fields = ordered
            .into_iter()
            .map(|(k, v)| {
                Ok(format!(
                    "{}: {}",
                    python_string(k),
                    python_string(v.as_str().context("回答内容无效")?)
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        format!("{{{}}}", fields.join(", "))
    };
    Ok(format!("{:x}", Sha256::digest(text)))
}

fn answer_payload(item: &Value, answers: &Value) -> Result<Value> {
    let questions = item["questions"].as_array().context("Codex 问题记录无效")?;
    let mut values = Map::new();
    if !answers.is_null() {
        let obj = answers.as_object().context("请回答 Codex 提出的每个问题")?;
        for q in questions {
            let id = q["id"].as_str().context("Codex 问题记录无效")?;
            let v = obj.get(id).context("请回答 Codex 提出的每个问题")?;
            let options = q["options"].as_array();
            ensure!(
                v.as_str().is_some_and(|s| !s.trim().is_empty())
                    && (q["isOther"] == true
                        || options.is_none_or(
                            |opts| opts.is_empty() || opts.iter().any(|o| o["label"] == *v)
                        )),
                "回答不符合问题要求：{}",
                q["question"].as_str().unwrap_or("")
            );
            values.insert(id.into(), json!({"answers":[v]}));
        }
        ensure!(values.len() == obj.len(), "请回答 Codex 提出的每个问题");
    }
    if let Some(approval) = item.get("approval") {
        if answers.is_null() {
            return Ok(approval["skip"].clone());
        }
        return approval["responses"]
            .get(answers["decision"].as_str().context("审批选项无效")?)
            .cloned()
            .context("审批选项无效");
    }
    Ok(json!({"answers":values}))
}

fn list(base: &Path, session: &Value, running: &impl Fn(&Path) -> Result<bool>) -> Result<Value> {
    let entries = match fs::read_dir(base) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(json!([])),
        Err(e) => return Err(e.into()),
    };
    let mut result = Vec::new();
    for e in entries {
        let e = e?;
        if !e.file_type()?.is_dir() || !e.path().join("questions.json").is_file() {
            continue;
        }
        let Some(id) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(mut task) = Task::open(base, &id, session) else {
            continue;
        };
        if task.record["caller_session_id"] != *session {
            continue;
        }
        let pending = task.pending()?;
        if pending.is_empty() {
            continue;
        }
        task.reconcile(running)?;
        if task.record["status"] != "working" {
            continue;
        }
        for q in pending {
            let mut item = json!({"id":q["id"],"task_id":id,"questions":q["questions"],"blocking":q["blocking"],"device":task.record["execution_device"]["name"]});
            if q.get("approval").is_some() {
                item["approval_details"] = q["details"].clone();
            }
            result.push(item);
        }
    }
    Ok(result.into())
}

pub fn invoke(req: &Value, running: impl Fn(&Path) -> Result<bool>) -> Result<Value> {
    let base = Path::new(req["base"].as_str().context("Codex 任务目录无效")?);
    let session = &req["session"];
    let op = req["op"].as_str().context("Codex 任务操作无效")?;
    if op == "list" {
        return list(base, session, &running);
    }
    let ticket = req["ticket"].as_str().context(BAD_TASK)?;
    let (id, suffix) = ticket
        .get(30..)
        .and_then(|s| {
            s.strip_prefix('_')
                .map(|stage| (&ticket[..30], Some(stage)))
        })
        .unwrap_or((ticket, None));
    if let Some(stage) = suffix {
        ensure!(
            matches!(op, "ticket" | "ticket_path" | "cancel") && hex(stage, 32),
            BAD_TASK
        );
    }
    let mut task = Task::open(base, id, session)?;
    if let Some(stage) = suffix {
        ensure!(task.path("issued", stage).is_file(), MISSING);
    }
    let stage = suffix.unwrap_or("initial");
    match op {
        "path" | "ticket_path" => Ok(json!([task.dir, stage])),
        "status" => {
            task.reconcile(&running)?;
            Ok(task.response(id, false))
        }
        "ticket" => {
            task.reconcile(&running)?;
            task.ticket(ticket, stage, req["creation"] == true)
        }
        "cancel" => {
            if task.record["status"] == "working" {
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(task.dir.join("cancel"))?;
            }
            Ok(Value::Null)
        }
        "answer" | "answer_tool" => {
            let q = question_id(&req["request_id"])?;
            let mcp = op == "answer_tool";
            if !mcp {
                task.reconcile(&running)?;
            }
            task.answer(q, &req["answers"], mcp)?;
            if mcp {
                task.reconcile(&running)?;
                task.ticket(&format!("{id}_{q}"), q, true)
            } else {
                Ok(Value::Null)
            }
        }
        _ => bail!("Codex 任务操作无效"),
    }
}


// The owner uses the very same native question files and answer locks as
// legacy tasks. A receipt is durable even after the App Server consumes it.
pub(super) fn owner_pending(base: &Path, id: &str) -> Result<Vec<Value>> {
    Task::open(base,id,&Value::Null)?.pending()
}
pub(super) fn owner_answer(base: &Path,id: &str,question: &Value,answers: &Value) -> Result<()> {
    let task=Task::open(base,id,&Value::Null)?;
    ensure!(task.record["owner_managed"]==true,MISSING);
    task.answer_inner(question_id(question)?,answers,false,true)
}
