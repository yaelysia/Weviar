use super::{Descriptor,STANDARD,Engine};
use crate::agent::transport::ChildGroup;
use anyhow::{ensure,Context,Result};
use bytes::Bytes;
use http_body_util::{combinators::UnsyncBoxBody,BodyExt,Full};
use hyper::{body::Incoming,Request,Response,Uri};
use hyper_util::{client::legacy::{Client,connect::{Connected,Connection}},rt::{TokioIo,TokioTimer}};
use rustls::{ClientConfig,RootCertStore,pki_types::{CertificateDer,ServerName}};
use serde::{Deserialize,Serialize};
use std::{future::Future,io,net::{SocketAddr,TcpListener},pin::Pin,process::{Command,Stdio},sync::{Arc,OnceLock},task::{Context as TaskContext,Poll},time::Duration};
use tokio::{io::{AsyncRead,AsyncWrite,ReadBuf},sync::{watch,Semaphore,OwnedSemaphorePermit},task::JoinSet,time::timeout};
use tokio_rustls::TlsConnector;
use tower_service::Service;

#[derive(Clone,Deserialize,Serialize)]
#[serde(tag="kind",rename_all="snake_case")]
pub enum Transport {Local,Command{argv:Vec<String>},Paired{argv:Vec<String>,profile:std::path::PathBuf}}

#[path="routes.rs"]
mod routes;
#[path="stream.rs"]
mod stream;
#[derive(Clone,Deserialize,Serialize)]
pub struct Config {
    pub descriptor:Descriptor,
    pub transport:Transport,
    #[serde(default)]
    pub listen:u16,
}

type Body=UnsyncBoxBody<Bytes,hyper::Error>;
type Reply=Response<Body>;
fn reject(status:u16,message:&str)->Reply {
    let bytes=serde_json::json!({"error":message}).to_string();
    Response::builder().status(status).header("Content-Type","application/json")
        .header("Cache-Control","no-store").header("Connection","close")
        .body(Full::new(Bytes::from(bytes)).map_err(|never|match never{}).boxed_unsync()).unwrap()
}

fn runtime()->Result<&'static tokio::runtime::Runtime> {
    static RUNTIME:OnceLock<tokio::runtime::Runtime>=OnceLock::new();
    if let Some(runtime)=RUNTIME.get(){return Ok(runtime);}
    let runtime=tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().thread_name("console-proxy").build()?;
    let _=RUNTIME.set(runtime);Ok(RUNTIME.get().unwrap())
}

pub struct Proxy {url:String,stop:watch::Sender<bool>}
impl Proxy {
    pub fn start(config:Config)->Result<Self> {
        config.descriptor.validate()?;
        let mut roots=RootCertStore::empty();
        roots.add(CertificateDer::from(STANDARD.decode(&config.descriptor.ca_der)?))?;
        let provider=Arc::new(rustls::crypto::ring::default_provider());
        let mut tls=ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions()?
            .with_root_certificates(roots).with_no_client_auth();
        tls.enable_early_data=false;
        tls.alpn_protocols=vec![b"http/1.1".to_vec()];
        let leaf=STANDARD.decode(&config.descriptor.leaf_der)?;
        ensure!(!leaf.is_empty(),"控制台叶证书为空。");
        if let Transport::Command{argv}|Transport::Paired{argv,..}=&config.transport {ensure!(!argv.is_empty() && !argv[0].is_empty(),"缺少控制台连接命令。");}
        let listener=TcpListener::bind(("127.0.0.1",config.listen))?;
        listener.set_nonblocking(true)?;
        let url=format!("http://{}",listener.local_addr()?);
        let (stop,rx)=watch::channel(false);
        let worker=Worker {url:url.clone(),config:Arc::new(config),tls:Arc::new(tls),leaf:Arc::new(leaf),stop:rx};
        runtime()?.spawn(worker.run(listener));
        Ok(Self{url,stop})
    }
    pub fn url(&self)->&str{&self.url}
    pub fn close(&self){self.stop.send_replace(true);}
}
impl Drop for Proxy {fn drop(&mut self){self.close();}}

#[derive(Clone)]
struct ScopedExecutor(watch::Receiver<bool>);
impl<F> hyper::rt::Executor<F> for ScopedExecutor
where F:Future+Send+'static,F::Output:Send {
    fn execute(&self,future:F) {
        let mut stop=self.0.clone();
        tokio::spawn(async move {
            if *stop.borrow(){return;}
            tokio::select!{_ = future=>{},_ = stop.changed()=>{}}
        });
    }
}

trait Duplex:AsyncRead+AsyncWrite+Unpin+Send{}
impl<T:AsyncRead+AsyncWrite+Unpin+Send> Duplex for T{}
struct ProcessIo {
    input:tokio::process::ChildStdin,
    output:tokio::process::ChildStdout,
    _group:ChildGroup,
}
impl AsyncRead for ProcessIo {
    fn poll_read(mut self:Pin<&mut Self>,cx:&mut TaskContext<'_>,buffer:&mut ReadBuf<'_>)->Poll<io::Result<()>> {Pin::new(&mut self.output).poll_read(cx,buffer)}
}
impl AsyncWrite for ProcessIo {
    fn poll_write(mut self:Pin<&mut Self>,cx:&mut TaskContext<'_>,bytes:&[u8])->Poll<io::Result<usize>>{Pin::new(&mut self.input).poll_write(cx,bytes)}
    fn poll_flush(mut self:Pin<&mut Self>,cx:&mut TaskContext<'_>)->Poll<io::Result<()>>{Pin::new(&mut self.input).poll_flush(cx)}
    fn poll_shutdown(mut self:Pin<&mut Self>,cx:&mut TaskContext<'_>)->Poll<io::Result<()>>{Pin::new(&mut self.input).poll_shutdown(cx)}
}

struct Upstream {
    io:TokioIo<tokio_rustls::client::TlsStream<Box<dyn Duplex>>>,
    _slot:OwnedSemaphorePermit,
}
impl Connection for Upstream {fn connected(&self)->Connected{Connected::new()}}
impl hyper::rt::Read for Upstream {
    fn poll_read(mut self:Pin<&mut Self>,cx:&mut TaskContext<'_>,buf:hyper::rt::ReadBufCursor<'_>)->Poll<io::Result<()>> {
        hyper::rt::Read::poll_read(Pin::new(&mut self.io),cx,buf)
    }
}
impl hyper::rt::Write for Upstream {
    fn poll_write(mut self:Pin<&mut Self>,cx:&mut TaskContext<'_>,buf:&[u8])->Poll<io::Result<usize>>{hyper::rt::Write::poll_write(Pin::new(&mut self.io),cx,buf)}
    fn poll_flush(mut self:Pin<&mut Self>,cx:&mut TaskContext<'_>)->Poll<io::Result<()>>{hyper::rt::Write::poll_flush(Pin::new(&mut self.io),cx)}
    fn poll_shutdown(mut self:Pin<&mut Self>,cx:&mut TaskContext<'_>)->Poll<io::Result<()>>{hyper::rt::Write::poll_shutdown(Pin::new(&mut self.io),cx)}
}

#[derive(Clone)]
struct Connector {config:Arc<Config>,tls:Arc<ClientConfig>,leaf:Arc<Vec<u8>>,slots:Arc<Semaphore>,stop:watch::Receiver<bool>}
impl Connector {
    async fn open(self)->Result<Upstream> {
        let slot=self.slots.clone().acquire_owned().await?;
        let io:Box<dyn Duplex>=match &self.config.transport {
            Transport::Local=>{
                let port=self.config.descriptor.port;
                let socket=tokio::task::spawn_blocking(move||->io::Result<std::net::TcpStream>{
                    let socket=std::net::TcpStream::connect_timeout(&([127,0,0,1],port).into(),Duration::from_secs(3))?;
                    crate::system::verify_socket_server(&socket,None)?;
                    socket.set_nonblocking(true)?;socket.set_nodelay(true)?;Ok(socket)
                }).await??;
                Box::new(tokio::net::TcpStream::from_std(socket)?)
            }
            Transport::Command{argv}|Transport::Paired{argv,..}=>{
                let mut command=Command::new(&argv[0]);
                command.args(&argv[1..]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
                let mut group=ChildGroup::spawn(&mut command)?;
                let input=tokio::process::ChildStdin::from_std(group.inner().stdin.take().context("控制台中继缺少输入。")?)?;
                let output=tokio::process::ChildStdout::from_std(group.inner().stdout.take().context("控制台中继缺少输出。")?)?;
                Box::new(ProcessIo{input,output,_group:group})
            }
        };
        let stream=TlsConnector::from(self.tls).connect(ServerName::try_from("localhost")?,io).await?;
        // Normal CA/SAN/signature verification has already succeeded. Pin the
        // exact instance certificate before Hyper can write any HTTP bytes.
        ensure!(stream.get_ref().1.peer_certificates().and_then(|c|c.first()).is_some_and(|cert|cert.as_ref()==self.leaf.as_slice()),"控制台实例证书已变化，请重新打开。");
        Ok(Upstream{io:TokioIo::new(stream),_slot:slot})
    }
}
impl Service<Uri> for Connector {
    type Response=Upstream;
    type Error=io::Error;
    type Future=Pin<Box<dyn Future<Output=io::Result<Upstream>>+Send>>;
    fn poll_ready(&mut self,_:&mut TaskContext<'_>)->Poll<io::Result<()>> {Poll::Ready(Ok(()))}
    fn call(&mut self,_:Uri)->Self::Future {
        let connector=self.clone();let mut stop=self.stop.clone();
        Box::pin(async move {
            if *stop.borrow(){return Err(io::ErrorKind::ConnectionAborted.into());}
            tokio::select!{
                result=timeout(Duration::from_secs(15),connector.open())=>result.map_err(|_|io::Error::from(io::ErrorKind::TimedOut))?.map_err(io::Error::other),
                _=stop.changed()=>Err(io::ErrorKind::ConnectionAborted.into()),
            }
        })
    }
}

type HttpClient=Client<Connector,Body>;
struct Worker {url:String,config:Arc<Config>,tls:Arc<ClientConfig>,leaf:Arc<Vec<u8>>,stop:watch::Receiver<bool>}
impl Worker {
    fn client(&self,config:Arc<Config>)->HttpClient {
        let connector=Connector{config,tls:self.tls.clone(),leaf:self.leaf.clone(),slots:Arc::new(Semaphore::new(4)),stop:self.stop.clone()};
        Client::builder(ScopedExecutor(self.stop.clone())).pool_timer(TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(60)).pool_max_idle_per_host(4)
            .retry_canceled_requests(false).build(connector)
    }
    async fn run(self,listener:TcpListener) {
        let Ok(listener)=tokio::net::TcpListener::from_std(listener) else {return};
        let client=routes::Pool::start(&self);let events=self.client(self.config.clone());
        let mut stop=self.stop.clone();let mut tasks=JoinSet::new();let slots=Arc::new(Semaphore::new(32));
        let worker=Arc::new(self);
        loop {
            if *stop.borrow(){break;}
            tokio::select!{
                accepted=listener.accept()=>{
                    let Ok((socket,remote))=accepted else {break};
                    let _=socket.set_nodelay(true);
                    let Ok(slot)=slots.clone().try_acquire_owned() else {continue};
                    let worker=worker.clone();let client=client.clone();let events=events.clone();
                    tasks.spawn(async move {
                        let _slot=slot;
                        let Ok(SocketAddr::V4(local))=socket.local_addr() else{return};
                        let SocketAddr::V4(remote)=remote else{return};
                        let owned=tokio::task::spawn_blocking(move||crate::system::socket_owner(remote,local)).await.unwrap_or(false);
                        let mut stop=worker.stop.clone();
                        if *stop.borrow(){return;}
                        let service=hyper::service::service_fn(move|request|{
                            let worker=worker.clone();let client=client.clone();let events=events.clone();
                            async move {Ok::<_,std::convert::Infallible>(if owned {worker.request(request,client,events).await}else{reject(403,"无法确认浏览器连接属于当前账户。")})}
                        });
                        let connection=hyper::server::conn::http1::Builder::new().timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(10)).max_buf_size(512*1024)
                            .serve_connection(TokioIo::new(socket),service).with_upgrades();
                        tokio::select!{_=connection=>{},_=stop.changed()=>{}}
                    });
                }
                _=stop.changed()=>break,
                _=tasks.join_next(),if !tasks.is_empty()=>{},
            }
        }
        // Abort both the browser tasks and every client driver (ScopedExecutor)
        // on the same cancellation signal; no SSE or idle SSH survives revocation.
        tasks.abort_all();while tasks.join_next().await.is_some(){}
    }
    async fn request(&self,mut request:Request<Incoming>,client:Arc<routes::Pool>,events:HttpClient)->Reply {
        let host=self.url.strip_prefix("http://").unwrap();
        if request.headers().get("host").and_then(|h|h.to_str().ok())!=Some(host)
            || request.headers().get_all("host").iter().count()!=1
            || request.headers().get("origin").is_some_and(|h|h.to_str().ok()!=Some(&self.url))
            || request.headers().get_all("origin").iter().count()>1
            || request.uri().scheme().is_some() || request.uri().authority().is_some() {
            return reject(403,"控制台请求来源无效。");
        }
        let path=request.uri().path_and_query().map(|p|p.as_str()).unwrap_or("/").to_owned();
        if !path.starts_with('/') {return reject(400,"控制台请求路径无效。");}
        if path=="/api/cc-stream" {
            return stream::upgrade(request,self,client)
        }
        // Owner and MCP credentials have their own account/bearer endpoint.
        if path.starts_with("/mcp/") || path.split('?').next().is_some_and(|p|matches!(p,"/api/github-owner"|"/api/project-owner")) {
            return reject(404,"此入口不提供控制协议。");
        }
        let stream=request.headers().get("accept").is_some_and(|v|v.as_bytes().windows(17).any(|s|s==b"text/event-stream")) || path.starts_with("/api/events");
        strip_hop_headers(request.headers_mut());
        request.headers_mut().remove("x-wevia-console");
        let backend=format!("127.0.0.1:{}",self.config.descriptor.port);
        let Ok(uri)=format!("https://{backend}{path}").parse() else {return reject(400,"控制台请求路径无效。");};
        *request.uri_mut()=uri;
        request.headers_mut().insert("host",backend.parse().unwrap());
        if request.headers().contains_key("origin") {request.headers_mut().insert("origin",format!("https://{backend}").parse().unwrap());}
        request.headers_mut().insert("x-wevia-console",self.config.descriptor.credential.parse().unwrap());
        // A history query or a slow asset download must never occupy a key's warm SSH connection.
        client.touch();
        let request=request.map(BodyExt::boxed_unsync);
        if client.enabled() && path=="/api/cc-terminal" {
            return client.terminal(request,&path).await
        }
        let selected=if stream{&events}else{&client.ordinary};
        match timeout(Duration::from_secs(90),selected.request(request)).await {
            Ok(Ok(mut response))=>{
                strip_hop_headers(response.headers_mut());
                response.map(|body|body.boxed_unsync())
            }
            _=>reject(502,"控制台连接中断或实例已变化。写操作结果可能未知，请读取状态后再决定是否重试。"),
        }
    }
}
fn strip_hop_headers(headers:&mut hyper::HeaderMap) {
    let named:Vec<String>=headers.get_all("connection").iter().filter_map(|v|v.to_str().ok())
        .flat_map(|s|s.split(',').map(|v|v.trim().to_owned())).collect();
    for name in named {headers.remove(name);}
    for name in ["connection","keep-alive","proxy-authenticate","proxy-authorization","te","trailer","transfer-encoding","upgrade"] {headers.remove(name);}
}

/// The local front-end client also verifies the process on its socket. This
/// covers a proxy port reused after revocation, including GETs and images.
pub(crate) fn owned_get(base:&str,path:&str,deadline:Duration,limit:usize)->Result<(u16,hyper::HeaderMap,Vec<u8>)> {
    let port=base.strip_prefix("http://127.0.0.1:").and_then(|p|p.parse::<u16>().ok()).filter(|p|*p!=0).context("本机组件地址无效。")?;
    ensure!(path.starts_with('/') && !path.contains(['\r','\n']),"组件路径无效。");
    let path=path.to_owned();let (tx,rx)=std::sync::mpsc::sync_channel(1);
    runtime()?.spawn(async move {
        let result=timeout(deadline,async move {
            let socket=tokio::task::spawn_blocking(move||->io::Result<std::net::TcpStream>{
                let socket=std::net::TcpStream::connect_timeout(&([127,0,0,1],port).into(),deadline)?;
                crate::system::verify_socket_server(&socket,Some(std::time::Instant::now()+deadline))?;
                socket.set_nonblocking(true)?;Ok(socket)
            }).await??;
            let socket=tokio::net::TcpStream::from_std(socket)?;
            let (mut sender,connection)=hyper::client::conn::http1::handshake(TokioIo::new(socket)).await?;
            let driver=tokio::spawn(connection);
            struct Driver(tokio::task::JoinHandle<Result<(),hyper::Error>>);
            impl Drop for Driver {fn drop(&mut self){self.0.abort();}}
            let _driver=Driver(driver);
            let request=Request::builder().uri(path).header("Host",format!("127.0.0.1:{port}"))
                .header("Connection","close").body(Full::new(Bytes::new()))?;
            let response=sender.send_request(request).await?;
            let (parts,body)=response.into_parts();
            let bytes=http_body_util::Limited::new(body,limit).collect().await.map_err(|e|anyhow::anyhow!("{e}"))?.to_bytes();
            Ok::<_,anyhow::Error>((parts.status.as_u16(),parts.headers,bytes.to_vec()))
        }).await.map_err(|_|anyhow::anyhow!("读取组件超时。")).and_then(|v|v);
        let _=tx.send(result);
    });
    rx.recv_timeout(deadline+Duration::from_millis(100)).context("读取组件超时。")?
}
