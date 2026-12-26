use super::{
    listing::{self, Boundary, Column, Entry, Index, View},
    locations::{self, Location},
    native,
    path_names::casefold,
    rclone::{self, Env},
    runtime::{Host, Peer, Runtime, Slot},
};
use anyhow::{ensure, Context, Result};
use blake2::{
    digest::{Update, VariableOutput},
    Blake2sVar,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::BufReader;
use std::path::Path;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

const BUDGET: usize = 64 * 1024 * 1024;
const PAGE: usize = 200;
const AMBIGUOUS: &str = "此位置有多个同名项目，请先在存储服务中重命名，再打开或复制。";
type Cached = Arc<Mutex<Snapshot>>;
type Key = (String, String, String);
#[derive(Default)]
struct Snapshot {
    loaded: Option<(Index, Charge)>,
    views: VecDeque<((String, Column, bool), View)>,
    time: Option<Instant>,
    stream_bytes: Option<u64>,
}
impl Snapshot {
    fn fresh(&self) -> bool {
        self.time.is_some_and(|t| t.elapsed() < Duration::from_secs(10))
    }

    fn page(&mut self, key: (String, Column, bool), after: Option<&Boundary>, consumed: usize, limit: usize)
        -> Result<listing::Page>
    {
        let index = &self.loaded.as_ref().context("目录索引尚未就绪。")?.0;
        let cached = self.views.iter().position(|(k, _)| *k == key).and_then(|i| self.views.remove(i));
        let view = match cached {
            Some((_, view)) => view,
            None => {
                if self.views.len() == 2 { self.views.pop_front(); }
                index.view(&key.0, key.1, key.2)?
            }
        };
        let entries = view.page(index, after, consumed, limit)?;
        let page = listing::Page { total: index.len(), matched: view.len(), entries };
        self.views.push_back((key, view));
        Ok(page)
    }
}

struct Charge(Arc<AtomicUsize>, usize);
impl Drop for Charge {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::AcqRel);
    }
}
#[derive(Default)]
pub(super) struct Cache {
    keys: Mutex<VecDeque<(Key, Cached)>>,
    used: Arc<AtomicUsize>,
    slots: AtomicUsize,
}

impl Cache {
    fn folder(&self, key: &Key, refresh: bool) -> Cached {
        let mut keys = self.keys.lock().unwrap();
        let old = keys
            .iter()
            .position(|(k, _)| k == key)
            .and_then(|i| keys.remove(i));
        let entry = old.filter(|_| !refresh).map(|(_, e)| e).unwrap_or_default();
        keys.push_back((key.clone(), Arc::clone(&entry)));
        while keys.len() > 48 {
            keys.pop_front();
        }
        entry
    }
    fn reserve(&self, owner: &Cached, charge: &mut Charge, bytes: usize) -> bool {
        let mut keys = self.keys.lock().unwrap();
        if !keys.iter().any(|(_, e)| Arc::ptr_eq(e, owner)) {
            return false;
        }
        while self.used.load(Ordering::Acquire).saturating_add(bytes) > BUDGET {
            let Some(i) = keys
                .iter()
                .position(|(_, e)| !Arc::ptr_eq(e, owner) && Arc::strong_count(e) == 1)
            else {
                return false;
            };
            keys.remove(i);
        }
        self.used.fetch_add(bytes, Ordering::AcqRel);
        charge.1 += bytes;
        true
    }
    fn index(&self, owner: &Cached, file: &mut std::fs::File, try_memory: bool) -> Result<Option<(Index, Charge)>> {
        use std::io::Seek;
        if try_memory {
            let mut charge = Charge(Arc::clone(&self.used), 0);
            if let Some(index) = Index::load(BufReader::new(&*file), BUDGET, |n| self.reserve(owner, &mut charge, n))? {
                return Ok(Some((index, charge)));
            }
        }
        let mut charge = Charge(Arc::clone(&self.used), 0);
        if !self.reserve(owner, &mut charge, super::disk_listing::MEMORY) {
            return Ok(None);
        }
        loop {
            file.rewind()?;
            match Index::disk(BufReader::new(&*file)) {
                Ok(Some(index)) => return Ok(Some((index, charge))),
                Ok(None) if self.reclaim_disk(owner) => continue,
                _ => return Ok(None),
            }
        }
    }

    fn reclaim_disk(&self, owner:&Cached)->bool {
        let mut keys=self.keys.lock().unwrap();
        let Some(index)=keys.iter().position(|(_,entry)| !Arc::ptr_eq(entry,owner)
            && Arc::strong_count(entry)==1 && entry.try_lock().is_ok_and(|s|s.loaded.as_ref().is_some_and(|(i,_)|i.is_disk()))) else {return false};
        keys.remove(index);
        true
    }
    // A stale listing is never served. Release it on the node tick even if
    // nobody opens this folder again. Never wait for a scan with keys locked.
    pub(super) fn reap(&self) {
        self.keys.lock().unwrap().retain(|(_, entry)| {
            Arc::strong_count(entry) > 1 || entry.try_lock().map_or(true, |snap| snap.fresh())
        });
    }
    pub fn clear(&self) { self.keys.lock().unwrap().clear(); }
    pub fn forget(&self, source: &str) { self.keys.lock().unwrap().retain(|((s,_,_),_)| s != source); }
    pub(super) fn invalidate_native(&self,target:&std::path::Path){
        // Native paths can also have been browsed through a symlink or
        // different drive spelling. Only compare local cache keys, not
        // unrelated peer or cloud directories.
        let Some(parent)=target.parent()else{return;};
        self.keys.lock().unwrap().retain(|((source,path,_),_)|{
            if source!="local"{return true;}
            let Ok(path)=super::copy::canonical(std::path::Path::new(path))else{return true;};
            !super::copy::overlaps(parent,&path,false).unwrap_or(false)
                && !super::copy::overlaps(target,&path,true).unwrap_or(false)
        });
    }
    pub fn invalidate(&self, row: &Value) {
        // A phone download records only its verified physical destination.
        if row["mode"] == "native" && row["target_identity"][0] == "physical:local" {
            if let Some(path) = row["target_identity"][1].as_str() {
                self.invalidate_native(Path::new(path));
            }
            return;
        }
        let (Some(src), Some(folder), Some(target)) = (
            row["destination"]["source"].as_str(),
            row["destination"]["path"].as_str(),
            row["target"].as_str(),
        ) else {
            return;
        };
        let sep = if src == "local" {
            std::path::MAIN_SEPARATOR
        } else {
            '/'
        };
        let fold = (src == "local" && cfg!(windows))
            || (src.starts_with("peer/") && folder.as_bytes().get(2) == Some(&b':'));
        let norm = |s: &str| {
            let s = s.trim_end_matches(sep);
            if fold {
                casefold(s)
            } else {
                s.into()
            }
        };
        let folder = norm(folder);
        let target = norm(target);
        let prefix = format!("{target}{sep}");
        self.keys.lock().unwrap().retain(|((s, p, _), _)| {
            if s != src {
                return true;
            }
            let p = norm(p);
            p != folder && !(row["directory"] == true && (p == target || p.starts_with(&prefix)))
        });
    }
}

fn digest(values: &[Option<&str>]) -> Result<String> {
    // Existing Python cursors include a space after each comma.
    let items = values.iter().map(crate::python_json::ascii).collect::<Result<Vec<_>, _>>()?;
    let mut hash = Blake2sVar::new(12).unwrap();
    hash.update(format!("[{}]", items.join(", ")).as_bytes());
    let mut out = [0; 12];
    hash.finalize_variable(&mut out).unwrap();
    Ok(weviar_core::identity::hex(&out))
}

impl Runtime {
    pub(super) fn peer_cache_key(&self, peer: &Peer, config: &str) -> Option<String> {
        let (identity, hosts) = if let Some(incarnation) = &peer.mesh_incarnation {
            let local = crate::node::mesh::current_profile(&self.state).ok()??;
            (crate::node::mesh::identity_path(&self.state, &local.incarnation).ok()?,
             crate::node::transport::member_known_hosts(&self.state, &peer.endpoint, incarnation))
        } else {
            (self.state.join("ssh_ed25519"), self.state.join("known_hosts"))
        };
        Some(format!("{config}:{}:{}:{}", peer.connection,
            rclone::stamp(&identity).ok()?, rclone::stamp(&hosts).ok()?))
    }

    pub(super) fn pooled_id(
        &self,
        loc: &Location,
        exe: &Path,
        env: &Env,
    ) -> Result<Option<String>> {
        if loc.source == "local" || !rclone::pool_allowed(env) {
            return Ok(None);
        }
        let Some(config) = rclone::config_key(exe, env) else {
            return Ok(None);
        };
        if let Some(p) = &loc.peer {
            if !matches!(p.platform.as_str(), "windows" | "linux" | "darwin") {
                return Ok(None);
            }
            return Ok(self.peer_cache_key(p, &config));
        }
        Ok(Some(config))
    }

    pub(super) fn browse(&self, host: &impl Host, req: &Value) -> Result<Value> {
        let _slot = Slot::acquire(&self.browse_cache.slots, 4, "目录查询繁忙，请稍后重试。")?;
        let page_size = req["limit"].as_u64().unwrap_or(PAGE as u64).clamp(1, PAGE as u64) as usize;
        let v = &req["location"];
        let exe = self.program()?;
        let refresh = req
            .get("refresh")
            .map_or(Some(false), Value::as_bool)
            .context("刷新参数无效。")?;
        let sort = req
            .get("sort")
            .map_or(Some("name"), Value::as_str)
            .context("目录搜索或排序参数无效。")?;
        let col: Column =
            serde_json::from_value(json!(sort)).context("目录搜索或排序参数无效。")?;
        let order = req
            .get("order")
            .map_or(Some("asc"), Value::as_str)
            .filter(|o| matches!(*o, "asc" | "desc"))
            .context("目录搜索或排序参数无效。")?;
        let desc = order == "desc";
        let query = casefold(
            req.get("query")
                .map_or(Some(""), Value::as_str)
                .context("目录搜索或排序参数无效。")?,
        );
        let mut env = Env::new();
        let configured = v["source"]
            .as_str()
            .is_some_and(|s| s.starts_with("remote/"));
        let config = if configured {
            rclone::config_key(&exe, &env)
        } else {
            None
        };
        let names = if configured {
            self.remotes(&exe, refresh)?
        } else {
            vec![]
        };
        let loc = locations::resolve(self, host, v, &mut env, &names)?;
        let connection = loc.peer.as_ref().map(|p| p.connection.as_str());
        let id = digest(&[
            Some(&loc.source), Some(&loc.path), Some(&query), Some(sort), Some(order), connection,
        ])?;
        let legacy = col == Column::Name && !desc && query.is_empty();
        let (after, consumed) = cursor(&req["after"], &id, col, legacy).context("无效的分页位置。")?;
        let pool_id = self.pooled_id(&loc, &exe, &env)?;
        let standard_local = loc.source == "local" && native::standard_local(&exe, &env);
        let key_id = if loc.source == "local" {
            let path = Path::new(&loc.path);
            // An encoded display path can name a different OS directory.
            (standard_local && native::plain_local_path(path)).then(|| rclone::stamp(path).ok()).flatten()
        } else if let Some(peer) = &loc.peer {
            pool_id.clone().or_else(|| {
                self.peer_cache_key(peer, &rclone::config_key(&exe, &env)?)
            })
        } else {
            config.clone()
        };
        let key = key_id.map(|i| (loc.source.clone(), loc.path.clone(), i));
        let owner = key
            .as_ref()
            .map(|k| self.browse_cache.folder(k, refresh))
            .unwrap_or_default();
        let mut snap = owner.lock().unwrap();
        let stream_result = if snap.loaded.is_none() || !snap.fresh() {
            snap.loaded = None;
            snap.views.clear();
            let mut charge = Charge(Arc::clone(&self.browse_cache.used), 0);
            let source = if let Some(pool_id) = pool_id.as_deref() {
                self.pool.listing(&loc.source, pool_id, &exe, &env, &loc.argument, loc.windows_peer())?
                    .map(native::Source::rclone)
            } else {
                native::local_listing(&loc, &env, &exe, standard_local, BUDGET,
                    |n| self.browse_cache.reserve(&owner, &mut charge, n))?
            };
            let source = match source {
                Some(source) => source,
                None => native::Source::rclone(rclone::query(&exe, &env, "lsjson", &[&loc.argument],
                                                            &["--no-mimetype", "--max-depth=1"])?),
            };
            let mut fallback = None;
            let mut retry = false;
            let index = match source {
                native::Source::Memory(index) => Some((Index::Memory(index), charge)),
                native::Source::File { mut file, try_memory } => {
                    drop(charge);
                    let size = file.metadata()?.len();
                    retry = snap.stream_bytes == Some(size) && snap.fresh();
                    let index = if !retry && key.is_some() && (!configured || rclone::config_key(&exe, &Env::new()) == config) {
                        self.browse_cache.index(&owner, &mut file, try_memory && size <= BUDGET as u64)?
                    } else {
                        None
                    };
                    if index.is_none() {
                        fallback = Some((file, size));
                    }
                    index
                }
            };
            // Revalidate before publishing a cached view or answering from a streamed file.
            if let Some((_, _, expected)) = &key {
                let current = if loc.source == "local" { rclone::stamp(Path::new(&loc.path)).ok() }
                    else if let Some(peer) = &loc.peer { rclone::config_key(&exe, &env).and_then(|c| self.peer_cache_key(peer, &c)) }
                    else { rclone::config_key(&exe, &Env::new()) };
                ensure!(Some(expected) == current.as_ref(), "存储目录或连接已变化，请刷新后重试。");
            }
            snap.loaded = index;
            snap.stream_bytes = fallback.as_ref().map(|(_, size)| *size);
            if !retry { snap.time = Some(Instant::now()); }
            fallback
        } else {
            None
        };
        let listing::Page { total, matched, entries } = if let Some((mut file, _)) = stream_result {
            use std::io::Seek;
            file.rewind()?;
            listing::stream_page(BufReader::new(file), &query, col, desc, after.as_ref(), consumed, page_size + 1)?
        } else {
            snap.page((query, col, desc), after.as_ref(), consumed, page_size + 1)?
        };
        drop(snap);
        let mut page = render(&entries, col, &loc, &id, legacy, after.as_ref(), consumed, page_size);
        native::mark_unaddressable(&loc, &env, &exe, &mut page.0, standard_local)?;
        let project_path = (req["project_directory"] == true)
            .then(|| super::project_path::selected_directory(self, &exe, &env, &loc).ok());
        if let Some(p) = &loc.peer {
            ensure!(
                host.peers()?
                    .iter()
                    .any(|q| q.endpoint == p.endpoint && q.connection == p.connection),
                "存储连接已变更，请重新浏览并选择文件。"
            );
        }
        let crumbs = loc.crumbs();
        let parent = if crumbs.len() > 1 {
            crumbs[crumbs.len() - 2]["path"].clone()
        } else {
            json!(loc.path)
        };
        let mut result = json!({"path":loc.path,"parent":parent,"breadcrumbs":crumbs,"total":total,"matched":matched});
        result["entries"] = Value::Array(page.0);
        result["next"] = page.1;
        if let Some(path) = project_path {
            result["native_path"] = json!(path);
        }
        if connection.is_some() {
            result["connection"] = json!(connection);
        }
        Ok(result)
    }
}

fn cursor(a: &Value, view: &str, col: Column, legacy: bool) -> Option<(Option<Boundary>, usize)> {
    if a.is_null() {
        return Some((None, 0));
    }
    if legacy && a.as_array().is_some_and(|v| v.len() == 2) {
        let name = a[1].as_str()?;
        let folded = casefold(name);
        let key = Boundary {
            directory: a[0].as_bool()?, name: name.into(), value: Value::String(folded.clone()), folded, id: None,
        };
        return Some((Some(key), 0));
    }
    let value = &a["value"];
    let valid = if col == Column::Size { value.is_i64() || value.is_u64() } else { value.is_string() };
    if !a.is_object() || a["view"] != view || !valid {
        return None;
    }
    let name = a["name"].as_str()?;
    let key = Boundary {
        directory: a["directory"].as_bool()?,
        name: name.into(),
        folded: casefold(name),
        value: value.clone(),
        id: match a.get("id") {
            Some(id) => Some(id.as_str()?.to_owned()),
            None => None,
        },
    };
    let consumed = a.get("consumed").map_or(Some(0), Value::as_u64)?;
    Some((Some(key), consumed.try_into().unwrap_or(usize::MAX)))
}

fn render(
    rows: &[Entry],
    col: Column,
    loc: &Location,
    view: &str,
    legacy: bool,
    after: Option<&Boundary>,
    consumed: usize,
    page_size: usize,
) -> (Vec<Value>, Value) {
    let same = |a: &Entry, b: &Entry| {
        a.name == b.name
            && a.directory == b.directory
            && if col == Column::Size {
                a.size == b.size
            } else {
                col.text(a) == col.text(b)
            }
    };
    let mut entries = Vec::with_capacity(rows.len().min(page_size));
    for e in rows.iter().take(page_size) {
        let mut item = json!({"name":e.name,"type":e.extension,"size":e.size,"directory":e.directory,
        "modified":e.modified,"path":locations::join(&loc.path,&e.name,loc.source=="local")});
        if e.ambiguous {
            item["path_error"] = json!(AMBIGUOUS);
        } else if !e.object_id.is_empty() && !e.directory {
            item["object_id"] = json!(e.object_id);
        }
        entries.push(item);
    }
    let mut cursor = Value::Null;
    if rows.len() > page_size {
        let (last, following) = (&rows[page_size - 1], &rows[page_size]);
        let dup = same(last, following);
        if legacy && !dup {
            cursor = json!([last.directory, last.name]);
        } else {
            let v = if col == Column::Size { json!(last.size) } else { json!(col.text(last)) };
            cursor = json!({"view":view,"directory":last.directory,"name":last.name,"value":v});
            if dup {
                cursor["id"] = json!(last.object_id);
            }
            if dup && last.object_id == following.object_id {
                let earlier = after.is_some_and(|a| {
                    a.directory == last.directory
                        && a.name == last.name
                        && a.value == v
                        && a.id.as_deref() == Some(&last.object_id)
                });
                let count = rows[..page_size]
                    .iter()
                    .rev()
                    .take_while(|e| same(last, e) && last.object_id == e.object_id)
                    .count();
                cursor["consumed"] = json!(if earlier {
                    consumed.saturating_add(count)
                } else {
                    count
                });
            }
        }
    }
    (entries, cursor)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::{mesh, transport, write_json};
    use std::fs;

    #[test]
    fn expired_snapshot_releases_its_charge_after_the_last_reader() {
        let cache = Cache::default();
        let entry = cache.folder(&("local".into(), "/synthetic".into(), "stamp".into()), false);
        let mut charge = Charge(Arc::clone(&cache.used), 0);
        let index = Index::load(&b"[]"[..], BUDGET, |n| cache.reserve(&entry, &mut charge, n)).unwrap().unwrap();
        entry.lock().unwrap().loaded = Some((index, charge));
        cache.reap();
        assert!(cache.used.load(Ordering::Acquire) > 0);
        drop(entry);
        cache.reap();
        assert_eq!(cache.used.load(Ordering::Acquire), 0);
    }

    #[test]
    fn phone_download_invalidates_only_its_desktop_directory() -> Result<()> {
        let root = tempfile::tempdir()?;
        let folder = root.path().to_string_lossy().into_owned();
        let cache = Cache::default();
        let local = ("local".into(), folder.clone(), "same-stamp".into());
        let peer = ("peer/other".into(), folder, "connection".into());
        let old = cache.folder(&local, false);
        let remote = cache.folder(&peer, false);
        cache.invalidate(&json!({"mode":"native","target_identity":["physical:local",root.path().join("item")]}));
        assert!(!Arc::ptr_eq(&old, &cache.folder(&local, false)));
        assert!(Arc::ptr_eq(&remote, &cache.folder(&peer, false)));
        Ok(())
    }

    #[test]
    fn native_limit_keeps_the_first_unreturned_entry_for_the_next_page() {
        let loc = Location { source:"local".into(),path:"/".into(),argument:String::new(),
            name:String::new(),parent:String::new(),peer:None };
        let rows: Vec<Entry> = (0..201).map(|n| Entry {
            name:format!("{n:03}"), folded:format!("{n:03}"),directory:false,extension:String::new(),
            size:0,modified:None,object_id:String::new(),ambiguous:false,modified_key:Default::default()
        }).collect();
        for limit in [1,100,200] {
            for legacy in [true,false] {
                let mut offset=0;
                while offset<rows.len() {
                    let stop=rows.len().min(offset+limit+1);
                    let (page,cursor)=render(&rows[offset..stop],Column::Name,&loc,"view",legacy,None,0,limit);
                    assert_eq!(page.len(),limit.min(rows.len()-offset));
                    for entry in page {
                        assert_eq!(entry["name"],format!("{offset:03}"));
                        offset+=1;
                    }
                    if offset==rows.len() {
                        assert!(cursor.is_null());
                    } else {
                        let last=&rows[offset-1].name;
                        if legacy {assert_eq!(cursor,json!([false,last]));}
                        else {assert_eq!(cursor["name"],json!(last));}
                    }
                }
            }
        }
    }

    #[test]
    fn mesh_pool_uses_the_selected_login_key_and_host_pin_without_v1_state() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        let dir = state.join("mesh");
        fs::create_dir(&dir).unwrap();
        let own = "c".repeat(32);
        let incarnation = "d".repeat(32);
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4eHh4";
        write_json(&dir.join("profile.json"), &json!({"endpoint":"a".repeat(64),"member":"1".repeat(64),
            "incarnation":own,"ssh_user":"owner","public_key":key,"host_keys":[key],"name":"local"})).unwrap();
        fs::write(mesh::identity_path(state,&own).unwrap(), b"login").unwrap();
        let peer = Peer { endpoint:"b".repeat(64), name:"peer".into(), platform:"linux".into(),
            status:"online".into(), connection:"bound".into(), can_transfer:true, native_helper:false, mesh_member:Some("2".repeat(64)), mesh_incarnation:Some(incarnation.clone()) };
        let hosts=transport::member_known_hosts(state,&peer.endpoint,&incarnation);
        let rt=Runtime::new(state.into(),state.into());
        assert!(rt.peer_cache_key(&peer,"config").is_none());
        fs::write(&hosts,b"original").unwrap();
        let first=rt.peer_cache_key(&peer,"config").unwrap();
        fs::write(&hosts,b"replacement").unwrap();
        assert_ne!(rt.peer_cache_key(&peer,"config").unwrap(),first);
        fs::remove_file(mesh::identity_path(state,&own).unwrap()).unwrap();
        assert!(rt.peer_cache_key(&peer,"config").is_none());
    }
}
