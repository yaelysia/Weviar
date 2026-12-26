//! Project signed members and the remaining legacy connections into the local
//! SSH registry. Directory discovery supplies display data and grants no access.
use super::{json_file, write_json};
use crate::peer_control::Pool;
use crate::peer_directory::{Directory, Record};
use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use indexmap::IndexMap;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

mod ssh;
pub(super) use ssh::{Lost, Plan};
mod telemetry;
pub use telemetry::valid_resources;
pub type SshFactory = Arc<dyn Fn(&str, &str) -> Result<Vec<String>> + Send + Sync>;
pub(crate) type NativeProbe = Arc<dyn Fn(&weviar_core::identity::MemberRef, &str) -> Result<Value> + Send + Sync>;

#[derive(Clone)]
struct Pair {
    // Never serialized into directory, authorization, or restored after restart.
    probe_failures: u8,
    last_native: Option<Value>,
    evidence: BTreeMap<&'static str, Evidence>,
    entry: Value,
    generation: String,
}
const LIVE_FOR: Duration = Duration::from_secs(120);

#[derive(Clone)]
struct Evidence {
    at: Instant,
    stamp: String,
    timing: Value,
}

impl Pair {
    fn recent(&self) -> Option<(&'static str, &Evidence)> {
        self.evidence.iter().filter(|(_, e)| e.at.elapsed() < LIVE_FOR)
            .max_by_key(|(_, e)| e.at).map(|(lane, e)| (*lane, e))
    }

    fn suspect(&self) -> bool {
        self.entry["mesh_incarnation"].is_string() && self.entry["ssh_user"].is_string()
            && (1..3).contains(&self.probe_failures) && !self.entry["result"]["node"].is_object()
            && self.entry["result"]["ssh_connected"]!=true
    }

    fn report(&self, row: &mut Value) {
        for key in ["confirmed_at","confirmed_via","channels","last_native_attempt","probe_state"] {
            row.as_object_mut().unwrap().remove(key);
        }
        if self.entry["ssh_user"].is_string() && self.entry["mesh_incarnation"].is_string() {
            let sample = &self.entry["result"];
            row["probe_state"] = json!(if stale(&self.entry,120) { "unknown" }
                else if sample["node"].is_object() { "online" }
                else if sample["ssh_connected"] == true { "ssh_only" }
                else if self.probe_failures == 0 { "unknown" }
                else if self.probe_failures < 3 { "suspect" } else { "offline" });
        }
        if let Some(last) = &self.last_native { row["last_native_attempt"] = last.clone(); }
        if let Some((lane, evidence)) = self.recent() {
            row["confirmed_at"] = json!(evidence.stamp);
            row["confirmed_via"] = json!(lane);
        }
        for (lane, evidence) in &self.evidence {
            row["channels"][*lane] = json!({"last_success":evidence.stamp,
                "recent":evidence.at.elapsed() < LIVE_FOR,"timing":evidence.timing});
        }
    }
}

struct Registry {
    suspended: bool,
    pairs: IndexMap<String, Pair>,
    owner: String,
    device: Value,
    dir: Directory,
    local_retirements: BTreeSet<String>,
    retired: BTreeSet<String>,
    retired_digest: String,
    cached: Option<(Vec<Value>, String)>,
    dirty_dir: bool,
    dirty_pairs: bool,
    stale_legacy_configs: BTreeSet<PathBuf>,
    check_member_files: bool,
    last_pairs_write: Instant,
    local: Value,
    pending: VecDeque<String>,
    active: HashSet<String>,
    before_native_enable: HashSet<String>,
    network_stamp: Option<std::time::SystemTime>,
    next: Instant,
}
pub struct Peers {
    state: PathBuf,
    port: u16,
    ssh: SshFactory,
    native_probe: OnceLock<NativeProbe>,
    native_sessions: crate::storage::native_client::Sessions,
    inner: Mutex<Registry>,
    pool: Pool,
    spares: ssh::Spares,
    tunnels: Mutex<ssh::Tunnels>,
    stopped: AtomicBool,
    probes_done: Condvar,
}

fn random_key() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow!("{e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}
fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}
fn stamp() -> String {
    now().to_rfc3339_opts(SecondsFormat::Micros, false)
}
fn endpoint(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn account(user: &str) -> bool {
    (1..=64).contains(&user.len())
        && (user.as_bytes()[0].is_ascii_alphanumeric() || user.as_bytes()[0] == b'_')
        && user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}
fn name(v: &Value) -> Result<&str> {
    let s = v.as_str().context("设备名称无效。")?;
    ensure!(
        s.trim().chars().count() <= 80 && !s.chars().any(|c| c < ' ' || c == '\x7f'),
        "设备名称最多 80 个字符，且不能包含控制字符。"
    );
    Ok(s.trim())
}
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn load(path: &Path, default: Value) -> Result<Value> {
    if !path.try_exists()? {
        return Ok(default);
    }
    match json_file(path) {
        Ok(value)
            if value.is_array() == default.is_array()
                && value.is_object() == default.is_object() =>
        {
            Ok(value)
        }
        Err(e) if e.downcast_ref::<std::io::Error>().is_some() => Err(e),
        _ => {
            let invalid = path.with_file_name(format!(
                "{}.invalid-{}",
                path.file_name().unwrap().to_string_lossy(),
                &random_key()?[..8]
            ));
            fs::rename(path, invalid)?;
            Ok(default)
        }
    }
}

fn validated_entry(mut entry: Value) -> Option<(String, Value)> {
    let id = entry["endpoint"].as_str()?.to_string();
    let ssh = entry["ssh_user"].as_str().is_some_and(account);
    let native = serde_json::from_value::<weviar_core::identity::NativeAccess>(entry["native_access"].clone())
        .is_ok_and(|access| access.validate().is_ok())
        && (weviar_core::identity::MemberRef { endpoint:id.clone(),
            member:entry["mesh_member"].as_str().unwrap_or("").into(),
            incarnation:entry["mesh_incarnation"].as_str().unwrap_or("").into() }).validate().is_ok();
    if !endpoint(&id) || !(ssh || native) {
        return None;
    }
    let empty = Value::from("");
    entry["name"] = name(entry.get("name").unwrap_or(&empty)).ok()?.into();
    for key in ["result", "last_node"] {
        if !entry[key].is_object() {
            entry[key] = Value::Null;
        }
    }
    let reported = entry["result"]["node"]
        .as_object()
        .filter(|v| !v.is_empty())
        .or_else(|| entry["last_node"].as_object());
    if let Some(v) = reported {
        let n = Value::Object(v.clone());
        if Record::parse(&n, &id, 0).is_some() {
            entry["last_node"] = n;
        } else {
            entry["last_node"] = Value::Null;
            entry["result"] = Value::Null;
        }
    }
    if entry.get("last_resources").is_some() {
        entry["last_resources"] = valid_resources(&entry["last_resources"]).unwrap_or_default();
    }
    if entry["result"].get("resources").is_some() {
        entry["result"]["resources"] =
            valid_resources(&entry["result"]["resources"]).unwrap_or_default();
    }
    if !entry["last_checked"]
        .as_str()
        .is_some_and(|s| DateTime::parse_from_rfc3339(s).is_ok())
    {
        entry["last_checked"] = Value::Null;
    }
    Some((id, entry))
}

// Retirement state is not a v1 directory record and never grants/revokes
// SSH authorization. A same-account management request is required for
// remote writes; the regular public discovery endpoint remains unchanged.
const PROBE_WRITE_INTERVAL: Duration = Duration::from_secs(2);
const RETIRED_LIMIT: usize = 4096;
const RETIRED_BATCH: usize = 96;
fn retirement_digest(ids: &BTreeSet<String>) -> String {
    let bytes = serde_json::to_vec(ids).expect("serializable retirement IDs");
    format!("{:x}", Sha256::digest(bytes))
}

fn retirement_ids(value: &Value, limit: usize) -> Result<BTreeSet<String>> {
    let rows = value.as_array().context("退役目录无效。")?;
    ensure!(rows.len() <= limit, "退役目录超出容量。");
    rows.iter().map(|value| {
        let id = value.as_str().filter(|id| endpoint(id)).context("退役设备 ID 无效。")?;
        Ok(id.to_owned())
    }).collect()
}

impl Registry {
    fn replace_retirements(&mut self, next: BTreeSet<String>, state: &Path) -> Result<bool> {
        ensure!(next.len() <= RETIRED_LIMIT, "退役历史容量已满，未删除原记录。");
        if next != self.retired {
            write_json(&state.join("directory-retired.json"), &json!(&next))?;
            self.publish_retirements(next);
            return Ok(true);
        }
        Ok(false)
    }

    fn publish_retirements(&mut self, retired: BTreeSet<String>) {
        self.retired_digest = retirement_digest(&retired);
        self.retired = retired;
        self.dirty_dir |= self.dir.remove_retired(&self.retired, &self.owner);
    }

    fn merge_retirements(&mut self, incoming: &Value, limit: usize, state: &Path) -> Result<bool> {
        let mut next = self.retired.clone();
        next.extend(retirement_ids(incoming, limit)?);
        self.replace_retirements(next, state)
    }

    fn apply(
        &mut self,
        incoming: Option<&Value>,
        direct: Option<(&str, &Value)>,
        state: &Path,
    ) -> Result<bool> {
        let protected = if incoming.is_some() || direct.is_some() {
            self.pairs
                .iter()
                .filter(|(_, p)| p.entry["last_node"].is_object())
                .map(|(id, _)| id.clone())
                .collect()
        } else {
            Vec::new()
        };
        // Filter all three sources (gossip, direct probe, persisted last_node)
        // against the separate retirement history; direct SSH still operates.
        self.dirty_dir |= self.dir.remove_retired(&self.retired, &self.owner);
        let filtered = incoming.and_then(Value::as_array)
            .filter(|rows| rows.len() <= 512 && rows.iter().any(|row| row["id"].as_str().is_some_and(|id| self.retired.contains(id))))
            .map(|rows| Value::Array(rows.iter().filter(|row| !row["id"].as_str().is_some_and(|id| self.retired.contains(id))).cloned().collect()));
        let incoming = filtered.as_ref().or(incoming);
        let direct = direct.filter(|(id, _)| !self.retired.contains(*id));
        if let Some(snap) = self
            .dir
            .apply(&self.local, &self.owner, &protected, incoming, direct)
            .map_err(|e| anyhow!(e))?
        {
            let rows = snap
                .rows
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()?;
            self.cached = Some((rows, snap.digest));
            self.dirty_dir |= snap.changed;
        }
        if self.dirty_dir {
            write_json(
                &state.join("directory.json"),
                &json!(&self.cached.as_ref().unwrap().0),
            )?;
            self.dirty_dir = false;
            return Ok(true);
        }
        Ok(false)
    }

    fn refresh_directory(&mut self, incoming: Option<&Value>, state: &Path) -> Result<()> {
        if self.apply(incoming, None, state)? {
            self.persist_pairs(state)?;
        }
        Ok(())
    }

    fn local(&mut self, local: &Value, state: &Path) -> Result<()> {
        if let Some(id) = local["endpoint"].as_str().filter(|id| endpoint(id)) {
            if self.owner != id {
                let path = state.join("device.json");
                let mut device = self.device.clone();
                device["endpoint"] = id.into();
                write_json(&path, &device)?;
                self.owner = id.into();
                self.device = device;
            }
        }
        // Only directory metadata is needed between probes.
        let local_name = self.device["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .or(local["name"].as_str())
            .unwrap_or("");
        self.local = json!({"platform":local["platform"],"name":local_name,"capabilities":local["capabilities"]});
        Ok(())
    }

    fn flush_probe_results(&mut self, state: &Path) -> Result<()> {
        if (self.active.is_empty() && self.pending.is_empty())
            || self.last_pairs_write.elapsed() >= PROBE_WRITE_INTERVAL
        {
            self.persist_pairs(state)?;
        }
        Ok(())
    }

    fn persist_pairs(&mut self, state: &Path) -> Result<()> {
        if !self.dirty_pairs {
            return Ok(());
        }
        write_pairs(state, &self.pairs, &self.local_retirements)?;
        self.write_devices(state)?;
        self.dirty_pairs = false;
        self.last_pairs_write = Instant::now();
        Ok(())
    }
    fn write_devices(&self, state: &Path) -> Result<()> {
        if self.suspended { return Self::write_device_rows(state, &IndexMap::new()); }
        Self::write_device_rows(state, &self.pairs)
    }

    fn write_device_rows(state: &Path, pairs: &IndexMap<String, Pair>) -> Result<()> {
        let mut tsv = Vec::new();
        for (id, p) in pairs {
            let entry = &p.entry;
            // The command-line index is for SSH targets. Native-only members
            // are still discoverable through the panel and MCP.
            let Some(account) = entry["ssh_user"].as_str().filter(|s| !s.is_empty()) else {continue};
            let node = reported(entry);
            let name = entry["name"]
                .as_str()
                .filter(|n| !n.is_empty())
                .or(node["name"].as_str())
                .unwrap_or(&id[..12]);
            let mut caps = vec!["terminal.ssh"];
            for s in node["capabilities"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if !caps.contains(&s) {
                    caps.push(s);
                }
            }
            let joined = caps.join(",");
            let fields = [
                id,
                account,
                name,
                node["platform"].as_str().unwrap_or(""),
                &joined,
            ];
            if !tsv.is_empty() {
                tsv.write_all(b"\n")?;
            }
            let line = fields
                .map(|s| {
                    s.chars()
                        .map(|c| {
                            if c < ' ' || ('\u{7f}'..='\u{9f}').contains(&c) {
                                ' '
                            } else {
                                c
                            }
                        })
                        .collect::<String>()
                })
                .join("\t");
            tsv.write_all(line.as_bytes())?;
        }
        let path = state.join("agent-devices.tsv");
        let unchanged = fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.is_file() && meta.len() == tsv.len() as u64)
            && fs::read(&path).is_ok_and(|old| old == tsv);
        if !unchanged {
            super::transport::atomic(&path, &tsv, false)?;
        }
        Ok(())
    }
}

fn write_pairs(
    state: &Path,
    pairs: &IndexMap<String, Pair>,
    local_retirements: &BTreeSet<String>,
) -> Result<()> {
    // Managed credentials are reconstructed from the signed roster on every boot.
    // Never publish these as v1 pairs: an older slot would use the legacy identity.
    let mut rows: Vec<&Value> = pairs.values().filter(|p| p.entry["mesh_incarnation"].is_null()).map(|p| &p.entry).collect();
    // Retiring a local pairing and publishing its directory record share one
    // atomic write. Readers of the previous array format skip this metadata row.
    let metadata = json!({"local_retirements": local_retirements});
    if !local_retirements.is_empty() {
        rows.push(&metadata);
    }
    let path=state.join("nodes.json");
    let data=json!(rows);
    if json_file(&path).ok().as_ref()==Some(&data) {return Ok(());}
    write_json(&path, &data)
}

fn reported(entry: &Value) -> &Value {
    entry["result"]
        .get("node")
        .filter(|v| v.is_object())
        .unwrap_or(&entry["last_node"])
}

impl Peers {
    pub fn open(state: PathBuf, port: u16, ssh: SshFactory) -> Result<Arc<Self>> {
        super::private_directory(&state)?;
        let peers = load(&state.join("nodes.json"), json!([]))?;
        let disk = load(&state.join("directory.json"), json!([]))?;
        let mut device = load(&state.join("device.json"), json!({}))?;
        let fields = device.as_object_mut().unwrap();
        if !fields
            .get("endpoint")
            .and_then(Value::as_str)
            .is_some_and(endpoint)
        {
            fields.remove("endpoint");
        }
        match fields.get("name").map(name).transpose() {
            Ok(normalized) => {
                let value = Value::from(normalized.unwrap_or(""));
                fields.insert("name".into(), value);
            }
            Err(_) => {
                fields.remove("name");
            }
        }
        let owner = device["endpoint"]
            .as_str()
            .filter(|id| endpoint(id))
            .unwrap_or("")
            .to_owned();
        let mut pairs = IndexMap::new();
        let mut local_retirements = BTreeSet::new();
        for row in peers.as_array().unwrap() {
            if let Some(ids) = row.get("local_retirements").filter(|_| row.get("endpoint").is_none()) {
                local_retirements.extend(retirement_ids(ids, RETIRED_LIMIT)?);
            }
            if let Some((id, entry)) = validated_entry(row.clone()) {
                pairs.insert(
                    id,
                    Pair {
                        probe_failures: 0, last_native: None, evidence: Default::default(),
                        entry,
                        generation: random_key()?,
                    },
                );
            }
        }
        let mut retired = retirement_ids(&load(&state.join("directory-retired.json"), json!([]))?, RETIRED_LIMIT)?;
        retired.extend(local_retirements.iter().cloned());
        ensure!(retired.len() <= RETIRED_LIMIT, "退役历史容量已满，未删除原记录。");
        let retired_digest = retirement_digest(&retired);
        let mut dir = Directory::from_records(disk.as_array().unwrap());
        let removed = dir.remove_retired(&retired, &owner);
        let mut known = Vec::new();
        for (id, p) in &pairs {
            if !retired.contains(id) && p.entry["last_node"].is_object() {
                let mut r = p.entry["last_node"].clone();
                r["id"] = id.as_str().into();
                r["revision"] = 0.into();
                known.push(r);
                if known.len() == 512 {
                    break;
                }
            }
        }
        let dirty_dir = dir.restore_peers(&known, &owner) || removed;
        Ok(Arc::new(Self {
            state,
            port,
            ssh,
            native_probe: OnceLock::new(),
            spares: Default::default(),
            native_sessions: Default::default(),
            inner: Mutex::new(Registry {
                suspended: false,
                pairs,
                owner,
                device,
                dir,
                local_retirements,
                retired,
                retired_digest,
                cached: None,
                dirty_dir,
                dirty_pairs: false,
                stale_legacy_configs: BTreeSet::new(),
                check_member_files: true,
                last_pairs_write: Instant::now(),
                local: Value::Null,
                pending: VecDeque::new(),
                active: HashSet::new(),
                before_native_enable: HashSet::new(),
                network_stamp: None,
                next: Instant::now(),
            }),
            pool: Pool::default(),
            tunnels: Mutex::default(),
            stopped: false.into(),
            probes_done: Condvar::new(),
        }))
    }

    pub(crate) fn set_native_probe(&self, probe: NativeProbe) -> Result<()> {
        ensure!(self.native_probe.set(probe).is_ok(), "原生设备探测器已配置。");
        Ok(())
    }

    pub fn rename(&self, value: &Value) -> Result<()> {
        let name = name(value)?;
        let mut r = lock(&self.inner);
        let path = self.state.join("device.json");
        let mut device = r.device.clone();
        device["name"] = name.into();
        write_json(&path, &device)?;
        r.device = device;
        r.next = Instant::now();
        Ok(())
    }
    pub fn device(&self) -> Value {
        lock(&self.inner).device.clone()
    }

    pub fn install_devices(&self) -> Result<()> {
        let r = lock(&self.inner);
        r.write_devices(&self.state)
    }
    /// A standalone launcher has no live probe registry. Rebuild its TSV from
    /// the authenticated roster without changing the running service's pairs.
    pub fn install_cli_devices(&self) -> Result<()> {
        let Some((members, pending)) = cli_members(&self.state)? else {
            return self.install_devices();
        };
        let registry = lock(&self.inner);
        let mut rows = registry.pairs.clone();
        rows.retain(|id, _| pending.contains(id));
        for member in members {
            let Some(ssh) = &member.ssh_access else { continue; };
            let record = registry.dir.get(&member.endpoint);
            let entry = json!({
                "name": record.map(|r|r.name.as_str()).unwrap_or(&member.name),
                "ssh_user": ssh.user,
                "last_node": record
            });
            rows.insert(member.endpoint, Pair { probe_failures: 0, last_native: None, evidence: Default::default(), entry, generation:String::new() });
        }
        Registry::write_device_rows(&self.state, &rows)
    }

    pub fn panel(&self) -> Vec<Value> {
        let reg = lock(&self.inner);
        if reg.suspended { return vec![]; }
        reg.pairs
            .iter()
            .map(|(id, p)| {
                let mut v = p.entry.clone();
                p.report(&mut v);
                v["checking"] = reg.active.contains(id).into();
                v["connection"] = p.generation.clone().into();
                v["directory_retired"] = reg.retired.contains(id).into();
                v
            })
            .collect()
    }
    /// Keep existing consumers (storage, terminal, management) bound to a local
    /// connection generation while deriving managed access solely from membership.
    pub fn project_members(
        &self, members: &[super::mesh::Profile], known: &HashSet<String>, legacy: &BTreeSet<String>, left: bool
    ) -> Result<()> {
        let mut reg = lock(&self.inner);
        if reg.suspended {
            for p in reg.pairs.values_mut() {
                p.generation = random_key()?;
                p.evidence.clear();
                p.last_native = None;
            }
            reg.suspended = false;
            reg.dirty_pairs = true;
        }
        let wanted: HashSet<_> = members.iter().map(|p|p.endpoint.as_str()).collect();
        let removed: Vec<_> = reg.pairs.iter().filter(|(id, p)| !wanted.contains(id.as_str())
            && (left || !legacy.contains(id.as_str()) || known.contains(id.as_str()) || !p.entry["mesh_incarnation"].is_null()))
            .map(|(id,_)| id.clone()).collect();
        for id in removed {
            self.remove_projected(&mut reg, &id);
            reg.pending.retain(|p| p != &id);
        }
        for member in members {
            let id = &member.endpoint;
            let ssh = member.ssh_access.as_ref();
            let user = json!(ssh.map(|s|&s.user));
            let host_keys = json!(ssh.map(|s|&s.host_keys));
            let public_key = json!(ssh.map(|s|&s.public_key));
            let control_port = json!(ssh.map(|s|s.control_port));
            if let Some(old) = reg.pairs.get_mut(id) {
                if old.entry["mesh_incarnation"] == member.incarnation.as_str() && old.entry["mesh_member"] == member.member.as_str()
                    && old.entry["ssh_user"] == user && old.entry["host_keys"] == host_keys
                    && old.entry["mesh_key"] == public_key && old.entry["control_port"] == control_port
                    && old.entry["native_access"] == json!(member.native_access) {
                    if old.entry["name"] != member.name.as_str() {
                        old.entry["name"] = json!(member.name);
                        reg.dirty_pairs = true;
                    }
                    continue;
                }
                self.remove_projected(&mut reg, id);
            }
            reg.pairs.insert(id.clone(), Pair { probe_failures: 0, last_native: None, evidence: Default::default(), generation: random_key()?, entry: json!({
                "endpoint":id,"name":member.name,"ssh_user":user,"mesh_incarnation":member.incarnation,"mesh_member":member.member,
                "host_keys":host_keys,"mesh_key":public_key,"control_port":control_port,"native_access":member.native_access,
                "result":null,"last_checked":null,"error":""
            }) });
            reg.dirty_pairs = true;
            self.enqueue(&mut reg,id,true);
        }
        // A locked SSH config or read-only cache must not leave other stale
        // entries or open channels in the live authorization registry.
        reg.persist_pairs(&self.state)?;
        let mut pending = None;
        reg.stale_legacy_configs.retain(|path| match fs::remove_file(path) {
            Ok(()) => false,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => { pending = Some(e); true }
        });
        if reg.check_member_files {
            cleanup_member_files(&self.state, members)?;
            reg.check_member_files = false;
        }
        if let Some(error) = pending { return Err(error.into()); }
        Ok(())
    }

    pub(super) fn change_route(&self, id: &str) {
        self.pool.change_route(id);
        self.spares.forget(Some(id));
    }

    fn remove_projected(&self, reg: &mut Registry, id: &str) {
        let Some(old) = reg.pairs.shift_remove(id) else { return; };
        self.pool.forget(Some(id));
        self.spares.forget(Some(id));
        self.native_sessions.forget(Some(id));
        lock(&self.tunnels).forget(Some(id));
        if old.entry["mesh_incarnation"].is_null() {
            if let Some(user) = old.entry["ssh_user"].as_str() {
                reg.stale_legacy_configs.insert(self.state.join(format!("peer-{id}-{user}.conf")));
            }
        }
        reg.check_member_files = true;
        reg.dirty_pairs = true;
    }

    /// Keep the original migration records on disk while the roster cannot
    /// authorize this installation. A later valid projection can resume them.
    pub fn suspend_members(&self) {
        let mut reg = lock(&self.inner);
        if reg.suspended { return; }
        reg.suspended = true;
        reg.pending.clear();
        reg.pairs.retain(|_, p| p.entry["mesh_incarnation"].is_null());
        reg.check_member_files = true;
        self.pool.forget(None);
        self.spares.forget(None);
        self.native_sessions.forget(None);
        lock(&self.tunnels).forget(None);
        if let Err(error) = reg.write_devices(&self.state) {
            eprintln!("暂停成员访问后更新设备索引失败：{error}");
        }
    }

    // A fresh business response proves only its lane. It cannot update the
    // resource timestamp or grant access. A late failed probe leaves it intact.
    pub(crate) fn native_request(self:&Arc<Self>, target:&weviar_core::identity::MemberRef,
        generation:&str, request_id:&str, operation:Value) -> Result<Value> {
        let id = &target.endpoint;
        let lane = match operation["method"].as_str() {
            Some("android") => "control",
            Some("storage") => "storage",
            Some("content") => "messages",
            _ => "probe",
        };
        let mut trace = crate::storage::native_client::Timing::new();
        let result = self.native_sessions.request(&self.state, target, generation, request_id, operation,
            &mut trace, || {
                ensure!(!self.stopped.load(Ordering::Acquire), "节点已关闭。");
                let (current, entry) = self.pairing(id)?;
                ensure!(current == generation && entry["mesh_member"] == target.member
                    && entry["mesh_incarnation"] == target.incarnation, "原生成员或连接已变化。");
                self.verify_binding(id, &entry)
            });
        let mut timing = trace.finish(&result);
        timing["lane"] = json!(lane);
        timing["at"] = json!(stamp());
        {
            let mut reg = lock(&self.inner);
            if !reg.suspended && !self.stopped.load(Ordering::Acquire) {
                if let Some(pair) = reg.pairs.get_mut(id).filter(|p|p.generation == generation) {
                    pair.last_native = Some(timing.clone());
                }
            }
        }
        if result.is_ok() && lane != "probe" { self.confirmed(id,generation,lane,timing); }
        result
    }

    pub(crate) fn confirmed(self: &Arc<Self>, id: &str, generation: &str, lane: &'static str, timing: Value) {
        let mut reg = lock(&self.inner);
        if reg.suspended || self.stopped.load(Ordering::Acquire) { return; }
        let Some(pair) = reg.pairs.get_mut(id).filter(|p| p.generation == generation) else { return };
        let retry = (pair.entry["result"]["node"].is_null() || stale(&pair.entry, 90))
            && pair.recent().is_none_or(|(_, last)| last.at.elapsed() > Duration::from_secs(20));
        pair.evidence.insert(lane, Evidence { at: Instant::now(), stamp: stamp(), timing });
        if retry {
            self.enqueue(&mut reg, id, true);
            self.pump(&mut reg);
        }
    }

    pub(super) fn native_enabled(self:&Arc<Self>) {
        let mut reg=lock(&self.inner);
        // An in-flight check can already have observed the previous local
        // setting, but still be waiting to publish its answer under this lock.
        reg.before_native_enable=reg.active.clone();
        let mut retry=Vec::new();
        for (id,p) in &mut reg.pairs {
            if p.entry["result"]["unavailable"]=="local_native_disabled" {
                p.entry["result"]=Value::Null;
                p.entry["last_checked"]=Value::Null;
                retry.push(id.clone());
            }
        }
        if !retry.is_empty() {reg.dirty_pairs=true;}
        for id in retry { self.enqueue(&mut reg,&id,true); }
        self.pump(&mut reg);
    }

    pub fn refresh_member(&self,id:&str) {
        let mut reg=lock(&self.inner);
        if reg.pairs.get(id).is_some_and(|p|!p.entry["mesh_incarnation"].is_null() && stale(&p.entry,120)) {
            self.enqueue(&mut reg,id,true);
        }
    }
    pub fn legacy_ids(&self) -> Vec<String> {
        let reg = lock(&self.inner);
        if reg.suspended { return vec![]; }
        reg.pairs.iter().filter(|(_,p)|p.entry["mesh_incarnation"].is_null())
            .map(|(id,_)| id.clone()).collect()
    }
    pub fn pairing(&self, id: &str) -> Result<(String, Value)> {
        let r = lock(&self.inner);
        ensure!(!r.suspended, "织域访问已暂停。");
        let p = r.pairs.get(id).context("本机尚未配置此节点的访问授权。")?;
        Ok((p.generation.clone(), p.entry.clone()))
    }
    fn verify_binding(&self, id: &str, entry: &Value) -> Result<()> {
        // A roster commit precedes its in-memory projection. Do not start a
        // business operation with yesterday's generation during that window.
        if let Some(incarnation) = entry["mesh_incarnation"].as_str() {
            let members = super::mesh::active(&self.state)?;
            let local = super::mesh::current_profile(&self.state)?.context("本机缺少成员身份。")?;
            ensure!(members.contains(&local) && members.iter().any(|m|
                m.endpoint == id && m.incarnation == incarnation && entry["mesh_member"] == m.member.as_str()
                && entry["ssh_user"] == json!(m.ssh_access.as_ref().map(|s|&s.user))
                && entry["mesh_key"] == json!(m.ssh_access.as_ref().map(|s|&s.public_key))
                && entry["control_port"] == json!(m.ssh_access.as_ref().map(|s|s.control_port))
                && entry["native_access"] == json!(m.native_access)), "织域成员连接身份已变化。");
        } else if let Some((_, pending)) = cli_members(&self.state)? {
            ensure!(pending.contains(id), "织域成员连接身份已变化。");
        }
        Ok(())
    }
    pub fn selected_peer(&self, id: &str, expected: Option<&Value>) -> Result<(String, Value)> {
        let (token, peer) = self.pairing(id)?;
        if expected.is_some() || !peer["mesh_incarnation"].is_null() {
            ensure!(expected.and_then(Value::as_str) == Some(token.as_str()), "设备连接已变化，请刷新后重新选择。");
        }
        Ok((token, peer))
    }
    pub fn storage_peers(&self) -> Vec<crate::storage::runtime::Peer> {
        let reg = lock(&self.inner);
        if reg.suspended { return vec![]; }
        let now = now();
        reg.pairs
            .iter()
            .map(|(id, pair)| {
                let entry = &pair.entry;
                let info = &entry["result"]["node"];
                let record = reg.dir.get(id);
                let name = record
                    .map(|r| r.name.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| info["name"].as_str().filter(|s| !s.is_empty()))
                    .or_else(|| entry["name"].as_str().filter(|s| !s.is_empty()))
                    .unwrap_or(&id[..12]);
                let status = if pair.recent().is_some() { "online" }
                else if entry["result"]["unavailable"] == "local_native_disabled" || pair.suspect() { "unknown" }
                else { match entry["last_checked"]
                    .as_str()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                {
                    Some(t) if (0..120).contains(&now.signed_duration_since(t).num_seconds()) => {
                        if entry["result"]["ssh_connected"] == true || entry["result"]["native_connected"] == true {
                            "online"
                        } else {
                            "offline"
                        }
                    }
                    _ => "unknown",
                } };
                crate::storage::runtime::Peer {
                    endpoint: id.clone(),
                    name: name.into(),
                    status: status.into(),
                    platform: info["platform"]
                        .as_str()
                        .or_else(|| record.map(|r| r.platform.as_str()))
                        .unwrap_or("")
                        .into(),
                    connection: pair.generation.clone(),
                    mesh_member: entry["mesh_member"].as_str().map(str::to_owned),
                    mesh_incarnation: entry["mesh_incarnation"].as_str().map(str::to_owned),
                    can_transfer: info["capabilities"]
                        .as_array()
                        .is_some_and(|caps| caps.iter().any(|s| s == "storage.peer-transfer.v1")),
                    native_helper: info["capabilities"]
                        .as_array()
                        .is_some_and(|caps| caps.iter().any(|s| s == crate::terminal_agent::COMMAND_V2)),
                }
            })
            .collect()
    }

    pub fn peer_rows(&self) -> Vec<Value> {
        let r = lock(&self.inner);
        if r.suspended { return vec![]; }
        r.pairs.iter().map(|(id,p)|{
            let entry=&p.entry;
            let result=&entry["result"];
            let name=result["node"]["name"].as_str().filter(|s|!s.is_empty()).or_else(||entry["name"].as_str().filter(|s|!s.is_empty())).unwrap_or(&id[..12]);
            let online = if p.recent().is_some() { json!(true) }
                else if result["unavailable"] == "local_native_disabled" || stale(entry,120) || p.suspect() { Value::Null }
                else { json!(result["node"].is_object()) };
            let mut row = json!({"endpoint":id,"name":name,"remark":entry["name"],"ssh_user":entry["ssh_user"],"connection":p.generation,
                "checked":entry["last_checked"],"online":online,"unavailable":result["unavailable"],"message":result["message"],
                "route":result["route"],"elapsed_ms":result["elapsed_ms"],
                "checking":r.active.contains(id),"directory_retired":r.retired.contains(id),"error":entry["error"].as_str().unwrap_or("")});
            p.report(&mut row);
            row
        }).collect()
    }

    pub fn directory(
        &self,
        local: &Value,
        incoming: Option<&Value>,
    ) -> Result<(Vec<Value>, String)> {
        let mut reg = lock(&self.inner);
        reg.local(local, &self.state)?;
        reg.refresh_directory(incoming, &self.state)?;
        Ok(reg.cached.as_ref().unwrap().clone())
    }

    pub fn retirements(&self, local: &Value) -> Result<(Vec<String>, String)> {
        let mut r = lock(&self.inner);
        r.local(local, &self.state)?;
        Ok((r.retired.iter().cloned().collect(), r.retired_digest.clone()))
    }

    pub fn exchange_retirements(&self, local: &Value, incoming: &Value) -> Result<Value> {
        let mut r = lock(&self.inner);
        r.local(local, &self.state)?;
        let changed = r.merge_retirements(incoming, RETIRED_BATCH, &self.state)?;
        if r.apply(None, None, &self.state)? || changed {
            r.persist_pairs(&self.state)?;
        }
        Ok(json!({"retired":r.retired,"digest":r.retired_digest}))
    }

    /// The common node-info probe only needs the digest; keep the row vector
    /// in the cache for peers that actually request an exchange.
    pub fn directory_digest(&self, local: &Value) -> Result<String> {
        let mut r = lock(&self.inner);
        r.local(local, &self.state)?;
        r.refresh_directory(None, &self.state)?;
        Ok(r.cached.as_ref().unwrap().1.clone())
    }

    pub fn tick(self: &Arc<Self>, local: &Value) -> Result<()> {
        self.pool.reap();
        self.tend_spares();
        let mut reg = lock(&self.inner);
        reg.local(local, &self.state)?;
        if reg.suspended { return Ok(()); }
        reg.flush_probe_results(&self.state)?;
        if reg.dirty_dir {
            reg.refresh_directory(None, &self.state)?;
        }
        if Instant::now() >= reg.next {
            reg.next = Instant::now() + Duration::from_secs(2);
            // Broker publishes a new stamp when the local endpoint changes.
            let stamp = std::fs::metadata(super::transport::broker::descriptor_path(&self.state))
                .and_then(|m| m.modified()).ok();
            let changed = stamp.is_some() && reg.network_stamp.is_some() && stamp != reg.network_stamp;
            if stamp.is_some() { reg.network_stamp = stamp; }
            if changed {
                for pair in reg.pairs.values_mut() { pair.probe_failures = 0; }
            }
            let mut ids: Vec<_> = reg
                .pairs
                .iter()
                .filter(|(_, p)| probe_due(&p.entry, p.probe_failures, changed))
                .map(|(id, p)| {
                    (
                        p.entry["last_checked"].as_str().unwrap_or("").to_owned(),
                        id.clone(),
                    )
                })
                .collect();
            ids.sort_by(|a, b| a.0.cmp(&b.0));
            for (_, id) in ids {
                self.enqueue(&mut reg, &id, true);
            }
        }
        self.pump(&mut reg);
        Ok(())
    }

    fn enqueue(&self, reg: &mut Registry, id: &str, queue: bool) {
        // Native-only members use the same cache and connection generation,
        // with mTLS instead of inventing an SSH login account.
        if reg.pairs.get(id).is_some_and(|p|p.entry["ssh_user"].as_str().is_none())
            && self.native_probe.get().is_none() { return; }
        if !reg.suspended && !reg.active.contains(id)
            && !reg.pending.iter().any(|s| s == id)
            && (queue || reg.active.len() + reg.pending.len() < 4)
        {
            reg.pending.push_back(id.to_owned());
        }
    }

    fn pump(self: &Arc<Self>, reg: &mut Registry) {
        while reg.active.len() < 4 && !self.stopped.load(Ordering::Acquire) {
            let Some(id) = reg.pending.pop_front() else {
                break;
            };
            let Some(pair) = reg.pairs.get(&id) else {
                continue;
            };
            let generation = pair.generation.clone();
            let user = pair.entry["ssh_user"].as_str().map(str::to_owned);
            let worker = self.clone();
            let target = id.clone();
            reg.active.insert(id.clone());
            if let Err(e) = thread::Builder::new()
                .name("node-peer-probe".into())
                .spawn(move || {
                    let found = if let Some(user) = user { worker.probe(&target, &user, &generation) }
                        else { worker.probe_native(&target, &generation) };
                    worker.finish_probe(&target, &generation, found);
                })
            {
                reg.active.remove(&id);
                reg.pairs[&id].entry["error"] = e.to_string().into();
                reg.dirty_pairs = true;
            }
        }
    }

    fn probe_native(&self, id: &str, generation: &str) -> Result<Value> {
        let checked = || -> Result<weviar_core::identity::MemberRef> {
            let reg = lock(&self.inner);
            ensure!(!reg.suspended, "织域访问已暂停。");
            let pair = reg.pairs.get(id).context("成员连接已移除。")?;
            ensure!(pair.generation == generation, "设备连接已变化。");
            self.verify_binding(id, &pair.entry)?;
            ensure!(pair.entry["native_access"].is_object(), "成员未开放原生接入。");
            let member = weviar_core::identity::MemberRef { endpoint:id.to_owned(),
                member:pair.entry["mesh_member"].as_str().context("成员身份缺失。")?.into(),
                incarnation:pair.entry["mesh_incarnation"].as_str().context("成员代次缺失。")?.into() };
            member.validate()?;
            Ok(member)
        };
        let member = checked()?;
        let result = self.native_probe.get().context("原生设备探测器尚未就绪。")?(&member, generation)?;
        ensure!(checked()? == member, "设备成员身份已变化。");
        Ok(result)
    }

    fn finish_probe(self: &Arc<Self>, id: &str, generation: &str, found: Result<Value>) {
        let mut reg = lock(&self.inner);
        reg.active.remove(id);
        let stale_disabled=reg.before_native_enable.remove(id)
            && found.as_ref().is_ok_and(|v|v["unavailable"]=="local_native_disabled");
        self.probes_done.notify_all();
        if reg.suspended || self.stopped.load(Ordering::Acquire) {
            return;
        }
        let mut directory_changed = false;
        if stale_disabled && reg.pairs.contains_key(id) {
            self.enqueue(&mut reg,id,true);
        } else if reg
            .pairs
            .get(id)
            .is_some_and(|p| p.generation == generation)
        {
            let checked = stamp();
            reg.pairs[id].entry["last_checked"] = checked.clone().into();
            let outcome = found.and_then(|mut probe| {
                let node = probe["node"].clone();
                let shared = probe
                    .as_object_mut()
                    .and_then(|v| v.remove("directory"))
                    .filter(|v| v.is_array())
                    .unwrap_or_else(|| json!([]));
                let retired = probe.as_object_mut().and_then(|v| v.remove("retirements"));
                if node.is_object() {
                    if let Some(retired) = retired.as_ref().filter(|r| r.is_array()) {
                        directory_changed = reg.merge_retirements(retired, RETIRED_LIMIT, &self.state)?;
                    }
                    reg.pairs[id].entry["last_node"] = node.clone();
                    directory_changed |= reg.apply(Some(&shared), Some((id, &node)), &self.state)?;
                }
                if probe["resources"].is_object() {
                    reg.pairs[id].entry["last_resources"] = probe["resources"].clone();
                }
                Ok(probe)
            });
            let pair = &mut reg.pairs[id];
            pair.probe_failures = if outcome.as_ref().is_ok_and(|p| p["node"].is_object()) {
                0
            } else { pair.probe_failures.saturating_add(1) };
            let entry = &mut pair.entry;
            match outcome {
                Ok(p) => {
                    if p["unavailable"] != "local_native_disabled" {
                        entry["last_seen"] = checked.into();
                    }
                    entry["result"] = p;
                    entry["error"] = "".into();
                }
                Err(e) => {
                    entry["result"] = Value::Null;
                    entry["error"] = e.to_string().into();
                }
            }
            reg.dirty_pairs = true;
        } else if reg.pairs.contains_key(id) {
            // A new incarnation replaced the target while its old probe was
            // running; enqueue was blocked by the old in-flight slot.
            self.enqueue(&mut reg, id, true);
        }
        self.pump(&mut reg);
        // Directory and retirement changes keep their synchronous persistence.
        // A failed write leaves dirty_pairs set for the next tick.
        let _ = if directory_changed || reg.dirty_dir {
            reg.persist_pairs(&self.state)
        } else {
            reg.flush_probe_results(&self.state)
        };
    }

    pub fn operate(self: &Arc<Self>, request: &Value, local: &Value) -> Result<Value> {
        self.operate_bound(request, local, None)
    }

    /// expected is present for management writes originating from a selected
    /// pairing generation, including JSON null when creating a new pairing.
    pub fn operate_bound(
        self: &Arc<Self>,
        request: &Value,
        local: &Value,
        expected: Option<&Value>,
    ) -> Result<Value> {
        let mut r = lock(&self.inner);
        ensure!(!r.suspended, "织域访问已暂停。");
        r.local(local, &self.state)?;
        let id = request["endpoint"].as_str().unwrap_or("");
        if let Some(expected) = expected {
            let actual = r
                .pairs
                .get(id)
                .map(|p| Value::from(p.generation.as_str()))
                .unwrap_or_default();
            ensure!(
                &actual == expected,
                "目标设备连接已变化，请刷新节点配置。"
            );
        }
        match request["action"].as_str() {
            Some("save") => {
                ensure!(endpoint(id), "请输入完整的 Pigeons 设备 ID。");
                let user = request["ssh_user"].as_str().unwrap_or("");
                ensure!(account(user), "请输入有效的 SSH 用户名。");
                let empty = Value::from("");
                let remark = name(request.get("name").unwrap_or(&empty))?;
                ensure!(id != r.owner, "这是本机节点。");
                ensure!(!r.active.contains(id), "此节点正在探测。");
                if let Some(pair) = r.pairs.get_mut(id).filter(|p| p.entry["ssh_user"] == user) {
                    pair.entry["name"] = remark.into();
                } else {
                    let gen = random_key()?;
                    if let Some(old) = r.pairs.get(id) {
                        if let Some(user) = old.entry["ssh_user"].as_str() { self.revoke(id, user)?; }
                    }
                    r.pairs.insert(
                        id.into(),
                        Pair {
                            probe_failures: 0, last_native: None, evidence: Default::default(),
                            generation: gen,
                            entry: json!({"endpoint":id,"ssh_user":user,"name":remark,
                        "result":null,"last_checked":null,"last_seen":null,"error":""}),
                        },
                    );
                }
                r.dirty_pairs = true;
                r.persist_pairs(&self.state)?;
                self.enqueue(&mut r, id, true);
            }
            Some("check") => {
                ensure!(r.pairs.contains_key(id), "节点不存在。");
                ensure!(
                    r.active.contains(id) || r.active.len() < 4,
                    "正在核验其他节点，请稍后再试。"
                );
                self.enqueue(&mut r, id, true);
            }
            Some(action @ ("retire" | "replace")) => {
                ensure!(endpoint(id) && id != r.owner, "不能退役本机或无效设备。");
                ensure!(r.pairs.contains_key(id) || r.dir.get(id).is_some(), "设备目录和本机连接记录中均无此设备。");
                let replacement = if action == "replace" {
                    let next = request["replacement"].as_str().unwrap_or("");
                    ensure!(endpoint(next) && next != id && next != r.owner, "接替设备 ID 无效。");
                    let pair = r.pairs.get(next).context("请先配置接替设备的访问授权。")?;
                    ensure!(request["replacement_connection"].as_str() == Some(pair.generation.as_str()),
                        "接替设备连接已变化，请刷新设备。");
                    ensure!(!r.retired.contains(next), "接替设备已在共享目录退役。");
                    ensure!(!r.active.contains(next) && !stale(&pair.entry, 120)
                        && pair.entry["result"]["node"].is_object(), "请先成功探测接替设备的 SSH 与节点身份。");
                    let remark = r.pairs.get(id).and_then(|p| p.entry["name"].as_str())
                        .filter(|s| !s.is_empty()).or_else(||r.dir.get(id).map(|r|r.name.as_str())).unwrap_or("").to_owned();
                    Some((next.to_owned(), remark))
                } else { None };
                let mut next = r.retired.clone();
                next.insert(id.to_owned());
                ensure!(next.len() <= RETIRED_LIMIT, "退役历史容量已满，未删除原记录。");
                let mut local_retirements = r.local_retirements.clone();
                local_retirements.insert(id.to_owned());
                let mut pairs = r.pairs.clone();
                let old = pairs.shift_remove(id);
                if let Some((next, remark)) = replacement {
                    let pair = pairs.get_mut(&next).unwrap();
                    if pair.entry["name"].as_str().unwrap_or("").is_empty() {
                        pair.entry["name"] = remark.into();
                    }
                    pair.entry["replaces"] = id.into();
                }
                write_pairs(&self.state, &pairs, &local_retirements)?;
                r.last_pairs_write = Instant::now();
                r.pairs = pairs;
                r.local_retirements = local_retirements;
                r.pending.retain(|s| s != id);
                r.publish_retirements(next);
                r.next = Instant::now();

                if let Some(old) = old {
                    if let Err(error) = old.entry["ssh_user"].as_str().map(|user| self.revoke(id,user)).transpose() {
                        eprintln!("设备已退役，清理 SSH 连接配置失败：{error}");
                    }
                }
                r.dirty_pairs = r.write_devices(&self.state).inspect_err(|error| {
                    eprintln!("设备已退役，更新设备索引失败，将重试：{error}");
                }).is_err();
                if let Err(error) = r.apply(None, None, &self.state) {
                    eprintln!("设备已退役，更新共享目录缓存失败，将重试：{error}");
                }
            }
            Some("forget") => {
                ensure!(!r.active.contains(id), "此节点正在探测。");
                let old = r.pairs.get(id).context("节点不存在。")?;
                if let Some(user) = old.entry["ssh_user"].as_str() { self.revoke(id, user)?; }
                r.pending.retain(|s| s != id);
                r.pairs.shift_remove(id);
                r.dirty_pairs = true;
                r.persist_pairs(&self.state)?;
            }
            Some(action @ ("refresh" | "recheck")) => {
                let ids: Vec<_> = r
                    .pairs
                    .iter()
                    .filter(|(_, p)| action == "recheck" || stale(&p.entry, 60))
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in ids {
                    self.enqueue(&mut r, &id, action == "recheck");
                }
            }
            _ => bail!("未知节点操作。"),
        }
        self.pump(&mut r);
        Ok(json!({"accepted":true}))
    }

    fn revoke(&self, id: &str, user: &str) -> Result<()> {
        self.pool.forget(Some(id));
        self.spares.forget(Some(id));
        self.native_sessions.forget(Some(id));
        lock(&self.tunnels).forget(Some(id));
        match fs::remove_file(self.state.join(format!("peer-{id}-{user}.conf"))) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
    pub fn close(&self) {
        self.stopped.store(true, Ordering::Release);
        self.pool.close();
        self.spares.close();
        self.native_sessions.forget(None);
        lock(&self.tunnels).forget(None);
        // Wait until interrupted legacy SSH children and their proxies have
        // been reaped before the calling node process exits.
        let mut reg = self.probes_done
            .wait_while(lock(&self.inner), |r| !r.active.is_empty())
            .unwrap_or_else(|e| e.into_inner());
        if let Err(error) = reg.persist_pairs(&self.state) {
            eprintln!("退出时保存设备状态失败：{error}");
        }
    }
}

// A native-only phone does not run the SSH roster sync that retries desktop
// failures. Keep its recovery independent from resource sampling and UI visits.
fn probe_due(entry: &Value, failures: u8, network_changed: bool) -> bool {
    let result = &entry["result"];
    if entry["mesh_incarnation"].is_null() { return stale(entry, 20); }
    if !entry["ssh_user"].is_null() {
        if result["node"].is_object() { return stale(entry, 20); }
        // Never depend on roster sync to rediscover a paired desktop.
        let delay = (4_i64 << failures.saturating_sub(1).min(4)).min(60);
        return network_changed || stale(entry, delay);
    }
    if result["unavailable"] == "local_native_disabled" { return false; }
    // Keep the period below the 120s freshness limit, including tick rounding.
    let seconds = if !result["node"].is_object() { 60 }
        else if result["node"]["screen"]["interactive"] == false { 80 }
        else { 40 };
    stale(entry, seconds)
}

pub(super) fn stale(row: &Value, seconds: i64) -> bool {
    row["last_checked"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .is_none_or(|checked| !(0..seconds).contains(&now().signed_duration_since(checked).num_seconds()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locked_legacy_config_does_not_keep_other_retired_connections_live() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        let ids = ["a".repeat(64), "b".repeat(64)];
        let accounts = ids.iter().map(|id| json!({"endpoint":id,"ssh_user":"owner","name":"old"})).collect::<Vec<_>>();
        write_json(&state.join("nodes.json"), &json!(accounts)).unwrap();
        let peers = Peers::open(state.into(), 18769, Arc::new(|_,_|unreachable!())).unwrap();
        let blocked = state.join(format!("peer-{}-owner.conf",ids[0]));
        let other = state.join(format!("peer-{}-owner.conf",ids[1]));
        fs::create_dir(&blocked).unwrap();
        fs::write(&other, b"temporary").unwrap();
        assert!(peers.project_members(&[], &HashSet::new(), &BTreeSet::new(), true).is_err());
        assert!(peers.panel().is_empty());
        assert!(!other.exists());
        assert_eq!(json_file(&state.join("nodes.json")).unwrap(),json!([]));
        assert_eq!(fs::read(state.join("agent-devices.tsv")).unwrap(), b"");
        fs::remove_dir(&blocked).unwrap();
        peers.project_members(&[], &HashSet::new(), &BTreeSet::new(), true).unwrap();
    }

    #[test]
    fn suspended_access_hides_but_preserves_pending_migration_until_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        let id = "b".repeat(64);
        let old = json!([{"endpoint":id,"ssh_user":"owner","name":"old"}]);
        write_json(&state.join("nodes.json"), &old).unwrap();
        let peers = Peers::open(state.into(), 18769, Arc::new(|_,_|unreachable!())).unwrap();
        let (original,_) = peers.pairing(&id).unwrap();
        peers.suspend_members();
        assert!(peers.panel().is_empty());
        assert!(peers.storage_peers().is_empty());
        assert!(peers.pairing(&id).is_err());
        assert_eq!(json_file(&state.join("nodes.json")).unwrap(),old);
        assert_eq!(fs::read(state.join("agent-devices.tsv")).unwrap(), b"");
        peers.project_members(&[], &HashSet::new(), &BTreeSet::from([id.clone()]), false).unwrap();
        assert_ne!(peers.pairing(&id).unwrap().0, original);
        assert!(peers.selected_peer(&id, Some(&json!(original))).is_err());
        assert!(fs::read_to_string(state.join("agent-devices.tsv")).unwrap().contains(&id));
    }

    #[test]
    fn periodic_probes_refresh_reachable_members_and_legacy_pairs() {
        let temp = tempfile::tempdir().unwrap();
        let reachable = "b".repeat(64);
        let recent = "c".repeat(64);
        let offline = "d".repeat(64);
        let legacy = "e".repeat(64);
        let old = (now() - chrono::TimeDelta::seconds(40)).to_rfc3339();
        let member = |id: &str, checked: &str, node: Value| {
            json!({"endpoint":id,"ssh_user":"fixture","mesh_incarnation":"member",
                "last_checked":checked,"result":{"node":node}})
        };
        let info = |id: &str| json!({"endpoint":id,"name":"peer","platform":"linux","capabilities":[]});
        write_json(&temp.path().join("nodes.json"), &json!([
            member(&reachable, &old, info(&reachable)),
            member(&recent, &stamp(), info(&recent)),
            member(&offline, &old, Value::Null),
            {"endpoint":legacy,"ssh_user":"fixture"}
        ])).unwrap();
        let peers = Peers::open(temp.path().into(), 18769, Arc::new(|_, _| unreachable!())).unwrap();
        // Leave the selected probes in the queue so the test needs no SSH process.
        peers.stopped.store(true, Ordering::Release);
        let local = json!({"endpoint":"a".repeat(64),"name":"local","platform":"linux","capabilities":[]});
        peers.tick(&local).unwrap();
        let queued: Vec<_> = lock(&peers.inner).pending.iter().cloned().collect();
        assert_eq!(queued, vec![legacy, reachable, offline]);
    }

    #[test]
    fn failed_desktop_rejoins_the_queue_and_success_resets_backoff() {
        let temp=tempfile::tempdir().unwrap();
        let id="d".repeat(64);
        write_json(&temp.path().join("nodes.json"),&json!([{"endpoint":id,"ssh_user":"owner","mesh_incarnation":"fixture"}])).unwrap();
        let peers=Peers::open(temp.path().to_owned(),18769,Arc::new(|_,_| unreachable!())).unwrap();
        let generation=peers.pairing(&id).unwrap().0;
        for state in ["suspect","suspect","offline"] {
            peers.finish_probe(&id,&generation,Err(anyhow::anyhow!("offline fixture")));
            assert_eq!(peers.panel()[0]["probe_state"],state);
            assert_eq!(peers.peer_rows()[0]["online"],if state=="suspect"{Value::Null}else{json!(false)});
        }
        peers.finish_probe(&id,&generation,Ok(json!({"ssh_connected":true})));
        assert_eq!(peers.panel()[0]["probe_state"],"ssh_only");
        peers.finish_probe(&id,&generation,Ok(json!({"ssh_connected":true,"node":{
            "endpoint":id,"platform":"linux","name":"fixture","capabilities":[]}})));
        assert_eq!(peers.panel()[0]["probe_state"],"online");
        assert_eq!(lock(&peers.inner).pairs[&id].probe_failures,0);
    }

    #[test]
    fn native_probe_spacing_tracks_display_without_affecting_ssh() {
        let mut row = json!({"mesh_incarnation":"phone","last_checked":(now()-chrono::TimeDelta::seconds(50)).to_rfc3339(),
            "result":{"node":{"screen":{"interactive":false}}}});
        assert!(!probe_due(&row, 0, false));
        row["result"]["node"]["screen"]["interactive"] = json!(true);
        assert!(probe_due(&row, 0, false));
        row["last_checked"] = json!((now()-chrono::TimeDelta::seconds(25)).to_rfc3339());
        assert!(!probe_due(&row, 0, false));
        row["ssh_user"] = json!("desktop");
        assert!(probe_due(&row, 0, false));
        row["ssh_user"] = Value::Null;
        row["result"]["node"]["screen"]["interactive"] = json!(false);
        row["last_checked"] = json!((now()-chrono::TimeDelta::seconds(81)).to_rfc3339());
        assert!(probe_due(&row, 0, false));
    }

    #[test]
    fn failed_native_probe_recovers_without_ssh_or_foreground_refresh() {
        let mut entry = json!({"mesh_incarnation":"active","last_checked":stamp(),"error":"tls handshake eof"});
        assert!(!probe_due(&entry, 0, false));
        entry["last_checked"] = json!((now()-chrono::TimeDelta::seconds(55)).to_rfc3339());
        assert!(!probe_due(&entry, 0, false));
        entry["last_checked"] = json!((now()-chrono::TimeDelta::seconds(65)).to_rfc3339());
        assert!(probe_due(&entry, 0, false));
        entry["ssh_user"] = json!("desktop");
        assert!(probe_due(&entry, 20, false));
        entry["last_checked"] = json!((now()-chrono::TimeDelta::seconds(6)).to_rfc3339());
        assert!(probe_due(&entry, 1, false));
        assert!(!probe_due(&entry, 2, false));
        assert!(probe_due(&entry, 2, true));
        entry["ssh_user"] = Value::Null;
        entry["result"] = json!({"unavailable":"local_native_disabled"});
        assert!(!probe_due(&entry, 0, false));
    }

    #[test]
    fn business_success_survives_a_late_failed_probe_without_refreshing_samples() {
        let dir = tempfile::tempdir().unwrap();
        let id = "e".repeat(64);
        let path = dir.path().join("nodes.json");
        let resources = json!({"sampled_at":1});
        write_json(&path, &json!([{"endpoint":id,"ssh_user":"fixture","last_resources":resources}])).unwrap();
        let peers = Peers::open(dir.path().into(),18769,Arc::new(|_,_|bail!("unexpected probe"))).unwrap();
        let (generation, before) = peers.pairing(&id).unwrap();
        lock(&peers.inner).active.insert(id.clone());
        peers.confirmed(&id,"stale","control",json!({}));
        assert!(peers.panel()[0].get("confirmed_at").is_none());
        peers.confirmed(&id,&generation,"management",json!({"total_ms":11}));
        assert_eq!(peers.pairing(&id).unwrap().1,before);
        peers.finish_probe(&id,&generation,Err(anyhow!("late probe")));
        assert_eq!(peers.panel()[0]["confirmed_via"],"management");
        assert_eq!(peers.peer_rows()[0]["online"],true);
        assert_eq!(peers.panel()[0]["last_resources"],before["last_resources"]);
        lock(&peers.inner).pairs.get_mut(&id).unwrap().evidence.get_mut("management").unwrap().at -= LIVE_FOR;
        assert!(peers.panel()[0].get("confirmed_via").is_none());
        assert_eq!(peers.peer_rows()[0]["online"],false);
        peers.close();
        assert!(!std::fs::read_to_string(path).unwrap().contains("total_ms"));
    }

    #[test]
    fn enabling_native_rejects_a_late_disabled_probe_and_retries() {
        let temporary=tempfile::tempdir().unwrap();
        let id="b".repeat(64);
        write_json(&temporary.path().join("nodes.json"),&json!([{"endpoint":id,"ssh_user":"fixture"}])).unwrap();
        let (sent,retry)=std::sync::mpsc::channel();
        let peers=Peers::open(temporary.path().into(),18769,Arc::new(move|_,_|{
            let _=sent.send(());
            bail!("synthetic retry")
        })).unwrap();
        let (generation,_)=peers.pairing(&id).unwrap();
        let disabled=json!({"unavailable":"local_native_disabled"});
        {
            let mut reg=lock(&peers.inner);
            reg.pairs[&id].entry["result"]=disabled.clone();
            reg.active.insert(id.clone());
        }
        peers.native_enabled();
        peers.finish_probe(&id,&generation,Ok(disabled));
        retry.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(lock(&peers.inner).pairs[&id].entry["result"].is_null());
        peers.close();
    }

    #[test]
    fn locally_disabled_native_probe_preserves_last_seen_and_cached_phone() {
        let temporary = tempfile::tempdir().unwrap();
        let seen = "b".repeat(64);
        let unseen = "c".repeat(64);
        let old_stamp = "2026-01-02T03:04:05Z";
        let cached = json!({"endpoint":seen,"name":"synthetic phone","platform":"android",
            "capabilities":["device.status"],"battery":{"percent":42}});
        write_json(&temporary.path().join("nodes.json"), &json!([
            {"endpoint":seen,"ssh_user":"fixture","last_seen":old_stamp,"last_node":cached},
            {"endpoint":unseen,"ssh_user":"fixture"}
        ])).unwrap();
        let peers = Peers::open(temporary.path().into(), 18769, Arc::new(|_, _|bail!("unexpected probe"))).unwrap();
        let before = peers.pairing(&seen).unwrap().1["last_node"].clone();
        for id in [&seen, &unseen] {
            let (generation, _) = peers.pairing(id).unwrap();
            peers.finish_probe(id, &generation, Ok(json!({"unavailable":"local_native_disabled",
                "native_connected":null,"node":null,"message":"本机尚未启用原生接入。","route":"native"})));
        }
        let row = peers.pairing(&seen).unwrap().1;
        assert_eq!(row["last_seen"], old_stamp);
        assert_eq!(row["last_node"], before);
        assert_eq!(row["result"]["unavailable"], "local_native_disabled");
        assert!(row["last_checked"].is_string());
        assert!(peers.peer_rows().iter().all(|row|row["online"].is_null()
            && row["unavailable"] == "local_native_disabled"));
        assert!(peers.pairing(&unseen).unwrap().1["last_seen"].is_null());
        peers.close();
    }

    #[test]
    fn probe_batch_flushes_once_and_leaves_unchanged_device_index_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let disk = tmp.path().join("nodes.json");
        let index = tmp.path().join("agent-devices.tsv");
        let ids: Vec<_> = (1..=4).map(|n| format!("{n:064x}")).collect();
        let original: Vec<_> = ids.iter()
            .map(|id| json!({"endpoint":id,"ssh_user":"fixture","name":"peer"}))
            .collect();
        write_json(&disk, &json!(original)).unwrap();
        let factory: SshFactory = Arc::new(|_, _| bail!("unexpected probe"));
        let peers = Peers::open(tmp.path().into(), 18769, factory).unwrap();
        peers.install_devices().unwrap();
        fs::File::options().write(true).open(&index).unwrap()
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)).unwrap();
        let index_time = index.metadata().unwrap().modified().unwrap();

        lock(&peers.inner).active.extend(ids.iter().cloned());
        for (i, id) in ids.iter().enumerate() {
            let (generation, _) = peers.pairing(id).unwrap();
            peers.finish_probe(id, &generation, Err(anyhow!("offline")));
            let stored = json_file(&disk).unwrap();
            if i + 1 < ids.len() {
                assert_eq!(stored, json!(original));
            } else {
                assert!(stored.as_array().unwrap().iter().all(|row| row["error"] == "offline"));
            }
        }
        assert_eq!(index.metadata().unwrap().modified().unwrap(), index_time);
        peers.close();
    }

    #[test]
    fn probe_results_flush_on_the_timer_lifecycle_writes_and_shutdown() {
        let tmp = tempfile::tempdir().unwrap();
        let id = "b".repeat(64);
        let other = "c".repeat(64);
        let local = json!({"endpoint":"a".repeat(64),"name":"local","platform":"linux","capabilities":[]});
        let disk = tmp.path().join("nodes.json");
        write_json(&disk, &json!([
            {"endpoint":id,"ssh_user":"fixture"},
            {"endpoint":other,"ssh_user":"fixture"}
        ])).unwrap();
        let factory: SshFactory = Arc::new(|_, _| bail!("unexpected probe"));
        let peers = Peers::open(tmp.path().into(), 18769, factory).unwrap();
        let (generation, _) = peers.pairing(&id).unwrap();
        // Keep another probe in flight across the timer and lifecycle writes.
        {
            let mut r = lock(&peers.inner);
            r.active.insert(other.clone());
            r.next = Instant::now() + Duration::from_secs(20);
        }
        peers.finish_probe(&id, &generation, Err(anyhow!("first")));
        assert!(json_file(&disk).unwrap()[0]["error"].is_null());
        lock(&peers.inner).last_pairs_write = Instant::now() - PROBE_WRITE_INTERVAL;
        peers.tick(&local).unwrap();
        assert_eq!(json_file(&disk).unwrap()[0]["error"], "first");

        peers.finish_probe(&id, &generation, Err(anyhow!("second")));
        assert_eq!(json_file(&disk).unwrap()[0]["error"], "first");
        peers.exchange_retirements(&local, &json!(["d".repeat(64)])).unwrap();
        assert_eq!(json_file(&disk).unwrap()[0]["error"], "second");
        peers.finish_probe(&id, &generation, Err(anyhow!("before local retirement")));
        assert_eq!(json_file(&disk).unwrap()[0]["error"], "second");
        peers.operate(&json!({"action":"retire","endpoint":other}), &local).unwrap();
        let stored = json_file(&disk).unwrap();
        assert_eq!(stored[0]["error"], "before local retirement");
        assert_eq!(stored[1]["local_retirements"], json!([other]));
        peers.finish_probe(&id, &generation, Err(anyhow!("third")));
        assert_eq!(json_file(&disk).unwrap()[0]["error"], "before local retirement");
        lock(&peers.inner).active.clear();
        peers.close();
        assert_eq!(json_file(&disk).unwrap()[0]["error"], "third");
    }

    #[test]
    fn registry_keeps_pairing_generation_out_of_gossip_and_restores_unknown_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let peer = "b".repeat(64);
        let local =
            json!({"endpoint":"a".repeat(64),"name":"本机","platform":"linux","capabilities":[]});
        let raw = json!([{"endpoint":peer,"name":"别名","ssh_user":"fixture","extension":"preserved",
                        "last_checked":"bad","last_node":{"name":"对端","platform":"darwin","capabilities":[]}}]);
        write_json(&tmp.path().join("nodes.json"), &raw).unwrap();
        let factory: SshFactory = Arc::new(|_, _| bail!("synthetic offline"));
        let peers = Peers::open(tmp.path().into(), 18769, factory.clone()).unwrap();
        let (generation, entry) = peers.pairing(&peer).unwrap();
        assert!(entry["last_checked"].is_null());
        assert_eq!(entry["extension"], "preserved");
        let (rows, digest) = peers.directory(&local, None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(peers.directory_digest(&local).unwrap(), digest);
        assert!(!serde_json::to_string(&rows).unwrap().contains(&generation));
        let update = json!({"action":"save","endpoint":peer,"ssh_user":"other","name":"远端"});
        assert!(peers
            .operate_bound(&update, &local, Some(&Value::Null))
            .is_err());
        peers
            .operate_bound(&update, &local, Some(&Value::from(generation.clone())))
            .unwrap();
        let until = Instant::now() + Duration::from_secs(3);
        while peers.panel()[0]["checking"] == true && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        let (next, entry) = peers.pairing(&peer).unwrap();
        assert_ne!(next, generation);
        assert_eq!(entry["error"], "synthetic offline");
        assert!(peers.ssh(&peer, "other", &generation).is_err());
        assert!(peers
            .with_pairings(&[(peer.clone(), generation)], || Ok(()))
            .is_err());
        peers
            .with_pairings(&[(peer.clone(), next.clone())], || Ok(()))
            .unwrap();
        let persisted = json_file(&tmp.path().join("nodes.json")).unwrap();
        assert_eq!(persisted[0]["ssh_user"], "other");
        assert_eq!(persisted[0]["last_checked"], entry["last_checked"]);
        assert!(fs::read_to_string(tmp.path().join("agent-devices.tsv"))
            .unwrap()
            .contains("\tother\t远端"));
        let forgot = json!({"action":"forget","endpoint":peer});
        peers
            .operate_bound(&forgot, &local, Some(&Value::from(next)))
            .unwrap();
        assert!(peers.pairing(&peer).is_err());
        assert_eq!(peers.directory(&local, None).unwrap().0.len(), 2);
        peers.close();
        assert!(Peers::open(tmp.path().into(), 18769, factory)
            .unwrap()
            .panel()
            .is_empty());
    }
    #[test]
    fn failed_retirement_write_preserves_the_pairing_and_shared_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let peer = "b".repeat(64);
        let replacement = "c".repeat(64);
        let local = json!({"endpoint":"a".repeat(64),"name":"local","platform":"linux","capabilities":[]});
        let node = json!({"name":"peer","platform":"linux","capabilities":[]});
        let disk = tmp.path().join("nodes.json");
        let original = tmp.path().join("original-nodes.json");
        let ssh_config = tmp.path().join(format!("peer-{peer}-fixture.conf"));
        write_json(&disk, &json!([
            {"endpoint":peer,"ssh_user":"fixture","name":"old remark","last_node":node},
            {"endpoint":replacement,"ssh_user":"fixture","name":"","last_node":node,"last_checked":stamp(),"result":{"node":node}}
        ])).unwrap();
        fs::write(&ssh_config, "original config").unwrap();
        let factory: SshFactory = Arc::new(|_, _| bail!("synthetic offline"));
        let peers = Peers::open(tmp.path().into(), 18769, factory.clone()).unwrap();
        let (generation, _) = peers.pairing(&peer).unwrap();
        let (replacement_generation, _) = peers.pairing(&replacement).unwrap();
        let directory = peers.directory(&local, None).unwrap();
        fs::rename(&disk, &original).unwrap();
        fs::create_dir(&disk).unwrap();

        for action in ["retire", "replace"] {
            let request = json!({"action":action,"endpoint":peer,"replacement":replacement,
                "replacement_connection":replacement_generation});
            assert!(peers.operate_bound(&request, &local, Some(&json!(generation))).is_err());
            assert_eq!(peers.pairing(&peer).unwrap().0, generation);
            assert!(peers.pairing(&replacement).unwrap().1.get("replaces").is_none());
            assert_eq!(fs::read_to_string(&ssh_config).unwrap(), "original config");
            assert_eq!(peers.directory(&local, None).unwrap(), directory);
            assert_eq!(peers.exchange_retirements(&local, &json!([])).unwrap()["retired"], json!([]));
        }

        peers.close();
        fs::remove_dir(&disk).unwrap();
        fs::rename(&original, &disk).unwrap();
        let reopened = Peers::open(tmp.path().into(), 18769, factory).unwrap();
        assert!(reopened.pairing(&peer).is_ok());
        assert!(reopened.retirements(&local).unwrap().0.is_empty());
        reopened.close();
    }

    #[test]
    fn retirement_survives_cache_cleanup_failures_and_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let peer = "b".repeat(64);
        let local = json!({"endpoint":"a".repeat(64),"name":"local","platform":"linux","capabilities":[]});
        let node = json!({"name":"peer","platform":"linux","capabilities":[]});
        write_json(&tmp.path().join("nodes.json"), &json!([
            {"endpoint":peer,"ssh_user":"fixture","name":"old","last_node":node}
        ])).unwrap();
        fs::create_dir(tmp.path().join(format!("peer-{peer}-fixture.conf"))).unwrap();
        let index = tmp.path().join("agent-devices.tsv");
        fs::create_dir(&index).unwrap();
        let factory: SshFactory = Arc::new(|_, _| bail!("synthetic offline"));
        let peers = Peers::open(tmp.path().into(), 18769, factory.clone()).unwrap();
        let (generation, _) = peers.pairing(&peer).unwrap();
        assert_eq!(peers.operate_bound(&json!({"action":"retire","endpoint":peer}), &local,
            Some(&json!(generation))).unwrap()["accepted"], true);
        assert!(peers.pairing(&peer).is_err());
        assert_eq!(peers.exchange_retirements(&local, &json!([])).unwrap()["retired"], json!([peer]));
        assert!(lock(&peers.inner).dirty_pairs);
        peers.close();

        fs::remove_dir(&index).unwrap();
        let reopened = Peers::open(tmp.path().into(), 18769, factory).unwrap();
        assert!(reopened.pairing(&peer).is_err());
        reopened.install_devices().unwrap();
        assert_eq!(fs::read_to_string(&index).unwrap(), "");
        assert_eq!(reopened.retirements(&local).unwrap().0, vec![peer]);
        reopened.close();
    }

    #[test]
    fn retired_history_is_separate_and_keeps_other_pairings() {
        let tmp=tempfile::tempdir().unwrap();
        let old="b".repeat(64);
        let new="c".repeat(64);
        let owner="a".repeat(64);
        let local=json!({"endpoint":owner,"name":"local","platform":"linux","capabilities":[]});
        let node=json!({"name":"peer","platform":"linux","capabilities":["terminal.ssh"]});
        write_json(&tmp.path().join("nodes.json"),&json!([
            {"endpoint":old,"ssh_user":"fixture","name":"old remark","last_node":node},
            {"endpoint":new,"ssh_user":"fixture","name":"","last_node":node,"last_checked":stamp(),"result":{"node":node}}
        ])).unwrap();
        let factory:SshFactory=Arc::new(|_,_|bail!("synthetic offline"));
        let peers=Peers::open(tmp.path().into(),18769,factory.clone()).unwrap();
        let (old_generation,_)=peers.pairing(&old).unwrap();
        let (new_generation,_)=peers.pairing(&new).unwrap();
        let (_,before)=peers.retirements(&local).unwrap();
        assert!(peers.operate_bound(&json!({"action":"replace","endpoint":old,"replacement":new,"replacement_connection":"stale"}),&local,Some(&json!(old_generation))).is_err());
        peers.operate_bound(&json!({"action":"replace","endpoint":old,"replacement":new,"replacement_connection":new_generation}),&local,Some(&json!(old_generation))).unwrap();
        assert!(peers.pairing(&old).is_err());
        let (_,entry)=peers.pairing(&new).unwrap();
        assert_eq!(entry["name"],"old remark");
        assert_eq!(entry["replaces"],old);
        let (ids,after)=peers.retirements(&local).unwrap();
        assert_eq!(ids,vec![old.clone()]);
        assert_ne!(before,after);
        let gossip=json!([{"id":old,"name":"stale","platform":"linux","capabilities":[],"revision":99999999}]);
        assert!(!peers.directory(&local,Some(&gossip)).unwrap().0.iter().any(|row|row["id"]==old));
        peers.close();
        let restored=Peers::open(tmp.path().into(),18769,factory).unwrap();
        assert!(!restored.directory(&local,Some(&gossip)).unwrap().0.iter().any(|row|row["id"]==old));
        // An authenticated remote retirement is discovery metadata only.
        restored.exchange_retirements(&local,&json!([new,owner])).unwrap();
        assert!(restored.pairing(&new).is_ok());
        assert_eq!(restored.panel()[0]["directory_retired"],true);
        assert!(restored.retirements(&local).unwrap().0.contains(&owner));
        assert!(restored.directory(&local,None).unwrap().0.iter().any(|row|row["id"]==owner));
        assert!(restored.exchange_retirements(&local,&json!(["invalid"])).is_err());
        restored.close();
    }
}

/// Only remove files whose names match our signed-member SSH file format.
fn cleanup_member_files(state: &Path, members: &[super::mesh::Profile]) -> Result<()> {
    let dir = state.join("mesh");
    if !dir.try_exists()? { return Ok(()); }
    let local = super::mesh::current_profile(state)?;
    let allowed: HashSet<_> = members.iter().map(|p|(p.endpoint.as_str(),p.incarnation.as_str())).collect();
    let valid = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(name) = filename.to_str() else { continue; };
        let parts: Vec<_> = name.strip_suffix(".conf").unwrap_or(name).split('-').collect();
        let expired = match parts.as_slice() {
            ["hosts", id, remote] if !name.ends_with(".conf") && endpoint(id) && valid(remote) => !allowed.contains(&(*id,*remote)),
            ["peer", id, remote, owner] if name.ends_with(".conf") && endpoint(id) && valid(remote) && valid(owner) =>
                !allowed.contains(&(*id,*remote)) || local.as_ref().map(|p|p.incarnation.as_str()) != Some(*owner),
            ["peer", id, remote, binding] if name.ends_with(".conf") && endpoint(id) && valid(remote) && endpoint(binding) =>
                !members.iter().any(|p|p.endpoint==*id && p.incarnation==*remote &&
                    local.as_ref().is_some_and(|me|super::transport::ssh_binding(me,p)==*binding)),
            _ => false,
        };
        if expired && entry.file_type()?.is_file() { fs::remove_file(entry.path())?; }
    }
    Ok(())
}

/// The standalone CLI reads the same membership authority as the resident
/// node. Remaining legacy endpoints must also match an actual saved account.
pub fn cli_members(state: &Path) -> Result<Option<(Vec<super::mesh::Profile>, BTreeSet<String>)>> {
    if super::mesh::domain(state)?.is_none() {
        return Ok(None);
    }
    let mut members = super::mesh::active(state)?;
    let local = super::mesh::current_profile(state)?.context("本机缺少入域身份。")?;
    ensure!(super::mesh::local_member(state)? == local.member, "本机签名身份与入域记录不匹配。");
    if !members.contains(&local) {
        return Ok(Some((vec![], BTreeSet::new())));
    }
    members.retain(|p| p.member != local.member);
    let frozen = state.join("mesh-legacy-candidates.json");
    let mut pending: BTreeSet<String> = if frozen.try_exists()? {
        serde_json::from_value(json_file(&frozen)?)?
    } else {
        BTreeSet::new()
    };
    if !pending.is_empty() {
        for record in super::mesh::history(state)? {
            pending.remove(&record.endpoint);
        }
    }
    Ok(Some((members, pending)))
}

/// Signed remote setting for members. Legacy connections use their existing discovery defaults.
pub(super) fn peer_control_port(entry: &Value) -> Option<u16> {
    u16::try_from(entry["control_port"].as_u64()?).ok().filter(|port| *port != 0)
}
