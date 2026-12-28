//! Durable phone notifications written in the same transaction as session
//! state. Delivery attempts are recorded per phone; the node sends them without
//! holding the session lock.
use super::*;

const NOTICE_TTL_MS: u64 = 24 * 60 * 60 * 1000;
const APPROVAL_DELAY_MS: u64 = 60 * 1000;
const SUMMARY_CHARS: usize = 120;
const MESSAGE_SUMMARY_CHARS: usize = 300;
const TITLE_CHARS: usize = 120;
const MAX_ATTEMPTS: i64 = 30;

pub(super) fn now_ms() -> u64 {
    std::time::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as u64
}

fn ms(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn one_line(value: &str, limit: usize) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut out = String::new();
    for word in cleaned.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(word.chars());
    }
    out.chars().take(limit).collect()
}

fn notice_id(session: &str, turn: u64, kind: &str, ticket: &str) -> String {
    fn fnv(bytes: &[u8], seed: u64) -> u64 {
        let mut hash = seed;
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash
    }
    let key = format!("weviar.notice.v1\0{session}\0{turn}\0{kind}\0{ticket}");
    let first = fnv(key.as_bytes(), 0xcbf29ce484222325);
    let second = fnv(key.as_bytes(), 0x84222325cbf29ce4);
    format!("{first:016x}{second:016x}")
}

pub(super) fn init(tx: &Connection) -> Result<()> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS notices(
            id TEXT PRIMARY KEY,
            session TEXT NOT NULL,
            turn INTEGER NOT NULL,
            kind TEXT NOT NULL,
            ticket TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL,
            summary TEXT NOT NULL,
            created_ms INTEGER NOT NULL,
            due_ms INTEGER NOT NULL,
            expires_ms INTEGER NOT NULL,
            state TEXT NOT NULL DEFAULT 'active'
        );
        CREATE INDEX IF NOT EXISTS notices_session ON notices(session);
        CREATE INDEX IF NOT EXISTS notices_due ON notices(state,due_ms,expires_ms);
        CREATE TABLE IF NOT EXISTS notice_deliveries(
            notice_id TEXT NOT NULL,
            phone TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            attempts INTEGER NOT NULL DEFAULT 0,
            last_attempt_ms INTEGER NOT NULL DEFAULT 0,
            reason TEXT,
            last_error TEXT,
            withdrawn INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY(notice_id,phone)
        );
        CREATE INDEX IF NOT EXISTS notice_deliveries_phone ON notice_deliveries(phone);
        CREATE TABLE IF NOT EXISTS phone_notice_state(
            phone TEXT PRIMARY KEY,
            reason TEXT,
            updated_ms INTEGER NOT NULL
        );",
    )?;
    tx.execute_batch(
        "UPDATE notice_deliveries SET status='failed', withdrawn=1, attempts=0, last_attempt_ms=0
         WHERE status='sending' AND notice_id IN (SELECT id FROM notices WHERE state='withdrawn');
         UPDATE notice_deliveries SET status='pending' WHERE status='sending';"
    )?;
    Ok(())
}

pub(super) fn turn_source(s: &Value) -> &str {
    s["turn_source"].as_str().unwrap_or("desktop")
}

pub(super) fn enabled(config: &Value) -> bool {
    config["phone_notify"] == true
}

fn parse_phones(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(list) = value.as_array() {
        for key in list {
            if let Some(key) = key.as_str().filter(|key| !key.is_empty()) {
                if !out.iter().any(|existing| existing == key) {
                    out.push(key.to_owned());
                }
            }
        }
    }
    out
}

fn recipients_of(config: &Value) -> Vec<String> {
    parse_phones(&config["phones"])
}

pub(super) fn recipients(config: &Value) -> Vec<String> {
    recipients_of(&config)
}

// Remember the recipients on the session so recovery after an abrupt exit can
// still notify the phones that were authorized when the turn was running.
pub(super) fn remember(s: &mut Value, config: &Value) {
    if !enabled(config) {
        return;
    }
    let list = recipients(config);
    if !list.is_empty() {
        s["notice_phones"] = json!(list);
    }
}

fn configured_recipients(s: &mut Value, config: &Value) -> Vec<String> {
    if !enabled(config) {
        return Vec::new();
    }
    let list = recipients(config);
    if !list.is_empty() {
        s["notice_phones"] = json!(list);
    }
    list
}

fn enqueue(
    s: &mut Value,
    kind: &str,
    ticket: &str,
    summary: &str,
    due_ms: u64,
    now_ms: u64,
    phones: &[String],
) {
    let session = text(&s["id"]).to_owned();
    if session.is_empty() || phones.is_empty() {
        return;
    }
    let limit = if kind == "message" {
        MESSAGE_SUMMARY_CHARS
    } else {
        SUMMARY_CHARS
    };
    let summary = one_line(summary, limit);
    if summary.is_empty() {
        return;
    }
    let title = {
        let line = one_line(text(&s["title"]), TITLE_CHARS);
        if line.is_empty() { "未命名会话".into() } else { line }
    };
    let turn = count(s, "turn");
    // The persisted sequence distinguishes repeated pauses or messages in one
    // turn, while approvals still use their ticket so the same approval is one
    // notice.
    let seq = count(s, "notice_seq") + 1;
    s["notice_seq"] = json!(seq);
    let key = if kind == "approval" {
        ticket.to_owned()
    } else {
        format!("#{seq}")
    };
    let notice = json!({
        "id": notice_id(&session, turn, kind, &key),
        "session": session,
        "turn": turn,
        "kind": kind,
        "ticket": ticket,
        "title": title,
        "summary": summary,
        "created_ms": now_ms,
        "due_ms": due_ms,
        "expires_ms": now_ms.saturating_add(NOTICE_TTL_MS),
        "phones": phones,
    });
    s["notice_phones"] = json!(phones);
    if !s["_notices"].is_array() {
        s["_notices"] = json!([]);
    }
    let rows = s["_notices"].as_array_mut().unwrap();
    if !rows.iter().any(|row| row["id"] == notice["id"]) {
        rows.push(notice);
    }
}

pub(super) fn approval(s: &mut Value, description: &str, config: &Value, now_ms: u64) {
    let phones = configured_recipients(s, config);
    if phones.is_empty() {
        return;
    }
    let ticket = text(&s["approval"]["ticket"]).to_owned();
    if ticket.is_empty() {
        return;
    }
    let due_ms = if turn_source(s) == "phone" {
        now_ms
    } else {
        now_ms.saturating_add(APPROVAL_DELAY_MS)
    };
    enqueue(
        s,
        "approval",
        &ticket,
        &format!("等待确认：{description}"),
        due_ms,
        now_ms,
        &phones,
    );
}

pub(super) fn completed(s: &mut Value, content: &str, config: &Value, now_ms: u64) {
    let phones = configured_recipients(s, config);
    if phones.is_empty() {
        return;
    }
    if count(s, "notify_count") > 0 {
        return;
    }
    match turn_source(s) {
        "phone" => {}
        "wake" => {
            let waiting = s["waits"].as_array().is_some_and(|waits| !waits.is_empty());
            if waiting {
                return;
            }
        }
        _ => return,
    }
    let summary = one_line(content, SUMMARY_CHARS);
    let summary = if summary.is_empty() {
        "本轮已完成".to_owned()
    } else {
        summary
    };
    enqueue(s, "completed", "", &summary, now_ms, now_ms, &phones);
}

pub(super) fn paused(s: &mut Value, error: &str, config: &Value, now_ms: u64) {
    let phones = configured_recipients(s, config);
    if phones.is_empty() {
        return;
    }
    if !matches!(turn_source(s), "phone" | "wake") {
        return;
    }
    let reason = one_line(error, SUMMARY_CHARS);
    let summary = if reason.is_empty() {
        "已暂停，请在电脑上查看".to_owned()
    } else {
        format!("已暂停：{reason}")
    };
    enqueue(s, "paused", "", &summary, now_ms, now_ms, &phones);
}

pub(super) fn wait_stopped(s: &mut Value, reason: &str, config: &Value, now_ms: u64) {
    let phones = configured_recipients(s, config);
    if phones.is_empty() {
        return;
    }
    let reason = one_line(reason, SUMMARY_CHARS);
    let summary = if reason.is_empty() {
        "等待已停止".to_owned()
    } else {
        format!("等待已停止：{reason}")
    };
    enqueue(s, "paused", "", &summary, now_ms, now_ms, &phones);
}

pub(super) fn message(s: &mut Value, content: &str, config: &Value, now_ms: u64) {
    let phones = configured_recipients(s, config);
    if phones.is_empty() {
        return;
    }
    enqueue(s, "message", "", content, now_ms, now_ms, &phones);
}

// Recovery reopening a database has no live config; use the recipient list last
// saved with the session.
pub(super) fn recovery(s: &mut Value, error: &str, now_ms: u64) {
    if !matches!(turn_source(s), "phone" | "wake") {
        return;
    }
    let phones = parse_phones(&s["notice_phones"]);
    if phones.is_empty() {
        return;
    }
    let reason = one_line(error, SUMMARY_CHARS);
    let summary = if reason.is_empty() {
        "已暂停，请在电脑上查看".to_owned()
    } else {
        format!("已暂停：{reason}")
    };
    enqueue(s, "paused", "", &summary, now_ms, now_ms, &phones);
}

fn take(s: &mut Value) -> Vec<Value> {
    match s.as_object_mut().and_then(|object| object.remove("_notices")) {
        Some(Value::Array(rows)) => rows,
        _ => Vec::new(),
    }
}

pub(super) fn drain(s: &mut Value) -> Vec<Value> {
    take(s)
}

pub(super) fn insert(db: &Connection, notice: &Value) -> Result<()> {
    let changed = db
        .prepare_cached(
            "INSERT OR IGNORE INTO notices(id,session,turn,kind,ticket,title,summary,created_ms,due_ms,expires_ms,state)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,'active')",
        )?
        .execute(params![
            text(&notice["id"]),
            text(&notice["session"]),
            ms(count(notice, "turn")),
            text(&notice["kind"]),
            text(&notice["ticket"]),
            text(&notice["title"]),
            text(&notice["summary"]),
            ms(count(notice, "created_ms")),
            ms(count(notice, "due_ms")),
            ms(count(notice, "expires_ms")),
        ])?;
    if changed == 0 {
        return Ok(());
    }
    if let Some(phones) = notice["phones"].as_array() {
        for phone in phones {
            let Some(phone) = phone.as_str().filter(|phone| !phone.is_empty()) else {
                continue;
            };
            db.prepare_cached(
                "INSERT OR IGNORE INTO notice_deliveries(notice_id,phone,status,attempts,last_attempt_ms,withdrawn)
                 VALUES(?1,?2,'pending',0,0,0)",
            )?
            .execute(params![text(&notice["id"]), phone])?;
        }
    }
    Ok(())
}

fn delete_notice(db: &Connection, id: &str) -> Result<()> {
    db.execute("DELETE FROM notice_deliveries WHERE notice_id=?1", [id])?;
    db.execute("DELETE FROM notices WHERE id=?1", [id])?;
    Ok(())
}

fn cleanup_withdrawn_notice(db: &Connection, id: &str) -> Result<()> {
    let keep: i64 = db.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM notice_deliveries
         WHERE notice_id=?1 AND (withdrawn=1 OR status IN ('pending','sending')))",
    )?
    .query_row([id], |row| row.get(0))?;
    if keep != 0 {
        return Ok(());
    }
    let state: Option<String> = db
        .prepare_cached("SELECT state FROM notices WHERE id=?1")?
        .query_row([id], |row| row.get(0))
        .optional()?;
    if state.as_deref() == Some("withdrawn") {
        delete_notice(db, id)?;
    }
    Ok(())
}

fn withdraw_notice(db: &Connection, id: &str) -> Result<()> {
    db.execute(
        "UPDATE notices SET state='withdrawn' WHERE id=?1 AND state='active'",
        [id],
    )?;
    db.execute(
        "DELETE FROM notice_deliveries WHERE notice_id=?1 AND status='pending' AND attempts=0",
        [id],
    )?;
    db.execute(
        "UPDATE notice_deliveries SET withdrawn=2
         WHERE notice_id=?1 AND withdrawn=0 AND status='shown_false'",
        [id],
    )?;
    db.execute(
        "UPDATE notice_deliveries SET withdrawn=1, attempts=0, last_attempt_ms=0,
            status=CASE WHEN status='pending' THEN 'failed' ELSE status END
         WHERE notice_id=?1 AND withdrawn=0 AND
           (status='delivered' OR (status IN ('pending','failed') AND attempts>0))",
        [id],
    )?;
    cleanup_withdrawn_notice(db, id)
}

fn approval_active(db: &Connection, session: &str, ticket: &str) -> Result<bool> {
    let row: Option<(Option<String>, Option<String>)> = db
        .prepare_cached(
            "SELECT json_extract(body,'$.state'), json_extract(body,'$.approval.ticket')
             FROM sessions WHERE id=?1",
        )?
        .query_row([session], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    Ok(matches!(
        row,
        Some((Some(state), Some(current))) if state == "WaitingUser" && current == ticket
    ))
}

fn cleanup_expired(db: &Connection, now_ms: u64) -> Result<()> {
    let now = ms(now_ms);
    db.execute(
        "DELETE FROM notice_deliveries
         WHERE notice_id IN (SELECT id FROM notices WHERE expires_ms<=?1)",
        [now],
    )?;
    db.execute("DELETE FROM notices WHERE expires_ms<=?1", [now])?;
    db.execute(
        "DELETE FROM notice_deliveries
         WHERE notice_id IN (SELECT id FROM notices WHERE session NOT IN (SELECT id FROM sessions))",
        [],
    )?;
    db.execute(
        "DELETE FROM notices WHERE session NOT IN (SELECT id FROM sessions)",
        [],
    )?;
    Ok(())
}

pub(super) fn reconcile(db: &Connection, s: &Value) -> Result<()> {
    let session = text(&s["id"]);
    if session.is_empty() {
        return Ok(());
    }
    let current = (s["state"] == "WaitingUser")
        .then(|| s["approval"]["ticket"].as_str())
        .flatten();
    let active: Vec<(String, String)> = db
        .prepare_cached(
            "SELECT id,ticket FROM notices
             WHERE session=?1 AND kind='approval' AND state='active'",
        )?
        .query_map([session], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, ticket) in active {
        if current != Some(ticket.as_str()) {
            withdraw_notice(db, &id)?;
        }
    }
    Ok(())
}

struct ActiveNotice {
    id: String,
    session: String,
    kind: String,
    ticket: String,
    title: String,
    summary: String,
    due_ms: u64,
}

fn cleanup_delivery(db: &Connection, notice_id: &str) -> Result<()> {
    let info: Option<(String, String)> = db
        .prepare_cached("SELECT kind,state FROM notices WHERE id=?1")?
        .query_row([notice_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    let Some((kind, state)) = info else {
        return Ok(());
    };
    if state == "withdrawn" {
        cleanup_withdrawn_notice(db, notice_id)?;
    } else if kind != "approval" {
        let active: i64 = db
            .prepare_cached(
                "SELECT count(*) FROM notice_deliveries
                 WHERE notice_id=?1 AND status IN ('pending','sending')",
            )?
            .query_row([notice_id], |row| row.get(0))?;
        if active == 0 {
            delete_notice(db, notice_id)?;
        }
    }
    Ok(())
}

impl Inner {
    pub(super) fn save_notices(&self, s: &mut Value) -> Result<()> {
        let notices = take(s);
        if notices.is_empty() {
            return self.save(s);
        }
        let tx = self.db.unchecked_transaction()?;
        let result = (|| -> Result<()> {
            Inner::persist(&tx, s)?;
            for notice in &notices {
                insert(&tx, notice)?;
            }
            reconcile(&tx, s)?;
            tx.commit()?;
            Ok(())
        })();
        if let Err(error) = result {
            s["_notices"] = Value::Array(notices);
            return Err(error);
        }
        Ok(())
    }
}

impl Runtime {
    /// Cheap check before reading the roster, settings or device catalog.
    /// Expired records are cleaned in the same transaction; when nothing else
    /// is due the node skips those reads entirely.
    pub fn notices_pending(&self, now_ms: u64) -> Result<bool> {
        let g = self.lock()?;
        let tx = g.db.unchecked_transaction()?;
        cleanup_expired(&tx, now_ms)?;
        let now = ms(now_ms);
        let work: i64 = tx
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM notices WHERE state='withdrawn')
                 OR EXISTS(SELECT 1 FROM notice_deliveries
                     WHERE (status='pending' AND attempts>=?2) OR withdrawn=1)
                 OR EXISTS(SELECT 1 FROM notices n
                     WHERE n.state='active' AND n.due_ms<=?1 AND n.expires_ms>?1
                     AND EXISTS(SELECT 1 FROM notice_deliveries d
                         WHERE d.notice_id=n.id AND d.status='pending' AND d.attempts<?2))",
            )?
            .query_row(params![now, MAX_ATTEMPTS], |row| row.get(0))?;
        tx.commit()?;
        Ok(work != 0)
    }

    /// `recipients` are the currently authorized phones still in the roster.
    /// `available` are only the phones that can receive right now, with their
    /// newest successful connection time; temporarily unavailable recipients
    /// keep their pending deliveries until the 24 hour expiry.
    pub fn notices_plan(
        &self,
        now_ms: u64,
        recipients: &[String],
        available: &[(String, u64)],
    ) -> Result<Value> {
        let g = self.lock()?;
        let tx = g.db.unchecked_transaction()?;
        cleanup_expired(&tx, now_ms)?;
        let now = ms(now_ms);
        let known_phones: Vec<String> = tx
            .prepare("SELECT DISTINCT phone FROM notice_deliveries")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for phone in known_phones {
            if !recipients.iter().any(|key| key == &phone) {
                tx.execute("DELETE FROM notice_deliveries WHERE phone=?1", [&phone])?;
            }
        }
        tx.execute(
            "UPDATE notice_deliveries SET status='failed'
             WHERE status='pending' AND attempts>=?1",
            [MAX_ATTEMPTS],
        )?;
        let active = {
            let mut stmt = tx.prepare(
                "SELECT id,session,kind,ticket,title,summary,due_ms FROM notices
                 WHERE state='active' AND expires_ms>?1
                 ORDER BY created_ms,id",
            )?;
            let rows = stmt
                .query_map([now], |row| {
                    Ok(ActiveNotice {
                        id: row.get(0)?,
                        session: row.get(1)?,
                        kind: row.get(2)?,
                        ticket: row.get(3)?,
                        title: row.get(4)?,
                        summary: row.get(5)?,
                        due_ms: row.get::<_, i64>(6)?.max(0) as u64,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        let mut sends = Vec::new();
        for notice in active {
            if notice.kind == "approval"
                && !approval_active(&tx, &notice.session, &notice.ticket)?
            {
                withdraw_notice(&tx, &notice.id)?;
                continue;
            }
            let active_count: i64 = tx
                .prepare_cached(
                    "SELECT count(*) FROM notice_deliveries
                     WHERE notice_id=?1 AND status IN ('pending','sending')",
                )?
                .query_row([&notice.id], |row| row.get(0))?;
            let total: i64 = tx
                .prepare_cached("SELECT count(*) FROM notice_deliveries WHERE notice_id=?1")?
                .query_row([&notice.id], |row| row.get(0))?;
            if total == 0 || (notice.kind != "approval" && active_count == 0) {
                delete_notice(&tx, &notice.id)?;
                continue;
            }
            if notice.due_ms > now_ms {
                continue;
            }
            let pending = {
                let mut stmt = tx.prepare(
                    "SELECT phone,attempts,last_attempt_ms FROM notice_deliveries
                     WHERE notice_id=?1 AND status='pending' AND attempts<?2 ORDER BY phone",
                )?;
                let rows = stmt
                    .query_map(params![notice.id, MAX_ATTEMPTS], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                rows
            };
            for (phone, attempts, last_attempt_ms) in pending {
                let Some((_, success_ms)) = available.iter().find(|(key, _)| key == &phone) else {
                    continue;
                };
                if attempts == 0 || *success_ms > last_attempt_ms.max(0) as u64 {
                    sends.push(json!({
                        "notice_id": notice.id,
                        "phone": phone,
                        "kind": notice.kind,
                        "session": notice.session,
                        "title": notice.title,
                        "summary": notice.summary,
                    }));
                }
            }
        }
        let withdrawn: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM notices WHERE state='withdrawn'
                 AND NOT EXISTS (SELECT 1 FROM notice_deliveries
                     WHERE notice_id=notices.id AND (withdrawn=1 OR status='sending'))",
            )?;
            let rows = stmt
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows
        };
        for id in withdrawn {
            tx.execute(
                "DELETE FROM notice_deliveries WHERE notice_id=?1 AND status='pending'",
                [&id],
            )?;
            cleanup_withdrawn_notice(&tx, &id)?;
        }
        let withdraws = {
            let mut stmt = tx.prepare(
                "SELECT d.notice_id,d.phone,d.attempts,d.last_attempt_ms FROM notice_deliveries d
                 JOIN notices n ON n.id=d.notice_id
                 WHERE n.state='withdrawn' AND d.withdrawn=1
                 ORDER BY n.created_ms,d.phone",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?, row.get::<_, i64>(3)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .filter(|(_, phone, attempts, last)| available.iter().any(|(key, success)|
                    key == phone && (*attempts == 0 || *success > (*last).max(0) as u64)))
                .map(|(notice_id, phone, _, _)| json!({"notice_id":notice_id, "phone":phone}))
                .collect::<Vec<_>>()
        };
        tx.commit()?;
        Ok(json!({"send":sends, "withdraw":withdraws}))
    }

    /// Re-check that the notice and its approval ticket are still valid, then
    /// record the delivery attempt before the network call.
    pub fn notice_claim(&self, notice_id: &str, phone: &str, now_ms: u64) -> Result<Option<Value>> {
        let g = self.lock()?;
        let tx = g.db.unchecked_transaction()?;
        let row: Option<(String, String, String, String, String, String, u64, u64)> = tx
            .prepare_cached(
                "SELECT session,kind,ticket,title,summary,state,due_ms,expires_ms
                 FROM notices WHERE id=?1",
            )?
            .query_row([notice_id], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                ))
            })
            .optional()?;
        let Some((session, kind, ticket, title, summary, state, due_ms, expires_ms)) = row else {
            return Ok(None);
        };
        if state != "active" || now_ms < due_ms || now_ms >= expires_ms {
            tx.commit()?;
            return Ok(None);
        }
        if kind == "approval" && !approval_active(&tx, &session, &ticket)? {
            withdraw_notice(&tx, notice_id)?;
            tx.commit()?;
            return Ok(None);
        }
        let changed = tx
            .prepare_cached(
                "UPDATE notice_deliveries
                 SET status='sending', attempts=attempts+1, last_attempt_ms=?1
                 WHERE notice_id=?2 AND phone=?3 AND status='pending' AND attempts<?4",
            )?
            .execute(params![ms(now_ms), notice_id, phone, MAX_ATTEMPTS])?;
        if changed == 0 {
            tx.commit()?;
            return Ok(None);
        }
        tx.commit()?;
        Ok(Some(json!({
            "notice_id": notice_id,
            "kind": kind,
            "session": session,
            "title": title,
            "summary": summary,
        })))
    }

    pub fn notice_finish(
        &self,
        notice_id: &str,
        phone: &str,
        shown: Option<bool>,
        reason: Option<&str>,
        now_ms: u64,
    ) -> Result<()> {
        let g = self.lock()?;
        let tx = g.db.unchecked_transaction()?;
        let info: Option<(String, String)> = tx
            .prepare_cached("SELECT kind,state FROM notices WHERE id=?1")?
            .query_row([notice_id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?;
        let Some((_kind, state)) = info else {
            return Ok(());
        };
        let withdrawn = state == "withdrawn";
        let clean_reason = reason.map(|value| one_line(value, 120));
        match shown {
            Some(true) => {
                tx.execute(
                    "UPDATE notice_deliveries
                     SET status='delivered', reason=NULL, last_error=NULL,
                         withdrawn=CASE WHEN ?3=1 THEN 1 ELSE withdrawn END,
                         attempts=CASE WHEN ?3=1 THEN 0 ELSE attempts END
                     WHERE notice_id=?1 AND phone=?2 AND status='sending'",
                    params![notice_id, phone, i64::from(withdrawn)],
                )?;
                tx.execute(
                    "INSERT INTO phone_notice_state(phone,reason,updated_ms)
                     VALUES(?1,NULL,?2)
                     ON CONFLICT(phone) DO UPDATE SET reason=NULL,updated_ms=excluded.updated_ms",
                    params![phone, ms(now_ms)],
                )?;
            }
            Some(false) => {
                let detail = clean_reason
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "系统通知已关闭".into());
                tx.execute(
                    "UPDATE notice_deliveries
                     SET status='shown_false', reason=?3, last_error=NULL,
                         withdrawn=CASE WHEN ?4=1 THEN 2 ELSE withdrawn END
                     WHERE notice_id=?1 AND phone=?2 AND status='sending'",
                    params![notice_id, phone, detail, i64::from(withdrawn)],
                )?;
                tx.execute(
                    "INSERT INTO phone_notice_state(phone,reason,updated_ms)
                     VALUES(?1,?2,?3)
                     ON CONFLICT(phone) DO UPDATE SET reason=excluded.reason,updated_ms=excluded.updated_ms",
                    params![phone, detail, ms(now_ms)],
                )?;
            }
            None => {
                let error = clean_reason
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "通知发送失败".into());
                if withdrawn {
                    // Lost send replies do not establish that the phone never showed it.
                    tx.execute(
                        "UPDATE notice_deliveries SET status='failed', withdrawn=1, attempts=0, last_attempt_ms=0
                         WHERE notice_id=?1 AND phone=?2 AND status='sending'",
                        params![notice_id, phone],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE notice_deliveries
                         SET status=CASE WHEN attempts>=?4 THEN 'failed' ELSE 'pending' END,
                             last_error=?3
                         WHERE notice_id=?1 AND phone=?2 AND status='sending'",
                        params![notice_id, phone, error, MAX_ATTEMPTS],
                    )?;
                }
            }
        }
        cleanup_delivery(&tx, notice_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Record an explicit refusal from the phone as terminal, without retries.
    pub fn notice_reject(
        &self,
        notice_id: &str,
        phone: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        let g = self.lock()?;
        let tx = g.db.unchecked_transaction()?;
        let clean_reason = reason.map(|value| one_line(value, 120));
        let error = clean_reason
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "手机拒绝了通知".into());
        let state: Option<String> = tx
            .prepare_cached("SELECT state FROM notices WHERE id=?1")?
            .query_row([notice_id], |row| row.get(0))
            .optional()?;
        if state.as_deref() == Some("withdrawn") {
            tx.execute(
                "DELETE FROM notice_deliveries
                 WHERE notice_id=?1 AND phone=?2 AND status='sending'",
                params![notice_id, phone],
            )?;
        } else {
            tx.execute(
                "UPDATE notice_deliveries SET status='failed', last_error=?3
                 WHERE notice_id=?1 AND phone=?2 AND status='sending'",
                params![notice_id, phone, error],
            )?;
        }
        cleanup_delivery(&tx, notice_id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn notice_withdraw_retry(&self, notice_id: &str, phone: &str, now_ms: u64) -> Result<()> {
        let g = self.lock()?;
        let tx = g.db.unchecked_transaction()?;
        tx.execute(
            "UPDATE notice_deliveries SET attempts=attempts+1, last_attempt_ms=?3,
                withdrawn=CASE WHEN attempts+1>=?4 THEN 2 ELSE 1 END
             WHERE notice_id=?1 AND phone=?2 AND withdrawn=1",
            params![notice_id, phone, ms(now_ms), MAX_ATTEMPTS],
        )?;
        cleanup_withdrawn_notice(&tx, notice_id)?;
        tx.commit()?;
        Ok(())
    }

    pub fn notice_withdraw_finish(&self, notice_id: &str, phone: &str) -> Result<()> {
        let g = self.lock()?;
        let tx = g.db.unchecked_transaction()?;
        tx.execute(
            "UPDATE notice_deliveries SET withdrawn=2
             WHERE notice_id=?1 AND phone=?2 AND withdrawn=1",
            params![notice_id, phone],
        )?;
        cleanup_withdrawn_notice(&tx, notice_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Reasons reported by phones whose system notifications are disabled,
    /// keyed by the phone identity used in settings.
    pub fn phone_notice_reasons(&self, phones: &[String]) -> Result<Value> {
        let g = self.lock()?;
        let mut result = serde_json::Map::new();
        for phone in phones {
            let reason: Option<String> = g
                .db
                .prepare_cached("SELECT reason FROM phone_notice_state WHERE phone=?1")?
                .query_row([phone], |row| row.get(0))
                .optional()?
                .flatten();
            if let Some(reason) = reason.filter(|value| !value.is_empty()) {
                result.insert(phone.clone(), json!(reason));
            }
        }
        Ok(Value::Object(result))
    }
}
