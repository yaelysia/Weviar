//! State and integration boundary for the node's storage API.
use super::{cloud, locations, rclone};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct Peer {
    pub endpoint: String,
    pub name: String,
    pub platform: String,
    pub status: String,
    pub connection: String,
    pub can_transfer: bool,
    /// Its `workbench` command starts the storage helper.
    pub native_helper: bool,
    pub mesh_member: Option<String>,
    pub mesh_incarnation: Option<String>,
}

pub trait Host {
    fn native_member(&self, _endpoint: &str, _connection: &str) -> Result<Option<weviar_core::identity::MemberRef>> { Ok(None) }
    fn native_control(&self, _endpoint: &str, _connection: &str, _request_id: &str, _operation: Value) -> Result<Value> {
        bail!("此存储宿主未提供原生成员入口。")
    }
    fn native_read(&self, _endpoint: &str, _connection: &str, _object: &Value, _length: u64) -> Result<Vec<u8>> {
        bail!("此存储宿主未提供原生文件读取。")
    }
    fn device(&self) -> Value;
    fn peers(&self) -> Result<Vec<Peer>>;
    fn ssh(&self, endpoint: &str, connection: &str) -> Result<Vec<String>>;
    fn mkdir_on_peer(&self, id: &str, connection: &str, parent: &str, name: &str) -> Result<()>;
    fn resource_supported(&self,_peer:&Peer)->Result<bool>{Ok(false)}
    fn resource_path_proof(&self,_peer:&Peer)->Result<bool>{Ok(false)}
    fn resource_peer(&self,_peer:&Peer,_op:&str,_params:&Value)->Result<Value>{bail!("目标不支持受管资源占用。")}
    fn resource_member(&self)->Result<Option<super::reservation::MemberRef>>{Ok(None)}
    /// Connect the channel of later resource requests while other checks run.
    fn connect_ahead(&self,_endpoint:&str){}
    fn authorize_copy(
        &self,
        bindings: &[(String, String)],
        start: impl FnOnce() -> Result<Value>,
    ) -> Result<Value>;
}

type Capacities = Mutex<HashMap<String, (String, Instant, Value)>>;

pub struct Runtime {
    pub app: PathBuf,
    pub state: PathBuf,
    prefix: OnceLock<String>,
    pub(super) pool: rclone::Pool,
    pub(super) sftp_paths: super::sftp_path::Pool,
    pub(super) browse_cache: Arc<super::browse::Cache>,
    pub(super) read_cache: super::file_read::Cache,
    pub(crate) starts: Arc<super::starts::Starts>,
    pub(super) ledger: Mutex<cloud::Ledger>,
    remotes: Mutex<Option<(String, Instant, Vec<String>)>>,
    pub(super) cloud_revision: Mutex<Option<(String,String)>>,
    capacities: Arc<Capacities>,
    capacity_slots: AtomicUsize,
    finished: Mutex<std::collections::HashSet<String>>,
    directory_changes: Mutex<std::collections::VecDeque<Value>>,
    dispatch_pruned: Mutex<Option<Instant>>,
    helper_recovery: Arc<AtomicBool>,
    helper_checked: Mutex<Option<Instant>>,
    helper_cursor: AtomicUsize,
    pub(super) jobs: Mutex<()>,
    pub(super) closed: AtomicBool,
    resource_stream: Mutex<Option<super::resource_stream::Server>>,
}

pub(super) fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn valid_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// The worker holds its lock until it has published the terminal receipt.
// A missing or unreadable receipt must not release a live transfer's reservation.
pub(super) fn receipt(folder: &Path) -> Result<Option<Value>> {
    let path = folder.join("job.json");
    let read = || {
        crate::node::json_file(&path).ok().filter(|row| {
            matches!(row["phase"].as_str(), Some("running" | "complete" | "cancelled" | "error"))
        })
    };
    let row = read();
    if row.as_ref().is_some_and(|value| value["phase"] != "running" && value["lifetime_version"] != 1
        && value["failure"]["code"] != "interrupted"
        && value["error"] != "复制进程已中断。已写入的文件保留，可查看文件明细。") { return Ok(row); }
    let lock = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(row.is_some())
        .truncate(false)
        .open(folder.join("worker.lock"))
    {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    match lock.try_lock() {
        Err(std::fs::TryLockError::WouldBlock) => Ok(Some(row.unwrap_or_else(|| {
            json!({"phase":"running", "name":"复制任务（状态暂不可读）"})
        }))),
        Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
        Ok(()) => {
            let Some(mut row) = read() else {
                let mut unknown=json!({"phase":"running","lifetime_version":1,"name":"复制任务（状态暂不可读）"});
                return Ok(super::lifetime::recover(folder,&mut unknown)?.then_some(unknown));
            };
            if (row["lifetime_version"] == 1 && super::lifetime::recover(folder, &mut row)?)
                || (row["lifetime_version"] != 1 && super::lifetime::legacy(folder, &mut row)?) {
                crate::node::write_json(&path, &row)?;
                return Ok(Some(row));
            }
            if row["phase"] == "running"
                && (row["started"].as_bool() == Some(true)
                    || row["attempt_started"].as_f64().or_else(||row["created"].as_f64()).is_some_and(|t| now() - t > 15.0))
            {
                let message = "复制进程已中断。已写入的文件保留，可查看文件明细。";
                row["phase"] = json!(if folder.join("cancel").exists() { "cancelled" } else { "error" });
                row["error"] = json!(message);
                row["failure"] = json!({"code":"interrupted","message":message});
                if row["cloud_month"].as_str().is_some_and(|s| !s.is_empty()) {
                    row["cloud_bytes"] = json!(File::open(folder.join("transfer.log"))
                        .and_then(|f| super::traffic::scan(f, 0, None, 0.0, 0.0, true)).ok().and_then(|s|s.count));
                }
                super::lifetime::persist(&path, &row)?;
            }
            if row["phase"] == "running" && row["lifecycle"] == "finished" { row["lifecycle"] = json!("active"); }
            Ok(Some(row))
        }
    }
}

fn record_at(folder:&Path,id:&str)->Result<Option<Value>>{
    ensure!(valid_id(id),"复制任务编号无效。");
    let Some(mut row) = receipt(&folder.join(id))? else { return Ok(None); };
    if row["phase"] == "error" && row.get("failure").is_none() {
        let message = row["error"].as_str().unwrap_or("Rclone 执行失败。");
        let code = match message {
            "目标已有同名文件，原文件已保留。可改用其他目标目录。" => "conflict",
            "无法确认 SSH 主机密钥。请在设备页核对目标设备和配对后再重试。"
            | "无法确认 SSH 主机密钥。请在设备页核对目标设备的连接身份后重试。" => "host_key",
            "此 Rclone 版本缺少复制所需的临时写入支持。请使用节点随包的 Rclone 或升级 PATH 中的版本。" => "unsupported_version",
            "复制进程已中断。已写入的文件保留，可查看文件明细。" => "interrupted",
            _ => "transfer_failed",
        };
        row["failure"] = json!({"code":code,"message":message});
    }
    row["id"] = json!(id);
    Ok(Some(row))
}

pub(super) fn records(folder: &Path) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    let children = match fs::read_dir(folder) {
        Ok(children) => children,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(rows),
        Err(e) => return Err(e.into()),
    };
    for child in children {
        let child = child?;
        let id = child.file_name().to_string_lossy().into_owned();
        if !valid_id(&id) {
            continue;
        }
        if let Some(row)=record_at(folder,&id)?{rows.push(row);}
    }
    rows.sort_by(|a, b| {
        b["created"]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&a["created"].as_f64().unwrap_or(0.0))
    });
    Ok(rows)
}

impl Runtime {
    pub fn new(app: PathBuf, state: PathBuf) -> Self {
        Self {
            app,
            ledger: Mutex::new(cloud::Ledger::new(&state)),
            state,
            prefix: OnceLock::new(),
            pool: rclone::Pool::default(),
            sftp_paths: Default::default(),
            browse_cache: Default::default(),
            read_cache: Default::default(),
            starts: Default::default(),
            remotes: Mutex::new(None),
            cloud_revision: Mutex::new(None),
            capacities: Arc::default(),
            capacity_slots: AtomicUsize::new(0),
            finished: Mutex::new(Default::default()),
            directory_changes: Mutex::new(Default::default()),
            dispatch_pruned: Mutex::new(None),
            helper_recovery: Arc::default(),
            helper_checked: Mutex::new(None),
            helper_cursor: AtomicUsize::new(0),
            jobs: Mutex::new(()),
            closed: AtomicBool::new(false),
            resource_stream: Mutex::new(None),
        }
    }

    pub(super) fn folder(&self) -> PathBuf {
        self.state.join("storage-transfers")
    }

    // Stable request results outlive the bounded detailed transfer history.
    // Unfinished native jobs retain their directory and per-file resume data.
    pub(super) fn task_record(&self,id:&str)->Result<Option<Value>> {
        if let Some(row)=record_at(&self.folder(),id)? {return Ok(Some(row));}
        let path=self.state.join("storage-transfer-receipts").join(format!("{id}.json"));
        if !path.try_exists()? {return Ok(None);}
        let row=crate::node::json_file(&path)?;
        ensure!(row["id"]==id && matches!(row["phase"].as_str(),Some("complete"|"cancelled"|"error")),
            "原复制任务回执无效。");
        Ok(Some(row))
    }

    pub(super) fn remove_history(&self,old:&[Value])->Result<()> {
        for row in old {
            let id=row["id"].as_str().filter(|id|valid_id(id)).context("复制任务编号无效。")?;
            ensure!(row["phase"]!="running" && (row["mode"]!="native" || row["phase"]=="complete" || row["checkpoint_discarded"]==true),
                "未完成原生任务仍需保留恢复数据。");
            if row["mode"]=="native" || row["original_request"].is_object() {
                let folder=self.state.join("storage-transfer-receipts");
                crate::node::private_directory(&folder)?;
                let mut saved=row.clone();saved["history_pruned"]=json!(true);
                super::lifetime::persist(&folder.join(format!("{id}.json")),&saved)?;
            }
            self.remember_dispatch_terminal(row)?;
            fs::remove_dir_all(self.folder().join(id))?;
        }
        Ok(())
    }
    pub(super) fn alias_prefix(&self) -> Result<&str> {
        if self.prefix.get().is_none() {
            let _ = self.prefix.set(rclone::token()?);
        }
        Ok(self.prefix.get().unwrap())
    }
    pub(crate) fn copy_slots_full(&self) -> Result<bool> {
        Ok(records(&self.folder())?.iter().filter(|j| j["phase"]=="running").nth(1).is_some())
    }
    pub fn copying(&self) -> Result<bool> {
        if records(&self.folder())?.iter().any(|j|j["phase"]=="running"){return Ok(true);}
        if !self.state.join("storage-reservations").is_dir(){return Ok(false);}
        let table=super::reservation::Table::open(&self.state)?;
        table.reap(&self.state,&|g|self.resource_released(g))?;
        table.busy()
    }
    pub fn reap(&self) {
        // Recover workers and settle expired reads in one scan. Progress logs
        // and the panel JSON are only needed on a status request.
        let _ = self.reap_transfers(Duration::from_secs(120));
        if self.state.join("storage-dispatch-in").is_dir(){
            let mut last=self.dispatch_pruned.lock().unwrap();
            if last.is_none_or(|t|t.elapsed()>=Duration::from_secs(60)){
                *last=Some(Instant::now());
                drop(last);
                let _=self.prune_dispatch_inbound();
            }
        }
        self.pool.reap();
        self.sftp_paths.reap();
        self.read_cache.reap();
        if self.state.join("storage-reservations").is_dir() {if let Ok(table)=super::reservation::Table::open(&self.state){let _=table.reap(&self.state,&|g|self.resource_released(g));}}
    }
    pub fn recover_helpers(&self, host: &impl Host) {
        if self.closed.load(Ordering::Acquire) || self.helper_recovery.load(Ordering::Acquire) { return; }
        {
            let mut checked = self.helper_checked.lock().unwrap();
            if checked.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) { return; }
            *checked = Some(Instant::now());
        }
        let Ok(children) = fs::read_dir(self.folder()) else { return };
        // Offline receipts must not occupy the same two retry slots forever.
        let mut children=children.flatten().filter(|entry|valid_id(&entry.file_name().to_string_lossy())).collect::<Vec<_>>();
        children.sort_by_key(|entry|entry.file_name());
        if !children.is_empty() {
            let start=self.helper_cursor.fetch_add(2,Ordering::Relaxed)%children.len();
            children.rotate_left(start);
        }
        let mut requests = Vec::new();
        for entry in children {
            let folder = entry.path();
            let Ok(receipt) = crate::node::json_file(&folder.join("helper.json")) else { continue };
            let Ok(lock) = OpenOptions::new().read(true).write(true).open(folder.join("worker.lock")) else { continue };
            if lock.try_lock().is_err() { continue; }
            let (Some(endpoint),Some(connection)) = (receipt["endpoint"].as_str(),receipt["connection"].as_str()) else { continue };
            // Host::ssh checks current pairing/member authorization, so a
            // retained receipt can never revive a revoked device connection.
            let Ok(mut ssh) = host.ssh(endpoint, connection) else { continue };
            let Some(destination) = ssh.pop() else { continue };
            if ssh.pop().as_deref() != Some("-tt") { continue; }
            ssh.extend(["-T".into(),"-o".into(),"StrictHostKeyChecking=yes".into(),destination]);
            requests.push((folder,ssh,receipt));
            if requests.len() == 2 { break; }
        }
        if requests.is_empty() || self.helper_recovery.swap(true,Ordering::AcqRel) { return; }
        let native = host.peers().unwrap_or_default().into_iter().filter(|peer|peer.native_helper)
            .map(|peer|peer.endpoint).collect::<Vec<_>>();
        let busy = Arc::clone(&self.helper_recovery);
        std::thread::spawn(move || {
            struct Reset(Arc<AtomicBool>);
            impl Drop for Reset { fn drop(&mut self) { self.0.store(false,Ordering::Release); } }
            let _reset = Reset(busy);
            for (folder,ssh,expected) in requests {
                let native = native.iter().any(|endpoint|expected["endpoint"]==*endpoint);
                let _ = super::controller::recover(&folder, &ssh, &expected, native);
                let _ = receipt(&folder);
            }
        });
    }

    pub(crate) fn start_resource_stream(&self)->Result<()>{
        let mut stream=self.resource_stream.lock().unwrap();
        if stream.is_none()&&super::reservation::server().is_some(){
            *stream=Some(super::resource_stream::Server::start(&self.state)?);
        }
        Ok(())
    }
    pub(crate) fn resource_stream_port(&self)->Option<u16>{
        self.resource_stream.lock().unwrap().as_ref().map(|s|s.port())
    }
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.resource_stream.lock().unwrap().take();
        self.read_cache.clear();
        self.browse_cache.clear();
        self.cancel_reads(None);
        self.pool.close();
        self.sftp_paths.close();
    }
    pub fn forget(&self, endpoint: &str) {
        let source = format!("peer/{endpoint}");
        self.read_cache.forget(&source);
        self.browse_cache.forget(&source);
        self.cancel_reads(Some(&source));
        self.pool.forget(&source);
        self.sftp_paths.forget(endpoint);
    }
    /// A remote writer need not have a job in this node's own transfer
    /// table. Invalidate its actual physical directory after the last
    /// managed session ends, then publish a small idempotent UI notification.
    pub(crate) fn resource_released(&self,grant:&super::reservation::Grant){
        if !grant.used{return;}
        for (i,claim) in grant.claims.iter().enumerate().filter(|(_,c)|c.write){
            self.browse_cache.invalidate_native(&claim.path);
            let Some(parent)=claim.path.parent()else{continue;};
            let event=json!({"id":format!("{}:{i}",grant.id),
                "destination":{"source":"local","path":parent},"target":claim.path,"directory":true});
            let mut changes=self.directory_changes.lock().unwrap();
            if !changes.iter().any(|v|v["id"]==event["id"]){
                changes.push_back(event);
                while changes.len()>32{changes.pop_front();}
            }
        }
    }

    pub(crate) fn invalidate(&self, row: &Value) {
        invalidate(&self.browse_cache, &self.capacities, row)
    }
    pub(super) fn wait_for_transfer(&self, mut child: std::process::Child, row: Value) {
        let cache = Arc::clone(&self.browse_cache);
        let capacities = Arc::clone(&self.capacities);
        std::thread::spawn(move || {
            let _ = child.wait();
            invalidate(&cache, &capacities, &row);
        });
    }
    pub fn device_sources(&self, host: &impl Host) -> Result<Vec<Value>> {
        let local = host.device();
        let mut sources = vec![
            json!({"id":"local","name":local["name"],"path":locations::home()?,
            "kind":"local","platform":crate::node::arch().split('-').next(),"status":"online"}),
        ];
        for p in host.peers()? {
            if host.native_member(&p.endpoint, &p.connection)?.is_some() {
                sources.push(json!({"id":format!("peer/{}",p.endpoint),"name":p.name,
                    "path":"","kind":"native","platform":p.platform,"status":p.status,
                    "connection":p.connection,"roots":[],"shortcuts":[],"object_storage":true}));
                continue;
            }
            sources.push(json!({"id":format!("peer/{}",p.endpoint),"name":p.name,"path":"/","kind":"peer",
            "platform":p.platform,"status":p.status,"connection":p.connection,"roots":["/"],"shortcuts":[]}));
        }
        Ok(sources)
    }
    pub(super) fn program(&self) -> Result<PathBuf> {
        rclone::program(&self.app)
            .context("此设备缺少 Rclone，请使用包含 Rclone 的织域安装包，或将 rclone 安装到 PATH。")
    }
    pub(super) fn remotes(&self, exe: &Path, refresh: bool) -> Result<Vec<String>> {
        let env = rclone::Env::new();
        let stamp = rclone::config_key(exe, &env);
        if !refresh {
            if let Some((key, t, names)) = self.remotes.lock().unwrap().as_ref() {
                if Some(key) == stamp.as_ref() && t.elapsed() < Duration::from_secs(10) {
                    return Ok(names.clone());
                }
            }
        }
        let names = rclone::remotes(exe, &env)?;
        if let Some(stamp) = stamp.filter(|s| rclone::config_key(exe, &env).as_ref() == Some(s)) {
            *self.remotes.lock().unwrap() = Some((stamp, Instant::now(), names.clone()));
        }
        Ok(names)
    }

    fn capacity_snapshots(&self, names: &[String], config: Option<&str>) -> Value {
        let cache = self.capacities.lock().unwrap();
        let now = Instant::now();
        let values: serde_json::Map<String, Value> = names
            .iter()
            .filter_map(|name| {
                let (key, expires, value) = cache.get(name)?;
                (Some(key.as_str()) == config).then(|| {
                    let ttl_ms = expires.saturating_duration_since(now).as_millis() as u64;
                    (name.clone(), json!({"value":value,"ttl_ms":ttl_ms}))
                })
            })
            .collect();
        Value::Object(values)
    }

    fn cloud_capacity(&self, exe: &Path, name: &str, refresh: bool) -> Result<Value> {
        let env = rclone::Env::new();
        let key = rclone::config_key(exe, &env);
        if !refresh {
            if let Some((k, t, v)) = self.capacities.lock().unwrap().get(name) {
                if Some(k) == key.as_ref() && *t > Instant::now() {
                    return Ok(v.clone());
                }
            }
        }
        let _slot = Slot::acquire(&self.capacity_slots, 2, "云盘容量查询繁忙，请稍后刷新。")?;
        let data = (|| -> Result<Value> {
            let arg = format!("{name}:");
            let v = if let Some(id) = key.as_deref().filter(|_| rclone::pool_allowed(&env)) {
                self.pool.call(
                    &format!("remote/{name}"),
                    id,
                    exe,
                    &env,
                    "about",
                    &json!({"fs":arg}),
                )?
            } else {
                None
            };
            let v = match v {
                Some(v) => v,
                None => serde_json::from_reader(rclone::query(
                    exe,
                    &env,
                    "about",
                    &[&arg],
                    &["--json", "--retries=1", "--low-level-retries=1"],
                )?)?,
            };
            let quota = cloud::quota_fields(&v)?;
            let mut result = json!({"quota":quota,"sampled_at":now()});
            if quota.as_object().is_some_and(|o| o.is_empty()) {
                result["warning"] = json!("云盘未提供容量数据。");
            }
            Ok(result)
        })();
        let result = data.unwrap_or_else(|error| {
            let cache = self.capacities.lock().unwrap();
            let mut last = cache
                .get(name)
                .filter(|(cached, _, _)| Some(cached) == key.as_ref())
                .map(|(_, _, value)| value.clone())
                .unwrap_or_else(|| json!({"quota":{}}));
            last["warning"] = json!(error.to_string().chars().take(500).collect::<String>());
            if last.get("sampled_at").is_some() {
                last["stale"] = json!(true);
            }
            last
        });
        if let Some(key) = key.filter(|s| rclone::config_key(exe, &env).as_ref() == Some(s)) {
            let mut cache = self.capacities.lock().unwrap();
            if cache.len() >= 64 {
                if let Some(old) = cache
                    .iter()
                    .min_by_key(|(_, (_, t, _))| *t)
                    .map(|(n, _)| n.clone())
                {
                    cache.remove(&old);
                }
            }
            let ttl = if result.get("warning").is_some() {
                30
            } else {
                120
            };
            cache.insert(
                name.into(),
                (
                    key,
                    Instant::now() + Duration::from_secs(ttl),
                    result.clone(),
                ),
            );
        }
        Ok(result)
    }

    pub(super) fn job(&self, id: &Value) -> Result<PathBuf> {
        let id = id
            .as_str()
            .filter(|s| valid_id(s))
            .context("复制任务编号无效。")?;
        let folder = self.folder().join(id);
        ensure!(folder.join("job.json").is_file() || folder.join("worker.lock").is_file(), "找不到复制任务。");
        Ok(folder)
    }

    fn results(&self, request: &Value) -> Result<Value> {
        let folder = self.job(&request["job"])?;
        let mut offset = request
            .get("offset")
            .unwrap_or(&json!(0))
            .as_u64()
            .context("文件明细位置无效。")?;
        let mut rows = Vec::new();
        let mut file = match File::open(folder.join("transfer.log")) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(json!({"entries":[],"next":null}))
            }
            Err(e) => return Err(e.into()),
        };
        file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        loop {
            line.clear();
            let bytes = reader.read_until(b'\n', &mut line)?;
            if bytes == 0 {
                break;
            }
            offset += bytes as u64;
            let Ok(item) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            if item["object"].as_str().is_some_and(|s| !s.is_empty())
                && matches!(item["level"].as_str(), Some("info" | "error" | "critical"))
            {
                rows.push(json!({"name":item["object"],"message":item["msg"].as_str().unwrap_or("").chars().take(500).collect::<String>()}));
                if rows.len() == 100 {
                    return Ok(json!({"entries":rows,"next":offset}));
                }
            }
        }
        Ok(json!({"entries":rows,"next":null}))
    }

    fn project_record(&self,row:&mut Value)->Result<()>{
        if row["mode"]=="native" {row["task_scope"]=json!("local");}
        if let Some(fields) = row.as_object_mut() {
            fields.remove("source_identity");
            fields.remove("target_identity");
            fields.remove("source_proof_parent");
        }
        if row["phase"] != "running" {return Ok(());}
        let job = self.folder().join(row["id"].as_str().unwrap_or(""));
        if let Ok(mut file) = File::open(job.join("transfer.log")) {
            let len = file.seek(SeekFrom::End(0))?;
            let offset = row["progress_offset"].as_u64().unwrap_or_default().min(len);
            file.seek(SeekFrom::Start(len.saturating_sub(32768).max(offset)))?;
            let mut bytes = Vec::new();
            file.take(32768).read_to_end(&mut bytes)?;
            for line in bytes.rsplit(|&b| b == b'\n') {
                let Ok(event) = serde_json::from_slice::<Value>(line) else {
                    continue;
                };
                if let Some(stats) = (if row["mode"] == "native" && event["nativeStats"].is_object() {
                    &event["nativeStats"]
                } else { &event["stats"] }).as_object() {
                    row["bytes"] = stats.get("bytes").cloned().unwrap_or(json!(0));
                    row["total"] = stats.get("totalBytes").cloned().unwrap_or(json!(0));
                    row["speed"] = stats.get("speed").cloned().unwrap_or(Value::Null);
                    if row["mode"] == "segmented" && matches!(event["weviaStage"].as_str(), Some("segments" | "verify")) {
                        row["stage"] = event["weviaStage"].clone();
                        row["confirmed_bytes"] = event["stats"]["confirmedBytes"].clone();
                        row["retry_bytes"] = event["stats"]["retryBytes"].clone();
                        if let Some(bytes) = event["stats"]["assistedBytes"].as_u64() {
                            row["assisted_bytes"] = json!(bytes);
                        }
                    } else if matches!(event["weviaStage"].as_str(), Some("upload" | "materialize")) {
                        row["stage"] = event["weviaStage"].clone();
                    }
                    break;
                }
            }
        }
        if job.join("archive.sent").is_file() {
            row["stage"] = json!("materialize");
        }
        Ok(())
    }

    /// A task-specific lookup should not parse every transfer log or be
    /// blocked by an unrelated damaged historical receipt.
    pub(crate) fn task_snapshot(&self,id:&str)->Result<Option<Value>>{
        let Some(mut row)=self.task_record(id)? else{return Ok(None);};
        if row["purpose"]=="read"{return Ok(None);}
        if row["phase"]!="running"{
            let mut finished=self.finished.lock().unwrap();
            if !finished.contains(id){
                self.remember_dispatch_terminal(&row)?;
                self.invalidate(&row);
                finished.insert(id.to_owned());
            }
        }
        self.project_record(&mut row)?;
        Ok(Some(row))
    }

    fn observe_finished(&self, jobs: &[Value]) -> Result<()> {
        let mut finished = self.finished.lock().unwrap();
        let mut current = std::collections::HashSet::new();
        for row in jobs.iter().filter(|j| j["phase"] != "running" && j["purpose"] != "read") {
            if let Some(id) = row["id"].as_str() {
                if !finished.contains(id) {
                    self.remember_dispatch_terminal(row)?;
                    self.invalidate(row);
                }
                current.insert(id.to_owned());
            }
        }
        *finished = current;
        Ok(())
    }

    pub(super) fn reap_transfers(&self, read_age: Duration) -> Result<()> {
        let guard = self.jobs.lock().unwrap();
        let rows = records(&self.folder())?;
        let cleanup = self.reap_reads_locked(&rows, read_age);
        drop(guard);
        self.observe_finished(&rows)?;
        cleanup
    }

    pub fn status(&self) -> Result<Value> {
        let mut jobs = records(&self.folder())?;
        jobs.retain(|row| row["purpose"] != "read");
        self.observe_finished(&jobs)?;
        for row in &mut jobs {self.project_record(row)?;}
        let mut status = json!({"directory_changes":*self.directory_changes.lock().unwrap()});
        status["jobs"] = Value::Array(jobs);
        Ok(status)
    }

    pub fn operate(&self, host: &impl Host, request: &Value) -> Result<Value> {
        self.recover_helpers(host);
        if let Some(result) = super::native_peer::operate(self, host, request)? { return Ok(result); }
        match request["action"].as_str() {
            Some("storage-mkdir") => self.mkdir(host, request),
            Some("storage-browse") => self.browse(host, request),
            Some("storage-copy") => self.copy(host, request),
            Some("storage-file-info") => self.file_info(host, &request["location"]),
            Some("storage-file-read") => self.read_text(host, request),
            Some("storage-sources") => {
                let mut sources = self.device_sources(host)?;
                sources[0]["roots"] = json!(locations::roots());
                sources[0]["shortcuts"] = json!(locations::shortcuts(&locations::home()?));
                let Some(exe) = rclone::program(&self.app) else {
                    return Ok(
                        json!({"available":sources.iter().any(|s|s["kind"]=="native"),"sources":sources,
                            "warning":"此设备缺少 Rclone；云盘与 SSH 存储需安装后使用，原生对象存储不受影响。"}),
                    );
                };
                let mut warning = String::new();
                match self.remotes(&exe, request["refresh"].as_bool() == Some(true)) {
                    Ok(names) => {
                        for n in names {
                            sources.push(json!({"id":format!("remote/{n}"),"name":n,"path":"","kind":"remote","status":"configured","roots":[""],"shortcuts":[]}));
                        }
                    }
                    Err(e) => warning = e.to_string(),
                }
                Ok(json!({"available":true,"sources":sources,"warning":warning}))
            }
            Some("storage-cloud-summary") => {
                let exe = self.program()?;
                let names = self.remotes(&exe, false)?;
                let folder = self.folder();
                let mut summary = self
                    .ledger
                    .lock()
                    .unwrap()
                    .summary(&names, &records(&folder)?, &folder, now())?;
                let config = rclone::config_key(&exe, &rclone::Env::new());
                summary["capacities"] = self.capacity_snapshots(&names, config.as_deref());
                Ok(summary)
            }
            Some(op @ ("storage-cloud-capacity" | "storage-cloud-policy")) => {
                let name = request["remote"]
                    .as_str()
                    .filter(|s| rclone::valid_remote(s))
                    .context("找不到这个 Rclone 云盘。")?;
                let exe = self.program()?;
                ensure!(
                    self.remotes(&exe, false)?.iter().any(|n| n == name),
                    "找不到这个 Rclone 云盘。"
                );
                if let Some(revision)=request["cloud_revision"].as_str() {
                    self.check_cloud_revision(&exe,revision)?;
                }
                if op == "storage-cloud-policy" {
                    self.ledger.lock().unwrap().save(name, &request["policy"])?;
                    Ok(json!({"accepted":true}))
                } else {
                    let refresh = request
                        .get("refresh")
                        .map_or(Some(false), Value::as_bool)
                        .context("容量刷新参数无效。")?;
                    self.cloud_capacity(&exe, name, refresh)
                }
            }
            Some("storage-status") => self.status(),
            Some("storage-transfer-record") => self.transfer_record(request),
            Some("storage-results") => {self.verify_transfer_owner(request)?;self.results(request)},
            Some("storage-discard") => {
                self.verify_transfer_owner(request)?;
                super::native_transfer::discard(self,request)
            }
            Some("storage-cancel") => {
                self.verify_transfer_owner(request)?;
                // A resumed native worker reuses the same directory and clears
                // the previous cancel marker under this admission lock.
                let _jobs = self.jobs.lock().unwrap();
                let job = self.job(&request["job"])?;
                let row = receipt(&job)?.context("找不到复制任务。")?;
                if !request["attempt"].is_null() {
                    let attempt = request["attempt"].as_u64().context("复制尝试编号无效。")?;
                    ensure!(row["mode"] == "native" && row["attempt"].as_u64().unwrap_or(0) == attempt,
                        "任务已重新启动，请刷新后核对。");
                }
                if row["phase"] == "running" {
                    OpenOptions::new()
                        .append(true)
                        .create(true)
                        .open(job.join("cancel"))?;
                }
                Ok(json!({"accepted":true}))
            }
            _ => bail!("未知存储操作。"),
        }
    }
}

fn invalidate(cache: &super::browse::Cache, capacities: &Capacities, row: &Value) {
    if row["purpose"] == "read" {
        return;
    }
    cache.invalidate(row);
    let mut capacities = capacities.lock().unwrap();
    for (remote, _) in cloud::scope(&row["source"], &row["destination"]) {
        capacities.remove(remote);
    }
}

pub(super) struct Slot<'a>(&'a AtomicUsize);
impl<'a> Slot<'a> {
    pub fn acquire(n: &'a AtomicUsize, limit: usize, message: &str) -> Result<Self> {
        if n.fetch_add(1, Ordering::AcqRel) >= limit {
            n.fetch_sub(1, Ordering::AcqRel);
            bail!("{}", message);
        }
        Ok(Self(n))
    }
}
impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_task_lookup_is_scoped_and_ignores_unrelated_receipts() -> Result<()> {
        let first=tempfile::tempdir()?;
        let other=tempfile::tempdir()?;
        let runtime=Runtime::new(first.path().into(),first.path().into());
        let other_runtime=Runtime::new(other.path().into(),other.path().into());
        let id="a".repeat(32);
        let job=runtime.folder().join(&id);
        fs::create_dir_all(&job)?;
        let request=json!({"source":{"source":"local","path":"/fixture"},
            "destination":{"object":{"object_id":"original"}}});
        fs::write(job.join("job.json"),serde_json::to_vec(&json!({"phase":"cancelled","mode":"native",
            "native_request":request,"source_identity":"private","created":1,
            "task_owner":{"device":"original-device","account":"original-account"}}))?)?;
        let damaged=runtime.folder().join("b".repeat(32));
        fs::create_dir_all(&damaged)?;
        fs::write(damaged.join("job.json"),b"{")?;
        fs::create_dir(damaged.join("worker.lock"))?;
        assert!(records(&runtime.folder()).is_err());
        let selected=runtime.task_snapshot(&id)?.unwrap();
        assert_eq!(selected["id"],id);
        assert_eq!(selected["native_request"],request);
        assert_eq!(selected["task_owner"]["account"],"original-account");
        assert!(selected.get("source_identity").is_none());
        assert!(other_runtime.task_snapshot(&id)?.is_none());
        assert!(runtime.task_snapshot("../outside").is_err());
        Ok(())
    }

    #[test]
    fn native_resume_is_local_and_gets_its_own_spawn_window() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let rt = Runtime::new(temp.path().into(), temp.path().into());
        let job = rt.folder().join("e".repeat(32));
        fs::create_dir_all(&job)?;
        let mut row = json!({"mode":"native","owner_device":"this-device","attempt":2,
            "phase":"running","lifetime_version":1,"created":1,"attempt_started":now()});
        let log=job.join("transfer.log");
        let previous=br#"{"nativeStats":{"bytes":400}}"#;
        fs::write(&log,previous)?;
        row["progress_offset"]=json!(previous.len());
        let path = job.join("job.json");
        super::super::lifetime::persist(&path,&row)?;
        let status = rt.status()?;
        assert_eq!(status["jobs"][0]["phase"],"running");
        assert_eq!(status["jobs"][0]["task_scope"],"local");
        assert!(status["jobs"][0]["bytes"].is_null());
        let mut data=previous.to_vec();
        data.extend_from_slice(br#"{"nativeStats":{"bytes":9}}"#);
        fs::write(&log,data)?;
        assert_eq!(rt.status()?["jobs"][0]["bytes"],9);
        row["attempt_started"] = json!(now()-16.0);
        super::super::lifetime::persist(&path,&row)?;
        assert_eq!(rt.status()?["jobs"][0]["failure"]["code"],"interrupted");
        Ok(())
    }

    #[test]
    fn background_recovery_settles_reads_and_keeps_progress_for_status() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let rt = Runtime::new(temp.path().into(), temp.path().into());
        let job = |id: char, row: Value| -> Result<PathBuf> {
            let path = rt.folder().join(id.to_string().repeat(32));
            fs::create_dir_all(&path)?;
            fs::write(path.join("job.json"), serde_json::to_vec(&row)?)?;
            Ok(path)
        };
        let read = job('a', json!({"purpose":"read","phase":"complete","created":1}))?;
        let copy = job('b', json!({"phase":"running","created":now(),"started":true,
            "lifetime_version":1,"source_identity":"private"}))?;
        let worker = File::create(copy.join("worker.lock"))?;
        worker.lock()?;
        fs::write(copy.join("transfer.log"), b"{\"stats\":{\"bytes\":27,\"totalBytes\":53}}\n")?;
        rt.reap();
        assert!(!read.exists());
        let status = rt.status()?;
        let jobs = status["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0]["bytes"], 27);
        assert!(jobs[0].get("source_identity").is_none());
        drop(worker);
        rt.reap();
        assert_eq!(crate::node::json_file(&copy.join("job.json"))?["failure"]["code"], "interrupted");
        assert!(rt.finished.lock().unwrap().contains(&"b".repeat(32)));
        Ok(())
    }

    #[test]
    fn internal_read_does_not_invalidate_cloud_capacity() {
        let runtime = Runtime::new(PathBuf::new(), PathBuf::new());
        runtime.capacities.lock().unwrap().insert("fixture".into(),
            ("config".into(), Instant::now() + Duration::from_secs(60), json!({"quota":{"free":42}})));
        let mut row = json!({"purpose":"read","source":{"source":"remote/fixture"},
            "destination":{"source":"local","path":"/stage"},"target":"/stage/file"});
        runtime.invalidate(&row);
        assert!(runtime.capacities.lock().unwrap().contains_key("fixture"));
        row.as_object_mut().unwrap().remove("purpose");
        runtime.invalidate(&row);
        assert!(!runtime.capacities.lock().unwrap().contains_key("fixture"));
    }

    #[test]
    fn capacity_summary_reuses_fresh_and_expired_samples_for_current_config() {
        let runtime = Runtime::new(PathBuf::new(), PathBuf::new());
        let now = Instant::now();
        let sample = json!({"quota":{"free":0},"sampled_at":123.0});
        {
            let mut cache = runtime.capacities.lock().unwrap();
            let fresh_until = now + Duration::from_secs(60);
            cache.insert("fresh".into(), ("current".into(), fresh_until, sample.clone()));
            cache.insert("expired".into(), ("current".into(), now, sample.clone()));
            cache.insert("changed".into(), ("old".into(), fresh_until, sample.clone()));
            cache.insert("removed".into(), ("current".into(), now, sample.clone()));
        }
        let names = ["fresh", "expired", "changed"].map(str::to_owned);
        let snapshot = runtime.capacity_snapshots(&names, Some("current"));
        assert_eq!(snapshot["fresh"]["value"], sample);
        assert!(snapshot["fresh"]["ttl_ms"].as_u64().unwrap() > 0);
        assert_eq!(snapshot["expired"]["value"], sample);
        assert_eq!(snapshot["expired"]["ttl_ms"], 0);
        assert_eq!(snapshot.as_object().unwrap().len(), 2);
        assert_eq!(runtime.capacity_snapshots(&names, None), json!({}));
    }
}
