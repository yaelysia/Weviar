//! Account-owned native sessions for storage workers and the existing node.
//! Pigeons remains the desktop transport; no second Endpoint or localhost proxy.
use crate::node::{self, mesh, transport::Transport};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::Value;
use std::{path::{Path, PathBuf}, process::{Command, Stdio}, sync::{Mutex, OnceLock}, time::Duration};
use tokio::io::AsyncWrite;
use weviar_core::{identity::MemberRef,
    rpc::{ErrorCode, RpcClient, RpcError, RpcOperation, RpcRequest, RpcResponse},
    storage::{DataClient, DataRequest, DataReceipt, BoxReader},
    tls::{AuthenticatedIo, NativeCredentials, NativeTls, NativeTrust},
    tunnel::{self, NativeTunnel}};

type Pipe = tokio::io::Join<tokio::process::ChildStdout, tokio::process::ChildStdin>;
type ProgressCallback<'a> = &'a mut (dyn FnMut(u64) -> Result<()> + Send);

pub(crate) struct Client {
    state: PathBuf,
    target: MemberRef,
    local: MemberRef,
    tls: NativeTls,
    trust: NativeTrust,
    binary: PathBuf,
    roster_digest: Mutex<String>,
    control: Option<(tokio::process::Child, RpcClient)>,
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
        let binary = Transport::new(state).ensure()?;
        Ok(Self { state:state.into(), target, local, tls, trust, binary,
            roster_digest:Mutex::new(snapshot.digest), control:None })
    }

    fn current(&self) -> Result<()> {
        let mut digest = self.roster_digest.lock().map_err(|_|anyhow!("原生名册状态不可用。"))?;
        let snapshot = mesh::export_snapshot(&self.state)?;
        if *digest == snapshot.digest { return Ok(()); }
        let view = &snapshot.view;
        self.trust.update_verified_view(&view)?;
        ensure!(view.active().iter().any(|p|MemberRef::from(p)==self.local)
            && view.active().iter().any(|p|MemberRef::from(p)==self.target),
            "传输所属成员或目标成员已撤权。");
        *digest = snapshot.digest;
        Ok(())
    }

    async fn connect(&self, deadline:tokio::time::Instant) -> Result<(tokio::process::Child, AuthenticatedIo<tokio_rustls::client::TlsStream<Pipe>>)> {
        self.current().map_err(|e|before_submit(ErrorCode::MemberRevoked,e))?;
        let mut command = Command::new(&self.binary);
        node::transport::quiet(command.args(["fly","--stdio",&self.target.endpoint]))
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let mut child = tokio::process::Command::from(command).kill_on_drop(true).spawn()?;
        let input = child.stdin.take().context("原生数据连接缺少输入。")?;
        let output = child.stdout.take().context("原生数据连接缺少输出。")?;
        let result = tokio::time::timeout_at(deadline, async {
            let mut stream = tokio::io::join(output,input);
            tunnel::write_native(&mut stream,&NativeTunnel {version:1,source:self.local.clone(),target:self.target.clone()}).await?;
            self.tls.connect_until(stream,&self.target,deadline).await
        }).await.map_err(|_|RpcError::before(ErrorCode::DeadlineExceeded,
            "原生连接建立超时，尚未提交存储请求。").into()).and_then(|v|v);
        match result {
            Ok(io)=>Ok((child,io)),
            Err(error)=>{ let _=child.start_kill(); let _=child.wait().await; Err(error) }
        }
    }

    pub async fn control(&mut self, request_id:&str, operation:Value) -> Result<Value> {
        self.current().map_err(|e|before_submit(ErrorCode::MemberRevoked,e))?;
        let operation: RpcOperation = serde_json::from_value(operation)
            .map_err(|e|before_submit(ErrorCode::InvalidRequest,e.into()))?;
        let deadline=tokio::time::Instant::now()+Duration::from_secs(30);
        let request = RpcRequest::new(request_id.to_owned(),operation,Duration::from_secs(30));
        if self.control.as_ref().is_some_and(|(_,client)| !client.is_reusable()) {
            self.close_control().await;
        }
        if self.control.is_none() {
            let (mut child,io)=self.connect(deadline).await
                .map_err(|e|before_submit(ErrorCode::ConnectionClosed,e))?;
            let client=tokio::time::timeout_at(deadline,RpcClient::connect(io,self.trust.clone()))
                .await.map_err(|_|before_submit(ErrorCode::DeadlineExceeded,anyhow!("原生连接建立超时，尚未提交存储请求。")))
                .and_then(|v|v.map_err(|e|before_submit(ErrorCode::ConnectionClosed,e)));
            let client=match client {
                Ok(client)=>client,
                Err(error)=>{
                    let _=child.start_kill();
                    let _=tokio::time::timeout(Duration::from_secs(2),child.wait()).await;
                    return Err(error);
                }
            };
            self.control=Some((child,client));
        }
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
        if let Some((mut child,client))=self.control.take() {
            drop(client);
            let _=child.start_kill();
            let _=tokio::time::timeout(Duration::from_secs(2),child.wait()).await;
        }
    }

    async fn data(&mut self,cancel:Option<&Path>) -> Result<(tokio::process::Child,DataClient)> {
        // A large transfer must not leave a control connection idle past its
        // header budget. The next control request gets a fresh authenticated pipe.
        self.close_control().await;
        if cancel.is_some_and(Path::exists) {return Err(anyhow!("复制已请求取消。"));}
        let deadline=tokio::time::Instant::now()+Duration::from_secs(45);
        let dial=self.connect(deadline);tokio::pin!(dial);
        let mut check=tokio::time::interval(Duration::from_millis(250));
        let (child,io)=loop {tokio::select! {
            result=&mut dial=>break result?,
            _=check.tick()=>{if cancel.is_some_and(Path::exists){return Err(anyhow!("复制已请求取消。"));}}
        }};
        let client=tokio::time::timeout_at(deadline,DataClient::connect(io,self.trust.clone()))
            .await.context("原生数据连接建立超时，尚未提交存储请求。")??;
        Ok((child,client))
    }

    pub async fn download<W:AsyncWrite+Unpin+Send>(&mut self, request:DataRequest,
        writer:&mut W, cancel:Option<&Path>, mut progress:Option<ProgressCallback<'_>>) -> Result<DataReceipt> {
        let (mut child,mut client)=self.data(cancel).await?;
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
        let _=child.start_kill(); let _=tokio::time::timeout(Duration::from_secs(2),child.wait()).await;
        result
    }

    pub async fn upload(&mut self,request:DataRequest,reader:BoxReader,cancel:Option<&Path>,mut progress:Option<ProgressCallback<'_>>) -> Result<DataReceipt> {
        let (mut child,mut client)=self.data(cancel).await?;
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
        let _=child.start_kill(); let _=tokio::time::timeout(Duration::from_secs(2),child.wait()).await;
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
    let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis() as u64;
    Ok(serde_json::from_value(serde_json::json!({"protocol":1,"request_id":request_id,
        "deadline_unix_ms":now+30*60*1000,"operation":operation}))?)
}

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
            tls:NativeTls::new(local,&credentials,trust.clone())?,trust,binary:PathBuf::new(),
            roster_digest:Mutex::new(snapshot.digest.clone()),control:None};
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
