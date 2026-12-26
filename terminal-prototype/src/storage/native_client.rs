//! Account-owned native sessions for storage workers and the existing node.
//! Pigeons remains the desktop transport; no second Endpoint or localhost proxy.
use crate::node::{self, mesh, transport::Transport};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::Value;
use std::{path::{Path, PathBuf}, process::{Command, Stdio}, sync::{Mutex, OnceLock}, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};
use weviar_core::{identity::MemberRef,
    rpc::{ErrorCode, RpcClient, RpcError, RpcOperation, RpcRequest, RpcResponse},
    storage::{DataClient, DataRequest, DataReceipt, BoxReader},
    tls::{AuthenticatedIo, NativeCredentials, NativeTls, NativeTrust},
    tunnel::{self, NativeTunnel}};

mod pool;
pub(crate) use pool::{Sessions, Timing};

trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}
type Pipe = Box<dyn Duplex>;
type Child = Option<tokio::process::Child>;

async fn reap(child: Child) {
    if let Some(mut process) = child {
        let _ = process.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(2), process.wait()).await;
    }
}
type ProgressCallback<'a> = &'a mut (dyn FnMut(u64) -> Result<()> + Send);

pub(crate) struct Client {
    state: PathBuf,
    target: MemberRef,
    local: MemberRef,
    tls: NativeTls,
    trust: NativeTrust,
    roster_digest: Mutex<String>,
    via: Option<MemberRef>,
    control: Option<(Child, RpcClient)>,
    /// The broker opened this session on its own direct path, as it reported
    /// for that very connection, and when a path was last asked for.
    near: bool,
    asked: std::time::Instant,
}

impl Client {
    pub fn new(state: &Path, target: MemberRef) -> Result<Self> {
        target.validate()?;
        let snapshot = mesh::export_snapshot(state)?;
        let view = &snapshot.view;
        let profile = mesh::current_profile(state)?.context("本机尚未加入织域。")?;
        let local = MemberRef::from(&profile);
        ensure!(view.active().iter().any(|p| MemberRef::from(p) == local)
            && profile.native_access.is_some(), "本机原生接入未启用或已退出。");
        ensure!(view.active().iter().any(|p| MemberRef::from(p) == target
            && p.native_access.is_some()), "目标原生成员已失效。");
        let credentials = credentials(state, &local)?;
        let trust = NativeTrust::from_verified_view(&view)?;
        let tls = NativeTls::new(local.clone(), &credentials, trust.clone())?;
        Ok(Self { state:state.into(), target, local, tls, trust,
            via:None, roster_digest:Mutex::new(snapshot.digest), control:None,
            near:false, asked:std::time::Instant::now() })
    }

    fn current(&self) -> Result<()> { self.current_via(self.via.as_ref()) }

    fn current_via(&self, via: Option<&MemberRef>) -> Result<()> {
        let mut digest = self.roster_digest.lock().map_err(|_|anyhow!("原生名册状态不可用。"))?;
        let snapshot = mesh::export_snapshot(&self.state)?;
        if let Some(via) = via {
            ensure!(snapshot.view.active().iter().any(|p|MemberRef::from(p)==*via),"原生中转成员已失效。");
        }
        if *digest == snapshot.digest { return Ok(()); }
        let view = &snapshot.view;
        self.trust.update_verified_view(&view)?;
        ensure!(view.active().iter().any(|p|MemberRef::from(p)==self.local)
            && view.active().iter().any(|p|MemberRef::from(p)==self.target),
            "传输所属成员或目标成员已撤权。");
        *digest = snapshot.digest;
        Ok(())
    }

    /// The protocol of a phone cannot move an open session to a direct path
    /// found later. Between two requests a new session can take its place.
    async fn outdated(&mut self) -> bool {
        if self.near || self.asked.elapsed() < Duration::from_millis(500) { return false; }
        self.asked = std::time::Instant::now();
        node::transport::broker::nearby(&self.state, &self.target.endpoint).await
    }

    async fn connect(&mut self, deadline: tokio::time::Instant, trace: &mut Timing, class: node::transport::broker::Class)
        -> Result<(Child, AuthenticatedIo<tokio_rustls::client::TlsStream<Pipe>>)> {
        self.via = None;
        self.current().map_err(|e|before_submit(ErrorCode::MemberRevoked,e))?;
        let rotation = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs()/30;
        let alternatives = tunnel::relay_candidates(&mesh::active(&self.state)?,&self.local,&self.target,rotation as usize);
        trace.stage("broker");
        let mut primary_trace = trace.clone();
        let primary = async {
            let path = self.open_path(deadline, &mut primary_trace, class, None).await;
            path.map(|io|(io,primary_trace))
        };
        let ((io, timing), via) = tokio::time::timeout_at(deadline,tunnel::open_path(primary,&alternatives,async |peer| {
            let mut timing = trace.clone();
            let io = self.open_path(deadline,&mut timing,class,Some(peer)).await?;
            Ok((io,timing))
        })).await.map_err(|_|RpcError::before(ErrorCode::DeadlineExceeded,"原生通道拨号超时。"))??;
        *trace = timing;
        let (child, io, near) = io;
        self.near = near;
        self.asked = std::time::Instant::now();
        self.via = via;
        trace.nearby(near);
        Ok((child,io))
    }

    async fn open_path(&self, deadline: tokio::time::Instant, trace: &mut Timing,
        class: node::transport::broker::Class, via: Option<&MemberRef>)
        -> Result<(Child, AuthenticatedIo<tokio_rustls::client::TlsStream<Pipe>>, bool)> {
        if via.is_some() { self.current_via(via)?; }
        let broker = node::transport::broker::open_native(&self.state, &via.unwrap_or(&self.target).endpoint, deadline, class).await?;
        ensure!(via.is_none() || broker.is_some(),"本机常驻端点已关闭。");
        let near = via.is_none() && matches!(broker, Some((_, b'W', _)));
        let (child, mut stream): (Child, Pipe) = if let Some((socket, route, reused)) = broker {
            trace.path(route, reused);
            (None, Box::new(socket))
        } else {
            // Compatibility only when no usable account-local broker was found.
            trace.stage("spawn");
            let state = self.state.clone();
            let binary = tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(move ||
                Transport::new(&state).ensure())).await???;
            let mut command = Command::new(binary);
            node::transport::quiet(command.args(["fly","--stdio",&self.target.endpoint]))
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
            let mut child = tokio::process::Command::from(command).kill_on_drop(true).spawn()?;
            let input = child.stdin.take().context("原生数据连接缺少输入。")?;
            let output = child.stdout.take().context("原生数据连接缺少输出。")?;
            (Some(child), Box::new(tokio::io::join(output,input)))
        };
        let result = tokio::time::timeout_at(deadline, async {
            if let Some(via) = via {
                trace.stage("member_relay");
                tunnel::authenticate_relay(&mut stream,&self.local,via,&self.target,|data| {
                    self.current_via(Some(via))?;
                    mesh::sign(&self.state,data)
                }).await?;
                self.current_via(Some(via))?;
            }
            trace.stage("native_header");
            tunnel::write_native(&mut stream,&NativeTunnel {version:1,source:self.local.clone(),target:self.target.clone()}).await?;
            trace.stage("tls");
            self.tls.connect_until(stream,&self.target,deadline).await
        }).await.map_err(|_|RpcError::before(ErrorCode::DeadlineExceeded,
            "原生连接建立超时，尚未提交存储请求。").into()).and_then(|v|v);
        match result {
            Ok(io)=>Ok((child,io,near)),
            Err(error)=>{ reap(child).await; Err(error) }
        }
    }

    pub async fn control(&mut self, request_id:&str, operation:Value) -> Result<Value> {
        let op = serde_json::from_value(operation)
            .map_err(|e|before_submit(ErrorCode::InvalidRequest,e.into()))?;
        self.control_until(request_id, op, tokio::time::Instant::now()+Duration::from_secs(30),
            &mut Timing::new()).await
    }

    async fn control_until(&mut self, id: &str, op: RpcOperation, deadline: tokio::time::Instant,
        trace: &mut Timing) -> Result<Value> {
        self.current().map_err(|e|before_submit(ErrorCode::MemberRevoked,e))?;
        if self.control.as_ref().is_some_and(|(_,client)| !client.is_reusable()) {
            self.close_control().await;
        }
        if self.control.is_none() {
            use node::transport::broker::Class;
            let class = match &op {
                RpcOperation::Android{..} | RpcOperation::Storage {
                    operation: weviar_core::storage::StorageOperation::Abort {..}
                } => Class::Interactive,
                _ => Class::Normal,
            };
            let (child,io)=self.connect(deadline, trace, class).await
                .map_err(|e|before_submit(ErrorCode::ConnectionClosed,e))?;
            trace.stage("http");
            let client=tokio::time::timeout_at(deadline,RpcClient::connect(io,self.trust.clone()))
                .await.map_err(|_|before_submit(ErrorCode::DeadlineExceeded,anyhow!("原生连接建立超时，尚未提交存储请求。")))
                .and_then(|v|v.map_err(|e|before_submit(ErrorCode::ConnectionClosed,e)));
            match client {
                Ok(client)=>self.control=Some((child,client)),
                Err(error)=>{ reap(child).await; return Err(error); }
            }
        } else { trace.reused(); }
        trace.member_relay(self.via.is_some());
        self.current().map_err(|e|before_submit(ErrorCode::MemberRevoked,e))?;
        trace.stage("ready");
        tokio::time::timeout_at(deadline,self.control.as_mut().unwrap().1.ready()).await
            .map_err(|_|RpcError::before(ErrorCode::DeadlineExceeded,"原生连接尚未就绪，请求已过期。"))??;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() { return Err(RpcError::before(ErrorCode::DeadlineExceeded,"原生请求已过期。").into()); }
        let request = RpcRequest::new(id.to_owned(), op, remaining.min(Duration::from_secs(30)));
        trace.stage("rpc");
        let outcome=self.control.as_mut().unwrap().1.call(request).await;
        if outcome.is_err() { self.close_control().await; }
        match outcome? {
            RpcResponse::Ok {result,..}=>{
                self.current().map_err(|e|RpcError::unknown(ErrorCode::MemberRevoked,e.to_string()))?;
                Ok(result)
            },
            RpcResponse::Error {error,..}=>Err(error.into())
        }
    }

    pub async fn close_control(&mut self) {
        if let Some((child,client))=self.control.take() {
            drop(client);
            reap(child).await;
        }
    }

    async fn data(&mut self,cancel:Option<&Path>) -> Result<(Child,DataClient)> {
        self.close_control().await;
        if cancel.is_some_and(Path::exists) {return Err(anyhow!("复制已请求取消。"));}
        let deadline=tokio::time::Instant::now()+Duration::from_secs(45);
        let mut trace = Timing::new();
        let (child,io) = {
        let dial=self.connect(deadline, &mut trace, node::transport::broker::Class::Bulk);tokio::pin!(dial);
        let mut check=tokio::time::interval(Duration::from_millis(250));
        loop {tokio::select! {
            result=&mut dial=>break result?,
            _=check.tick()=>{if cancel.is_some_and(Path::exists){return Err(anyhow!("复制已请求取消。"));}}
        }}
        };
        let client=tokio::time::timeout_at(deadline,DataClient::connect(io,self.trust.clone()))
            .await.context("原生数据连接建立超时，尚未提交存储请求。")??;
        Ok((child,client.with_progress_lease()))
    }

    pub async fn download<W:AsyncWrite+Unpin+Send>(&mut self, request:DataRequest,
        writer:&mut W, cancel:Option<&Path>, mut progress:Option<ProgressCallback<'_>>) -> Result<DataReceipt> {
        let (child,mut client)=self.data(cancel).await?;
        let counter=client.progress();
        let result={
            let call=client.get(request,writer);
            tokio::pin!(call);
            let mut check=tokio::time::interval(Duration::from_secs(1));
            loop { tokio::select! {
                value=&mut call=>break value.map_err(anyhow::Error::from),
                _=check.tick()=>{
                    if cancel.is_some_and(Path::exists) { break Err(anyhow!("复制已请求取消。")); }
                    if let Err(e)=self.current() { break Err(e); }
                    if let Some(report)=progress.as_mut() {
                        if let Err(error)=report(counter.bytes()) {break Err(error);}
                    }
                }
            }}
        };
        client.close().await;
        reap(child).await;
        result
    }

    pub async fn upload(&mut self,request:DataRequest,reader:BoxReader,cancel:Option<&Path>,mut progress:Option<ProgressCallback<'_>>) -> Result<DataReceipt> {
        let (child,mut client)=self.data(cancel).await?;
        let counter=client.progress();
        let result={
            let call=client.put(request,reader);
            tokio::pin!(call);
            let mut check=tokio::time::interval(Duration::from_secs(1));
            loop { tokio::select! {
                value=&mut call=>break value.map_err(anyhow::Error::from),
                _=check.tick()=>{
                    if cancel.is_some_and(Path::exists) { break Err(anyhow!("复制已请求取消。")); }
                    if let Err(e)=self.current() { break Err(e); }
                    if let Some(report)=progress.as_mut() {
                        if let Err(error)=report(counter.bytes()) {break Err(error);}
                    }
                }
            }}
        };
        client.close().await;
        reap(child).await;
        result
    }
}

// Credential clones retain the core's in-memory rotating leaf cache. Observe
// the same file identity stamp as the roster so repairs/replacements are read.
fn credentials(state:&Path, local:&MemberRef)->Result<NativeCredentials> {
    use std::io::Read;
    static SAVED: Mutex<Option<(PathBuf,MemberRef,node::FileStamp,NativeCredentials)>> = Mutex::new(None);
    let mut saved=SAVED.lock().map_err(|_|anyhow!("原生凭据缓存不可用。"))?;
    let path=state.join("mesh/native").join(format!("{}-{}.json",local.member,local.incarnation));
    let mut file=std::fs::File::open(&path)?;
    let stamp=node::snapshot_stamp(&file);
    if let Some((_,_,_,credentials))=saved.as_ref()
        .filter(|(path,member,old,_)|path==state&&member==local&&Some(*old)==stamp) {
        return Ok(credentials.clone());
    }
    let mut bytes=Vec::new();file.read_to_end(&mut bytes)?;
    let credentials:NativeCredentials=serde_json::from_slice(bytes.strip_prefix(&[0xef,0xbb,0xbf]).unwrap_or(&bytes))?;
    *saved=stamp.map(|stamp|(state.into(),local.clone(),stamp,credentials.clone()));
    Ok(credentials)
}

pub(crate) fn before_submit(code:ErrorCode,error:anyhow::Error)->anyhow::Error {
    let code=error.chain().find_map(|cause|cause.downcast_ref::<RpcError>())
        .map_or(code,|error|error.code);
    RpcError::before(code,error.to_string()).into()
}

pub(crate) fn executor() -> Result<&'static tokio::runtime::Runtime> {
    static EXECUTOR: OnceLock<std::result::Result<tokio::runtime::Runtime,String>> = OnceLock::new();
    EXECUTOR.get_or_init(||tokio::runtime::Builder::new_multi_thread().worker_threads(2)
        .thread_name("weviar-storage").enable_all().build().map_err(|e|e.to_string()))
        .as_ref().map_err(|e|anyhow!("{e}"))
}

pub(crate) fn data_request(request_id:&str,operation:Value) -> Result<DataRequest> {
    // Legacy servers ignore the lease header. Allow slow transfers a larger
    // absolute budget there; the caller still detects 120s without progress.
    Ok(DataRequest::new(request_id.to_owned(),serde_json::from_value(operation)?,Duration::from_secs(24*3600)))
}

#[cfg(test)]
pub(crate) fn request(state:&Path,target:MemberRef,request_id:&str,operation:Value)->Result<Value> {
    let mut client=Client::new(state,target).map_err(|e|before_submit(ErrorCode::CapabilityUnavailable,e))?;
    executor().map_err(|e|before_submit(ErrorCode::Internal,e))?.block_on(async {
        let result=client.control(request_id,operation).await;
        client.close_control().await;
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unchanged_roster_is_reused_and_revocation_never_becomes_cached_success() -> Result<()> {
        let directory=tempfile::tempdir()?;
        let state=directory.path();
        let credentials=NativeCredentials::generate()?;
        let profile=mesh::Profile {endpoint:"a".repeat(64),member:mesh::local_member(state)?,
            incarnation:"b".repeat(32),name:"synthetic native member".into(),ssh_access:None,
            native_access:Some(credentials.native_access()?)};
        node::write_json(&state.join("mesh/profile.json"),&json!(profile))?;
        mesh::create(state,&profile)?;
        let local=MemberRef::from(&profile);
        let snapshot=mesh::export_snapshot(state)?;
        let trust=NativeTrust::from_verified_view(&snapshot.view)?;
        let changes=trust.changes();
        let client=Client {state:state.into(),target:local.clone(),local:local.clone(),
            tls:NativeTls::new(local,&credentials,trust.clone())?,trust,
            via:None, roster_digest:Mutex::new(snapshot.digest.clone()),control:None,near:false,asked:std::time::Instant::now()};
        client.current()?;
        client.current()?;
        assert!(!changes.has_changed()?);
        mesh::retire(state,&profile.endpoint,&profile.incarnation)?;
        assert!(client.current().is_err());
        assert!(changes.has_changed()?);
        assert!(client.current().is_err());
        assert_eq!(*client.roster_digest.lock().unwrap(),snapshot.digest);
        Ok(())
    }

    #[test]
    fn missing_local_setup_has_not_submitted_a_request() -> Result<()> {
        let state=tempfile::tempdir()?;
        let target=MemberRef {endpoint:"a".repeat(64),member:"b".repeat(64),incarnation:"c".repeat(32)};
        let error=request(state.path(),target,"original",json!({"method":"device.status"})).unwrap_err();
        let typed=error.downcast_ref::<RpcError>().unwrap();
        assert_eq!(typed.execution,weviar_core::rpc::ExecutionState::NotStarted);
        assert_eq!(typed.code,ErrorCode::CapabilityUnavailable);
        assert!(std::ptr::eq(executor()?,executor()?));
        Ok(())
    }

    #[test]
    fn credential_replacement_invalidates_the_same_member_cache() -> Result<()> {
        let state=tempfile::tempdir()?;
        let member=MemberRef {endpoint:"a".repeat(64),member:"b".repeat(64),incarnation:"c".repeat(32)};
        let path=state.path().join("mesh/native").join(format!("{}-{}.json",member.member,member.incarnation));
        node::private_directory(path.parent().unwrap())?;
        let first=NativeCredentials::generate()?;
        node::write_json(&path,&serde_json::to_value(&first)?)?;
        assert_eq!(credentials(state.path(),&member)?.native_access()?,first.native_access()?);
        let replacement=NativeCredentials::generate()?;
        node::write_json(&path,&serde_json::to_value(&replacement)?)?;
        assert_eq!(credentials(state.path(),&member)?.native_access()?,replacement.native_access()?);
        Ok(())
    }
}
