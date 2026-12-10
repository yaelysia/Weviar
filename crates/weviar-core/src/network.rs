//! One Rust runtime and Iroh endpoint, owned by the platform's node service.
//! The local platform owns admission UX; only verified, anchored ledger data
//! can alter native trust. Android stores this directory under noBackupFilesDir.
use crate::{identity::{self, MemberRef, Profile, SigningIdentity}, iroh_transport::{self, DialHint},
    ledger::{Proof, View}, rpc::{self, Dispatcher, ErrorCode, ReadOnlySnapshot, RpcClient, RpcError, RpcRequest, SnapshotHandler},
    tls::{NativeCredentials, NativeTls, NativeTrust}, tunnel::{self, NativeTunnel, RelayChallenge, RelayRoute}};
use anyhow::{anyhow, ensure, Context, Result};
use iroh::Endpoint;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, BTreeSet}, fs, io::Write, path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}}, time::{Duration, SystemTime, UNIX_EPOCH}};
use tokio::{io::AsyncWriteExt, runtime::Runtime, sync::Mutex as AsyncMutex, task::{JoinHandle, JoinSet}, time::timeout};

const PROOF_LIMIT: usize = 8 * 1024 * 1024;
const CONTROL_CONNECTIONS: usize = 8;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredIdentity {
    version: u8,
    signing_seed: Vec<u8>,
    endpoint_seed: [u8; 32],
    incarnation: String,
    credentials: NativeCredentials,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartOptions {
    #[serde(default)] direct_only: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RelayTarget {
    pub member: MemberRef,
    #[serde(default)] pub direct_addresses: Vec<String>,
    #[serde(default)] pub relay_url: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CallTarget {
    pub member: MemberRef,
    #[serde(default)] pub direct_addresses: Vec<String>,
    #[serde(default)] pub relay_url: Option<String>,
    #[serde(default)] pub via_member: Option<RelayTarget>,
}

struct CachedConnection {
    connection: iroh::endpoint::Connection,
    member: MemberRef,
    client: AsyncMutex<RpcClient>,
    via_member: Option<MemberRef>,
    last_success_ms: AtomicU64,
}

struct Running {
    endpoint: Endpoint,
    server: JoinHandle<()>,
    direct_only: bool,
}

struct RosterState {
    proof: Option<Proof>,
    /// Replaced together with the signed proof after verification. Hot calls
    /// only consult this set; they never reverify the whole history.
    active: BTreeSet<MemberRef>,
}

struct Inner {
    directory: PathBuf,
    identity: SigningIdentity,
    endpoint_seed: [u8; 32],
    credentials: NativeCredentials,
    profile: Profile,
    roster: Mutex<RosterState>,
    trust: NativeTrust,
    handler: Arc<SnapshotHandler>,
    dispatcher: Arc<Dispatcher>,
    running: Mutex<Option<Running>>,
    connections: AsyncMutex<BTreeMap<String, Arc<CachedConnection>>>,
}

pub struct NativeNode {
    runtime: Runtime,
    inner: Arc<Inner>,
    lifecycle: Mutex<()>,
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::getrandom(&mut bytes).map_err(|e| anyhow!("{e}"))?;
    Ok(bytes)
}

fn read_limited(path: &Path, limit: usize) -> Result<Vec<u8>> {
    ensure!(fs::metadata(path)?.len() <= limit as u64, "本地原生状态超过大小限制。");
    let bytes = fs::read(path)?;
    ensure!(bytes.len() <= limit, "本地原生状态超过大小限制。");
    Ok(bytes)
}

fn persist(path: &Path, value: &impl Serialize, create: bool) -> Result<()> {
    let parent = path.parent().context("状态目录无效。")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;
        file.as_file().set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    serde_json::to_writer(&mut file, value)?;
    file.flush()?;
    file.as_file().sync_all()?;
    if create { file.persist_noclobber(path)?; } else { file.persist(path)?; }
    // Android/Linux must persist the rename too before acknowledging an
    // identity or signed roster update.
    #[cfg(unix)] fs::File::open(parent)?.sync_all()?;
    Ok(())
}

pub fn basic_capabilities() -> Vec<Value> {
    vec![
        json!({"id":"device.status","description":"读取节点基础状态","read_only":true}),
        json!({"id":"capabilities.list","description":"查询原生入口已登记能力","read_only":true}),
        json!({"id":"capabilities.describe","description":"读取指定原生能力说明","read_only":true}),
    ]
}

impl NativeNode {
    pub fn open(state_dir: &str, name: &str) -> Result<Arc<Self>> {
        let directory = PathBuf::from(state_dir);
        ensure!(directory.is_absolute(), "原生状态目录必须是应用私有绝对路径。");
        let created = !directory.exists();
        fs::create_dir_all(&directory)?;
        #[cfg(unix)] if created {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(not(unix))] let _ = created;
        let file = directory.join("identity.json");
        let proof_file = directory.join("roster.json");
        if !file.try_exists()? {
            ensure!(!proof_file.try_exists()?, "已有成员名册但本机私有身份丢失，不能自动生成替代身份。");
            let identity = SigningIdentity::generate()?;
            let stored = StoredIdentity { version: 1, signing_seed: identity.seed().to_vec(),
                endpoint_seed: random()?, incarnation: identity::hex(&random::<16>()?),
                credentials: NativeCredentials::generate()? };
            persist(&file, &stored, true)?;
        }
        let stored: StoredIdentity = serde_json::from_slice(&read_limited(&file, 64 * 1024)?)?;
        ensure!(stored.version == 1, "原生身份文件版本不受支持。");
        let seed: [u8; 32] = stored.signing_seed.as_slice().try_into().context("成员签名种子无效。")?;
        let identity = SigningIdentity::from_seed(&seed)?;
        let secret = iroh::SecretKey::from_bytes(&stored.endpoint_seed);
        let member = MemberRef { endpoint: identity::hex(secret.public().as_bytes()),
            member: identity.member(), incarnation: stored.incarnation };
        let profile = Profile::native(member, name.to_owned(), stored.credentials.native_access()?)?;
        let proof: Option<Proof> = if proof_file.exists() {
            Some(serde_json::from_slice(&read_limited(&proof_file, PROOF_LIMIT)?)?)
        } else { None };
        let view = proof.as_ref().map(Proof::verify).transpose()?.unwrap_or_else(View::default);
        let trust = NativeTrust::from_verified_view(&view)?;
        let active = view.active().iter().map(MemberRef::from).collect();
        let handler = Arc::new(SnapshotHandler::new(ReadOnlySnapshot {
            device_status: json!({"name":name,"platform":std::env::consts::OS,"member":MemberRef::from(&profile),
                "resource_metrics":{"supported":false,"reason":"platform_adapter_pending"},"sampled_at_ms":unix_ms()}),
            capabilities: basic_capabilities(),
        }));
        // Android's private app process has one OS identity. A remote request
        // cannot choose an execution account; desktop binds its actual account.
        let account = if cfg!(target_os = "android") { "android-app" } else { "native-process" };
        let dispatcher = Arc::new(Dispatcher::new(account.to_owned(), handler.clone())?);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2)
            .thread_name("weviar-core").enable_all().build()?;
        Ok(Arc::new(Self { runtime, lifecycle: Mutex::new(()), inner: Arc::new(Inner {
            directory, identity, endpoint_seed: stored.endpoint_seed, credentials: stored.credentials,
            profile, roster: Mutex::new(RosterState { proof, active }), trust, handler, dispatcher,
            running: Mutex::new(None), connections: AsyncMutex::new(BTreeMap::new()),
        }) }))
    }

    pub fn start(&self, options_json: &str) -> Result<String> {
        ensure!(options_json.len() <= 4096, "连接配置过大。");
        let options: StartOptions = serde_json::from_str(options_json)?;
        let _guard = self.lifecycle.lock().map_err(|_| anyhow!("核心生命周期不可用。"))?;
        let mut running = self.inner.running.lock().map_err(|_| anyhow!("核心状态不可用。"))?;
        if let Some(active) = running.as_ref() {
            ensure!(active.direct_only == options.direct_only, "连接已运行；更改连接模式前先停止。");
            drop(running);
            return self.status();
        }
        let endpoint = self.runtime.block_on(async {
            timeout(Duration::from_secs(30), iroh_transport::bind(self.inner.endpoint_seed, options.direct_only))
                .await.context("原生 Endpoint 启动超时。")?
        })?;
        let server_endpoint = endpoint.clone();
        let inner = self.inner.clone();
        let server = self.runtime.spawn(async move { serve_endpoint(inner, server_endpoint).await; });
        *running = Some(Running { endpoint, server, direct_only: options.direct_only });
        drop(running);
        self.status()
    }

    pub fn status(&self) -> Result<String> {
        let running = self.inner.running.lock().map_err(|_| anyhow!("核心状态不可用。"))?;
        let endpoint = running.as_ref().map(|r| iroh_transport::address(&r.endpoint));
        let active = self.inner.roster.lock().map_err(|_| anyhow!("名册不可用。"))?
            .active.contains(&MemberRef::from(&self.inner.profile));
        let connections = self.runtime.block_on(async {
            let pool = self.inner.connections.lock().await;
            let mut records = Vec::new();
            for entry in pool.values() {
                let last_success = entry.last_success_ms.load(Ordering::Relaxed);
                records.push(json!({"member":entry.member,"via_member":entry.via_member,
                    "last_success_ms":if last_success == 0 {None} else {Some(last_success)},
                    "paths":iroh_transport::paths(&entry.connection)}));
            }
            records
        });
        Ok(serde_json::to_string(&json!({"profile":self.inner.profile,"running":running.is_some(),
            "membership":if active {"active"} else {"not_active"},"endpoint":endpoint,
            "connections":connections,"sampled_at_ms":unix_ms()}))?)
    }

    /// Local platform admission boundary, not a remotely exposed RPC method.
    /// First adoption must include our exact native identity. Later updates are
    /// merged with existing signed history, never substituted or rolled back.
    pub fn install_roster(&self, proof_json: &str) -> Result<String> {
        ensure!(proof_json.len() <= PROOF_LIMIT, "名册超过大小限制。");
        let incoming: Proof = serde_json::from_str(proof_json)?;
        let incoming_view = incoming.verify()?;
        let mut current = self.inner.roster.lock().map_err(|_| anyhow!("名册不可用。"))?;
        let next = if let Some(prior) = current.proof.as_ref() {
            let mut merged = prior.clone();
            merged.union(&incoming)?;
            merged
        } else {
            ensure!(incoming_view.active().iter().any(|profile|
                profile.same_enrollment(&self.inner.profile)
                    && profile.native_access == self.inner.profile.native_access),
                "接纳名册没有包含本机实际原生身份。");
            incoming
        };
        let view = next.verify()?;
        // Validate every CA before persisting an otherwise valid ledger update.
        NativeTrust::from_verified_view(&view)?;
        persist(&self.inner.directory.join("roster.json"), &next, false)?;
        self.inner.trust.update_verified_view(&view)?;
        let active: BTreeSet<_> = view.active().iter().map(MemberRef::from).collect();
        current.proof = Some(next);
        current.active = active.clone();
        drop(current);
        // A relay is not the end-to-end TLS peer, so it must also revoke the
        // outer connection explicitly. This never waits for the RPC client lock.
        let local_active = active.contains(&MemberRef::from(&self.inner.profile));
        self.runtime.block_on(async {
            self.inner.connections.lock().await.retain(|_, entry| {
                let keep = local_active && active.contains(&entry.member)
                    && entry.via_member.as_ref().is_none_or(|relay| active.contains(relay));
                if !keep { entry.connection.close(0u32.into(), b"member revoked"); }
                keep
            });
        });
        self.status()
    }

    pub fn call(&self, target_json: &str, request_json: &str) -> Result<String> {
        if target_json.len() > 16 * 1024 || request_json.len() > rpc::MAX_REQUEST_BYTES {
            return failed_call("", RpcError::before(ErrorCode::PayloadTooLarge, "原生调用参数超过大小限制。"), None);
        }
        let request: RpcRequest = match serde_json::from_str(request_json) {
            Ok(request) => request,
            Err(_) => return failed_call("", RpcError::before(ErrorCode::InvalidRequest, "原生请求格式无效。"), None),
        };
        let request_id = request.request_id.clone();
        let budget = match request.validate() {
            Ok(budget) => budget,
            Err(error) => return failed_call(&request_id, error, None),
        };
        let target: CallTarget = match serde_json::from_str(target_json) {
            Ok(target) => target,
            Err(_) => return failed_call(&request_id,
                RpcError::before(ErrorCode::InvalidRequest, "原生目标格式无效。"), None),
        };
        if target.member.validate().is_err()
            || target.via_member.as_ref().is_some_and(|relay| relay.member.validate().is_err()) {
            return failed_call(&request_id, RpcError::before(ErrorCode::InvalidRequest, "目标或中转成员标识无效。"), None);
        }
        let key = serde_json::to_string(&(target.member.clone(), target.via_member.as_ref().map(|r|r.member.clone())))?;
        let submitted = AtomicBool::new(false);
        let mut used: Option<Arc<CachedConnection>> = None;
        let result = self.runtime.block_on(async {
            let result = timeout(budget, async {
                check_call_members(&self.inner, &target)?;
                let cached = {
                    let mut pool = self.inner.connections.lock().await;
                    let cached = pool.get(&key).cloned();
                    if cached.as_ref().is_some_and(|entry| entry.connection.close_reason().is_some()) {
                        pool.remove(&key);
                        None
                    } else { cached }
                };
                let connection = match cached {
                    Some(connection) => connection,
                    None => {
                        let candidate = Arc::new(connect(self.inner.clone(), &target).await
                            .map_err(|error| error.downcast_ref::<RpcError>().cloned().unwrap_or_else(||
                                RpcError::before(ErrorCode::ConnectionClosed,
                                    format!("原生连接建立失败，尚未提交请求：{error:#}"))))?);
                        let mut pool = self.inner.connections.lock().await;
                        if let Some(existing) = pool.get(&key) {
                            candidate.connection.close(0u32.into(), b"duplicate native connection");
                            existing.clone()
                        } else if pool.len() >= CONTROL_CONNECTIONS {
                            candidate.connection.close(0u32.into(), b"native connection limit");
                            return Err(RpcError::before(ErrorCode::ConnectionClosed, "原生控制连接已达到上限。"));
                        } else {
                            pool.insert(key.clone(), candidate.clone());
                            candidate
                        }
                    }
                };
                used = Some(connection.clone());
                let mut client = connection.client.lock().await;
                // A waiting request may outlive a relay's enrollment. TLS only
                // knows source/target, so recheck the route before every send.
                check_call_members(&self.inner, &target)?;
                submitted.store(true, Ordering::Relaxed);
                let response = client.call(request).await?;
                if let Err(error) = check_call_members(&self.inner, &target) {
                    return Err(RpcError::unknown(error.code, error.message));
                }
                connection.last_success_ms.store(unix_ms(), Ordering::Relaxed);
                Ok::<_, RpcError>(json!({"response":response,"transport":connection_state(&connection)}))
            }).await;
            match result {
                Ok(result) => result,
                Err(_) if submitted.load(Ordering::Relaxed) =>
                    Err(RpcError::unknown(ErrorCode::DeadlineExceeded, "原生调用超时，结果未知且未自动重放。")),
                Err(_) => Err(RpcError::before(ErrorCode::DeadlineExceeded, "原生调用在提交前超时。")),
            }
        });
        // A deadline while waiting for this connection's client mutex must not
        // close another request that already owns it. Only our submitted call
        // or a revoked route retires the shared connection.
        if result.as_ref().err().is_some_and(|error|
            submitted.load(Ordering::Relaxed) || error.code == ErrorCode::MemberRevoked) {
            if let Some(entry) = &used {
                entry.connection.close(0u32.into(), b"native request interrupted");
                self.runtime.block_on(async {
                    let mut pool = self.inner.connections.lock().await;
                    if pool.get(&key).is_some_and(|current| Arc::ptr_eq(current, entry)) { pool.remove(&key); }
                });
            }
        }
        match result {
            Ok(value) => Ok(serde_json::to_string(&value)?),
            Err(error) => failed_call(&request_id, error, used.as_ref().map(|entry| connection_state(entry))),
        }
    }

    pub fn stop(&self) -> Result<()> {
        let _guard = self.lifecycle.lock().map_err(|_| anyhow!("核心生命周期不可用。"))?;
        let running = self.inner.running.lock().map_err(|_| anyhow!("核心状态不可用。"))?.take();
        self.runtime.block_on(async {
            let mut pool = self.inner.connections.lock().await;
            for entry in pool.values() { entry.connection.close(0u32.into(), b"native node stopped"); }
            pool.clear();
            drop(pool);
            if let Some(active) = running {
                active.server.abort();
                let _ = active.server.await;
                timeout(Duration::from_secs(5), active.endpoint.close()).await
                    .context("Endpoint 正在关闭。")?;
            }
            Ok::<_, anyhow::Error>(())
        })
    }
}

impl Drop for NativeNode { fn drop(&mut self) { let _ = self.stop(); } }

fn failed_call(request_id: &str, error: RpcError, transport: Option<Value>) -> Result<String> {
    Ok(serde_json::to_string(&json!({"response":{"status":"error","protocol":rpc::RPC_PROTOCOL,
        "request_id":request_id,"owner_account":null,"error":error},"transport":transport}))?)
}

fn connection_state(connection: &CachedConnection) -> Value {
    let last_success = connection.last_success_ms.load(Ordering::Relaxed);
    json!({"via_member":connection.via_member,"paths":iroh_transport::paths(&connection.connection),
        "last_success_ms":if last_success == 0 {None} else {Some(last_success)}})
}

fn check_call_members(inner: &Inner, target: &CallTarget) -> std::result::Result<(), RpcError> {
    let roster = inner.roster.lock().map_err(|_| RpcError::before(ErrorCode::Internal, "名册不可用。"))?;
    if !roster.active.contains(&MemberRef::from(&inner.profile)) || !roster.active.contains(&target.member)
        || target.via_member.as_ref().is_some_and(|relay| !roster.active.contains(&relay.member)) {
        return Err(RpcError::before(ErrorCode::MemberRevoked, "本机、目标或中转成员已失效。"));
    }
    Ok(())
}

async fn serve_endpoint(inner: Arc<Inner>, endpoint: Endpoint) {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                if tasks.len() >= 32 { drop(incoming); continue; }
                let inner = inner.clone();
                tasks.spawn(async move {
                    let connection = timeout(Duration::from_secs(15), incoming).await??;
                    let mut stream = timeout(Duration::from_secs(15), iroh_transport::accept_stream(&connection)).await??;
                    let header = timeout(Duration::from_secs(10), tunnel::read_native(&mut stream)).await??;
                    ensure!(header.target == MemberRef::from(&inner.profile), "原生通道目标身份已变化。");
                    let tls = NativeTls::new(MemberRef::from(&inner.profile), &inner.credentials, inner.trust.clone())?;
                    let authenticated = tls.accept(stream, &header.source).await?;
                    rpc::serve(authenticated, inner.dispatcher.clone(), inner.trust.clone()).await
                });
            }
            _ = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

async fn connect(inner: Arc<Inner>, target: &CallTarget) -> Result<CachedConnection> {
    let endpoint = inner.running.lock().map_err(|_| anyhow!("核心状态不可用。"))?
        .as_ref().map(|running| running.endpoint.clone()).context("原生节点尚未启动。")?;
    let local = MemberRef::from(&inner.profile);
    let tls = NativeTls::new(local.clone(), &inner.credentials, inner.trust.clone())?;
    check_call_members(&inner, target)?;
    let hint = if let Some(relay) = &target.via_member {
        DialHint { endpoint: relay.member.endpoint.clone(), direct_addresses: relay.direct_addresses.clone(), relay_url: relay.relay_url.clone() }
    } else {
        DialHint { endpoint: target.member.endpoint.clone(), direct_addresses: target.direct_addresses.clone(), relay_url: target.relay_url.clone() }
    };
    let (connection, mut stream) = iroh_transport::connect(&endpoint, &hint).await?;
    if let Some(relay) = &target.via_member {
        let route = RelayRoute { source: local.clone(), relay: relay.member.clone(), destination: target.member.clone(),
            nonce: identity::hex(&random::<32>()?) };
        route.validate()?;
        stream.write_all(&tunnel::RELAY_MAGIC).await?;
        tunnel::write_frame(&mut stream, &route, tunnel::HEADER_LIMIT).await?;
        let challenge: RelayChallenge = tunnel::read_frame(&mut stream, tunnel::HEADER_LIMIT).await?;
        ensure!(identity::hex_id(&challenge.nonce, 64), "中转挑战无效。");
        identity::verify(&relay.member.member, &tunnel::relay_transcript("relay", &route, &challenge.nonce)?, &challenge.signature)?;
        let signature = inner.identity.sign(&tunnel::relay_transcript("source", &route, &challenge.nonce)?);
        tunnel::write_frame(&mut stream, &signature, tunnel::HEADER_LIMIT).await?;
        ensure!(tunnel::read_frame::<bool, _>(&mut stream, 16).await?, "成员未受理原生中转。");
    }
    tunnel::write_native(&mut stream, &NativeTunnel { version: 1, source: local, target: target.member.clone() }).await?;
    let authenticated = tls.connect(stream, &target.member).await?;
    let client = RpcClient::connect(authenticated, inner.trust.clone()).await?;
    Ok(CachedConnection { connection, member: target.member.clone(), client: AsyncMutex::new(client),
        via_member: target.via_member.as_ref().map(|r|r.member.clone()), last_success_ms: AtomicU64::new(0) })
}
