//! Framed membership traffic and authenticated SSH streams share one Pigeons
//! endpoint. Pigeons' temporary dialer identity is never an access decision.
use super::{mesh, service::Node};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashMap, io::{self,Read,Write}, net::{Ipv4Addr,Shutdown,TcpListener,TcpStream},
    path::{Path,PathBuf}, sync::{Arc,Mutex,Weak,atomic::{AtomicBool,AtomicU64,AtomicUsize,Ordering}},
    thread, time::{Duration, SystemTime, UNIX_EPOCH}};
use subtle::ConstantTimeEq;

mod client;
mod wire;
pub use client::proxy;
use wire::*;

struct Stream {
    endpoint: String,
    incarnation: String,
    socket: TcpStream,
    sshd: TcpStream,
}

#[derive(Clone, Serialize, Deserialize)]
struct Application {
    ticket: Ticket,
    expires: u64,
    reserved_domain: Option<String>,
}

fn now() -> Result<u64> { Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()) }

fn ticket_path(state:&Path) -> PathBuf { state.join("mesh/join-request.json") }

pub struct Gateway {
    state: PathBuf,
    listener: Mutex<Option<TcpListener>>,
    port: u16,
    next: AtomicU64,
    serving: AtomicUsize,
    closed: AtomicBool,
    streams: Mutex<HashMap<u64,Stream>>,
    last_members: Mutex<Vec<(String,String)>>,
    ticket: Mutex<Option<Application>>,
    verifying: AtomicUsize,
}

impl Gateway {
    pub fn open(state:&Path) -> Result<Arc<Self>> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST,0))?;
        let saved=super::json_file(&ticket_path(state)).ok()
            .and_then(|v| serde_json::from_value::<Application>(v).ok())
            .filter(|a| a.expires>now().unwrap_or(u64::MAX));
        Ok(Arc::new(Self { state:state.to_owned(), port:listener.local_addr()?.port(),
            listener:Mutex::new(Some(listener)), next:0.into(), serving:0.into(), closed:false.into(),
            streams:Default::default(),last_members:Default::default(), ticket:Mutex::new(saved), verifying:0.into() }))
    }

    pub fn port(&self) -> u16 { self.port }

    pub fn attach(self:&Arc<Self>, node:Weak<Node>) {
        let Some(listener) = self.listener.lock().unwrap().take() else { return; };
        let gateway = self.clone();
        thread::spawn(move || {
            for socket in listener.incoming() {
                if gateway.closed.load(Ordering::Acquire) { break; }
                let Ok(socket) = socket else { break; };
                let Some(node) = node.upgrade() else { break; };
                if gateway.serving.fetch_add(1,Ordering::AcqRel) >= 96 {
                    gateway.serving.fetch_sub(1,Ordering::AcqRel);
                    continue;
                }
                let g = gateway.clone();
                if thread::Builder::new().name("mesh-ingress".into()).spawn(move || {
                    // Invalid handshakes end here, before any general HTTP or sshd access.
                    let _ = g.serve(&node,socket);
                    g.serving.fetch_sub(1,Ordering::AcqRel);
                }).is_err() { gateway.serving.fetch_sub(1,Ordering::AcqRel); }
            }
        });
    }

    pub fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.prune(&[]);
            let _ = TcpStream::connect((Ipv4Addr::LOCALHOST,self.port));
        }
    }

    pub fn prune(&self, active:&[(String,String)]) {
        let mut previous=self.last_members.lock().unwrap();
        let removal=previous.iter().any(|p| !active.contains(p));
        self.streams.lock().unwrap().retain(|_,stream| {
            // A legacy SSH stream has no authenticated member label until sshd
            // authenticates it, so close it conservatively on any revocation.
            let keep = if stream.endpoint.is_empty() { !removal && !self.closed.load(Ordering::Acquire) }
                else {active.iter().any(|(e,i)| *e == stream.endpoint && *i == stream.incarnation)};
            if !keep {
                let _ = stream.socket.shutdown(Shutdown::Both);
                let _ = stream.sshd.shutdown(Shutdown::Both);
            }
            keep
        });
        previous.clear();
        previous.extend_from_slice(active);
    }

    pub fn request_code(&self, node:&Node) -> Result<Value> {
        let p = node.mesh_profile()?;
        ensure!(!mesh::active(&self.state)?.iter().any(|r|r.member == p.member),"本机已经加入织域。");
        let ticket = Ticket { profile:p, challenge:nonce()? };
        let data = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&ticket)?);
        let result = json!({"code":format!("wevia-join-v1.{data}"),"profile":ticket.profile,"expires_in":600});
        let application=Application {ticket,expires:now()?+600,reserved_domain:None};
        let mut stored=self.ticket.lock().unwrap();
        super::write_json(&ticket_path(&self.state),&serde_json::to_value(&application)?)?;
        *stored=Some(application);
        Ok(result)
    }

    pub fn admit(&self, node:&Node, code:&str) -> Result<Value> {
        self.admit_inner(node,code,None)
    }

    pub fn admit_expected(&self, node:&Node, code:&str, endpoint:&str) -> Result<Value> {
        self.admit_inner(node,code,Some(endpoint))
    }

    fn admit_inner(&self, node:&Node, code:&str, expected:Option<&str>) -> Result<Value> {
        let encoded = code.trim().strip_prefix("wevia-join-v1.").context("申请码格式不正确。")?;
        ensure!(encoded.len() <= HEADER_LIMIT, "申请码过长。");
        let ticket:Ticket = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?;
        ticket.profile.validate()?;
        if let Some(endpoint) = expected {
            ensure!(endpoint == ticket.profile.endpoint,"迁入申请与原连接设备不匹配。");
            ensure!(!mesh::known(&self.state,endpoint)? || mesh::active(&self.state)?.contains(&ticket.profile),
                "旧配对不能恢复已退役的成员。");
        }
        ensure!(hex(&ticket.challenge,64), "申请码无效。");
        let local = mesh::current_profile(&self.state)?.context("请先创建或加入织域。")?;
        ensure!(mesh::active(&self.state)?.contains(&local), "本机成员身份已失效。");
        ensure!(ticket.profile.endpoint != local.endpoint && ticket.profile.member != local.member,"不能接纳本机。");
        let result = client::join(&self.state,&local,&ticket,expected.is_some());
        // A lost response can follow a durably committed admission on either side.
        // Keep local authorizations retryable even when the response was lost.
        let projection = node.apply_mesh();
        let remote_applied=result?;
        let error=projection.err().map(|e|e.to_string()).or_else(||
            (!remote_applied).then(||"对端已加入，SSH 授权尚待应用。".to_owned()));
        Ok(json!({"accepted":true,"profile":ticket.profile,"authorization_error":error}))
    }

    pub fn sync(&self, node:&Node, endpoint:&str) -> Result<()> {
        let local = mesh::current_profile(&self.state)?.context("本机没有入域记录。")?;
        let target = mesh::last_profile(&self.state,endpoint)?.context("设备没有入域记录。")?;
        ensure!(target.member != local.member,"不能与本机同步。");
        client::sync(&self.state,&local,&target)?;
        node.apply_mesh()
    }

    pub fn deliver_leave(&self,local:&mesh::Profile,target:&mesh::Profile,domain:&str,proof:&Value)->Result<()> {
        client::deliver_leave(&self.state,local,target,domain,proof)
    }

    fn pending(&self,h:&Hello) -> Result<mesh::Profile> {
        let token = h.ticket.as_deref().context("缺少入域申请。")?;
        ensure!(hex(&h.domain,64),"织域标识无效。");
        let mut stored = self.ticket.lock().unwrap();
        let application=stored.as_mut().context("申请码已失效。")?;
        ensure!(application.expires > now()? && hex(token,64)
            && application.ticket.challenge.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() == 1, "申请码已失效。");
        ensure!(application.ticket.profile.endpoint == h.to && application.ticket.profile.incarnation == h.target_incarnation,
            "申请设备身份已变化。");
        if let Some(domain)=&application.reserved_domain {
            ensure!(domain==&h.domain,"申请码已被其他织域使用。");
        } else {
            let mut reserved=application.clone();
            reserved.reserved_domain=Some(h.domain.clone());
            super::write_json(&ticket_path(&self.state),&serde_json::to_value(&reserved)?)?;
            *application=reserved;
        }
        Ok(application.ticket.profile.clone())
    }

    fn serve(&self, node:&Node, mut socket:TcpStream) -> Result<()> {
        socket.set_read_timeout(Some(Duration::from_secs(15)))?;
        socket.set_write_timeout(Some(Duration::from_secs(15)))?;
        let mut prefix = [0;4];
        socket.read_exact(&mut prefix)?;
        if prefix == *b"SSH-" {
            ensure!(!node.trial.load(Ordering::Acquire) && node.mesh_legacy_allowed(), "旧连接已停止。");
            let port = node.mesh_ssh_port().context("SSH 接入已暂停。")?;
            let mut service = connect_ssh(port)?;
            service.write_all(&prefix)?;
            let id=self.next.fetch_add(1,Ordering::Relaxed);
            {
                let mut streams=self.streams.lock().unwrap();
                ensure!(!self.closed.load(Ordering::Acquire) && node.mesh_legacy_allowed(),"旧连接已停止。");
                streams.insert(id,Stream{endpoint:String::new(),incarnation:String::new(),
                    socket:socket.try_clone()?,sshd:service.try_clone()?});
            }
            let result=bridge(socket,service);
            self.streams.lock().unwrap().remove(&id);
            return result;
        }
        ensure!(&prefix == MAGIC && !node.trial.load(Ordering::Acquire), "织域接入尚未就绪。");
        let h:Hello = read(&mut socket,HEADER_LIMIT)?;
        ensure!(hex(&h.nonce,64) && hex(&h.from,64) && hex(&h.member,64)
            && hex(&h.incarnation,32) && h.from != h.to && hex(&h.digest,64),"成员握手无效。");
        let local = if h.action == Action::Admit {
            self.pending(&h)?
        } else {
            let domain=mesh::domain(&self.state)?.context("本机尚未加入织域。")?;
            ensure!(h.ticket.is_none() && (h.domain == domain || h.action == Action::Sync),
                "织域身份不匹配。");
            mesh::current_profile(&self.state)?.context("本机没有成员身份。")?
        };
        ensure!(h.to == local.endpoint && h.target_incarnation == local.incarnation,"目标成员身份已变化。");
        let before = mesh::active(&self.state)?;
        if h.action == Action::Ssh { ensure!(before.contains(&local),"本机已退出织域。"); }
        let local_hash = if h.action == Action::Admit { String::new() } else { digest(&mesh::export(&self.state)?)? };
        let nonce = nonce()?;
        let signature = mesh::sign(&self.state,&transcript("server",&h,&nonce,&local_hash,"")?)?;
        write(&mut socket,&Challenge { nonce:nonce.clone(),digest:local_hash.clone(),signature },HEADER_LIMIT)?;
        // Bound memory used by peers presenting full proofs independently of
        // the long-lived SSH data streams.
        struct Verification<'a>(&'a AtomicUsize);
        impl Drop for Verification<'_> {
            fn drop(&mut self) { self.0.fetch_sub(1,Ordering::AcqRel); }
        }
        let previous=self.verifying.fetch_add(1,Ordering::AcqRel);
        let verification=Verification(&self.verifying);
        ensure!(previous < 8,"织域正在核验其他请求。");
        let req:Request = read(&mut socket,PROOF_LIMIT)?;
        if let Some(proof)=&req.proof {
            ensure!(proof["domain"] == h.domain,"织域证明与握手不匹配。");
        } else {
            ensure!(mesh::domain(&self.state)?.as_deref()==Some(h.domain.as_str()),"缺少织域变更证明。");
        }
        let supplied = req.proof.as_ref().map(digest).transpose()?.unwrap_or_else(||local_hash.clone());
        ensure!(h.action == Action::Admit || h.digest == supplied,"织域名册摘要不匹配。");
        mesh::verify(&h.member,&transcript("client",&h,&nonce,&local_hash,&supplied)?,&req.signature)?;
        let respond = |socket:&mut TcpStream,reply:Reply| -> Result<()> {
            let signature=mesh::sign(&self.state,&receipt(&h,&nonce,&reply)?)?;
            write(socket,&SignedReply {reply,signature},PROOF_LIMIT)
        };
        if h.action == Action::Admit {
            let proof = req.proof.as_ref().context("缺少织域名册。")?;
            // Serialize compare-and-adopt so a reissued application or a second
            // fabric cannot redeem this code after adoption.
            let stored = self.ticket.lock().unwrap();
            let application=stored.as_ref().context("申请码已撤销。")?;
            ensure!(Some(application.ticket.challenge.as_str()) == h.ticket.as_deref()
                && application.reserved_domain.as_deref()==Some(h.domain.as_str()) && application.expires>now()?,
                "申请码已失效。");
            ensure!(proof["domain"] == h.domain && mesh::standalone_active(proof)?.iter().any(|p|
                p.endpoint==h.from && p.member==h.member && p.incarnation==h.incarnation),
                "接纳操作的织域身份无效。");
            mesh::adopt(&self.state,proof,&local)?;
            drop(stored);
            return respond(&mut socket,Reply { proof:None,applied:node.apply_mesh().is_ok() });
        }
        let matches = |p:&mesh::Profile| p.member == h.member && p.endpoint == h.from && p.incarnation == h.incarnation;
        let projected = if let Some(proof) = &req.proof { mesh::preview(&self.state,proof)? } else { before.clone() };
        let known = before.iter().find(|p|matches(p));
        let present = projected.iter().any(matches);
        if !present && known.is_none() {
            if h.action == Action::Sync {
                let old = mesh::history(&self.state)?.into_iter().find(matches).context("未知成员。")?;
                let proof = mesh::removal_proof(&self.state,&old)?.context("未知成员。")?;
                return respond(&mut socket,Reply {proof:Some(proof),applied:node.apply_mesh().is_ok()});
            }
            bail!("成员已退役。");
        }
        if !present {
            ensure!(h.action == Action::Sync && known.is_some_and(|old|
                req.proof.as_ref().is_some_and(|proof|mesh::verify_removal(proof,old).unwrap_or(false))),
                "已退役的身份只能送达其退出记录。");
        }
        if let Some(proof) = &req.proof { mesh::merge(&self.state,proof)?; }
        let applied = node.apply_mesh();
        let effective = mesh::active(&self.state)?;
        if !effective.iter().any(matches) {
            ensure!(h.action == Action::Sync,"成员已退役。");
            return respond(&mut socket,Reply {proof:None,applied:applied.is_ok()});
        }
        if !effective.contains(&local) {
            ensure!(h.action == Action::Sync,"本机已退出织域。");
            return respond(&mut socket,Reply {proof:mesh::removal_proof(&self.state,&local)?,applied:applied.is_ok()});
        }
        let proof = mesh::export(&self.state)?;
        let changed = digest(&proof)? != supplied;
        let reply = Reply {proof:changed.then_some(proof),applied:applied.is_ok()};
        if h.action == Action::Sync { return respond(&mut socket,reply); }
        applied?;
        let port = node.mesh_ssh_port().context("SSH 接入已暂停。")?;
        let service = connect_ssh(port)?;
        let id = self.next.fetch_add(1,Ordering::Relaxed);
        {
            let mut live = self.streams.lock().unwrap();
            let now = mesh::active(&self.state)?;
            ensure!(!self.closed.load(Ordering::Acquire) && now.contains(&local) && now.iter().any(matches),
                "成员已退役。");
            live.insert(id,Stream { endpoint:h.from.clone(),incarnation:h.incarnation.clone(),socket:socket.try_clone()?,sshd:service.try_clone()? });
        }
        let result = respond(&mut socket,reply);
        drop(verification);
        let result=result.and_then(|_| bridge(socket,service));
        self.streams.lock().unwrap().remove(&id);
        result
    }
}

fn connect_ssh(port:u16) -> Result<TcpStream> {
    Ok(TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST,port).into(),Duration::from_secs(4))?)
}

fn bridge(mut remote:TcpStream, mut service:TcpStream) -> Result<()> {
    remote.set_read_timeout(None)?;
    remote.set_write_timeout(None)?;
    service.set_nodelay(true)?;
    remote.set_nodelay(true)?;
    let mut input = remote.try_clone()?;
    let mut output = service.try_clone()?;
    let copy_in = thread::spawn(move || {
        let result = io::copy(&mut input,&mut output);
        let _ = output.shutdown(Shutdown::Write);
        result
    });
    let result = io::copy(&mut service,&mut remote);
    let _ = remote.shutdown(Shutdown::Both);
    let _ = service.shutdown(Shutdown::Both);
    let _ = copy_in.join();
    result?;
    Ok(())
}
