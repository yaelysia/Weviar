//! Stable submission receipts, independent of the bounded transfer history.
//! A published intent is never replayed after an ambiguous process interruption.
use super::{lifetime, runtime};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{fs::{self, File, OpenOptions}, io, path::{Path, PathBuf}};

const WINDOW: i64 = 24 * 60 * 60;
const SKEW: i64 = 5 * 60;

pub(crate) fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Empty journals and lock files survive completed transfers. This is only
/// a scheduling hint; workers still read and verify receipts under the lock.
pub(crate) fn has_receipts(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut entries| entries.any(|entry| {
        entry.is_ok_and(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
    }))
}

pub(crate) fn clock() -> i64 { runtime::now() as i64 }

pub(crate) fn fresh(issued: i64, now: i64) -> bool {
    issued >= now.saturating_sub(WINDOW + SKEW) && issued <= now.saturating_add(SKEW)
}

pub(crate) fn request_id(request: &Value) -> Result<&str> {
    request["request_id"].as_str().filter(|s| valid_id(s)).context("派单 request_id 无效。")
}

pub(crate) fn issued_at(request: &Value) -> Result<i64> {
    request["issued_at"].as_i64().context("派单 issued_at 必须是 UTC Unix 秒。")
}

fn root(state: &Path, name: &str) -> Result<PathBuf> {
    let dir = state.join(name);
    crate::node::private_directory(&dir)?;
    Ok(dir)
}

fn lock(dir: &Path) -> Result<File> {
    let f = OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .open(dir.join("submission.lock"))?;
    f.lock()?;
    Ok(f)
}

fn read(path: &Path) -> Result<Option<Value>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(serde_json::from_slice(&data)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) struct Journal {
    dir: PathBuf,
    _lock: File,
}

impl Journal {
    /// One account-local lock only for publishing/reading receipts. Never hold
    /// it while doing network I/O or launching a copy.
    pub(crate) fn open(state: &Path, outbound: bool) -> Result<Self> {
        let dir = root(state, if outbound {"storage-dispatch-out"} else {"storage-dispatch-in"})?;
        let guard = lock(&dir)?;
        Ok(Self {dir, _lock:guard})
    }

    fn path(&self, id: &str) -> Result<PathBuf> {
        ensure!(valid_id(id), "派单编号无效。");
        Ok(self.dir.join(format!("{id}.json")))
    }

    pub(crate) fn get(&self, id: &str) -> Result<Option<Value>> {
        let Some(row)=read(&self.path(id)?)? else {return Ok(None)};
        ensure!(request_id(&row["request"])? == id, "派单回执编号与文件名不符。");
        issued_at(&row["request"])?;
        ensure!(matches!(row["phase"].as_str(),Some("pending"|"accepted"|"rejected"|"unknown")), "派单回执状态无效。");
        Ok(Some(row))
    }

    /// New intent is durable before returning true. Existing requests compare
    /// the complete stable envelope (not the caller's transient connection).
    pub(crate) fn begin(&self, request: &Value, now: i64) -> Result<(Value,bool)> {
        let id = request_id(request)?;
        if let Some(row) = self.get(id)? {
            ensure!(row["request"] == *request, "同一 request_id 已用于不同派单。");
            return Ok((row,false));
        }
        ensure!(fresh(issued_at(request)?, now), "派单请求已过期，请发起新的操作。");
        let row = json!({"request":request,"phase":"pending"});
        lifetime::persist(&self.path(id)?, &row)?;
        Ok((row,true))
    }

    pub(crate) fn update(&self, id: &str, phase: &str, result: Value) -> Result<Value> {
        let mut row = self.get(id)?.context("找不到原派单请求。")?;
        ensure!(matches!(phase,"pending"|"accepted"|"rejected"|"unknown"),"无效的派单状态。");
        row["phase"] = json!(phase);
        row["result"] = result;
        lifetime::persist(&self.path(id)?, &row)?;
        Ok(row)
    }

    /// Recover an executor's pending intent without replaying its worker.
    /// Completed/rejected receipts remain independent of detailed history
    /// until the original request window has expired.
    pub(crate) fn prune_inbound(&self,now:i64,live:&std::collections::HashSet<String>)->Result<()>{
        self.prune(now,|row|{
            request_id(&row["request"]).is_ok_and(|id|live.contains(id))
                || (row["phase"]=="accepted"&&!matches!(row["result"]["record"]["phase"].as_str(),Some("complete"|"error"|"cancelled")))
        }).map(drop)
    }

    pub(crate) fn stamp(&self) -> Option<std::time::SystemTime> {
        fs::metadata(&self.dir).and_then(|m| m.modified()).ok()
    }

    pub(crate) fn remove_expired(&self, id: &str, row: &Value, now:i64) -> Result<bool> {
        let req=&row["request"];
        if issued_at(req)?.saturating_add(WINDOW + SKEW) >= now {return Ok(false)}
        ensure!(request_id(req)? == id, "派单回执编号与文件名不符。");
        fs::remove_file(self.path(id)?)?;
        Ok(true)
    }

    pub(crate) fn visit(&self,mut visit:impl FnMut(&str,Result<Option<Value>>) -> Result<()>) -> Result<()> {
        for child in fs::read_dir(&self.dir)? {
            let child = child?;
            let name = child.file_name();
            let Some(id) = name.to_str().and_then(|s|s.strip_suffix(".json")).filter(|s|valid_id(s)) else {continue};
            visit(id,self.get(id))?;
        }
        Ok(())
    }

    fn select(&self, keep: impl Fn(&str, &Value) -> Result<bool>) -> Result<Vec<Value>> {
        let mut rows = Vec::new();
        self.visit(|id,row|{
            if let Some(row)=row? {
                if keep(id,&row)? { rows.push(row); }
            }
            Ok(())
        })?;
        rows.sort_by_key(|row|std::cmp::Reverse(row["request"]["issued_at"].as_i64().unwrap_or(0)));
        Ok(rows)
    }

    #[cfg(test)]
    pub(crate) fn rows(&self) -> Result<Vec<Value>> {
        self.select(|_, _| Ok(true))
    }

    /// Collect live work while pruning. Never let an expired intent restart
    /// a worker, even after removal of its completed receipt.
    pub(crate) fn prune(&self, now: i64, live: impl Fn(&Value)->bool) -> Result<Vec<Value>> {
        self.select(|id, row| {
            if live(row) { return Ok(true); }
            self.remove_expired(id,row,now)?;
            Ok(false)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_skips_empty_journals_and_only_returns_unresolved_work() -> Result<()> {
        let root = tempfile::tempdir()?;
        let journal = Journal::open(root.path(), true)?;
        assert!(!has_receipts(&journal.dir));
        let now = 1_000_000;
        let pending = json!({"request_id":"a".repeat(32),"issued_at":now});
        let rejected = json!({"request_id":"b".repeat(32),"issued_at":now});
        journal.begin(&pending, now)?;
        journal.begin(&rejected, now)?;
        journal.update(request_id(&rejected)?, "rejected", Value::Null)?;
        assert!(has_receipts(&journal.dir));
        let live = |row: &Value| row["phase"] == "pending";
        let rows = journal.prune(now, live)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["request"], pending);
        assert_eq!(journal.rows()?.len(), 2);
        assert_eq!(journal.prune(now + WINDOW + SKEW + 1, live)?, rows);
        assert_eq!(journal.rows()?, rows);
        Ok(())
    }
    #[test]
    fn duplicate_intent_does_not_start_another_job_after_history_removal() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let now = 1_000_000;
        let req = json!({"request_id":"a".repeat(32),"issued_at":now,"source":"/source","destination":"/target"});
        let journal = Journal::open(tmp.path(),false)?;
        assert!(journal.begin(&req,now)?.1);
        assert!(!journal.begin(&req,now)?.1);
        journal.update(request_id(&req)?,"accepted",json!({"job":request_id(&req)?}))?;
        let mut changed = req.clone();
        changed["destination"] = json!("/other");
        assert!(journal.begin(&changed,now).is_err());
        drop(journal);
        let journal = Journal::open(tmp.path(),false)?;
        assert_eq!(journal.begin(&req,now)?.0["phase"],"accepted");
        journal.prune(now+WINDOW+SKEW+1, |_|true)?;
        assert!(journal.get(request_id(&req)?)?.is_some());
        journal.prune(now+WINDOW+SKEW+1, |_|false)?;
        assert!(journal.get(request_id(&req)?)?.is_none());
        assert!(journal.begin(&req,now+WINDOW+SKEW+1).is_err());
        Ok(())
    }

    #[test]
    fn inbound_pruning_keeps_workers_and_rejects_old_intents() -> Result<()> {
        let tmp=tempfile::tempdir()?;
        let now=1000000;
        let journal=Journal::open(tmp.path(),false)?;
        let active=json!({"request_id":"a".repeat(32),"issued_at":now});
        let old=json!({"request_id":"b".repeat(32),"issued_at":now});
        journal.begin(&active,now)?;
        journal.begin(&old,now)?;
        let live=std::collections::HashSet::from([request_id(&active)?.to_owned()]);
        journal.prune_inbound(now+WINDOW+SKEW+1,&live)?;
        assert!(journal.get(request_id(&active)?)?.is_some());
        assert!(journal.get(request_id(&old)?)?.is_none());
        assert!(journal.begin(&old,now+WINDOW+SKEW+1).is_err());
        Ok(())
    }
    #[test]
    fn pending_receipt_is_not_a_second_start_permission() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let req = json!({"request_id":"b".repeat(32),"issued_at":10000});
        assert!(Journal::open(tmp.path(),false)?.begin(&req,10000)?.1);
        let (row,new) = Journal::open(tmp.path(),false)?.begin(&req,10001)?;
        assert!(!new);
        assert_eq!(row["phase"],"pending");
        Ok(())
    }
}
