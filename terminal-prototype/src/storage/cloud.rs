//! Cloud policy and traffic ledger, retaining the original SQLite schema.
use anyhow::{bail, ensure, Context, Result};
use chrono::{DateTime, Datelike, Days, NaiveDate, Utc};
use rusqlite::{ffi, params, Connection, ErrorCode, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

const MAX: u64 = (1 << 53) - 1;
const FIELDS: [&str; 6] = [
    "upload_limit",
    "download_limit",
    "upload_rate",
    "download_rate",
    "upload_day_limit",
    "download_day_limit",
];
const DIRECTIONS: [&str; 2] = ["upload", "download"];

pub fn default_policy() -> Value {
    let mut p = json!({"zone":"UTC+00:00","reset":"00:00"});
    for key in FIELDS {
        p[key] = Value::Null;
    }
    p
}

fn hm(s: &str) -> Option<(i64, i64)> {
    let s = s.as_bytes();
    if s.len() != 5 || s[2] != b':' || ![s[0], s[1], s[3], s[4]].iter().all(u8::is_ascii_digit) {
        return None;
    }
    let pair = |a: u8, b: u8| i64::from(a - b'0') * 10 + i64::from(b - b'0');
    let m = pair(s[3], s[4]);
    (m < 60).then(|| (pair(s[0], s[1]), m))
}

fn shift(p: &Value) -> Result<i64> {
    let zone = p["zone"].as_str().unwrap_or_default();
    let (sign, body) = zone
        .strip_prefix("UTC+")
        .map(|s| (1, s))
        .or_else(|| zone.strip_prefix("UTC-").map(|s| (-1, s)))
        .context("统计时区必须是 UTC 固定偏移。")?;
    let (h, m) = hm(body).context("统计时区必须是 UTC 固定偏移。")?;
    let offset = sign * (h * 60 + m);
    ensure!(
        (-720..=840).contains(&offset),
        "统计时区超出 UTC-12:00 至 UTC+14:00。"
    );
    let (h, m) = p["reset"]
        .as_str()
        .and_then(hm)
        .filter(|(h, _)| *h < 24)
        .context("重置时刻必须为 HH:MM。")?;
    Ok(offset - (h * 60 + m))
}

pub fn normalize(value: &Value) -> Result<Value> {
    let obj = value.as_object().context("云盘限制参数无效。")?;
    ensure!(
        FIELDS[..4].iter().all(|k| obj.contains_key(*k))
            && obj
                .keys()
                .all(|k| FIELDS.contains(&k.as_str()) || matches!(k.as_str(), "zone" | "reset")),
        "云盘限制参数无效。"
    );
    let mut p = default_policy();
    for (key, v) in obj {
        p[key] = v.clone();
    }
    for key in FIELDS {
        ensure!(
            p[key].is_null()
                || p[key]
                    .as_u64()
                    .is_some_and(|n| n <= MAX && (!key.ends_with("_rate") || n != 0)),
            "限额需为非负整数、限速需为正整数；不限时留空。"
        );
    }
    shift(&p)?;
    Ok(p)
}

pub fn quota_fields(value: &Value) -> Result<Value> {
    ensure!(value.is_object(), "云盘未返回有效容量。");
    let mut quota = json!({});
    for key in ["total", "used", "free", "trashed", "other"] {
        if let Some(n) = value[key].as_u64().filter(|n| *n <= MAX) {
            quota[key] = json!(n);
        }
    }
    if quota["free"].is_null()
        && quota["trashed"].as_u64().unwrap_or(0) == 0
        && quota["other"].as_u64().unwrap_or(0) == 0
    {
        if let (Some(total), Some(used)) = (
            quota["total"].as_u64().filter(|t| *t > 0),
            quota["used"].as_u64(),
        ) {
            quota["free"] = json!(total.saturating_sub(used));
            quota["free_estimated"] = json!(true);
        }
    }
    Ok(quota)
}

pub fn scope<'a>(source: &'a Value, destination: &'a Value) -> Vec<(&'a str, &'static str)> {
    [(source, "download"), (destination, "upload")]
        .into_iter()
        .filter_map(|(v, d)| {
            v["source"]
                .as_str()?
                .strip_prefix("remote/")
                .filter(|n| !n.is_empty())
                .map(|n| (n, d))
        })
        .collect()
}

#[derive(Default)]
struct Scan {
    file: Option<same_file::Handle>,
    offset: u64,
    attempt_base: u64,
    count: Option<u64>,
    speed: Option<u64>,
    buckets: BTreeMap<i64, u64>,
    uncertain: bool,
}

impl Scan {
    fn update(&mut self, path: &Path, created: f64, now: f64) {
        let Ok(file) = File::open(path) else { return };
        let Ok(info) = file.metadata() else { return };
        let Ok(id) = file.try_clone().and_then(same_file::Handle::from_file) else {
            return;
        };
        if self.file.as_ref() != Some(&id) || info.len() < self.offset {
            *self = Self {
                file: Some(id),
                ..Self::default()
            };
        }
        if info.len() == self.offset {
            return;
        }
        let Ok(next) = super::traffic::scan_attempt(file, self.offset, self.count, created, now, false, self.attempt_base)
        else {
            return;
        };
        self.offset = next.offset;
        self.attempt_base = next.attempt_base;
        if next.count.is_some() {
            self.count = next.count;
            self.speed = next.speed;
        }
        self.uncertain |= next.uncertain;
        for (minute, n) in next.buckets {
            *self.buckets.entry(minute).or_default() += n;
        }
    }
}

pub struct Ledger {
    path: PathBuf,
    db: Option<Connection>,
    scans: HashMap<String, Scan>,
}

impl Ledger {
    pub fn new(state: &Path) -> Self {
        Self {
            path: state.join("cloud-traffic.sqlite"),
            db: None,
            scans: HashMap::new(),
        }
    }
    fn open(&self) -> Result<Connection> {
        let db = Connection::open(&self.path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS policy (remote TEXT PRIMARY KEY,value TEXT NOT NULL);
            CREATE TABLE IF NOT EXISTS traffic(job TEXT NOT NULL,remote TEXT NOT NULL,direction TEXT NOT NULL,
            month TEXT NOT NULL,bytes INTEGER NOT NULL,uncertain INTEGER NOT NULL,timed INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(job,remote,direction));
            CREATE INDEX IF NOT EXISTS traffic_period ON traffic(month,remote,direction);
            CREATE TABLE IF NOT EXISTS traffic_minutes(job TEXT NOT NULL,remote TEXT NOT NULL,direction TEXT NOT NULL,
            minute INTEGER NOT NULL,bytes INTEGER NOT NULL,PRIMARY KEY(job,remote,direction,minute));
            CREATE INDEX IF NOT EXISTS traffic_minutes_remote ON traffic_minutes(remote,minute,direction);
            CREATE TABLE IF NOT EXISTS traffic_settlements(job TEXT PRIMARY KEY, log_stamp TEXT NOT NULL);")?;
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('traffic') WHERE name='timed')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            db.execute(
                "ALTER TABLE traffic ADD COLUMN timed INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        Ok(db)
    }

    fn with_db<T>(
        &mut self,
        run: impl FnOnce(&mut Self, &mut Connection) -> Result<T>,
    ) -> Result<T> {
        let mut db = match self.db.take().filter(|db| !database_moved(db)) {
            Some(db) => db,
            None => self.open()?,
        };
        let result = run(self, &mut db);
        let sqlite_error = result
            .as_ref()
            .err()
            .and_then(|err| err.downcast_ref::<rusqlite::Error>())
            .and_then(rusqlite::Error::sqlite_error);
        if !sqlite_error.is_some_and(|err| {
            // Restoring an older SQLite backup in place can remove tables or
            // columns without moving the inode. Reopen and migrate on next use.
            err.extended_code == ffi::SQLITE_ERROR
                || matches!(
                    err.code,
                    ErrorCode::SchemaChanged
                        | ErrorCode::ReadOnly
                        | ErrorCode::SystemIoFailure
                        | ErrorCode::CannotOpen
                        | ErrorCode::DatabaseCorrupt
                        | ErrorCode::NotADatabase
                )
        }) {
            self.db = Some(db);
        }
        result
    }

    pub fn save(&mut self, remote: &str, value: &Value) -> Result<()> {
        let p = normalize(value)?;
        self.with_db(|_, db| {
            db.execute(
                "INSERT OR REPLACE INTO policy VALUES(?,?)",
                params![remote, p.to_string()],
            )?;
            Ok(())
        })
    }

    fn policy(db: &Connection, remote: &str) -> Result<Value> {
        let value: Option<String> = db
            .query_row("SELECT value FROM policy WHERE remote=?", [remote], |r| {
                r.get(0)
            })
            .optional()?;
        match value {
            Some(v) => normalize(&serde_json::from_str(&v)?),
            None => Ok(default_policy()),
        }
    }

    fn scan(&mut self, job: &Value, folder: &Path, now: f64) -> Option<&Scan> {
        let created = job["created"]
            .as_f64()
            .filter(|v| (0.0..=now).contains(v))?;
        let id = job["id"].as_str()?;
        let s = self.scans.entry(id.to_owned()).or_default();
        s.update(&folder.join(id).join("transfer.log"), created, now);
        Some(s)
    }

    fn settle(&mut self, db: &Connection, jobs: &[Value], folder: &Path, now: f64) -> Result<()> {
        for job in jobs {
            let Some(month) = job["cloud_month"].as_str().filter(|m| !m.is_empty()) else {
                continue;
            };
            if job["phase"] == "running" {
                continue;
            }
            let id = job["id"].as_str().context("复制任务编号无效。")?;
            let remotes = scope(&job["source"], &job["destination"]);
            if remotes.is_empty() {
                continue;
            }
            let stored: Option<(u64, bool, bool)> = db
                .query_row(
                    "SELECT bytes,timed,uncertain FROM traffic WHERE job=? LIMIT 1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let stamp = std::fs::metadata(folder.join(id).join("transfer.log")).ok().and_then(|m| {
                Some(format!("{}:{}", m.len(), m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos()))
            });
            let previous: Option<String> = db.query_row("SELECT log_stamp FROM traffic_settlements WHERE job=?", [id], |r|r.get(0)).optional()?;
            let repair = stamp.is_some() && stamp != previous && (job["lifetime_version"] == 1 || job["failure"]["code"] == "interrupted");
            if let Some((count, true, uncertain)) = stored.filter(|_| !repair) {
                if count != 0
                    || !uncertain
                    || db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM traffic_minutes WHERE job=?)",
                        [id],
                        |r| r.get::<_, bool>(0),
                    )?
                {
                    self.scans.remove(id);
                    continue;
                }
            }
            let scan = self.scan(job, folder, now);
            let count = [
                stored.map(|r| r.0),
                job["cloud_bytes"].as_u64(),
                scan.and_then(|s| s.count),
            ]
            .into_iter()
            .flatten()
            .max();
            let timed = scan.is_some();
            let mut uncertain = count.is_none()
                || !timed
                || scan.is_some_and(|s| s.uncertain)
                || job["phase"] != "complete"
                || stored.is_some_and(|r| r.2);
            let mut buckets = scan.map(|s| s.buckets.clone()).unwrap_or_default();
            let minute = (job["created"].as_f64().unwrap_or(0.0) / 60.0).floor() as i64;
            if timed {
                let missing = count.unwrap_or(0).saturating_sub(buckets.values().sum());
                if missing > 0 {
                    *buckets.entry(minute).or_default() += missing;
                    uncertain = true;
                }
                if uncertain && buckets.is_empty() {
                    buckets.insert(minute, 0);
                }
            }
            for (remote, direction) in remotes {
                db.execute("INSERT OR REPLACE INTO traffic(job,remote,direction,month,bytes,uncertain,timed) VALUES(?,?,?,?,?,?,?)",
                    params![id,remote,direction,month,count.unwrap_or(0),uncertain,timed])?;
                if timed {
                    db.execute("DELETE FROM traffic_minutes WHERE job=? AND remote=? AND direction=?", params![id,remote,direction])?;
                }
                let mut insert =
                    db.prepare_cached("INSERT OR REPLACE INTO traffic_minutes VALUES(?,?,?,?,?)")?;
                for (at, n) in &buckets {
                    insert.execute(params![id, remote, direction, at, n])?;
                }
            }
            if let Some(stamp) = stamp {
                db.execute("INSERT OR REPLACE INTO traffic_settlements VALUES(?,?)", params![id,stamp])?;
            }
            self.scans.remove(id);
        }
        Ok(())
    }

    pub fn retain(&mut self, jobs: &[Value], folder: &Path, now: f64) -> Result<()> {
        if jobs
            .iter()
            .any(|j| j["phase"] != "running" && j["cloud_month"].is_string())
        {
            self.with_db(|ledger, db| {
                let tx = db.transaction()?;
                ledger.settle(&tx, jobs, folder, now)?;
                tx.commit()?;
                Ok(())
            })?;
        }
        Ok(())
    }

    pub fn summary(
        &mut self,
        names: &[String],
        jobs: &[Value],
        folder: &Path,
        now: f64,
    ) -> Result<Value> {
        self.with_db(|ledger, db| {
            let tx = db.transaction()?;
            ledger.settle(&tx, jobs, folder, now)?;
            let mut active = HashMap::new();
            let mut running = HashSet::new();
            for job in jobs
                .iter()
                .filter(|j| j["phase"] == "running" && j["cloud_month"].is_string())
            {
                let id = job["id"].as_str().context("复制任务编号无效。")?;
                running.insert(id);
                if ledger.scan(job, folder, now).is_some() {
                    for key in scope(&job["source"], &job["destination"]) {
                        active.insert(key, id);
                    }
                }
            }
            ledger.scans.retain(|key, _| running.contains(key.as_str()));
            let mut rows = Vec::new();
            for remote in names {
                let policy = Self::policy(&tx, remote)?;
                let mut result = usage(&tx, remote, &policy, now, |direction| {
                    active
                        .get(&(remote, direction))
                        .and_then(|id| ledger.scans.get(*id).map(|scan|(*id,scan)))
                })?;
                result["name"] = json!(remote);
                result["policy"] = policy;
                rows.push(result);
            }
            tx.commit()?;
            Ok(json!({"remotes":rows}))
        })
    }

    pub fn flags(
        &mut self,
        remotes: &[(&str, &str)],
        jobs: &[Value],
        folder: &Path,
        now: f64,
        expected: Option<u64>,
        disabled: &str,
        hard_cap: Option<u64>,
    ) -> Result<Vec<String>> {
        let mut flags = Vec::new();
        let policies = |ledger: &mut Self, db: &mut Connection| {
            let tx = db.transaction()?;
            ledger.settle(&tx, jobs, folder, now)?;
            let (mut limits, mut rates) = (Vec::new(), Vec::new());
            for &(remote, dir) in remotes {
                let p = Self::policy(&tx, remote)?;
                if let Some(rate) = p[format!("{dir}_rate")].as_u64() {
                    rates.push(rate);
                }
                let u = usage(&tx, remote, &p, now, |_| None)?;
                for (label, key) in [("今日", "day_remaining"), ("本月", "remaining")] {
                    if let Some(r) = u["usage"][dir][key].as_u64() {
                        if r == 0 {
                            bail!(
                                "{remote} 的{label}{}流量额度已用完。",
                                if dir == "upload" { "上传" } else { "下载" }
                            );
                        }
                        limits.push(r);
                    }
                }
            }
            tx.commit()?;
            Ok((limits, rates))
        };
        let (limits, rates) = if remotes.is_empty() { (Vec::new(), Vec::new()) } else { self.with_db(policies)? };
        if let Some(r) = limits.into_iter().chain(hard_cap).min() {
            ensure!(
                !expected.is_some_and(|n| n > r),
                "所选文件超过云盘日/月剩余流量额度。"
            );
            let mut features = Vec::new();
            for f in disabled
                .split(',')
                .map(str::trim)
                .filter(|f| !f.is_empty())
                .chain(["Copy", "Move"])
            {
                if !features.contains(&f) {
                    features.push(f);
                }
            }
            flags.extend([
                "--max-transfer".into(),
                format!("{r}B"),
                "--cutoff-mode".into(),
                "HARD".into(),
                "--disable".into(),
                features.join(","),
            ]);
        }
        if let Some(rate) = rates.into_iter().min() {
            flags.extend(["--bwlimit".into(), format!("{rate}B")]);
        }
        Ok(flags)
    }
}

// SQLite's Unix VFS compares the open inode with the path. This also catches a
// replacement before a read-only summary could return data from the old file.
// Windows normally prevents deleting an open database and returns NOTFOUND.
fn database_moved(db: &Connection) -> bool {
    let mut moved = 0i32;
    // SQLite writes one C int to the supplied pointer during this call.
    let rc = unsafe {
        ffi::sqlite3_file_control(
            db.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_HAS_MOVED,
            (&mut moved as *mut i32).cast(),
        )
    };
    moved != 0 || !matches!(rc, ffi::SQLITE_OK | ffi::SQLITE_NOTFOUND)
}

fn timed_uncertain(db: &Connection, remote: &str, dir: &str, first: i64, last: i64, period: &str) -> Result<u64> {
    // Select current jobs before joining their receipts; history can outlive
    // the small transfer list by years. DISTINCT counts a multi-minute job once.
    let timed = db.prepare_cached("SELECT COALESCE(SUM(t.uncertain),0)
        FROM (SELECT DISTINCT job FROM traffic_minutes
              WHERE remote=?1 AND direction=?2 AND minute BETWEEN ?3 AND ?4) AS b
        CROSS JOIN traffic AS t
        WHERE t.job=b.job AND t.remote=?1 AND t.direction=?2 AND t.timed=1")?
        .query_row(params![remote, dir, first, last], |r| r.get::<_, u64>(0))?;
    // This disjoint compatibility branch means no minutes at all, not merely
    // no samples in the requested period. It uses the existing month index.
    let empty = db.prepare_cached("SELECT COALESCE(SUM(t.uncertain),0) FROM traffic AS t
        WHERE t.month=?3 AND t.remote=?1 AND t.direction=?2 AND t.timed=1 AND t.bytes=0
        AND NOT EXISTS(SELECT 1 FROM traffic_minutes AS b
                       WHERE b.job=t.job AND b.remote=t.remote AND b.direction=t.direction)")?
        .query_row(params![remote, dir, period], |r| r.get::<_, u64>(0))?;
    Ok(timed + empty)
}

fn usage<'a>(
    db: &Connection,
    remote: &str,
    p: &Value,
    now: f64,
    active: impl Fn(&'static str) -> Option<(&'a str,&'a Scan)>,
) -> Result<Value> {
    let shift = shift(p)?;
    let date = DateTime::<Utc>::from_timestamp(now.floor() as i64 + 60 * shift, 0)
        .context("云盘统计时间无效。")?
        .date_naive();
    let start = |d: NaiveDate| d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp() / 60 - shift;
    let day = start(date);
    let month = start(date.with_day(1).unwrap());
    let period = date.format("%Y-%m").to_string();
    let last = (now / 60.0).floor() as i64;
    let first = day - 6 * 1440;
    let mut history: Vec<Value> = (0..7)
        .map(|i| {
            json!({"date":(date-Days::new(6-i)).format("%m/%d").to_string(),
        "upload":0,"download":0})
        })
        .collect();
    let (mut out, mut legacy) = (json!({}), 0u64);
    for dir in DIRECTIONS {
        let (mut today, mut monthly): (u64, u64) = db.query_row(
            "SELECT COALESCE(SUM(CASE WHEN minute>=? THEN bytes ELSE 0 END),0),
            COALESCE(SUM(CASE WHEN minute>=? THEN bytes ELSE 0 END),0) FROM traffic_minutes
            WHERE remote=? AND direction=? AND minute BETWEEN ? AND ?",
            params![day, month, remote, dir, day.min(month), last],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut q = db.prepare_cached(
            "SELECT (minute-?)/1440 AS d,SUM(bytes) FROM traffic_minutes
            WHERE remote=? AND direction=? AND minute BETWEEN ? AND ? GROUP BY d",
        )?;
        for pair in q.query_map(params![first, remote, dir, first, last], |r| {
            Ok((r.get::<_, usize>(0)?, r.get::<_, u64>(1)?))
        })? {
            let (i, bytes) = pair?;
            if i < 7 {
                history[i][dir] = json!(bytes);
            }
        }
        let (old, mut uncertain): (u64, u64) = db.query_row(
            "SELECT COALESCE(SUM(bytes),0),COALESCE(SUM(uncertain),0)
            FROM traffic WHERE remote=? AND direction=? AND month=? AND timed=0",
            params![remote, dir, period],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        monthly += old;
        legacy += old;
        uncertain += timed_uncertain(db, remote, dir, day.min(month), last, &period)?;
        let run_with_id = active(dir);
        let run = run_with_id.map(|(_,scan)|scan);
        let mut active_count = run.and_then(|scan|scan.count).unwrap_or(0);
        if let Some((id,s)) = run_with_id {
            let mut buckets = s.buckets.clone();
            let stored: Option<(u64,bool,bool,String)> = db.query_row(
                "SELECT bytes,timed,uncertain,month FROM traffic WHERE job=? AND remote=? AND direction=?",
                params![id,remote,dir],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
            let mut present = false;
            let mut in_window = false;
            let mut q = db.prepare_cached("SELECT minute,bytes FROM traffic_minutes WHERE job=? AND remote=? AND direction=?")?;
            for row in q.query_map(params![id,remote,dir],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,u64>(1)?)))? {
                let (minute,bytes) = row?;
                present = true;
                in_window |= (day.min(month)..=last).contains(&minute);
                if (day..=last).contains(&minute) { today = today.saturating_sub(bytes); }
                if (month..=last).contains(&minute) { monthly = monthly.saturating_sub(bytes); }
                if (first..=last).contains(&minute) {
                    let i=((minute-first)/1440) as usize;
                    history[i][dir]=json!(history[i][dir].as_u64().unwrap_or(0).saturating_sub(bytes));
                }
                buckets.entry(minute).and_modify(|n|*n=(*n).max(bytes)).or_insert(bytes);
            }
            let mut estimated=s.uncertain;
            if let Some((count,timed,failure,stored_month))=stored {
                active_count=active_count.max(count);
                let in_month=stored_month==period;
                if !timed && in_month { monthly=monthly.saturating_sub(count); legacy=legacy.saturating_sub(count); }
                if failure && ((!timed && in_month) || (timed && (in_window || (count==0 && !present && in_month)))) {
                    uncertain=uncertain.saturating_sub(1);
                }
                estimated|=failure;
                let missing=count.saturating_sub(buckets.values().sum());
                if missing>0 && in_month { *buckets.entry(month).or_default()+=missing; estimated=true; }
            }
            for (&minute,&bytes) in &buckets {
                if (day..=last).contains(&minute) { today += bytes; }
                if (month..=last).contains(&minute) { monthly += bytes; }
                if (first..=last).contains(&minute) {
                    let i=((minute-first)/1440) as usize;
                    history[i][dir]=json!(history[i][dir].as_u64().unwrap_or(0)+bytes);
                }
            }
            uncertain += u64::from(estimated);
        }
        out[dir] = json!({"today":today,"bytes":monthly,"active":active_count,
            "running":run.is_some(),"speed":run.map_or(Some(0),|s|s.speed),"uncertain":uncertain,
            "remaining":p[format!("{dir}_limit")].as_u64().map(|n|n.saturating_sub(monthly)),
            "day_remaining":p[format!("{dir}_day_limit")].as_u64().map(|n|n.saturating_sub(today))});
    }
    Ok(json!({"usage":out,"history":history,"legacy_unallocated":legacy}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn native_retry_keeps_the_previous_attempt_once_across_midnight() -> Result<()> {
        for settled in [true,false] {
            let tmp=tempfile::tempdir()?;
            let root=tmp.path();
            let dir=root.join("job");
            std::fs::create_dir(&dir)?;
            let at=chrono::DateTime::parse_from_rfc3339("2026-12-10T00:02:00Z")?.timestamp() as f64;
            let mut row=json!({"id":"job","phase":"error","created":at-240.0,"cloud_month":"2026-12",
                "lifetime_version":1,"source":{"source":"remote/a"}});
            let mut log=std::fs::OpenOptions::new().append(true).create(true).open(dir.join("transfer.log"))?;
            let mut ledger=Ledger::new(root);
            writeln!(log,"{}",json!({"time":"2026-12-09T23:59:00Z","stats":{"bytes":60}}))?;
            if settled {ledger.retain(&[row.clone()],root,at)?;}
            writeln!(log,"{}",json!({"weviaCloudAttempt":2}))?;
            row["phase"]=json!("running");
            ledger.summary(&["a".into()],&[row.clone()],root,at)?;
            for bytes in [0,100,90,100] {
                writeln!(log,"{}",json!({"time":"2026-12-10T00:01:00Z","stats":{"bytes":bytes}}))?;
            }
            for phase in ["running","complete","complete"] {
                row["phase"]=json!(phase);
                let out=ledger.summary(&["a".into()],&[row.clone()],root,at)?;
                let usage=&out["remotes"][0]["usage"]["download"];
                assert_eq!(usage["bytes"],160);
                assert_eq!(usage["today"],100);
            }
        }
        Ok(())
    }

    #[test]
    fn recovered_writer_keeps_tail_without_double_billing() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let root=temp.path();
        std::fs::create_dir(root.join("tail"))?;
        let now=chrono::DateTime::parse_from_rfc3339("2026-12-10T12:00:00Z")?.timestamp() as f64;
        let row=json!({"id":"tail","phase":"error","created":now-60.0,"cloud_month":"2026-12","lifetime_version":1,
            "failure":{"code":"interrupted"},"destination":{"source":"remote/a"}});
        let sample=|count|->Result<()> {
            let mut log=std::fs::OpenOptions::new().append(true).create(true).open(root.join("tail/transfer.log"))?;
            writeln!(log,"{}",json!({"time":"2026-12-10T12:00:00Z","stats":{"bytes":count}}))?;Ok(())
        };
        let mut ledger=Ledger::new(root);
        sample(10)?;
        assert_eq!(ledger.summary(&["a".into()],&[row.clone()],root,now)?["remotes"][0]["usage"]["upload"]["bytes"],10);
        sample(35)?;
        let mut active=row.clone();active["phase"]=json!("running");
        let current=ledger.summary(&["a".into()],&[active],root,now)?;
        assert_eq!(current["remotes"][0]["usage"]["upload"]["bytes"],35);
        assert_eq!(current["remotes"][0]["usage"]["upload"]["uncertain"],1);
        sample(55)?;
        for _ in 0..2 {
            assert_eq!(ledger.summary(&["a".into()],&[row.clone()],root,now)?["remotes"][0]["usage"]["upload"]["bytes"],55);
        }
        assert_eq!(Ledger::new(root).summary(&["a".into()],&[],root,now)?["remotes"][0]["usage"]["upload"]["bytes"],55);
        Ok(())
    }

    #[test]
    fn timed_uncertainty_preserves_legacy_empty_and_cross_period_receipts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = Ledger::new(tmp.path()).open()?;
        let buckets: [&[i64]; 4] = [&[], &[9], &[10, 11], &[8, 10, 20]];
        for remote in ["a", "b"] {
            for dir in DIRECTIONS {
                for n in 0..64 {
                    let timed = n & 1;
                    let uncertain = (n >> 1) & 1;
                    let bytes = if n & 4 == 0 { 0 } else { 7 };
                    let month = if n & 8 == 0 { "2026-11" } else { "2026-12" };
                    let job = n.to_string(); // deliberately shared across remotes and directions
                    db.execute("INSERT INTO traffic VALUES(?,?,?,?,?,?,?)",
                        params![job, remote, dir, month, bytes, uncertain, timed])?;
                    for &minute in buckets[n as usize / 16] {
                        db.execute("INSERT INTO traffic_minutes VALUES(?,?,?,?,?)",
                            params![job, remote, dir, minute, 3])?;
                    }
                }
            }
        }
        for remote in ["a", "b", "absent"] {
            for dir in DIRECTIONS {
                for (first,last) in [(0,8),(9,9),(9,11),(10,10),(10,20),(21,30),(20,10)] {
                    for period in ["2026-11", "2026-12"] {
                        let before: u64 = db.query_row("SELECT COALESCE(SUM(t.uncertain),0) FROM traffic t
                            WHERE t.remote=? AND t.direction=? AND t.timed=1 AND
                            (EXISTS(SELECT 1 FROM traffic_minutes b WHERE b.job=t.job AND b.remote=t.remote
                                AND b.direction=t.direction AND b.minute BETWEEN ? AND ?)
                            OR(t.bytes=0 AND t.month=? AND NOT EXISTS(SELECT 1 FROM traffic_minutes b
                                WHERE b.job=t.job AND b.remote=t.remote AND b.direction=t.direction)))",
                            params![remote,dir,first,last,period], |r| r.get(0))?;
                        assert_eq!(timed_uncertain(&db,remote,dir,first,last,period)?, before,
                            "{remote}/{dir} {first}..{last} {period}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn save_and_summary_reuse_the_initialized_database() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut ledger = Ledger::new(tmp.path());
        assert!(!ledger.path.exists());
        ledger.save("fixture", &default_policy())?;
        ledger
            .db
            .as_ref()
            .unwrap()
            .execute_batch("CREATE TEMP TABLE connection_marker(n); DROP INDEX traffic_period;")?;
        let mut policy = default_policy();
        policy["upload_limit"] = json!(100);
        ledger.save("fixture", &policy)?;
        let result = ledger.summary(&["fixture".into()], &[], tmp.path(), 0.0)?;
        assert_eq!(result["remotes"][0]["policy"], policy);
        let db = ledger.db.as_ref().unwrap();
        // The temp table identifies this connection; schema initialization would recreate the index.
        db.query_row("SELECT COUNT(*) FROM connection_marker", [], |_| Ok(()))?;
        assert!(!db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='traffic_period')",
            [],
            |row| row.get::<_, bool>(0)
        )?);
        Ok(())
    }

    #[test]
    fn write_after_readonly_handle_can_reopen() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut ledger = Ledger::new(tmp.path());
        ledger.save("fixture", &default_policy())?;
        ledger.db = Some(Connection::open_with_flags(
            &ledger.path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?);
        assert!(ledger.save("fixture", &default_policy()).is_err());
        assert!(ledger.db.is_none());
        ledger.save("fixture", &default_policy())
    }

    #[test]
    fn restoring_schema_in_place_can_reinitialize() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut ledger = Ledger::new(tmp.path());
        ledger.save("fixture", &default_policy())?;
        Connection::open(&ledger.path)?.execute_batch("DROP TABLE policy")?;
        assert!(ledger.save("fixture", &default_policy()).is_err());
        ledger.save("fixture", &default_policy())
    }

    #[test]
    fn initialization_failure_is_retried() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path().join("new");
        let mut ledger = Ledger::new(&state);
        assert!(ledger.save("fixture", &default_policy()).is_err());
        std::fs::create_dir(&state)?;
        ledger.save("fixture", &default_policy())
    }

    #[cfg(unix)]
    #[test]
    fn reading_after_unlink_or_replacement_reopens_the_database() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let mut ledger = Ledger::new(tmp.path());
        let mut policy = default_policy();
        policy["upload_limit"] = json!(80);
        ledger.save("fixture", &policy)?;
        std::fs::remove_file(&ledger.path)?;
        let names = ["fixture".into()];
        let summary = ledger.summary(&names, &[], tmp.path(), 0.0)?;
        assert_eq!(summary["remotes"][0]["policy"], default_policy());
        assert!(ledger.path.is_file());

        let replacement = tmp.path().join("replacement");
        std::fs::create_dir(&replacement)?;
        Ledger::new(&replacement).save("fixture", &policy)?;
        std::fs::rename(replacement.join("cloud-traffic.sqlite"), &ledger.path)?;
        let summary = ledger.summary(&names, &[], tmp.path(), 0.0)?;
        assert_eq!(summary["remotes"][0]["policy"], policy);
        Ok(())
    }

    #[test]
    fn old_records_and_new_logs_survive_restart_and_policy_reset() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let state = tmp.path();
        let folder = state.join("jobs");
        let job_folder = folder.join("transfer-fixture");
        std::fs::create_dir_all(&job_folder)?;
        let ts = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().timestamp() as f64;
        let now = ts("2025-12-01T00:32:00Z");
        let mut job = json!({"id":"transfer-fixture","created":now-180.0,"phase":"running",
            "cloud_month":"2025-12","source":{"source":"local"},"destination":{"source":"remote/fixture"}});
        let mut policy = default_policy();
        policy["zone"] = json!("UTC+08:00");
        policy["reset"] = json!("08:30");
        policy["upload_limit"] = json!(130);
        policy["upload_day_limit"] = json!(100);
        policy["upload_rate"] = json!(8);
        let db = Connection::open(state.join("cloud-traffic.sqlite"))?;
        db.execute_batch("CREATE TABLE traffic(job TEXT NOT NULL,remote TEXT NOT NULL,direction TEXT NOT NULL,
            month TEXT NOT NULL,bytes INTEGER NOT NULL,uncertain INTEGER NOT NULL,PRIMARY KEY(job,remote,direction));
            INSERT INTO traffic VALUES('legacy','fixture','upload','2025-12',5,0);")?;
        drop(db);
        let names = ["fixture".to_owned()];
        let mut ledger = Ledger::new(state);
        ledger.save("fixture", &policy)?;
        let mut log = File::create(job_folder.join("transfer.log"))?;
        writeln!(
            log,
            "{}",
            json!({"time":"2025-12-01T00:29:00Z","stats":{"bytes":30}})
        )?;
        let live = ledger.summary(&names, std::slice::from_ref(&job), &folder, now)?;
        assert_eq!(live["remotes"][0]["usage"]["upload"]["active"], 30);
        writeln!(
            log,
            "{}",
            json!({"time":"2025-12-01T00:31:00Z","stats":{"bytes":90,"serverSideCopyBytes":10,"speed":9}})
        )?;
        let live = ledger.summary(&names, std::slice::from_ref(&job), &folder, now)?;
        let upload = &live["remotes"][0]["usage"]["upload"];
        assert_eq!(upload["active"], 80);
        assert_eq!(upload["bytes"], 55);
        assert_eq!(upload["today"], 50);
        assert_eq!(upload["speed"], 9);
        job["phase"] = json!("complete");
        job["cloud_bytes"] = json!(80);
        ledger.retain(&[job], &folder, now)?;
        drop((ledger, log));
        std::fs::remove_dir_all(&folder)?;
        let mut ledger = Ledger::new(state);
        let saved = ledger.summary(&names, &[], &folder, now)?;
        let row = &saved["remotes"][0];
        assert_eq!(row["legacy_unallocated"], 5);
        assert_eq!(row["history"][5]["upload"], 30);
        assert_eq!(row["history"][6]["upload"], 50);
        assert_eq!(row["usage"]["upload"]["running"], false);
        assert_eq!(row["usage"]["upload"]["day_remaining"], 50);
        assert_eq!(row["usage"]["upload"]["remaining"], 75);
        let flags = ledger.flags(
            &[("fixture", "upload")],
            &[],
            &folder,
            now,
            Some(50),
            "Sync",
            None,
        )?;
        assert_eq!(
            flags,
            [
                "--max-transfer",
                "50B",
                "--cutoff-mode",
                "HARD",
                "--disable",
                "Sync,Copy,Move",
                "--bwlimit",
                "8B"
            ]
        );
        assert!(ledger
            .flags(&[("fixture", "upload")], &[], &folder, now, Some(51), "", None)
            .is_err());
        Ok(())
    }
}
