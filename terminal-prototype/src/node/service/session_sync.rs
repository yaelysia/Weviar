//! Only displayable first pages enter this cache. A revision is never an access
//! token: the current account, enrolment and connection are checked on each hit.
use super::{capabilities, manage, mesh, operations, Node};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, Weak},
};
use weviar_core::{clock::unix_ms, identity::hash};

const DAY: u64 = 86_400_000;
const MAX_PAGE: usize = 1024 * 1024;
const SYNC: &str = "agent.session.sync.v1";

#[derive(Default)]
pub(super) struct Pages {
    db: Mutex<Option<Connection>>,
    // Only readers of the same page can block one another. A preview bypasses this gate.
    gates: Mutex<HashMap<String, Weak<Mutex<()>>>>,
    generation: std::sync::atomic::AtomicU64,
}

impl Pages {
    fn gate(&self, key: &str) -> Arc<Mutex<()>> {
        let mut map = self.gates.lock().unwrap();
        if let Some(g) = map.get(key).and_then(Weak::upgrade) {
            return g;
        }
        map.retain(|_, g| g.strong_count() > 0);
        let gate = Arc::new(Mutex::new(()));
        map.insert(key.to_string(), Arc::downgrade(&gate));
        gate
    }

    fn with_db<T>(&self, state: &Path, run: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut db = self.db.lock().unwrap();
        if db.is_none() {
            let dir = state.join("session-pages");
            crate::node::private_directory(&dir)?;
            let conn = Connection::open(dir.join("recent.sqlite3"))?;
            conn.execute_batch("PRAGMA secure_delete=ON;
                CREATE TABLE IF NOT EXISTS pages(key TEXT PRIMARY KEY, scope TEXT, checked INTEGER, data BLOB);
                CREATE TABLE IF NOT EXISTS disabled(id INTEGER PRIMARY KEY);")?;
            conn.execute(
                "DELETE FROM pages WHERE checked NOT BETWEEN ? AND ?",
                params![unix_ms().saturating_sub(DAY), unix_ms()],
            )?;
            *db = Some(conn);
        }
        run(db.as_ref().unwrap())
    }

    fn load(&self, state: &Path, key: &str) -> Option<Value> {
        self.with_db(state, |db| {
            let row = db
                .query_row(
                    "SELECT checked,data FROM pages WHERE key=? AND checked BETWEEN ? AND ?
                        AND NOT EXISTS(SELECT 1 FROM disabled)",
                    params![key, unix_ms().saturating_sub(DAY), unix_ms()],
                    |r| Ok((r.get::<_, u64>(0)?, r.get::<_, Vec<u8>>(1)?)),
                )
                .optional()?;
            let Some((at, bytes)) = row else {
                return Ok(None);
            };
            if bytes.len() > MAX_PAGE {
                return Ok(None);
            }
            let data: Value = serde_json::from_slice(&bytes)?;
            Ok(Some(json!({"at":at,"revision":hash(&bytes),"data":data})))
        })
        .ok()
        .flatten()
    }

    fn save(&self, state: &Path, key: &str, scope: &str, epoch: u64, data: &Value) -> Result<()> {
        let bytes = serde_json::to_vec(data)?;
        self.with_db(state,|db|{
            if self.generation.load(std::sync::atomic::Ordering::Acquire)!=epoch{return Ok(())}
            if bytes.len()>MAX_PAGE {
                db.execute("DELETE FROM pages WHERE key=?",[key])?;
                return Ok(())
            }
            db.execute("INSERT OR REPLACE INTO pages SELECT ?,?,?,? WHERE NOT EXISTS(SELECT 1 FROM disabled)",
                params![key,scope,unix_ms(),bytes])?;
            db.execute("DELETE FROM pages WHERE checked < ? OR key IN
                (SELECT key FROM (SELECT key,row_number() OVER w AS n,sum(length(data)) OVER w AS bytes
                FROM pages WINDOW w AS (ORDER BY checked DESC,rowid DESC)) WHERE n>160 OR bytes>16777216)",
                [unix_ms().saturating_sub(DAY)])?;
            Ok(())
        })
    }

    fn clear(&self, state: &Path, enabled: Option<bool>) -> Result<bool> {
        self.with_db(state, |db| {
            if let Some(on) = enabled {
                self.generation
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                if on {
                    db.execute("DELETE FROM disabled", [])?;
                } else {
                    db.execute("INSERT OR IGNORE INTO disabled VALUES(1)", [])?;
                }
                db.execute("DELETE FROM pages", [])?;
            }
            Ok(
                db.query_row("SELECT NOT EXISTS(SELECT 1 FROM disabled)", [], |r| {
                    r.get(0)
                })?,
            )
        })
    }
}

fn list_field(id: &str) -> Result<&'static str> {
    Ok(match id {
        "agent.codex.sessions" | "agent.claude.sessions" => "sessions",
        "agent.codex.history" => "turns",
        "agent.claude.projects" => "projects",
        "agent.claude.messages" => "messages",
        _ => bail!("此操作不支持会话快照。"),
    })
}

// An integer points at an unchanged row in the named base. The new order also
// represents deletions, including an empty page. Changed rows are ordinary JSON.
fn delta(
    field: &str,
    base: &Value,
    old: Option<&Value>,
    mut data: Value,
    at: u64,
) -> Result<Value> {
    let revision = hash(&serde_json::to_vec(&data)?);
    if base == &revision {
        return Ok(json!({"base":revision,"revision":revision,"at":at}));
    }
    if let Some(previous) = old.filter(|p| base.is_string() && p["revision"] == *base) {
        if let (Some(before), Some(now)) = (
            previous["data"][field].as_array(),
            data[field].as_array_mut(),
        ) {
            let positions: HashMap<_, _> = before
                .iter()
                .enumerate()
                .map(|(i, r)| (r.to_string(), i))
                .collect();
            for row in now {
                if let Some(index) = positions.get(&row.to_string()) {
                    *row = json!(index);
                }
            }
            return Ok(json!({"base":base,"revision":revision,"at":at,"field":field,"data":data}));
        }
    }
    Ok(json!({"revision":revision,"at":at,"data":data}))
}

fn expand(field: &str, old: Option<&Value>, mut reply: Value) -> Result<Value> {
    if reply["base"].is_string() {
        let prev = old
            .filter(|p| p["revision"] == reply["base"])
            .context("会话快照版本已变化")?;
        if reply["revision"] == reply["base"] {
            return Ok(prev["data"].clone());
        }
        ensure!(reply["field"] == field, "会话增量类型不一致");
        let before = prev["data"][field].as_array().context("缺少历史快照")?;
        for row in reply["data"][field]
            .as_array_mut()
            .context("缺少增量记录")?
        {
            if let Some(i) = row.as_u64() {
                *row = before.get(i as usize).context("增量记录越界")?.clone();
            }
        }
    }
    let data = reply["data"].take();
    ensure!(
        data.is_object() && reply["revision"] == hash(&serde_json::to_vec(&data)?),
        "会话增量与版本不一致"
    );
    Ok(data)
}
impl Node {
    pub(super) fn session_cache(&self, request: &Value) -> Result<Value> {
        let setting = request
            .get("enabled")
            .map(|v| v.as_bool().context("请选择是否保存会话快照"))
            .transpose()?;
        Ok(json!({"enabled":self.session_pages.clear(&self.state,setting)?}))
    }

    fn page_owner(&self, args: &Value, codex: bool) -> Result<(String, bool, bool, String)> {
        let target = args["device"].as_str().context("缺少目标设备")?;
        let here = operations::identity(self);
        let local = target == "local" || (!here.is_empty() && target == here);
        let me = mesh::current_profile(&self.state)?;
        let local_scope = me
            .as_ref()
            .map(|p| (&p.endpoint, &p.member, &p.incarnation));
        let (account, remote, scope) = if local {
            ensure!(args["connection"].is_null(), "本机不应携带远端连接");
            (
                self.owner.clone(),
                false,
                json!([here, codex.then(crate::agent::probe::history_scope)]),
            )
        } else {
            let (_, peer) = self
                .peers
                .selected_peer(target, Some(&args["connection"]))?;
            self.peers.verify_binding(target, &peer)?;
            let reported = peer["result"]
                .get("node")
                .filter(|v| v.is_object())
                .unwrap_or(&peer["last_node"]);
            let sync = reported["capabilities"]
                .as_array()
                .is_some_and(|caps| caps.iter().any(|v| v == SYNC));
            (
                peer["ssh_user"]
                    .as_str()
                    .context("设备执行账户无效")?
                    .to_owned(),
                sync,
                json!([
                    target,
                    peer["mesh_member"],
                    peer["mesh_incarnation"],
                    peer["mesh_key"],
                    codex.then(|| &reported["session_scope"])
                ]),
            )
        };
        ensure!(
            args["owner_account"].is_null() || args["owner_account"] == account,
            "执行账户已变化，请重新选择会话。"
        );
        let scope = hash(&serde_json::to_vec(&json!([
            mesh::domain(&self.state)?,
            local_scope,
            self.owner,
            account,
            scope
        ]))?);
        Ok((scope, local, remote, account))
    }

    pub(super) fn session_read(&self, v: &Value) -> Result<Value> {
        let id = v["id"].as_str().context("缺少会话操作")?;
        let field = list_field(id)?;
        let codex = id.starts_with("agent.codex.");
        let args = operations::resolve(self, &v["arguments"])?;
        if codex {
            capabilities::ai_find(id)
                .and_then(|op| op.validate(&args))
                .map_err(anyhow::Error::msg)?;
        } else {
            capabilities::panel_claude_action(id, &args).map_err(anyhow::Error::msg)?;
        }
        let (scope, local, remote, account) = self.page_owner(&args, codex)?;
        let mut query = (*args).clone();
        let fields = query.as_object_mut().context("会话参数无效")?;
        for name in ["device", "connection", "owner_account", "refresh"] {
            fields.remove(name);
        }
        if id == "agent.codex.sessions" && fields.get("query").and_then(Value::as_str) == Some("") {
            fields.remove("query");
        }
        let cacheable = args["query"].as_str().unwrap_or("").is_empty()
            && args["cursor"].is_null()
            && args["before"].is_null();
        let key = hash(&serde_json::to_vec(&json!([scope, id, query]))?);
        let pages = &self.session_pages;
        let epoch = pages.generation.load(std::sync::atomic::Ordering::Acquire);
        let load = || cacheable.then(|| pages.load(&self.state, &key)).flatten();
        if v["cached"] == true {
            let page = load();
            ensure!(
                self.page_owner(&args, codex)?.0 == scope,
                "设备身份已变化，请重新选择会话。"
            );
            return Ok(page.unwrap_or_else(|| json!({})));
        }
        let start = unix_ms();
        let gate = pages.gate(&key);
        let _guard = gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        ensure!(
            self.page_owner(&args, codex)?.0 == scope,
            "读取期间设备身份已变化。"
        );
        let old = load();
        let refresh = v["refresh"] == true || args["refresh"] == true;
        let base = &v["base"];
        if let Some(page) = old
            .as_ref()
            .filter(|p| !refresh && p["at"].as_u64().is_some_and(|at| at >= start))
        {
            return delta(
                field,
                base,
                old.as_ref(),
                page["data"].clone(),
                page["at"].as_u64().unwrap(),
            );
        }
        let mut data = if remote {
            let mut params = json!({"id":id,"arguments":query,"base":old.as_ref().map(|o|o["revision"].clone()),"refresh":refresh});
            if id == "agent.claude.sessions" {
                params["arguments"]["refresh"] = refresh.into();
            }
            let result = manage::invoke(
                self,
                args["device"].as_str().unwrap(),
                "session-read",
                &params,
                &args["connection"],
            )?;
            match expand(field, old.as_ref(), result) {
                Ok(data) => data,
                Err(_) if old.is_some() => {
                    // A mismatched base can only retry this read, never a write.
                    params["base"] = Value::Null;
                    let full = manage::invoke(
                        self,
                        args["device"].as_str().unwrap(),
                        "session-read",
                        &params,
                        &args["connection"],
                    )?;
                    expand(field, None, full)?
                }
                Err(error) => return Err(error),
            }
        } else if local && id == "agent.codex.sessions" && !refresh && cacheable {
            let mut params = query;
            params["index_only"] = true.into();
            let mut list = crate::agent::node_read(&params, false)?;
            list["owner_account"] = account.clone().into();
            list["device"] = operations::identity(self).into();
            list
        } else if local && id == "agent.codex.history" && cacheable {
            let mut history = (*args).clone();
            // Reuse a successful smaller native window instead of decoding the
            // same oversized tool output again on every follow-up poll.
            if let Some(previous) = old.as_ref().map(|p| &p["data"]) {
                let count = previous["turns"].as_array().map_or(0, Vec::len) as u64;
                if !previous["next_cursor"].is_null()
                    && count > 0
                    && count < args["limit"].as_u64().unwrap_or(6)
                {
                    history["window_hint"] =
                        json!({"limit":count,"updated_at":previous["thread"]["updated_at"]});
                }
            }
            operations::invoke(self, id, &history)?
        } else if codex {
            operations::invoke(self, id, &args)?
        } else {
            operations::panel_claude(self, id, &args)?
        };
        let expected_device = if local {
            operations::identity(self)
        } else {
            args["device"].as_str().unwrap().to_owned()
        };
        ensure!(
            data["device"] == expected_device
                && data["owner_account"] == account
                && data[field].is_array(),
            "会话归属或内容已变化"
        );
        ensure!(
            self.page_owner(&args, codex)?.0 == scope,
            "设备身份已变化，请重新选择会话。"
        );
        if field == "projects" || field == "sessions" {
            // Project configurations and raw SDK metadata never enter a display snapshot.
            for row in data[field].as_array_mut().unwrap() {
                if let Some(fields) = row.as_object_mut() {
                    fields.retain(|k, _| {
                        matches!(
                            k.as_str(),
                            "id" | "name"
                                | "workspace"
                                | "thread_id"
                                | "title"
                                | "updated_at"
                                | "status"
                                | "model"
                                | "project_bound"
                                | "session_id"
                                | "summary"
                                | "first_prompt"
                                | "cwd"
                                | "last_modified"
                                | "phase"
                                | "route_id"
                        )
                    });
                }
            }
        }
        if cacheable
            && !old.as_ref().is_some_and(|page| {
                page["data"] == data
                    && unix_ms().saturating_sub(page["at"].as_u64().unwrap_or(0)) < 60_000
            })
        {
            // Caching is optional. Disk failures must not hide an otherwise usable response.
            let _ = pages.save(&self.state, &key, &scope, epoch, &data);
        }
        delta(field, base, old.as_ref(), data, unix_ms())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn revisions_reuse_unchanged_rows_and_omit_deleted_entries() {
        let first = json!({"sessions":[{"id":"a","title":"not retransmitted"},{"id":"gone"}]});
        let seed = delta("sessions", &Value::Null, None, first.clone(), 1).unwrap();
        let current = json!({"sessions":[{"id":"new"},{"id":"a","title":"not retransmitted"}]});
        let diff = delta(
            "sessions",
            &seed["revision"],
            Some(&seed),
            current.clone(),
            2,
        )
        .unwrap();
        assert_eq!(diff["data"]["sessions"][1], 0);
        assert!(!diff.to_string().contains("not retransmitted"));
        assert!(expand("sessions", None, diff.clone()).is_err());
        let mut invalid = diff.clone();
        invalid["data"]["sessions"][1] = json!(999);
        assert!(expand("sessions", Some(&seed), invalid).is_err());
        assert_eq!(expand("sessions", Some(&seed), diff).unwrap(), current);
        let same = delta("sessions", &seed["revision"], Some(&seed), first, 3).unwrap();
        assert!(same.get("data").is_none());
        assert!(list_field("agent.codex.submit").is_err());
        assert!(list_field("agent.claude.respond").is_err());
    }

    #[test]
    fn reopening_reads_the_private_snapshot_and_clear_fences_late_results() {
        let dir = tempfile::tempdir().unwrap();
        let db = Pages::default();
        let data = json!({"turns":[{"id":"t","messages":[]}]});
        db.save(dir.path(), "one", "owner", 0, &data).unwrap();
        drop(db);
        let db = Pages::default();
        assert_eq!(db.load(dir.path(), "one").unwrap()["data"], data);
        assert!(db.load(dir.path(), "other").is_none());
        db.clear(dir.path(), Some(false)).unwrap();
        db.save(dir.path(), "one", "owner", 1, &data).unwrap();
        assert!(db.load(dir.path(), "one").is_none());
        db.clear(dir.path(), Some(true)).unwrap();
        db.save(dir.path(), "one", "owner", 0, &data).unwrap();
        assert!(db.load(dir.path(), "one").is_none());
    }
}
