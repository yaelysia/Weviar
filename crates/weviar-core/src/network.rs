//! One Rust runtime and Iroh endpoint, owned by the platform's node service.
//! The local platform owns admission UX; only verified, anchored ledger data
//! can alter native trust. Android stores this directory under noBackupFilesDir.
use crate::{identity::{self, MemberRef, Profile, SigningIdentity}, iroh_transport::{self, DialHint},
    ledger::{Proof, View}, rpc::{self, Dispatcher, ErrorCode, ReadOnlySnapshot, RpcClient, RpcError, RpcRequest, SnapshotHandler},
    tls::{NativeCredentials, NativeTls, NativeTrust}, tunnel::{self, NativeTunnel}};
use anyhow::{anyhow, ensure, Context, Result};
use iroh::Endpoint;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, BTreeSet}, fs, io::Write, path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}}, time::{Duration, SystemTime, UNIX_EPOCH}};
use tokio::{io::AsyncReadExt, runtime::Runtime, sync::Mutex as AsyncMutex, task::{JoinHandle, JoinSet}, time::timeout};

mod diagnostics;
mod links;
mod membership;
mod storage;
mod android_control;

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
    network: u64,
    epoch: u64,
    connection: iroh::endpoint::Connection,
    member: MemberRef,
    client: AsyncMutex<RpcClient>,
    via_member: Option<MemberRef>,
    last_success_ms: AtomicU64,
}

// A route change evicts only the pool's reference. An already submitted
// single-stream call still owns its connection until its receipt arrives.
impl Drop for CachedConnection {
    fn drop(&mut self) { links::close_legacy(&self.connection); }
}

struct Running {
    epoch: u64,
    endpoint: iroh_transport::Dialer,
    server: JoinHandle<()>,
    membership_worker: JoinHandle<()>,
    direct_only: bool,
}

#[derive(Clone)]
struct RunLease {
    direct_only: bool,
    network: u64,
    epoch: u64,
    endpoint: iroh_transport::Dialer,
}

struct RosterState {
    wire_digest: std::sync::OnceLock<String>,
    proof: Option<Proof>,
    /// Replaced together with the signed proof after verification. Hot calls
    /// only consult this set; they never reverify the whole history.
    active: BTreeSet<MemberRef>,
    view: View,
}

struct Inner {
    directory: PathBuf,
    identity: SigningIdentity,
    endpoint_seed: [u8; 32],
    credentials: NativeCredentials,
    profile: Profile,
    roster: Mutex<RosterState>,
    membership: membership::Membership,
    trust: NativeTrust,
    handler: Arc<SnapshotHandler>,
    dispatcher: Arc<Dispatcher>,
    running: Mutex<Option<Running>>,
    run_epoch: AtomicU64,
    network_change_count: AtomicU64,
    last_network_change_ms: AtomicU64,
    diagnostics: Arc<diagnostics::Diagnostics>,
    links: links::Links,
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
        let capabilities = basic_capabilities();
        let capability_ids: Vec<_> = capabilities.iter().filter_map(|value|value["id"].as_str()).collect();
        let handler = Arc::new(SnapshotHandler::new(ReadOnlySnapshot {
            device_status: json!({"name":name,"platform":std::env::consts::OS,"member":MemberRef::from(&profile),
                "endpoint":profile.endpoint,"capabilities":capability_ids,
                "resources":{},"unsupported":{"platform_metrics":"not_sampled"},"sampled_at_ms":unix_ms()}),
            capabilities,
        }));
        // Android's private app process has one OS identity. A remote request
        // cannot choose an execution account; desktop binds its actual account.
        let account = if cfg!(target_os = "android") { "android-app" } else { "native-process" };
        let dispatcher = Arc::new(Dispatcher::new(account.to_owned(), handler.clone())?);
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2)
            .thread_name("weviar-core").enable_all().build()?;
        let membership = membership::Membership::open(&directory)?;
        Ok(Arc::new(Self { runtime, lifecycle: Mutex::new(()), inner: Arc::new(Inner {
            directory, identity, endpoint_seed: stored.endpoint_seed, credentials: stored.credentials,
            profile, roster: Mutex::new(RosterState { proof, active, view, wire_digest: Default::default() }), membership, trust, handler, dispatcher,
            running: Mutex::new(None), run_epoch: AtomicU64::new(0),
            network_change_count: AtomicU64::new(0), last_network_change_ms: AtomicU64::new(0),
            diagnostics: Arc::new(diagnostics::Diagnostics::default()),
            links: links::Links::default(),
            connections: AsyncMutex::new(BTreeMap::new()),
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
            timeout(Duration::from_secs(30), iroh_transport::bind_node(self.inner.endpoint_seed, options.direct_only, &self.inner.directory))
                .await.context("原生 Endpoint 启动超时。")?
        })?;
        let epoch = self.inner.run_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        let serving = endpoint.clone();
        let inner = self.inner.clone();
        let server = self.runtime.spawn(async move {
            let carrier = async {
                if let Some(path) = &serving.direct {
                    serve_endpoint(inner.clone(), path.carrier().clone(), None, epoch).await;
                }
            };
            tokio::join!(serve_endpoint(inner.clone(), serving.endpoint.clone(), serving.direct.clone(), epoch), carrier);
        });
        let membership_worker = self.runtime.spawn(membership::run(self.inner.clone(), endpoint.clone()));
        *running = Some(Running { epoch, endpoint, server, membership_worker, direct_only: options.direct_only });
        drop(running);
        membership::network_changed(&self.inner)?;
        self.status()
    }

    pub fn status(&self) -> Result<String> {
        // Never hold the synchronous lifecycle-state lock while awaiting the
        // connection pool. Calls and stop may need both in the other order.
        let (running, endpoint, connectivity) = {
            let running = self.inner.running.lock().map_err(|_| anyhow!("核心状态不可用。"))?;
            let endpoint = running.as_ref().map(|r| iroh_transport::address(&r.endpoint));
            let connectivity = running.as_ref().map(|r| json!({"run_epoch":r.epoch,
                "direct_only":r.direct_only, "direct":direct_report(&r.endpoint), "relay":iroh_transport::relay_status(&r.endpoint),
                "network_change_notifications":self.inner.network_change_count.load(Ordering::Relaxed),
                "last_network_change_ms":self.inner.last_network_change_ms.load(Ordering::Relaxed)}));
            (running.is_some(), endpoint, connectivity)
        };
        let active = self.inner.roster.lock().map_err(|_| anyhow!("名册不可用。"))?
            .active.contains(&MemberRef::from(&self.inner.profile));
        let connections = self.runtime.block_on(async {
            let pool = self.inner.connections.lock().await;
            let mut records = Vec::new();
            for entry in pool.values() {
                let last_success = entry.last_success_ms.load(Ordering::Relaxed);
                records.push(json!({"member":entry.member,"via_member":entry.via_member,"run_epoch":entry.epoch,
                    "last_success_ms":if last_success == 0 {None} else {Some(last_success)},
                    "paths":iroh_transport::paths(&entry.connection)}));
            }
            records
        });
        let membership = membership::status(&self.inner)?;
        Ok(serde_json::to_string(&json!({"profile":self.inner.profile,"running":running,
            "membership":if active {"active"} else {"not_active"},"endpoint":endpoint,
            "admission":membership["admission"],"members":membership["members"],"sync":membership["sync"],
            "connectivity":connectivity,"connections":connections,
            "connection_diagnostics":self.inner.diagnostics.snapshot(),
            "device_status":self.inner.handler.device_status()?,"sampled_at_ms":unix_ms()}))?)
    }

    /// Android's native network monitor has no OS callbacks. The platform
    /// forwards default-network changes; Iroh owns route refresh and recovery.
    /// This acknowledges a notification, not successful connectivity.
    pub fn network_changed(&self) -> Result<String> {
        let lease = running_lease(&self.inner)?;
        let Some(lease) = lease else {
            return Ok(json!({"submitted":false,"running":false,
                "run_epoch":self.inner.run_epoch.load(Ordering::Acquire),"sampled_at_ms":unix_ms()}).to_string());
        };
        self.runtime.block_on(async {
            if let Some(path) = &lease.endpoint.direct { path.network_changed(); }
            timeout(Duration::from_secs(3), lease.endpoint.network_change()).await
                .context("网络变化通知尚未提交。")
        })?;
        let current = epoch_is_current(&self.inner, lease.epoch);
        if current {
            self.inner.network_change_count.fetch_add(1, Ordering::Relaxed);
            self.inner.last_network_change_ms.store(unix_ms(), Ordering::Relaxed);
            membership::network_changed(&self.inner)?;
        }
        Ok(json!({"submitted":current,"running":current,"run_epoch":lease.epoch,
            "sampled_at_ms":unix_ms()}).to_string())
    }

    /// Merge sampled platform sections only. Identity, membership, execution
    /// account, catalogue and transport state remain owned by this Rust core.
    pub fn update_platform_status(&self, status_json: &str) -> Result<String> {
        ensure!(status_json.len() <= 64 * 1024, "平台状态超过大小限制。");
        let value: Value = serde_json::from_str(status_json)?;
        let fields = value.as_object().context("平台状态必须是 JSON 对象。")?;
        for (key, value) in fields {
            ensure!(matches!(key.as_str(), "device" | "battery" | "network" | "screen" | "resources" | "unsupported" | "sampled_at_ms"),
                "平台状态不能改写字段：{key}");
            if key == "sampled_at_ms" {
                ensure!(value.as_u64().is_some(), "平台采样时间必须是毫秒整数。");
            } else if key == "unsupported" {
                ensure!(value.is_object() || value.is_array(), "不支持项必须为对象或数组。");
            } else {
                ensure!(value.is_object(), "平台状态分区必须为对象：{key}");
            }
        }
        let status = self.inner.handler.merge_device_status(fields.clone())?;
        membership::platform_changed(&self.inner, &status);
        Ok(json!({"updated":true,"device_status":status}).to_string())
    }

    /// Local platform admission boundary, not a remotely exposed RPC method.
    /// First adoption must include our exact native identity. Later updates are
    /// merged with existing signed history, never substituted or rolled back.
    pub fn install_roster(&self, proof_json: &str) -> Result<String> {
        ensure!(proof_json.len() <= PROOF_LIMIT, "名册超过大小限制。");
        let incoming: Proof = serde_json::from_str(proof_json)?;
        self.runtime.block_on(membership::install(self.inner.clone(), incoming))?;
        self.status()
    }

    pub fn request_join(&self) -> Result<String> {
        membership::request_join(&self.inner)?;
        self.status()
    }

    pub fn cancel_join_request(&self) -> Result<String> {
        membership::cancel_join_request(&self.inner)?;
        self.status()
    }

    pub fn refresh_membership(&self) -> Result<String> {
        self.runtime.block_on(membership::refresh(self.inner.clone()))?;
        self.status()
    }

    /// Rust-local desktop/acceptance entry. Android's public FFI does not
    /// expose admission of other members or access to this node's signer.
    pub fn accept_join(&self, code: &str, hint_json: &str) -> Result<String> {
        let result = self.runtime.block_on(membership::admit(self.inner.clone(), code, hint_json))?;
        Ok(serde_json::to_string(&result)?)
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
        // Observation/input can wait for Android callbacks. Close must be able
        // to reach the same peer while either call still owns its HTTP stream.
        let independent = matches!(&request.operation, rpc::RpcOperation::Android {
            operation: crate::android_control::AndroidOperation::Inspect { .. }
                | crate::android_control::AndroidOperation::Execute { .. }
                | crate::android_control::AndroidOperation::Close { .. }
        });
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
        let Some(lease) = running_lease(&self.inner)? else {
            return failed_call(&request_id, RpcError::before(ErrorCode::ConnectionClosed, "原生节点尚未启动。"), None);
        };
        let key = serde_json::to_string(&target)?;
        let submitted = AtomicBool::new(false);
        let mut used: Option<Arc<CachedConnection>> = None;
        let mut trace = self.inner.diagnostics.begin(lease.epoch, "outbound", Some(request_id.clone()));
        let result = self.runtime.block_on(async {
            let result = timeout(budget, async {
                trace.phase("membership_check");
                check_call_state(&self.inner, &target, lease.epoch)?;
                let slot = self.inner.links.slot(lease.epoch, &target, false, &key).map_err(setup_error)?;
                // Inspect, input and stop get their own streams, never queue behind HTTP.
                let gate = if independent { None } else {
                    trace.phase("waiting_dial");
                    let guard = slot.acquire().await.map_err(setup_error)?;
                    check_call_state(&self.inner, &target, lease.epoch)?;
                    Some(guard)
                };
                let cached = if independent { None } else {
                    let mut pool = self.inner.connections.lock().await;
                    let cached = pool.get(&key).cloned();
                    if cached.as_ref().is_some_and(|entry| entry.epoch != lease.epoch || entry.network != lease.network
                        || entry.connection.close_reason().is_some() || superseded(&lease, &target, &entry.connection)
                        || entry.client.try_lock().is_ok_and(|client| !client.is_reusable())) {
                        pool.remove(&key);
                        None
                    } else { cached }
                };
                let connection = match cached {
                    Some(connection) => { trace.phase("rpc_reused"); connection },
                    None => {
                        let candidate = Arc::new(connect(self.inner.clone(), &lease, &target, &slot, &mut trace).await
                            .inspect_err(|_| { if !independent { slot.failed(); } }).map_err(setup_error)?);
                        if independent {
                            candidate
                        } else {
                            let mut pool = self.inner.connections.lock().await;
                            // stop increments the epoch before clearing this pool.
                            // A connection completed by an earlier run cannot be
                            // inserted after that clear or used by a later run.
                            if let Err(error) = check_route(&self.inner, &target, lease.epoch, candidate.via_member.as_ref()) {
                                candidate.connection.close(0u32.into(), b"native runtime changed");
                                return Err(error);
                            }
                            if self.inner.network_change_count.load(Ordering::Acquire) != lease.network {
                                candidate
                            } else if let Some(existing) = pool.get(&key) {
                                existing.clone()
                            } else if pool.len() >= CONTROL_CONNECTIONS && !evict_idle_connection(&mut pool) {
                                return Err(RpcError::before(ErrorCode::ConnectionClosed, "原生控制连接已达到上限。"));
                            } else {
                                pool.insert(key.clone(), candidate.clone());
                                candidate
                            }
                        }
                    }
                };
                drop(gate);
                // Own this one attempt through success, timeout and waiter
                // cancellation. It never enters or retires the shared pool.
                used = Some(connection.clone());
                trace.connection(&connection.connection);
                trace.phase("waiting_client");
                let mut client = connection.client.lock().await;
                // A waiting request may outlive a relay's enrollment. TLS only
                // knows source/target, so recheck the route before every send.
                check_route(&self.inner, &target, lease.epoch, connection.via_member.as_ref())?;
                // The connection may expire while another request owns its mutex.
                // This request has not been sent; retire it without replaying a call.
                if connection.connection.close_reason().is_some() || !client.is_reusable() {
                    return Err(RpcError::before(ErrorCode::ConnectionClosed,
                        "原生连接已结束或超过复用期限，未发送请求。"));
                }
                // Readiness is still pre-submission and shares the outer
                // request deadline; a timeout here must remain not_started.
                client.ready().await?;
                trace.phase("rpc");
                submitted.store(true, Ordering::Relaxed);
                let response = client.call(request).await?;
                if let Err(error) = check_route(&self.inner, &target, lease.epoch, connection.via_member.as_ref()) {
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
        match &result {
            Ok(_) => trace.finish("ok", None),
            Err(error) => trace.finish(if error.code == ErrorCode::DeadlineExceeded {"timeout"} else {"failed"}, Some(&error.message)),
        }
        // A deadline while waiting for this connection's client mutex must not
        // close another request that already owns it. Only our submitted call
        // or an unusable/revoked route retires the shared connection.
        if !independent && result.as_ref().err().is_some_and(|error|
            submitted.load(Ordering::Relaxed)
                || matches!(error.code, ErrorCode::MemberRevoked | ErrorCode::ConnectionClosed)) {
            if let Some(entry) = &used {
                self.runtime.block_on(async {
                    let mut pool = self.inner.connections.lock().await;
                    if pool.get(&key).is_some_and(|current| Arc::ptr_eq(current, entry)) { pool.remove(&key); }
                });
            }
        }
        match result {
            Ok(mut value) => {
                value["transport"]["attempt"] = trace.snapshot();
                Ok(serde_json::to_string(&value)?)
            }
            Err(error) => {
                let mut transport = used.as_ref().map(|entry| connection_state(entry))
                    .unwrap_or_else(|| json!({"paths":trace.paths()}));
                transport["attempt"] = trace.snapshot();
                failed_call(&request_id, error, Some(transport))
            }
        }
    }

    pub fn stop(&self) -> Result<()> {
        let _guard = self.lifecycle.lock().map_err(|_| anyhow!("核心生命周期不可用。"))?;
        self.android_control_changed();
        let running = {
            let mut state = self.inner.running.lock().map_err(|_| anyhow!("核心状态不可用。"))?;
            if state.is_some() { self.inner.run_epoch.fetch_add(1, Ordering::AcqRel); }
            state.take()
        };
        self.runtime.block_on(async {
            let mut pool = self.inner.connections.lock().await;
            for entry in pool.values() { entry.connection.close(0u32.into(), b"native node stopped"); }
            pool.clear();
            drop(pool);
            self.inner.links.retain(&BTreeSet::new());
            if let Some(active) = running {
                active.membership_worker.abort();
                let _ = active.membership_worker.await;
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
    json!({"multiplexed":connection.connection.alpn()==iroh_transport::MULTI_ALPN,"via_member":connection.via_member,"run_epoch":connection.epoch,"paths":iroh_transport::paths(&connection.connection),
        "last_success_ms":if last_success == 0 {None} else {Some(last_success)}})
}

/// The bound limits retained idle connections, not the set of members a node
/// can ever call. A cloned entry belongs to an active or waiting request and
/// cannot be retired to make room for another member.
fn evict_idle_connection(pool: &mut BTreeMap<String, Arc<CachedConnection>>) -> bool {
    let oldest = pool.iter().filter(|(_, entry)| Arc::strong_count(entry) == 1)
        .filter_map(|(key, entry)| {
            let client = entry.client.try_lock().ok()?;
            let stale = entry.connection.close_reason().is_some() || !client.is_reusable();
            Some((key.clone(), (!stale, entry.last_success_ms.load(Ordering::Relaxed))))
        }).min_by_key(|(_, age)| *age).map(|(key, _)| key);
    oldest.and_then(|key| pool.remove(&key)).is_some()
}

fn running_lease(inner: &Inner) -> Result<Option<RunLease>> {
    Ok(inner.running.lock().map_err(|_| anyhow!("核心状态不可用。"))?.as_ref()
        .map(|running| RunLease { epoch: running.epoch, endpoint: running.endpoint.clone(),
            direct_only: running.direct_only, network:inner.network_change_count.load(Ordering::Acquire) }))
}

fn epoch_is_current(inner: &Inner, epoch: u64) -> bool {
    inner.run_epoch.load(Ordering::Acquire) == epoch
}

fn check_call_state(inner: &Inner, target: &CallTarget, epoch: u64) -> std::result::Result<(), RpcError> {
    if !epoch_is_current(inner, epoch) {
        return Err(RpcError::before(ErrorCode::ConnectionClosed, "原生运行实例已停止或重新启动。"));
    }
    check_call_members(inner, target)
}

fn check_route(inner:&Inner, target:&CallTarget, epoch:u64, via:Option<&MemberRef>)
    -> std::result::Result<(),RpcError> {
    check_call_state(inner,target,epoch)?;
    if let Some(peer) = via {
        let roster = inner.roster.lock().map_err(|_|RpcError::before(ErrorCode::Internal,"名册不可用。"))?;
        if !roster.active.contains(peer) {
            return Err(RpcError::before(ErrorCode::MemberRevoked,"原生中转成员已失效。"));
        }
    }
    Ok(())
}

fn check_call_members(inner: &Inner, target: &CallTarget) -> std::result::Result<(), RpcError> {
    let roster = inner.roster.lock().map_err(|_| RpcError::before(ErrorCode::Internal, "名册不可用。"))?;
    if !roster.active.contains(&MemberRef::from(&inner.profile)) || !roster.active.contains(&target.member)
        || target.via_member.as_ref().is_some_and(|relay| !roster.active.contains(&relay.member)) {
        return Err(RpcError::before(ErrorCode::MemberRevoked, "本机、目标或中转成员已失效。"));
    }
    Ok(())
}

fn setup_error(error: anyhow::Error) -> RpcError {
    if let Some(error) = error.downcast_ref::<RpcError>() { return error.clone(); }
    let code = if error.is::<tokio::time::error::Elapsed>() { ErrorCode::DeadlineExceeded }
        else { ErrorCode::ConnectionClosed };
    RpcError::before(code, format!("原生连接建立失败，尚未提交请求：{error:#}"))
}

/// A legacy request owns its transport. A multi-stream request only owns its
/// stream, even when setup fails or the request is cancelled.
struct PendingConnection {
    connection: iroh::endpoint::Connection,
    established: bool,
}

impl Drop for PendingConnection {
    fn drop(&mut self) {
        if !self.established { links::close_legacy(&self.connection); }
    }
}

/// Shows why a peer is reached from afar. Two routers that both assign a port
/// per destination, for instance, leave only a relay.
fn direct_report(endpoint: &iroh_transport::Dialer) -> Value {
    let kind = |seen: Option<(usize, bool)>| seen.map(|(addresses, shifting)|
        json!({"addresses":addresses, "port_per_destination":shifting}));
    endpoint.direct.as_ref().map_or(Value::Null, |path| path.report().into_iter().map(|(peer, open, last)|
        json!({"endpoint":peer.to_string(), "open":open, "seconds_ago":last.at.elapsed().as_secs(),
            "started_here":last.started, "local":kind(last.local), "remote":kind(last.remote),
            "error":last.error})).collect())
}

/// A direct path became ready after this connection was made. Its running
/// calls finish undisturbed; new ones use the shorter path.
fn superseded(lease: &RunLease, target: &CallTarget, connection: &iroh::endpoint::Connection) -> bool {
    target.via_member.is_none() && target.direct_addresses.is_empty() && target.relay_url.is_none()
        && !iroh_transport::direct::carried(connection)
        && lease.endpoint.direct.as_ref().is_some_and(|path|
            target.member.endpoint.parse().is_ok_and(|peer| path.available(peer)))
}

async fn serve_endpoint(inner: Arc<Inner>, endpoint: Endpoint, direct: Option<Arc<iroh_transport::direct::Direct>>, epoch: u64) {
    let streams = Arc::new(tokio::sync::Semaphore::new(64));
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break; };
                if tasks.len() >= 32 { drop(incoming); continue; }
                let inner = inner.clone();
                let streams = streams.clone();
                let direct = direct.clone();
                tasks.spawn(async move {
                    let mut trace = inner.diagnostics.begin(epoch, "inbound", None);
                    let result: Result<()> = async {
                        trace.incoming(&incoming);
                        trace.phase("iroh_accept");
                        let connection = timeout(Duration::from_secs(15), incoming).await
                            .context("Iroh 入站握手超时。")??;
                        trace.connection(&connection);
                        if connection.alpn() == iroh_transport::direct::ALPN {
                            trace.phase("direct_path");
                            // Our addresses are for members. Requests on the
                            // new path still pass the ordinary admission.
                            let peer = connection.remote_id().to_string();
                            let member = inner.roster.lock().map_err(|_| anyhow!("名册不可用。"))?
                                .active.iter().any(|m| m.endpoint == peer);
                            ensure!(member, "直连协商方不是当前成员。");
                            return match direct { Some(path) => path.serve(connection).await, None => Ok(()) };
                        }
                        if connection.alpn() == iroh_transport::MULTI_ALPN {
                            trace.phase("multi_accept");
                            return serve_multi(inner, epoch, connection, streams).await;
                        }
                        let _owned = PendingConnection { connection: connection.clone(), established: false };
                        trace.phase("stream_accept");
                        let stream = timeout(Duration::from_secs(15), iroh_transport::accept_stream(&connection)).await
                            .context("等待原生数据流超时。")??;
                        trace.phase("protocol_header");
                        let mut stream = stream;
                        let prefix = read_prefix(&mut stream).await;
                        serve_stream(inner, epoch, connection, stream, prefix, &mut trace, false).await
                    }.await;
                    match result {
                        Ok(()) => trace.finish("closed", None),
                        Err(error) => trace.finish(if error.is::<tokio::time::error::Elapsed>() {"timeout"} else {"failed"},
                            Some(&format!("{error:#}"))),
                    }
                });
            }
            joined = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Err(error)) = joined {
                    let mut trace = inner.diagnostics.begin(epoch, "inbound", None);
                    trace.phase("server_task");
                    trace.finish("failed", Some(&error.to_string()));
                }
            }
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

async fn serve_multi(inner: Arc<Inner>, epoch: u64, connection: iroh::endpoint::Connection,
    permits: Arc<tokio::sync::Semaphore>) -> Result<()>
{
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            Some(_) = streams.join_next(), if !streams.is_empty() => {}
            _ = tokio::time::sleep(Duration::from_secs(30)), if streams.is_empty() => {
                connection.close(0u32.into(), b"idle native transport");
                break;
            }
            next = iroh_transport::accept_stream(&connection) => {
                let Ok(stream) = next else { break };
                // Dropping only the refused stream preserves other transfers.
                if streams.len() >= 12 { continue; }
                let Ok(permit) = permits.clone().try_acquire_owned() else { continue };
                let inner = inner.clone();
                let connection = connection.clone();
                streams.spawn(async move {
                    let _permit = permit;
                    let mut stream = stream;
                    let prefix = read_prefix(&mut stream).await;
                    // Desktops check a connection they are using with an empty
                    // stream. Ending ours answers it; that is not a failed call.
                    if matches!(prefix, Ok(None)) { return; }
                    let mut trace = inner.diagnostics.begin(epoch, "inbound_stream", None);
                    trace.connection(&connection);
                    match serve_stream(inner, epoch, connection, stream, prefix, &mut trace, true).await {
                        Ok(()) => trace.finish("closed", None),
                        Err(e) => trace.finish(if e.is::<tokio::time::error::Elapsed>() { "timeout" } else { "failed" },
                            Some(&format!("{e:#}"))),
                    }
                });
            }
        }
    }
    while streams.join_next().await.is_some() {}
    Ok(())
}

/// None is a stream that ended without sending anything.
async fn read_prefix(stream: &mut iroh_transport::BiStream) -> Result<Option<[u8; 4]>> {
    let mut magic = [0u8; 4];
    timeout(Duration::from_secs(10), async {
        let first = stream.read(&mut magic).await?;
        if first == 0 { return Ok(None); }
        stream.read_exact(&mut magic[first..]).await?;
        Ok::<_, std::io::Error>(Some(magic))
    }).await.context("读取原生协议前缀超时。")?.context("读取原生协议前缀失败。")
}

async fn serve_stream(inner: Arc<Inner>, epoch: u64, connection: iroh::endpoint::Connection,
    mut stream: iroh_transport::BiStream, prefix: Result<Option<[u8; 4]>>, trace: &mut diagnostics::Trace, multiplexed: bool) -> Result<()>
{
    trace.phase("protocol_header");
    let magic = prefix?.context("原生入口未收到协议前缀。")?;
    if &magic == crate::membership::MAGIC {
        trace.phase("membership");
        return timeout(Duration::from_secs(30), async {
            membership::serve(inner.clone(), &mut stream).await?;
            trace.phase("membership_delivery");
            stream.finish_delivery().await
        }).await.context("成员握手或响应交付超时。")?;
    }
    ensure!(magic == tunnel::NATIVE_MAGIC, "原生入口协议不受支持。");
    trace.phase("native_header");
    let header: NativeTunnel = timeout(Duration::from_secs(10),
        tunnel::read_frame(&mut stream, tunnel::HEADER_LIMIT)).await
        .context("读取原生通道头超时。")??;
    header.validate()?;
    ensure!(epoch_is_current(&inner, epoch), "原生运行实例已变化。");
    ensure!(header.target == MemberRef::from(&inner.profile), "原生通道目标身份已变化。");
    let tls = NativeTls::new(MemberRef::from(&inner.profile), &inner.credentials, inner.trust.clone())?;
    trace.phase("tls_accept");
    let outgoing = stream.delivery();
    let authenticated = tls.accept(stream, &header.source).await?;
    let last_receiver = connection.clone();
    trace.phase("rpc");
    rpc::serve_and_drain(authenticated, inner.dispatcher.clone(), inner.trust.clone(), async move {
        match outgoing.await {
            Ok(None) => Ok(()),
            Ok(Some(code)) => Err(anyhow!("native receiver stopped the response: {code}")),
            // Code zero is clean transport termination, including cancellation.
            // It is not evidence that the application received its DataReceipt.
            Err(_) if matches!(last_receiver.close_reason(),
                Some(iroh::endpoint::ConnectionError::ApplicationClosed(close)) if close.error_code == 0u32.into()) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }, async {
        // The peer owns an entire legacy connection, but only one stream
        // on a multiplexed transport. Wait for stream delivery in both cases.
        if multiplexed { return Ok(()); }
        let reason = connection.closed().await;
        ensure!(matches!(&reason, iroh::endpoint::ConnectionError::ApplicationClosed(close)
            if close.error_code == 0u32.into()), "native receiver closed abnormally: {reason}");
        Ok(())
    }).await
}

async fn connect_authenticated(inner: Arc<Inner>, lease: &RunLease, target: &CallTarget,
    slot: &links::Slot, trace: &mut diagnostics::Trace, withdrawn: Option<&AtomicBool>) -> Result<(iroh::endpoint::Connection,
        crate::tls::AuthenticatedIo<tokio_rustls::client::TlsStream<iroh_transport::BiStream>>, Option<MemberRef>)>
{
    let local = MemberRef::from(&inner.profile);
    let tls = NativeTls::new(local.clone(), &inner.credentials, inner.trust.clone())?;
    check_call_state(&inner, target, lease.epoch)?;
    let hint = if let Some(relay) = &target.via_member {
        DialHint { endpoint: relay.member.endpoint.clone(), direct_addresses: relay.direct_addresses.clone(), relay_url: relay.relay_url.clone() }
    } else {
        DialHint { endpoint: target.member.endpoint.clone(), direct_addresses: target.direct_addresses.clone(), relay_url: target.relay_url.clone() }
    };
    let mut reused = None;
    let ((connection, authenticated), via) = if let Some((connection, via, attempt)) = slot.reuse(lease.network,withdrawn)
        .filter(|(connection, _, _)| !superseded(lease, target, connection)) {
        trace.phase("quic_reused");
        reused = Some(attempt);
        (authenticate_path(&inner,lease,target,&local,&tls,connection,via.as_ref(),Some(trace)).await?, via)
    } else {
        // Explicit hints, pinned relay routes and LAN-only labs never expand
        // the caller's candidate set. Ordinary product calls have no hints.
        let alternatives = if !lease.direct_only && target.via_member.is_none()
            && hint.direct_addresses.is_empty() && hint.relay_url.is_none() {
            let profiles = inner.roster.lock().map_err(|_| anyhow!("名册不可用。"))?.view.active();
            tunnel::relay_candidates(&profiles,&local,&target.member,(unix_ms()/30000) as usize)
        } else { vec![] };
        let primary = async {
            let connection = iroh_transport::dial_protocol(&lease.endpoint,&hint,true,|event|trace.dial(event)).await?;
            authenticate_path(&inner,lease,target,&local,&tls,connection,target.via_member.as_ref().map(|r|&r.member),Some(trace)).await
        };
        let (path, relay) = tunnel::open_path(primary,&alternatives,async |peer| {
            check_route(&inner,target,lease.epoch,Some(peer))?;
            let hop = DialHint { endpoint:peer.endpoint.clone(), direct_addresses:vec![],relay_url:None };
            let connection = iroh_transport::dial_protocol(&lease.endpoint,&hop,true,|_|{}).await?;
            authenticate_path(&inner,lease,target,&local,&tls,connection,Some(peer),None).await
        }).await?;
        if relay.is_some() { trace.connection(&path.0); trace.phase("member_relay"); }
        (path,relay.or_else(||target.via_member.as_ref().map(|r|r.member.clone())))
    };
    if let Some(attempt) = reused {
        attempt.confirm();
    } else {
        slot.remember(&connection,via.clone(),lease.network);
    }
    Ok((connection, authenticated, via))
}

// A relay reaching its first hop is not yet a route. Keep the primary
// alive until a candidate completes both forwarding and target TLS.
async fn authenticate_path(inner: &Inner, lease: &RunLease, target: &CallTarget,
    local: &MemberRef, tls: &NativeTls, connection: iroh::endpoint::Connection,
    via: Option<&MemberRef>, mut trace: Option<&mut diagnostics::Trace>)
    -> Result<(iroh::endpoint::Connection, crate::tls::AuthenticatedIo<tokio_rustls::client::TlsStream<iroh_transport::BiStream>>)>
{
    let mut pending = PendingConnection { connection: connection.clone(), established: false };
    if let Some(t) = &mut trace { t.connection(&connection); }
    check_route(&inner,target,lease.epoch,via)?;
    if let Some(t) = &mut trace { t.phase("stream_open"); }
    let mut stream = iroh_transport::open_stream(&connection).await?;
    if let Some(relay) = via {
        if let Some(t) = &mut trace { t.phase("member_relay"); }
        tunnel::authenticate_relay(&mut stream,local,relay,&target.member,|message|{
            check_route(&inner,target,lease.epoch,Some(relay))?;
            Ok(inner.identity.sign(message))
        }).await?;
    }
    if let Some(t) = &mut trace { t.phase("native_header"); }
    tunnel::write_native(&mut stream, &NativeTunnel { version: 1, source: local.clone(), target: target.member.clone() }).await?;
    if let Some(t) = &mut trace { t.phase("tls_connect"); }
    let authenticated = tls.connect(stream, &target.member).await?;
    check_route(&inner,target,lease.epoch,via)?;
    pending.established = true;
    Ok((connection, authenticated))
}

async fn connect(inner: Arc<Inner>, lease: &RunLease, target: &CallTarget,
    slot: &links::Slot, trace: &mut diagnostics::Trace) -> Result<CachedConnection>
{
    let (connection, authenticated, via_member)=connect_authenticated(inner.clone(),lease,target,slot,trace,None).await?;
    let mut pending=PendingConnection {connection:connection.clone(),established:false};
    trace.phase("http_connect");
    let client = RpcClient::connect(authenticated, inner.trust.clone()).await?;
    check_route(&inner,target,lease.epoch,via_member.as_ref())?;
    pending.established = true;
    Ok(CachedConnection { network:lease.network, epoch: lease.epoch, connection, member: target.member.clone(), client: AsyncMutex::new(client),
        via_member, last_success_ms: AtomicU64::new(0) })
}
