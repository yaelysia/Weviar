//! Native-only members enter the same node, under its fixed process account.
//! No request is forwarded to the general localhost management API.
use super::Node;
use crate::node::{self, mesh};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use std::{net::TcpStream, path::PathBuf, sync::{Arc, Mutex, OnceLock, Weak}, time::{Duration, Instant}};
use weviar_core::{identity::MemberRef, ledger::Proof,
    rpc::{self, Dispatcher, ErrorCode, ReadContext, ReadFuture, ReadOnlyHandler, RpcError, RpcOperation},
    tls::{validate_native_access, NativeCredentials, NativeTls, NativeTrust}, tunnel::NativeTunnel};

struct ContextState {
    digest: String,
    local: MemberRef,
    tls: NativeTls,
    trust: NativeTrust,
    issued: Instant,
}

pub(super) struct NativeRuntime {
    enable: Mutex<()>,
    context: Mutex<Option<ContextState>>,
    executor: OnceLock<std::result::Result<tokio::runtime::Runtime, String>>,
}

impl NativeRuntime {
    pub fn new() -> Self { Self { enable: Mutex::new(()), context: Mutex::new(None), executor: OnceLock::new() } }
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
        Ok(json!({"accepted":true,"changed":changed,"protocol":1,"member":member}))
    }

    fn native_context(&self) -> Result<(NativeTls, NativeTrust, MemberRef)> {
        let snapshot = mesh::export_snapshot(&self.state)?;
        let mut saved = self.native_runtime.context.lock().map_err(|_|anyhow!("原生运行状态不可用。"))?;
        if let Some(context) = saved.as_ref().filter(|context|context.digest == snapshot.digest && context.issued.elapsed() < Duration::from_secs(24 * 60 * 60)) {
            return Ok((context.tls.clone(), context.trust.clone(), context.local.clone()));
        }
        let proof: Proof = serde_json::from_value((*snapshot.value).clone())?;
        let view = proof.verify()?;
        // Update the same trust object before checking our own enrollment, so
        // a removal also wakes and closes existing authenticated connections.
        if let Some(context) = saved.as_mut() { context.trust.update_verified_view(&view)?; }
        let profile = mesh::current_profile(&self.state)?.context("本机没有成员身份。")?;
        let current = view.active().into_iter().find(|p|p.same_enrollment(&profile))
            .context("本机已退出织域。")?;
        let member = MemberRef::from(&current);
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

    pub(crate) fn serve_native(&self, socket: TcpStream, header: NativeTunnel) -> Result<()> {
        header.validate()?;
        let (tls, trust, local) = self.native_context()?;
        ensure!(header.target == local, "原生通道目标身份已变化。");
        ensure!(mesh::active(&self.state)?.iter().any(|p|MemberRef::from(p)==header.source), "原生来源已退出织域。");
        let dispatcher = Arc::new(Dispatcher::new(self.owner.clone(), Arc::new(NodeHandler { node: self.this.clone() }))?);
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

struct NodeHandler { node: Weak<Node> }

impl ReadOnlyHandler for NodeHandler {
    fn call(&self, context: ReadContext, operation: RpcOperation) -> ReadFuture {
        let node = self.node.clone();
        Box::pin(async move {
            let node = node.upgrade().ok_or_else(||RpcError::before(ErrorCode::ConnectionClosed, "节点已关闭。"))?;
            node.native_context().map_err(|_|RpcError::before(ErrorCode::MemberRevoked, "原生接入身份已失效。"))?;
            let active = mesh::active(&node.state).map_err(|_|RpcError::before(ErrorCode::MemberRevoked, "无法核验当前名册。"))?;
            if !active.iter().any(|p|MemberRef::from(p)==context.member) {
                return Err(RpcError::before(ErrorCode::MemberRevoked, "调用成员已退役。"));
            }
            match operation {
                RpcOperation::DeviceStatus => node.local().map(|mut status| {
                    status["sampled_at_ms"] = json!(std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64);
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
    vec![json!({"id":"device.status","description":"读取所属节点基础状态","read_only":true}),
        json!({"id":"capabilities.list","description":"查询原生入口能力","read_only":true}),
        json!({"id":"capabilities.describe","description":"读取原生能力说明","read_only":true})]
}
