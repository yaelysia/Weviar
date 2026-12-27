//! Framed membership traffic and authenticated SSH streams share one Pigeons
//! endpoint. Pigeons' temporary dialer identity is never an access decision.
use super::{mesh, projects, service::Node};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashMap, io::{Read,Write}, net::{Ipv4Addr,Shutdown,TcpListener,TcpStream},
    path::{Path,PathBuf}, sync::{Arc,Mutex,Weak,atomic::{AtomicBool,AtomicU64,AtomicUsize,Ordering}},
    thread, time::{Duration, UNIX_EPOCH}};
use subtle::ConstantTimeEq;

mod client;
pub(super) mod public;
pub use public::http_connect;
mod native;
mod legacy;
mod relay;
mod routes;
pub use legacy::legacy_proxy;
pub(super) use legacy::prepare_legacy;
mod wire;
pub use client::{probe, proxy};
pub(crate) use relay::foreground_activity;
pub(crate) use routes::spare_candidate;
use wire::*;

// Allow the direct Iroh dial and both member-relay attempts to finish before
// OpenSSH ends the connection. The peer probe also reserves time for its GET.
const DIRECT_HANDSHAKE_SECS: u64 = 30;
const RELAY_HANDSHAKE_SECS: u64 = 10;
const RELAY_ATTEMPTS: usize = 2;
pub(crate) const SSH_CONNECT_TIMEOUT_SECS: u64 =
    DIRECT_HANDSHAKE_SECS + RELAY_ATTEMPTS as u64 * RELAY_HANDSHAKE_SECS + 5;
pub(crate) const RAW_SSH_DEADLINE_ENV: &str = "WEVIAR_RAW_SSH_DEADLINE_UNIX_MS";
pub(crate) const SSH_PROBE_TIMEOUT_SECS: u64 = SSH_CONNECT_TIMEOUT_SECS + 5;

struct Stream {
    endpoint: String,
    member: String,
    incarnation: String,
    socket: TcpStream,
    sshd: Option<TcpStream>,
    member_relay: bool,
    native: bool,
}

impl Stream {
    fn shutdown(&self) {
        let _ = self.socket.shutdown(Shutdown::Both);
        if let Some(sshd) = &self.sshd { let _ = sshd.shutdown(Shutdown::Both); }
    }
}

struct ProjectStream<'a> {
    gateway: &'a Gateway,
    id: u64,
}

impl Drop for ProjectStream<'_> {
    fn drop(&mut self) { self.gateway.streams.lock().unwrap().remove(&self.id); }
}

#[derive(Clone, Serialize, Deserialize)]
struct Application {
    ticket: Ticket,
    expires: u64,
    reserved_domain: Option<String>,
}

fn now() -> Result<u64> { Ok(UNIX_EPOCH.elapsed()?.as_secs()) }

fn ticket_path(state:&Path) -> PathBuf { state.join("mesh/join-request.json") }

pub struct Gateway {
    state: PathBuf,
    listener: Mutex<Option<TcpListener>>,
    port: u16,
    next: AtomicU64,
    serving: AtomicUsize,
    closed: AtomicBool,
    streams: Mutex<HashMap<u64,Stream>>,
    last_members: Mutex<Vec<(String,String,String)>>,
    ticket: Mutex<Option<Application>>,
    verifying: AtomicUsize,
    relaying: AtomicUsize,
}

impl Gateway {
    pub fn open(state:&Path) -> Result<Arc<Self>> {
        // A peer using only its public SSH carrier may be unable to discover
        // a changed loopback port until that very carrier connects again.
        let path=state.join("mesh-gateway-port.json");
        let previous=super::json_file(&path).ok().and_then(|v|v.as_u64())
            .and_then(|n|u16::try_from(n).ok()).filter(|p|*p>=1024);
        let listener=match previous.and_then(|p|TcpListener::bind((Ipv4Addr::LOCALHOST,p)).ok()){
            Some(listener)=>listener,
            None=>TcpListener::bind((Ipv4Addr::LOCALHOST,0))?,
        };
        let port=listener.local_addr()?.port();
        if previous!=Some(port){let _=super::write_json(&path,&json!(port));}
        let saved=super::json_file(&ticket_path(state)).ok()
            .and_then(|v| serde_json::from_value::<Application>(v).ok())
            .filter(|a| a.expires>now().unwrap_or(u64::MAX));
        Ok(Arc::new(Self { state:state.to_owned(), port,
            listener:Mutex::new(Some(listener)), next:0.into(), serving:0.into(), closed:false.into(),
            streams:Default::default(),last_members:Default::default(), ticket:Mutex::new(saved), verifying:0.into(), relaying:0.into() }))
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

    pub fn disconnect_ssh(&self) {
        self.streams.lock().unwrap().retain(|_, stream| {
            if stream.sshd.is_none() { return true; }
            stream.shutdown();
            false
        });
    }

    pub fn prune(&self, active:&[(String,String,String)]) {
        let mut previous=self.last_members.lock().unwrap();
        if previous.as_slice() == active && !self.closed.load(Ordering::Acquire) {
            return;
        }
        let removal=previous.iter().any(|p| !active.contains(p));
        self.streams.lock().unwrap().retain(|_,stream| {
            // A legacy SSH stream has no authenticated member label until sshd
            // authenticates it, so close it conservatively on any revocation.
            let keep = if stream.endpoint.is_empty() { !removal && !self.closed.load(Ordering::Acquire) }
                else {active.iter().any(|(e,m,i)| *e == stream.endpoint && *m == stream.member && *i == stream.incarnation)};
            if !keep {
                stream.shutdown();
            }
            keep
        });
        previous.clear();
        previous.extend_from_slice(active);
    }

    fn project_stream(&self, socket: &TcpStream, local: &mesh::Profile, peer: &mesh::Profile)
        -> Result<Option<ProjectStream<'_>>> {
        let mut streams = self.streams.lock().unwrap();
        let mut transfers = streams.values().filter(|s| s.sshd.is_none() && !s.member_relay && !s.native);
        if transfers.clone().any(|s| s.member == peer.member) || transfers.by_ref().take(2).count() == 2 {
            return Ok(None);
        }
        ensure!(!self.closed.load(Ordering::Acquire) && mesh::enrollments_active(&self.state, local, peer)?,
            "项目同步成员已退役。");
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        streams.insert(id, Stream { endpoint:peer.endpoint.clone(), member:peer.member.clone(),
            incarnation:peer.incarnation.clone(), socket:socket.try_clone()?, sshd:None, member_relay:false, native:false });
        Ok(Some(ProjectStream { gateway:self, id }))
    }

    pub fn request_code(&self, node:&Node) -> Result<Value> {
        let p = node.mesh_profile()?;
        let ticket = Ticket { profile:p, challenge:nonce()? };
        let result = json!({"code":ticket.encode()?,"profile":ticket.profile,"expires_in":JOIN_LIFETIME_SECS});
        let application=Application {ticket,expires:now()?+JOIN_LIFETIME_SECS,reserved_domain:None};
        let mut stored=self.ticket.lock().unwrap();
        ensure!(mesh::current_profile(&self.state)?.as_ref()==Some(&application.ticket.profile),"本机入域资料已变化。");
        ensure!(!mesh::active(&self.state)?.iter().any(|r|r.member == application.ticket.profile.member),"本机已经加入织域。");
        super::write_json(&ticket_path(&self.state),&serde_json::to_value(&application)?)?;
        *stored=Some(application);
        Ok(result)
    }

    pub fn admit(&self, node:&Node, code:&str) -> Result<Value> {
        let ticket = Ticket::decode(code)?;
        if let Some(access) = &ticket.profile.native_access {
            weviar_core::tls::validate_native_access(access)?;
            #[cfg(windows)] {
                use super::mesh_keys::windows_grants;
                if windows_grants::binding(&self.state)?.is_some() {
                    ensure!(windows_grants::current_binding(&self.state)?, "{}", windows_grants::UPDATE_REQUIRED);
                }
            }
        }
        let local = mesh::current_profile(&self.state)?.context("请先创建或加入织域。")?;
        let members=mesh::active(&self.state)?;
        ensure!(members.iter().any(|p|p.same_enrollment(&local)), "本机成员身份已失效。");
        ensure!(ticket.profile.endpoint != local.endpoint && ticket.profile.member != local.member,"不能接纳本机。");
        // A retried panel request can arrive after the receipt was lost and
        // the applicant's background sync completed the same enrollment.
        if let Some(enrolled)=members.iter().find(|p|p.same_enrollment(&ticket.profile)) {
            let _=node.apply_mesh();
            return Ok(json!({"accepted":true,"already_member":true,"profile":enrolled,
                "authorization_error":(!node.mesh_access_applied(&enrolled.endpoint,&enrolled.member,&enrolled.incarnation))
                    .then_some("本机成员授权尚待应用。")}));
        }
        let result = client::join(&self.state,&local,&ticket);
        // A lost response can follow a durably committed admission on either side.
        // Keep local authorizations retryable even when the response was lost.
        let projection = node.apply_mesh();
        let remote_applied=result?;
        let error=if !node.mesh_access_applied(&ticket.profile.endpoint,&ticket.profile.member,&ticket.profile.incarnation) {
            Some(projection.err().map_or_else(||"本机成员授权尚待应用。".to_owned(),|e|e.to_string()))
        } else {
            (!remote_applied).then(||"对端已加入，成员授权尚待应用。".to_owned())
        };
        Ok(json!({"accepted":true,"profile":ticket.profile,"authorization_error":error}))
    }

    pub fn sync(&self, node:&Node, endpoint:&str) -> Result<()> {
        let local = mesh::current_profile(&self.state)?.context("本机没有入域记录。")?;
        let target = mesh::last_profile(&self.state,endpoint)?.context("设备没有入域记录。")?;
        ensure!(target.member != local.member,"不能与本机同步。");
        let remote_applied=match client::sync(node,&local,&target) {
            Ok(applied) => applied,
            Err(error) => {
                // A local roster file may already have been replaced even
                // when its marker or the authenticated receipt could not be read.
                let _ = node.apply_mesh();
                return Err(error);
            }
        };
        let active=mesh::enrollments_active(&self.state,&local,&target)?;
        let applied=if active {node.mesh_access_applied(&target.endpoint,&target.member,&target.incarnation)}
            else {node.mesh_revocations_applied()};
        ensure!(applied && remote_applied,"名册已同步，本次连接的授权仍待应用。");
        Ok(())
    }

    pub fn deliver_leave(&self,local:&mesh::Profile,target:&mesh::Profile,domain:&str,proof:&Value)->Result<()> {
        client::deliver_leave(&self.state,local,target,domain,proof)
    }

    fn pending(&self,h:&Hello) -> Result<mesh::Profile> {
        let token = h.ticket.as_deref().context("缺少入域申请。")?;
        ensure!(hex(&h.domain,64),"织域标识无效。");
        let stored = self.ticket.lock().unwrap();
        let application=stored.as_ref().context("申请码已失效。")?;
        ensure!(application.expires > now()? && hex(token,64)
            && application.ticket.challenge.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() == 1, "申请码已失效。");
        ensure!(application.ticket.profile.endpoint == h.to && application.ticket.profile.incarnation == h.target_incarnation,
            "申请设备身份已变化。");
        if let Some(domain)=&application.reserved_domain {
            ensure!(domain==&h.domain,"申请码已被其他织域使用。");
        }
        // A crash after writing the ledger may leave a ticket file behind.
        // Its enrollment was already used, even if the device later left.
        let applicant = &application.ticket.profile;
        ensure!(!mesh::history(&self.state)?.iter().any(|p|p.same_enrollment(applicant)),
            "本次入域申请已经使用。");
        ensure!(mesh::current_profile(&self.state)?.as_ref()==Some(applicant), "本机入域资料已变化。");
        Ok(applicant.clone())
    }

    fn serve(&self, node:&Node, mut socket:TcpStream) -> Result<()> {
        socket.set_read_timeout(Some(Duration::from_secs(15)))?;
        socket.set_write_timeout(Some(Duration::from_secs(15)))?;
        let mut prefix = [0;4];
        socket.read_exact(&mut prefix)?;
        if prefix == weviar_core::tunnel::NATIVE_MAGIC {
            ensure!(!node.trial.load(Ordering::Acquire), "节点正在切换。");
            return self.serve_native(node, socket);
        }
        if prefix == relay::MAGIC {
            ensure!(!node.trial.load(Ordering::Acquire), "节点正在切换。");
            return self.serve_relay(socket);
        }
        if prefix == legacy::MAGIC {
            ensure!(!node.trial.load(Ordering::Acquire), "节点正在切换。");
            return self.serve_legacy_candidate(node, socket);
        }
        if prefix == *b"SSH-" {
            ensure!(!node.trial.load(Ordering::Acquire) && node.mesh_legacy_allowed(), "旧连接已停止。");
            let port = node.mesh_ssh_port().context("SSH 接入已暂停。")?;
            let mut service = connect_ssh(port)?;
            service.write_all(&prefix)?;
            let id=self.next.fetch_add(1,Ordering::Relaxed);
            {
                let mut streams=self.streams.lock().unwrap();
                ensure!(!self.closed.load(Ordering::Acquire) && node.mesh_ssh_port()==Some(port) && node.mesh_legacy_allowed(),"旧连接已停止。");
                streams.insert(id,Stream{endpoint:String::new(),member:String::new(),incarnation:String::new(),
                    socket:socket.try_clone()?,sshd:Some(service.try_clone()?),member_relay:false, native:false});
            }
            let result=bridge_ssh(socket,service,Some(&self.state));
            self.streams.lock().unwrap().remove(&id);
            return result;
        }
        ensure!(&prefix == MAGIC && !node.trial.load(Ordering::Acquire), "织域接入尚未就绪。");
        let h:Hello = read(&mut socket,HEADER_LIMIT)?;
        ensure!(hex(&h.nonce,64) && hex(&h.from,64) && hex(&h.member,64)
            && hex(&h.incarnation,32) && h.from != h.to && hex(&h.digest,64),"成员握手无效。");
        // Bound memory used by peers presenting full proofs independently of
        // the long-lived SSH data streams.
        struct Verification<'a>(&'a AtomicUsize);
        impl Drop for Verification<'_> {
            fn drop(&mut self) { self.0.fetch_sub(1,Ordering::AcqRel); }
        }
        let previous=self.verifying.fetch_add(1,Ordering::AcqRel);
        let verification=Verification(&self.verifying);
        ensure!(previous < 8,"织域正在核验其他请求。");
        if h.action == Action::Depart {
            let target = h.target_member.as_deref().filter(|m|hex(m,64)).context("缺少退出通知接收身份。")?;
            ensure!(hex(&h.to,64) && hex(&h.target_incarnation,32) && hex(&h.domain,64) && h.ticket.is_none(),
                "退出通知无效。");
            if let Some(ended)=mesh::ended_receipt(&self.state,&h.to,target,&h.target_incarnation)? {
                // A retired recipient no longer needs this notice. Its old
                // key signed this before rotation. No old roster crosses domains.
                ensure!(apply_revocations(node), "本机旧入域身份仍有授权待清理。");
                return write(&mut socket,&Challenge { nonce: String::new(), digest:String::new(),
                    signature:String::new(), ended:Some(ended) },HEADER_LIMIT);
            }
        }
        let local = if h.action == Action::Admit {
            self.pending(&h)?
        } else {
            // A legacy-domain union can change the canonical ID while an
            // enrolled node is offline. preview/merge below verifies the
            // signed union with this installation's anchored roster before
            // any business bytes are forwarded or member records returned.
            ensure!(mesh::domain(&self.state)?.is_some() && h.ticket.is_none() && hex(&h.domain,64),
                "织域身份不匹配。");
            mesh::current_profile(&self.state)?.context("本机没有成员身份。")?
        };
        ensure!(h.to == local.endpoint && h.target_incarnation == local.incarnation &&
            h.target_member.as_ref().is_none_or(|m|m==&local.member), "目标成员身份已变化。");
        let before = mesh::active(&self.state)?;
        if h.action == Action::Ssh { ensure!(before.iter().any(|p|p.same_enrollment(&local)),"本机已退出织域。"); }
        let local_hash = if matches!(h.action, Action::Admit|Action::Depart) { String::new() } else { mesh::export_snapshot(&self.state)?.digest };
        let nonce = nonce()?;
        let signature = sign_for(&self.state,&local,&transcript("server",&h,&nonce,&local_hash,"")?)?;
        write(&mut socket,&Challenge { nonce:nonce.clone(),digest:local_hash.clone(),signature,ended:None },HEADER_LIMIT)?;
        let req:Request = read(&mut socket,PROOF_LIMIT)?;
        req.verify_client(&h, &nonce, &local_hash, ||mesh::domain(&self.state))?;
        let answer = |socket:&mut TcpStream,reply:Reply,account_locked:Option<u32>| -> Result<()> {
            let signature=sign_for(&self.state,&local,&receipt(&h,&nonce,&reply)?)?;
            write(socket,&SignedReply {reply,signature,account_locked},PROOF_LIMIT)
        };
        let respond = |socket:&mut TcpStream,reply:Reply| answer(socket,reply,None);
        ensure!(!self.closed.load(Ordering::Acquire), "节点已停止接入。");
        if h.action == Action::Depart {
            let old = req.departing.as_ref().context("缺少退出身份。")?;
            let proof = req.proof.as_ref().context("缺少退出记录。")?;
            ensure!(req.signature.is_empty(),"无效的退域通知。");
            if old.same_enrollment(&local) {
                ensure!(mesh::verify_removal(proof,&local)?, "缺少本机原入域身份的退役记录。");
            } else {
                ensure!(old.endpoint==h.from && old.member==h.member && old.incarnation==h.incarnation &&
                    mesh::verify_self_departure(proof,old)?, "本次请求只能送达该身份已签署的退出记录。");
            }
            mesh::merge(&self.state,proof)?;
            return respond(&mut socket, Reply { projects:None, proof:None, applied:apply_revocations(node) });
        }
        if h.action == Action::Admit {
            let proof = req.proof.as_ref().context("缺少织域名册。")?;
            // Serialize compare-and-adopt so a reissued application or a second
            // fabric cannot redeem this code after adoption.
            let mut stored = self.ticket.lock().unwrap();
            let application=stored.as_ref().context("申请码已撤销。")?;
            ensure!(Some(application.ticket.challenge.as_str()) == h.ticket.as_deref()
                && application.reserved_domain.as_ref().is_none_or(|domain|domain==&h.domain) && application.expires>now()?,
                "申请码已失效。");
            ensure!(proof["domain"] == h.domain && mesh::standalone_active(proof)?.iter().any(|p|
                p.endpoint==h.from && p.member==h.member && p.incarnation==h.incarnation),
                "接纳操作的织域身份无效。");
            mesh::adopt(&self.state,proof,&local)?;
            // The signed roster is the durable receipt. On a lost reply, normal
            // sync recovers the admission, even after this one-use code expires.
            *stored=None;
            std::fs::remove_file(ticket_path(&self.state))?;
            drop(stored);
            let _ = node.apply_mesh();
            return respond(&mut socket,Reply { projects:None, proof:None,applied:node.mesh_access_applied(&h.from,&h.member,&h.incarnation) });
        }
        let matches = |p:&mesh::Profile| p.member == h.member && p.endpoint == h.from && p.incarnation == h.incarnation;
        let projected = if let Some(proof) = &req.proof { mesh::preview(&self.state,proof)? } else { before.clone() };
        let known = before.iter().find(|p|matches(p));
        let present = projected.iter().any(matches);
        // A remaining member admitted after this installation went offline
        // may be the only carrier of its signed retirement. The already
        // anchored, narrowly scoped proof is enough to apply that retirement.
        if !present && h.action == Action::Sync {
            if let Some(proof) = req.proof.as_ref().filter(|p|mesh::verify_removal(p,&local).unwrap_or(false)) {
                mesh::merge(&self.state,proof)?;
                return respond(&mut socket,Reply {projects:None,proof:None,applied:apply_revocations(node)});
            }
        }
        if !present && known.is_none() {
            if h.action == Action::Sync {
                let old = mesh::history(&self.state)?.into_iter().find(matches).context("未知成员。")?;
                let proof = mesh::removal_proof(&self.state,&old)?.context("未知成员。")?;
                return respond(&mut socket,Reply {projects:None,proof:Some(proof),applied:apply_revocations(node)});
            }
            bail!("成员已退役。");
        }
        if !present {
            ensure!(h.action == Action::Sync && known.is_some_and(|old|
                req.proof.as_ref().is_some_and(|proof|mesh::verify_removal(proof,old).unwrap_or(false))),
                "已退役的身份只能送达其退出记录。");
        }
        if let Some(proof) = &req.proof {
            if present {
                mesh::merge_from_active(&self.state,proof,&h.from,&h.member,&h.incarnation)?;
            } else {
                // The branch above verified this sender's single removal tip.
                mesh::merge(&self.state,proof)?;
            }
        }
        let _ = node.apply_mesh_cached();
        let effective = mesh::active(&self.state)?;
        if !effective.iter().any(matches) {
            ensure!(h.action == Action::Sync,"成员已退役。");
            let old=mesh::history(&self.state)?.into_iter().find(matches).context("未知成员。")?;
            return respond(&mut socket,Reply {projects:None,proof:mesh::removal_proof(&self.state,&old)?,
                applied:node.mesh_revocations_applied()});
        }
        if !effective.iter().any(|p|p.same_enrollment(&local)) {
            ensure!(h.action == Action::Sync,"本机已退出织域。");
            return respond(&mut socket,Reply {projects:None,proof:mesh::removal_proof(&self.state,&local)?,applied:node.mesh_revocations_applied()});
        }
        let snapshot = mesh::export_for_snapshot(&self.state,&local,&h.from,&h.member,&h.incarnation)?;
        let proof = (snapshot.digest != h.digest).then(|| (*snapshot.value).clone());
        if h.action == Action::Sync {
            let mut reply = Reply {projects:None,proof,applied:node.mesh_access_applied(&h.from,&h.member,&h.incarnation)};
            if let Some(offer) = &req.projects {
                ensure!(hex(&offer.digest, 64), "项目总表摘要无效。");
                mesh::verify(&h.member, &project_offer(&h, &nonce, &offer.digest)?, &offer.signature)?;
                let target = effective.iter().find(|p| matches(p)).context("项目同步成员已退役。")?;
                // Complete authentication before occupying a separate project
                // transfer slot. Pause SSH independently, but revoke both kinds
                // of live stream on membership changes.
                let Some(_stream) = self.project_stream(&socket, &local, target)? else {
                    return respond(&mut socket, reply);
                };
                drop(verification);
                let catalog = match projects::snapshot(&self.state, &local, target) {
                    Ok(catalog) => catalog,
                    Err(error) => {
                        eprintln!("无法同步项目总表：{error}");
                        return respond(&mut socket, reply);
                    }
                };
                let hash = catalog.digest.clone();
                let changed = hash != offer.digest;
                reply.projects = Some(hash);
                respond(&mut socket, reply)?;
                if changed {
                    let incoming = projects::Catalog::receive(&mut socket)?;
                    ensure!(digest(&incoming)? == offer.digest, "项目总表与成员签名不匹配。");
                    if projects::incorporate(&self.state, &local, target, incoming)? { node.schedule_project_sync(); }
                    catalog.table.send(&mut socket)?;
                }
                return Ok(());
            }
            return respond(&mut socket,reply);
        }
        ensure!(node.mesh_access_applied(&h.from,&h.member,&h.incarnation),"尚未应用此成员的 SSH 授权。");
        let reply = Reply {projects:None,proof,applied:true};
        let port = node.mesh_ssh_port().context("SSH 接入已暂停。")?;
        let service = connect_ssh(port)?;
        let id = self.next.fetch_add(1,Ordering::Relaxed);
        {
            let mut live = self.streams.lock().unwrap();
            let now = mesh::active(&self.state)?;
            ensure!(!self.closed.load(Ordering::Acquire) && node.mesh_ssh_port()==Some(port) && now.iter().any(|p|p.same_enrollment(&local)) && now.iter().any(matches),
                "成员已退役。");
            live.insert(id,Stream { endpoint:h.from.clone(),member:h.member.clone(),incarnation:h.incarnation.clone(),socket:socket.try_clone()?,sshd:Some(service.try_clone()?),member_relay:false, native:false });
        }
        // Still hand over the stream. sshd decides, and the lock may just end.
        let result = answer(&mut socket,reply,account_locked());
        drop(verification);
        let result=result.and_then(|_| bridge_ssh(socket,service,Some(&self.state)));
        self.streams.lock().unwrap().remove(&id);
        result
    }
}

fn apply_revocations(node:&Node)->bool {
    let _ = node.apply_mesh();
    node.mesh_revocations_applied()
}

#[cfg(windows)]
fn account_locked() -> Option<u32> {
    super::windows_ssh::locked_minutes(&super::manage::account_name().ok()?)
}
#[cfg(not(windows))]
fn account_locked() -> Option<u32> { None }

const LOCKED: &str = "的 Windows 账户因多次密码错误被锁定，";

/// sshd only closes the connection of a locked account. The SSH proxy prints
/// this next to it, and `locked_account` finds it again in a failed login.
pub(super) fn locked_notice(name:&str, minutes:u32) -> String {
    match minutes {
        0 => format!("{name} {LOCKED}恢复时间未知，可由管理员解锁。"),
        n => format!("{name} {LOCKED}最长约 {n} 分钟后自动恢复。"),
    }
}

pub(super) fn locked_account(stderr:&[u8]) -> Option<String> {
    String::from_utf8_lossy(stderr).lines().find(|line|line.contains(LOCKED)).map(|line|line.trim().to_owned())
}

fn connect_ssh(port:u16) -> Result<TcpStream> {
    Ok(TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST,port).into(),Duration::from_secs(4))?)
}

fn bridge(remote:TcpStream, service:TcpStream) -> Result<()> {
    bridge_ssh(remote,service,None)
}

fn bridge_ssh(mut remote:TcpStream, mut service:TcpStream, state:Option<&Path>) -> Result<()> {
    remote.set_read_timeout(None)?;
    remote.set_write_timeout(None)?;
    service.set_nodelay(true)?;
    remote.set_nodelay(true)?;
    let mut input = remote.try_clone()?;
    let mut output = service.try_clone()?;
    let incoming = state.map(relay::Activity::new);
    let copy_in = thread::spawn(move || {
        let result = client::pump(&mut input,&mut output,None,incoming);
        let _ = output.shutdown(Shutdown::Write);
        result
    });
    let result = client::pump(&mut service,&mut remote,None,state.map(relay::Activity::new));
    let _ = remote.shutdown(Shutdown::Both);
    let _ = service.shutdown(Shutdown::Both);
    let _ = copy_in.join();
    result?;
    Ok(())
}

#[cfg(test)]
mod project_stream_tests {
    use super::*;
    #[test]
    fn gateway_prefers_its_private_port_but_recovers_from_a_conflict() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let first = Gateway::open(temp.path())?.port();
        let reopened = Gateway::open(temp.path())?;
        assert_eq!(first, reopened.port());
        let replacement = Gateway::open(temp.path())?;
        assert_ne!(first, replacement.port());
        assert!(replacement.listener.lock().unwrap().as_ref().unwrap().local_addr()?.ip().is_loopback());
        assert_eq!(super::super::json_file(&temp.path().join("mesh-gateway-port.json"))?, json!(replacement.port()));
        Ok(())
    }

    #[test]
    fn project_stream_survives_pausing_ssh_but_closes_on_retirement() {
        let temp = tempfile::tempdir().unwrap();
        let gateway = Gateway::open(temp.path()).unwrap();
        let identity = ("endpoint".to_owned(),"member".to_owned(),"generation".to_owned());
        gateway.prune(std::slice::from_ref(&identity));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST,0)).unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let (mut accepted, _) = listener.accept().unwrap();
        gateway.streams.lock().unwrap().insert(1, Stream {
            endpoint:identity.0, member:identity.1, incarnation:identity.2,
            socket:accepted.try_clone().unwrap(), sshd:None, member_relay:false, native:false,
        });
        gateway.disconnect_ssh();
        accepted.write_all(b"p").unwrap();
        let mut byte = [0];
        peer.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"p");
        gateway.prune(&[]);
        assert_eq!(peer.read(&mut byte).unwrap(), 0);
    }
}
