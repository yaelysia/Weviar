//! Native-only members enter the same node, under its fixed process account.
//! A phone allowed in the node's settings can run catalogue operations. They use
//! the same checks as the local panel and MCP; no localhost URL is forwarded.
use super::Node;
use crate::{capabilities, node::{self, mesh}};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use std::{net::TcpStream, path::PathBuf, sync::{Arc, Mutex, OnceLock, Weak}, time::{Duration, Instant}};
use weviar_core::{identity::MemberRef,
    rpc::{self, CallContext, CallFuture, Dispatcher, ErrorCode, NodeHandler, RpcError, RpcOperation},
    tls::{validate_native_access, NativeCredentials, NativeTls, NativeTrust}, tunnel::NativeTunnel};

struct ContextState {
    digest: String,
    local: MemberRef,
    tls: NativeTls,
    trust: NativeTrust,
    issued: Instant,
}

pub(super) struct NativeRuntime {
    pub(super) apk: node::update::android::Provider,
    enable: Mutex<()>,
    context: Mutex<Option<ContextState>>,
    pub(super) message_commit: Mutex<()>,
    pub(super) storage: Mutex<Option<(MemberRef, Arc<weviar_core::storage::StorageDispatcher>)>>,
    executor: OnceLock<std::result::Result<tokio::runtime::Runtime, String>>,
}

impl NativeRuntime {
    pub fn new() -> Self { Self { message_commit: Mutex::new(()), apk: Default::default(), enable: Mutex::new(()), context: Mutex::new(None), storage: Mutex::new(None), executor: OnceLock::new() } }
    fn executor(&self) -> Result<&tokio::runtime::Runtime> {
        self.executor.get_or_init(|| tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2).thread_name("weviar-native").enable_all().build().map_err(|e|e.to_string()))
            .as_ref().map_err(|e|anyhow!("{e}"))
    }
}

fn credential_path(node: &Node, member: &MemberRef) -> PathBuf {
    node.state.join("mesh/native").join(format!("{}-{}.json", member.member, member.incarnation))
}

impl Node {
    /// Explicit local management action. Upgrading a node does not silently
    /// turn a v1 fabric into a v2 fabric while older roster readers are present.
    pub(super) fn enable_native(&self) -> Result<Value> {
        let _enable = self.native_runtime.enable.lock().map_err(|_|anyhow!("原生接入配置不可用。"))?;
        #[cfg(windows)] {
            use crate::node::mesh_keys::windows_grants;
            if windows_grants::binding(&self.state)?.is_some() {
                ensure!(windows_grants::current_binding(&self.state)?, "{}", windows_grants::UPDATE_REQUIRED);
            }
        }
        let profile = mesh::current_profile(&self.state)?.context("本机尚未加入织域。")?;
        ensure!(mesh::active(&self.state)?.iter().any(|p|p.same_enrollment(&profile)), "本机成员已失效。");
        let member = MemberRef::from(&profile);
        let path = credential_path(self, &member);
        node::private_directory(path.parent().context("原生凭据路径无效。")?)?;
        let credentials: NativeCredentials = if path.exists() {
            serde_json::from_value(node::json_file(&path)?)?
        } else {
            ensure!(profile.native_access.is_none(), "本机原生私有凭据缺失，不能替换已登记 CA。");
            let credentials = NativeCredentials::generate()?;
            mesh::durable_replace(&path, &serde_json::to_vec(&credentials)?)?;
            credentials
        };
        let access = credentials.native_access()?;
        validate_native_access(&access)?;
        let changed = mesh::publish_native_access(&self.state, &access)?;
        let _ = self.apply_mesh();
        self.native_context()?;
        self.peers.native_enabled();
        Ok(json!({"accepted":true,"changed":changed,"protocol":1,"member":member}))
    }

    pub(super) fn native_context(&self) -> Result<(NativeTls, NativeTrust, MemberRef)> {
        let mut saved = self.native_runtime.context.lock().map_err(|_|anyhow!("原生运行状态不可用。"))?;
        let snapshot = mesh::export_snapshot(&self.state)?;
        if let Some(context) = saved.as_ref().filter(|context|context.digest == snapshot.digest && context.issued.elapsed() < Duration::from_secs(24 * 60 * 60)) {
            return Ok((context.tls.clone(), context.trust.clone(), context.local.clone()));
        }
        let view = &snapshot.view;
        // Update the same trust object before checking our own enrollment, so
        // a removal also wakes and closes existing authenticated connections.
        if let Some(context) = saved.as_mut() { context.trust.update_verified_view(&view)?; }
        let profile = mesh::current_profile(&self.state)?.context("本机没有成员身份。")?;
        let current = view.iter_active().find(|p|p.same_enrollment(&profile))
            .context("本机已退出织域。")?;
        let member = MemberRef::from(current);
        ensure!(current.native_access.is_some(), "本机尚未启用原生接入。");
        if let Some(context) = saved.as_mut().filter(|context|context.local == member
            && context.issued.elapsed() < Duration::from_secs(24 * 60 * 60)) {
            context.digest = snapshot.digest;
            return Ok((context.tls.clone(), context.trust.clone(), member));
        }
        let credentials: NativeCredentials = serde_json::from_value(node::json_file(&credential_path(self, &member))?)?;
        let trust = if let Some(context) = saved.as_ref().filter(|context|context.local == member) {
            context.trust.clone()
        } else { NativeTrust::from_verified_view(&view)? };
        let tls = NativeTls::new(member.clone(), &credentials, trust.clone())?;
        *saved = Some(ContextState { digest: snapshot.digest, local: member.clone(), tls: tls.clone(), trust: trust.clone(), issued: Instant::now() });
        Ok((tls, trust, member))
    }

    /// Device discovery is a read-only native operation under this node's
    /// existing OS account. Pigeons still owns the desktop transport.
    pub(crate) fn probe_native_member(&self, target: &MemberRef, generation:&str) -> Result<Value> {
        target.validate()?;
        ensure!(mesh::active(&self.state)?.iter().any(|p|target.matches(p)
            && p.native_access.is_some()), "目标原生成员已失效。");
        if mesh::current_profile(&self.state)?.is_some_and(|p|p.native_access.is_none()) {
            // No remote bytes have been attempted. A local capability being
            // disabled says nothing about the phone's current reachability.
            return Ok(json!({"unavailable":"local_native_disabled","native_connected":null,
                "node":null,"message":"本机尚未启用原生接入。","route":"native"}));
        }
        let started = Instant::now();
        let status = self.peers.native_request(target, generation,
            &format!("probe-{}", weviar_core::membership::nonce()?),json!({"method":"device.status"}))?;
        native_probe_result(target, status, started.elapsed())
    }

    pub(crate) fn serve_native(&self, socket: TcpStream, header: NativeTunnel) -> Result<()> {
        header.validate()?;
        let (tls, trust, local) = self.native_context()?;
        ensure!(header.target == local, "原生通道目标身份已变化。");
        ensure!(mesh::member_active(&self.state, &header.source)?, "原生来源已退出织域。");
        let dispatcher = Arc::new(Dispatcher::new(self.owner.clone(), Arc::new(MemberHandler { node: self.this.clone() }))?);
        dispatcher.set_storage(self.storage_dispatcher(&local)?)?;
        dispatcher.set_assistant(Arc::new(weviar_core::assistant::AssistantDispatcher::new(
            super::ai::assistant_provider(self.this.clone()),
        )))?;
        socket.set_read_timeout(None)?;
        socket.set_write_timeout(None)?;
        socket.set_nonblocking(true)?;
        let node = self.this.clone();
        self.native_runtime.executor()?.block_on(async move {
            let stream = tokio::net::TcpStream::from_std(socket)?;
            let authenticated = tls.accept(stream, &header.source).await?;
            let serving = rpc::serve(authenticated, dispatcher, trust);
            tokio::pin!(serving);
            let mut refresh = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    result = &mut serving => return result,
                    _ = refresh.tick() => {
                        let node = node.upgrade().context("节点已关闭。")?;
                        node.native_context()?;
                    }
                }
            }
        })
    }
}

fn native_probe_result(target: &MemberRef, mut status: Value, elapsed: Duration) -> Result<Value> {
    ensure!(status.is_object(), "目标没有返回有效设备状态。");
    let reported: MemberRef = serde_json::from_value(status["member"].clone()).context("原生设备状态缺少成员身份。")?;
    ensure!(reported == *target && status["endpoint"] == target.endpoint, "设备状态与原生成员身份不匹配。");
    let record = crate::peer_directory::Record::parse(&status, &target.endpoint, 0)
        .context("目标返回的设备资料无效。")?;
    status["name"] = record.name.into();
    status["capabilities"] = json!(record.capabilities);
    status["version"] = status["device"]["version"].as_str().unwrap_or("").into();
    let resources = super::super::peers::valid_resources(&status["resources"]);
    Ok(json!({"native_connected":true,"node":status,"resources":resources,
        "message":"","route":"native","elapsed_ms":elapsed.as_millis() as u64,"directory":[]}))
}

/// Runs one catalogue operation for an allowed phone. The answer keeps the
/// operation's own JSON. A lost reply from a further device stays unknown.
pub(super) fn call_capability(node: &Node, context: &CallContext, id: &str, arguments: Value) -> std::result::Result<Value, RpcError> {
    super::ai::authorize_console(&node.state, &context.member)?;
    // Timing out the RPC drops the JoinHandle but does not cancel a queued blocking call.
    if Instant::now() >= context.deadline {
        return Err(RpcError::before(ErrorCode::DeadlineExceeded, "请求在等待执行时已过期。"));
    }
    let invalid = |message: String| RpcError::before(ErrorCode::InvalidRequest, message);
    // Session pages use the panel's trimmed and incremental views. The raw
    // catalogue result for the same session is too large to poll from a phone.
    let result = if id == "agent.session.read" {
        let reply = node.session_read(&arguments);
        super::ai::authorize_console(&node.state, &context.member)?;
        reply
    } else if super::operations::is_session_route(id) {
        if capabilities::is_panel_claude(id) {
            capabilities::panel_claude_action(id, &arguments).map_err(invalid)?;
        }
        super::operations::session_route(node, id, &arguments)
    } else {
        let operation = capabilities::ai_find(id)
            .map_err(|message|RpcError::before(ErrorCode::UnsupportedCapability, message))?;
        operation.validate(&arguments).map_err(invalid)?;
        super::operations::invoke(node, id, &arguments)
    };
    result.map_err(|error| {
        let message = format!("{error:#}");
        match error.downcast_ref::<RpcError>() {
            Some(original) => RpcError { message, ..original.clone() },
            None if error.is::<node::peers::Lost>() => RpcError::unknown(ErrorCode::ResultUnknown, message),
            None => RpcError::before(ErrorCode::Internal, message),
        }
    })
}

struct MemberHandler { node: Weak<Node> }

impl NodeHandler for MemberHandler {
    fn call(&self, context: CallContext, operation: RpcOperation) -> CallFuture {
        let node = self.node.clone();
        Box::pin(async move {
            let node = node.upgrade().ok_or_else(||RpcError::before(ErrorCode::ConnectionClosed, "节点已关闭。"))?;
            let (_, _, local) = node.native_context()
                .map_err(|_|RpcError::before(ErrorCode::MemberRevoked, "原生接入身份已失效。"))?;
            let active = mesh::member_active(&node.state, &context.member).map_err(|_|RpcError::before(ErrorCode::MemberRevoked, "无法核验当前名册。"))?;
            if !active {
                return Err(RpcError::before(ErrorCode::MemberRevoked, "调用成员已退役。"));
            }
            match operation {
                RpcOperation::Storage { .. } | RpcOperation::Content { .. } | RpcOperation::Android { .. }
                    | RpcOperation::Assistant { .. } =>
                    Err(RpcError::before(ErrorCode::UnsupportedCapability,"该能力由登记的专用平台入口处理。")),
                RpcOperation::CallCapability { id, arguments } => tokio::task::spawn_blocking(move ||
                    call_capability(&node, &context, &id, Value::Object(arguments))).await
                    .map_err(|_|RpcError::unknown(ErrorCode::Internal,"能力处理线程异常。"))?,
                RpcOperation::DeviceStatus => node.local().map(|mut status| {
                    status["member"] = json!(local);
                    status["resources"] = node.resources(false);
                    status["sampled_at_ms"] = json!(weviar_core::clock::unix_ms());
                    status["native_protocol"] = 1.into();
                    // The external Pigeons process does not expose its selected
                    // route here. Never infer it from a connected TCP stream.
                    status["native_transport"] = json!({"kind":"pigeons","path":"unknown"});
                    status
                }).map_err(|e|RpcError::before(ErrorCode::Internal,e.to_string())),
                RpcOperation::ListCapabilities { query } => {
                    let query=query.unwrap_or_default().to_lowercase();
                    Ok(json!({"capabilities":capabilities().into_iter().filter(|v|
                        query.is_empty() || v["id"].as_str().unwrap_or("").contains(&query)).collect::<Vec<_>>()}))
                }
                RpcOperation::DescribeCapability { id } => capabilities().into_iter().find(|v|v["id"]==id)
                    .ok_or_else(||RpcError::before(ErrorCode::UnsupportedCapability,"该能力未在原生入口登记。")),
            }
        })
    }
}

fn capabilities() -> Vec<Value> {
    let mut list = vec![json!({"id":"device.status","description":"读取所属节点基础状态","read_only":true}),
        json!({"id":"capabilities.list","description":"查询原生入口能力","read_only":true}),
        json!({"id":"capabilities.describe","description":"读取原生能力说明","read_only":true}),
        json!({"id":"capabilities.call","description":"获准的手机执行能力目录操作","read_only":false}),
        json!({"id":"storage.android_release","description":"为手机提供官方正式版或指定 Alpha APK","read_only":true}),
        json!({"id":"storage.roots","description":"读取本机授权存储来源","read_only":true}),
        json!({"id":"storage.list","description":"浏览原生存储对象","read_only":true}),
        json!({"id":"storage.stat","description":"查询原生存储对象","read_only":true}),
        json!({"id":"storage.mkdir","description":"创建所选存储目录","read_only":false}),
        json!({"id":"storage.request.receipt","description":"查询原生请求受理收据","read_only":true}),
        json!({"id":"storage.copy","description":"在本机执行持久复制任务","read_only":false}),
        json!({"id":"storage.task.get","description":"查询本机原任务","read_only":true}),
        json!({"id":"storage.task.cancel","description":"取消本机原任务","read_only":false}),
        json!({"id":"storage.task.resume","description":"恢复本机原文件任务","read_only":false}),
        json!({"id":"content.receive","description":"持久保存收件内容","read_only":false}),
        json!({"id":"content.inbox","description":"读取已保存收件","read_only":true}),
        json!({"id":"content.mark_read","description":"标记收件已读","read_only":false}),
        json!({"id":"content.receipt","description":"查询原内容收据","read_only":true})];
    list.extend(weviar_core::assistant::capability_entries());
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_probe_preserves_android_samples_and_binds_the_member() {
        let target = MemberRef { endpoint:"a".repeat(64), member:"b".repeat(64), incarnation:"c".repeat(32) };
        let mut capabilities = vec![json!("device.status"), json!("capabilities.list"), json!("capabilities.describe")];
        for entry in weviar_core::storage::capability_entries().into_iter()
            .chain(weviar_core::android_control::capability_entries()) {
            capabilities.push(entry["id"].clone());
        }
        let sample = json!({"endpoint":target.endpoint,"member":target,"name":"synthetic phone","platform":"android",
            "capabilities":capabilities,"device":{"model":"synthetic model","version":"0.1.0"},
            "battery":{"percent":42},"screen":{"interactive":true},"sampled_at_ms":12345,
            "unsupported":{"cpu_usage":"not_supported"},"resources":{}});
        let result = native_probe_result(&target, sample.clone(), Duration::from_millis(5)).unwrap();
        assert_eq!(result["native_connected"], true);
        let reported = result["node"]["capabilities"].as_array().unwrap();
        for id in ["storage.begin_write", "content.mark_read", "android.control.status"] {
            assert!(reported.contains(&json!(id)));
        }
        let mut invalid = sample.clone();
        invalid["capabilities"] = json!(["storage.invalid/name"]);
        assert!(native_probe_result(&target, invalid, Duration::ZERO).is_err());
        assert_eq!(result["node"]["device"], sample["device"]);
        assert_eq!(result["node"]["battery"], sample["battery"]);
        assert_eq!(result["node"]["screen"], sample["screen"]);
        assert_eq!(result["node"]["unsupported"], sample["unsupported"]);
        assert_eq!(result["node"]["version"], "0.1.0");
        let mut wrong = sample;
        wrong["member"]["incarnation"] = "d".repeat(32).into();
        assert!(native_probe_result(&target, wrong, Duration::ZERO).is_err());
    }
}
