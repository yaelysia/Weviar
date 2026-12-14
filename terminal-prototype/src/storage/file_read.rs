use super::{
    locations::{self, Location}, native,
    rclone::{self, Env},
    runtime::{now, receipt, records, Host, Runtime, Slot},
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
    sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const MAX_BYTES: u64 = 1024 * 1024;
const CACHE_BYTES: usize = 16 * 1024 * 1024;
const CACHE_ENTRIES: usize = 32;
const CACHE_TTL: Duration = Duration::from_secs(120);
const EXPIRED: &str = "文件读取快照已过期或来源身份已变化，请不带 revision 从头读取。";

#[derive(Clone, PartialEq, Eq)]
struct Key {
    source: String,
    path: String,
    authority: String,
}

struct Snapshot {
    text: Box<str>,
    encoding: &'static str,
    characters: usize,
    size: usize,
    revision: String,
    metadata: Value,
    sampled_at: f64,
}

impl Snapshot {
    fn capture(mut bytes: Vec<u8>, metadata: Value, sampled_at: f64) -> Result<Self> {
        let size = bytes.len();
        let revision = format!("{:x}", Sha256::digest(&bytes));
        let (text, encoding) = match bytes.as_slice() {
            [0xff, 0xfe, rest @ ..] | [0xfe, 0xff, rest @ ..] => {
                ensure!(rest.len() % 2 == 0, "UTF-16 文件在字符中途结束。");
                let little = bytes[0] == 0xff;
                let units = rest.chunks_exact(2).map(|pair| {
                    if little { u16::from_le_bytes([pair[0], pair[1]]) } else { u16::from_be_bytes([pair[0], pair[1]]) }
                });
                let text = char::decode_utf16(units).collect::<Result<String, _>>()
                    .context("文件包含无效的 UTF-16 字符。")?;
                (text, if little { "utf-16le" } else { "utf-16be" })
            }
            _ => {
                if bytes.starts_with(&[0xef, 0xbb, 0xbf]) { bytes.drain(..3); }
                (String::from_utf8(bytes)
                    .context("此文件无法解码为 UTF-8 或带 BOM 的 UTF-16 文本。")?, "utf-8")
            }
        };
        let mut characters = 0;
        for c in text.chars() {
            ensure!(c > '\u{1f}' || matches!(c, '\t' | '\n' | '\r' | '\u{c}'),
                "此文件含有二进制控制字符，无法作为正文读取。");
            characters += 1;
        }
        Ok(Self { text:text.into_boxed_str(), encoding, characters, size, revision, metadata, sampled_at })
    }

    fn page(&self, request: &Value) -> Result<Value> {
        if let Some(expected) = request["revision"].as_str() {
            ensure!(expected == self.revision, "文件内容已变化，请从头读取。");
        }
        let offset = request["offset"].as_u64().unwrap_or(0) as usize;
        let limit = request["limit"].as_u64().unwrap_or(8_000) as usize;
        ensure!(offset <= self.characters, "读取位置超出文件末尾。");
        let end = offset.saturating_add(limit).min(self.characters);
        Ok(json!({ "size":self.size, "encoding":self.encoding, "revision":self.revision, "offset":offset,
            "next_offset":(end < self.characters).then_some(end),
            "text":self.text.chars().skip(offset).take(end - offset).collect::<String>() }))
    }
}

#[derive(Default)]
pub(super) struct Cache {
    entries: Mutex<VecDeque<(Key, Arc<Snapshot>, Instant)>>,
    generation: AtomicUsize,
    slots: AtomicUsize,
}

impl Cache {
    pub fn reap(&self) {
        self.entries.lock().unwrap().retain(|(_, _, touched)| touched.elapsed() < CACHE_TTL);
    }

    pub fn clear(&self) {
        let mut entries = self.entries.lock().unwrap();
        self.generation.fetch_add(1, Ordering::AcqRel);
        entries.clear();
    }

    pub fn forget(&self, source: &str) {
        let mut entries = self.entries.lock().unwrap();
        self.generation.fetch_add(1, Ordering::AcqRel);
        entries.retain(|(key, _, _)| key.source != source);
    }

    fn get(&self, key: &Key, revision: &str) -> Result<Arc<Snapshot>> {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|(_, _, touched)| touched.elapsed() < CACHE_TTL);
        let i = entries.iter().position(|(k, snapshot, _)| k == key && snapshot.revision == revision)
            .context(EXPIRED)?;
        let (key, snapshot, _) = entries.remove(i).unwrap();
        entries.push_back((key, Arc::clone(&snapshot), Instant::now()));
        Ok(snapshot)
    }

    fn insert(&self, key: Key, snapshot: Arc<Snapshot>, generation: usize) -> Result<()> {
        let mut entries = self.entries.lock().unwrap();
        ensure!(self.generation.load(Ordering::Acquire) == generation, "来源授权已变化，请从头读取。");
        entries.retain(|(k, value, touched)| touched.elapsed() < CACHE_TTL
            && !(k == &key && value.revision == snapshot.revision));
        // UTF-16 can expand during decoding; account the retained text, not the
        // source byte count. No raw-byte copy or per-character index is kept.
        let mut used: usize = entries.iter().map(|(_, value, _)| value.text.len()).sum();
        while entries.len() >= CACHE_ENTRIES || used + snapshot.text.len() > CACHE_BYTES {
            let Some((_, old, _)) = entries.pop_front() else { break };
            used -= old.text.len();
        }
        entries.push_back((key, snapshot, Instant::now()));
        Ok(())
    }
}

struct Source {
    key: Key,
    name: String,
    stat: Value,
    metadata: Value,
    local: Option<File>,
}

fn require_peer_connection(location: &Value) -> Result<()> {
    if location["source"].as_str().is_some_and(|source| source.starts_with("peer/")) {
        ensure!(location["connection"].as_str().is_some_and(|value| !value.is_empty()),
            "请保留浏览结果中的设备连接代次。");
    }
    Ok(())
}

fn checked_stat(stat: &Value, location: &Value) -> Result<()> {
    ensure!(stat["IsDir"] == false, "请选择单个普通文件。");
    if let Some(id) = location.get("object_id") {
        ensure!(*id == stat["ID"], "来源项目已变化，请刷新后重新选择。");
    }
    Ok(())
}

fn metadata(stat: &Value) -> Value {
    json!({"id":stat["ID"],"size":stat["Size"],"modified":stat["ModTime"]})
}

fn native_error(error: native::ReadError) -> anyhow::Error {
    match error {
        native::ReadError::Reject(error) => error,
        native::ReadError::Fallback(error) => error.into(),
        native::ReadError::UseRclone => anyhow::anyhow!("此路径需要 Rclone 进行名称转换。"),
    }
}

fn wait_for_copy(job: &Path, timeout: Duration) -> Result<Option<Value>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(row) = receipt(job)? {
            if row["phase"] != "running" {
                return Ok(Some(row));
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(150));
    }
}

impl Runtime {
    fn read_authority(&self, loc: &Location, exe: &Path, env: &Env) -> Result<String> {
        let config = rclone::config_key(exe, env).context("无法核验当前存储配置，请重新浏览。").map(|key| {
            format!("{}:{key}", rclone::stamp(exe).unwrap_or_default())
        })?;
        if let Some(peer) = &loc.peer {
            let key = self.peer_cache_key(peer, &config).context("无法核验当前设备身份，请重新连接。");
            return key.map(|key| format!("{key}:{:?}:{:?}", peer.mesh_member, peer.mesh_incarnation));
        }
        Ok(config)
    }

    fn read_source(&self, host: &impl Host, location: &Value, reading: bool) -> Result<Source> {
        require_peer_connection(location)?;
        ensure!(!self.closed.load(Ordering::Acquire), "节点正在退出。");
        let mut env = Env::new();
        let exe = rclone::program(&self.app);
        let configured = location["source"].as_str().is_some_and(|source| source.starts_with("remote/"));
        let remotes = if configured { self.remotes(exe.as_deref().context("云盘读取需要 Rclone。")?, false)? } else { Vec::new() };
        let loc = locations::resolve(self, host, location, &mut env, &remotes)?;
        let direct = loc.source == "local" && native::plain_local_path(Path::new(&loc.path))
            && exe.as_deref().map_or_else(|| native::local_without_rclone(&env), |exe| native::standard_local(exe, &env));
        if direct {
            // Keep a readable handle only for this call, never in the cache.
            // Permission revocation and replacement are rechecked on every page.
            let path = Path::new(&loc.path);
            let stat = native::stat(path).map_err(native_error)?;
            checked_stat(&stat, location)?;
            let stamp = rclone::stamp(path)?;
            let file = if reading {
                let file = File::open(path).context("无法读取本机文件。")?;
                ensure!(file.metadata()?.is_file()
                    && same_file::Handle::from_file(file.try_clone()?)? == same_file::Handle::from_path(path)?,
                    "文件已变化，请从头读取。");
                Some(file)
            } else { None };
            ensure!(rclone::stamp(path)? == stamp, "文件已变化，请从头读取。");
            let mut meta = metadata(&stat);
            meta["local_stamp"] = json!(stamp);
            let authority = match exe.as_deref() {
                Some(exe) => format!("native:{}", self.read_authority(&loc, exe, &env)?),
                None => "native:default".into(),
            };
            return Ok(Source { key: Key { source:loc.source, path:loc.path, authority },
                name:loc.name, stat, metadata:meta, local:file });
        }
        let exe = exe.context("此路径读取需要 Rclone，请使用包含 Rclone 的织域安装包。")?;
        let authority = self.read_authority(&loc, &exe, &env)?;
        let stat = match native::source_stat(&loc, &env, &exe)? {
            Some(row) => row,
            None => self.rclone_stat(&exe, &env, &loc)?,
        };
        checked_stat(&stat, location)?;
        // Re-resolve SSH/account and member incarnation after the metadata I/O.
        let mut current_env = Env::new();
        let current = locations::resolve(self, host, location, &mut current_env, &remotes)?;
        ensure!(self.read_authority(&current, &exe, &current_env)? == authority,
            "来源授权或配置已变化，请重新浏览。");
        Ok(Source { key: Key { source:loc.source, path:loc.path, authority }, name:loc.name,
            metadata:metadata(&stat), stat, local:None })
    }

    pub(super) fn file_info(&self, host: &impl Host, location: &Value) -> Result<Value> {
        let source = self.read_source(host, location, false)?;
        Ok(json!({ "location":location, "name":source.name, "size":source.stat["Size"],
            "modified":source.stat["ModTime"] }))
    }

    pub(super) fn read_text(&self, host: &impl Host, request: &Value) -> Result<Value> {
        let _slot = Slot::acquire(&self.read_cache.slots, 4, "文件读取繁忙，请稍后重试。")?;
        let generation = self.read_cache.generation.load(Ordering::Acquire);
        let location = &request["location"];
        let source = self.read_source(host, location, true)?;
        ensure!(source.stat["Size"].as_u64().is_some_and(|size| size <= MAX_BYTES),
            "正文读取要求文件大小已知且不超过 1 MiB。");
        ensure!(request["offset"].as_u64().unwrap_or(0) == 0 || request["revision"].is_string(),
            "续读时请保留上一页的 revision，或从头读取。");
        let snapshot = if let Some(revision) = request["revision"].as_str() {
            let snapshot = self.read_cache.get(&source.key, revision)?;
            ensure!(snapshot.metadata == source.metadata, "文件对象或元数据已变化，请从头读取。");
            snapshot
        } else {
            let mut bytes = Vec::new();
            if let Some(file) = &source.local {
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            } else {
                bytes = self.read_remote(host, location)?;
            }
            ensure!(bytes.len() as u64 <= MAX_BYTES, "文件超过 1 MiB，无法直接读取正文。");
            ensure!(source.stat["Size"].as_u64() == Some(bytes.len() as u64),
                "读取期间来源文件大小已变化，请从头读取。");
            let sampled_at = now();
            let current = self.read_source(host, location, true)?;
            ensure!(current.key == source.key && current.metadata == source.metadata,
                "文件对象或来源授权已变化，请从头读取。");
            // Decode and validate once per capture, before retaining a snapshot.
            let snapshot = Arc::new(Snapshot::capture(bytes, source.metadata, sampled_at)?);
            self.read_cache.insert(source.key, Arc::clone(&snapshot), generation)?;
            snapshot
        };
        let mut result = snapshot.page(request)?;
        ensure!(!self.closed.load(Ordering::Acquire)
            && self.read_cache.generation.load(Ordering::Acquire) == generation,
            "来源授权已变化，请从头读取。");
        result["location"] = location.clone();
        result["sampled_at"] = json!(snapshot.sampled_at);
        result["consistency"] = json!("snapshot");
        Ok(result)
    }


    pub(super) fn read_native(&self,host:&impl Host,request:&Value,target:&weviar_core::identity::MemberRef)->Result<Value> {
        let _slot=Slot::acquire(&self.read_cache.slots,4,"文件读取繁忙，请稍后重试。")?;
        let generation=self.read_cache.generation.load(Ordering::Acquire);
        let location=&request["location"];
        let reference:weviar_core::storage::ObjectRef=serde_json::from_value(location["object"].clone())?;
        reference.validate_owner(target)?;
        let endpoint=&target.endpoint;
        let connection=location["connection"].as_str().context("缺少当前连接代次。")?;
        let stat=|| super::native_peer::control(host,location,&rclone::token()?,
            json!({"method":"storage.stat","reference":reference}));
        let metadata=stat()?;
        ensure!(metadata["directory"]==false,"正文读取需要一个普通文件。");
        let size=metadata["size"].as_u64().filter(|s|*s<=MAX_BYTES).context("正文读取要求文件大小已知且不超过 1 MiB。")?;
        ensure!(request["offset"].as_u64().unwrap_or(0)==0 || request["revision"].is_string(),
            "续读时请保留上一页 revision，或从头读取。");
        let limit=request["limit"].as_u64().unwrap_or(8000);
        ensure!(limit>0 && limit<=40000,"正文分页上限为 40000 字符。");
        let key=Key {source:location["source"].as_str().unwrap_or("").into(),path:reference.object_id.clone(),
            authority:serde_json::to_string(&(target,&reference.root,reference.grant_version,connection))?};
        let snapshot=if let Some(revision)=request["revision"].as_str() {
            let found=self.read_cache.get(&key,revision)?;
            ensure!(found.metadata==metadata,"文件对象或元数据已变化，请从头读取。");
            found
        } else {
            let bytes=host.native_read(endpoint,connection,&serde_json::to_value(&reference)?,size)?;
            ensure!(bytes.len() as u64==size && stat()?==metadata,"文件对象或内容长度已变化，请从头读取。");
            let captured=Arc::new(Snapshot::capture(bytes,metadata,now())?);
            self.read_cache.insert(key,Arc::clone(&captured),generation)?;
            captured
        };
        ensure!(!self.closed.load(Ordering::Acquire) && self.read_cache.generation.load(Ordering::Acquire)==generation,
            "来源授权已变化，请从头读取。");
        let mut result=snapshot.page(request)?;
        result["location"]=location.clone();
        result["sampled_at"]=json!(snapshot.sampled_at);
        result["consistency"]=json!("snapshot");
        Ok(result)
    }
    fn read_remote(&self, host: &impl Host, location: &Value) -> Result<Vec<u8>> {
        let stage = tempfile::Builder::new().prefix("storage-read-").tempdir_in(&self.state)?;
        let path = stage.path().to_str().context("本机读取暂存路径无效。")?;
        let (copy, inline) = self.copy_with_limit(host, &json!({
            "source":location, "directory":false, "destination":{"source":"local","path":path},
        }), MAX_BYTES)?;
        let job = self.job(&copy["job"])?;
        let mut timeout = Duration::from_secs(15);
        if location["source"].as_str().is_some_and(|source| source.starts_with("peer/")) {
            timeout += Duration::from_secs(crate::node::mesh_gateway::SSH_CONNECT_TIMEOUT_SECS);
        }
        if let Some(inline) = inline {
            // The same admitted job and owner lease protect this capture.
            // Cleanup/recovery still use the original internal receipt path.
            let result = inline.run(timeout);
            self.finish_read(&job)?;
            return result;
        }
        let completed = match wait_for_copy(&job, timeout) {
            Ok(Some(row)) => row,
            result => {
                let _ = OpenOptions::new().append(true).create(true).open(job.join("cancel"));
                thread::spawn(move || {
                    if !matches!(wait_for_copy(&job, Duration::from_secs(60)), Ok(Some(_))) {
                        // Keep the stage until the worker has actually stopped;
                        // The background sweep recovers it together with the receipt.
                        let _ = stage.keep();
                    }
                });
                result?;
                bail!("织域文件读取超时，已请求停止临时传输。");
            }
        };
        let result = (|| {
            ensure!(completed["phase"] == "complete", "{}", completed["failure"]["message"].as_str().unwrap_or("织域未完成临时传输。"));
            let mut entries = fs::read_dir(stage.path())?;
            let entry = entries.next().transpose()?.context("源文件未传入暂存目录，可能已超过 1 MiB。")?;
            ensure!(entry.file_type()?.is_file() && entries.next().is_none(), "读取结果不是单个普通文件。");
            let mut bytes = Vec::new();
            File::open(entry.path())?.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
            ensure!(bytes.len() as u64 <= MAX_BYTES, "文件超过 1 MiB，无法直接读取正文。");
            Ok(bytes)
        })();
        // Includes failed/partial downloads. Never discard an unsettled receipt.
        self.finish_read(&job)?;
        result
    }

    fn finish_read(&self, job: &Path) -> Result<()> {
        let _jobs = self.jobs.lock().unwrap();
        self.finish_read_locked(job)
    }

    fn finish_read_locked(&self, job: &Path) -> Result<()> {
        let Some(mut row) = receipt(job)? else { return Ok(()) };
        if row["purpose"] != "read" || row["phase"] == "running" {
            return Ok(());
        }
        row["id"] = json!(job.file_name().and_then(|s| s.to_str()).context("读取任务编号无效。")?);
        self.ledger.lock().unwrap().retain(std::slice::from_ref(&row), &self.folder(), now())?;
        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(job.join("worker.lock"))?;
        match lock.try_lock() {
            Err(fs::TryLockError::WouldBlock) => return Ok(()),
            Err(fs::TryLockError::Error(error)) => return Err(error.into()),
            Ok(()) => {},
        }
        drop(lock);
        if let Some(path) = row["destination"]["path"].as_str().map(PathBuf::from) {
            if path.parent() == Some(self.state.as_path())
                && path.file_name().and_then(|s| s.to_str()).is_some_and(|s| s.starts_with("storage-read-")) {
                match fs::remove_dir_all(path) {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
                    _ => {},
                }
            }
        }
        fs::remove_dir_all(job)?;
        Ok(())
    }

    pub(super) fn reap_reads_locked(&self, rows: &[Value], age: Duration) -> Result<()> {
        let cutoff = now() - age.as_secs_f64();
        for row in rows {
            if row["purpose"] == "read" && row["phase"] != "running"
                && row["created"].as_f64().is_some_and(|created| created <= cutoff) {
                self.finish_read_locked(&self.folder().join(row["id"].as_str().context("读取任务编号无效。")?))?;
            }
        }
        Ok(())
    }

    pub(super) fn cancel_reads(&self, source: Option<&str>) {
        let _jobs = self.jobs.lock().unwrap();
        for row in records(&self.folder()).unwrap_or_default() {
            if row["purpose"] == "read" && row["phase"] == "running"
                && source.is_none_or(|source| row["source"]["source"] == source) {
                if let Some(id) = row["id"].as_str() {
                    let _ = OpenOptions::new().append(true).create(true).open(self.folder().join(id).join("cancel"));
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "file_read_tests.rs"]
mod tests;
