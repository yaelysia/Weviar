use super::{mesh, projects, wire::*, Node};
use super::super::transport::{quiet, Transport};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

pub(super) struct Flight {
    pub(super) input: Option<ChildStdin>,
    pub(super) output: ChildStdout,
    child: Arc<Mutex<Child>>,
    timer: Option<mpsc::Sender<()>>,
    member_watch: Option<mpsc::Sender<()>>,
}

impl Flight {
    pub(super) fn connect(state: &Path, target: &str) -> Result<Self> {
        ensure!(hex(target,64), "织域设备地址无效。");
        let binary = Transport::new(state).ensure()?;
        let mut child = quiet(Command::new(binary).args(["fly","--stdio",target]))
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn()?;
        let input = child.stdin.take();
        let output = child.stdout.take().context("设备连接缺少输出。")?;
        let child = Arc::new(Mutex::new(child));
        let (tx,rx) = mpsc::channel();
        let watched = child.clone();
        thread::spawn(move || {
            if rx.recv_timeout(Duration::from_secs(30)) == Err(mpsc::RecvTimeoutError::Timeout) {
                let _ = watched.lock().unwrap().kill();
            }
        });
        Ok(Self { input, output, child, timer: Some(tx), member_watch: None })
    }

    fn watch_members(&mut self, state: &Path, local: &mesh::Profile, target: &mesh::Profile) {
        // Revocation also stops outgoing project bytes if the other node has
        // not yet received the new roster.
        let (done, stopped) = mpsc::channel();
        self.member_watch = Some(done);
        let (state, local, target) = (state.to_path_buf(), local.clone(), target.clone());
        let child = self.child.clone();
        thread::spawn(move || {
            while stopped.recv_timeout(Duration::from_secs(1)) == Err(mpsc::RecvTimeoutError::Timeout) {
                let live = mesh::enrollments_active(&state, &local, &target).unwrap_or(false);
                if !live {
                    let _ = child.lock().unwrap().kill();
                    break;
                }
            }
        });
    }

    fn bridge(mut self, state: &Path, local: &mesh::Profile, target: &mesh::Profile) -> Result<()> {
        self.timer.take();
        self.watch_members(state, local, target);
        self.copy_stdio()
    }

    pub(super) fn copy_legacy(mut self) -> Result<()> {
        self.timer.take();
        self.copy_stdio()
    }

    fn copy_stdio(mut self) -> Result<()> {
        let mut input = self.input.take().context("SSH 管道已关闭。")?;
        thread::spawn(move || { let _ = io::copy(&mut io::stdin().lock(), &mut input); });
        // StdoutLock is line buffered. SSH key exchange and interactive input
        // include short binary packets with no newline.
        let mut stdout = io::stdout().lock();
        let mut buffer = [0u8; 32 * 1024];
        loop {
            let count = match self.output.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(count) => count,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.into()),
            };
            stdout.write_all(&buffer[..count])?;
            stdout.flush()?;
        }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.timer.take();
        self.member_watch.take();
        self.input.take();
        let mut child = self.child.lock().unwrap();
        if !matches!(child.try_wait(),Ok(Some(_))) { let _ = child.kill(); }
        let _ = child.wait();
    }
}

enum Traffic<'a> {
    Join(&'a Ticket, &'a Value),
    Sync(&'a Node),
    Ssh,
    Notice(&'a mesh::Profile, &'a Value),
}

fn exchange(
    state:&Path, local:&mesh::Profile, target:&mesh::Profile, traffic:Traffic<'_>,
) -> Result<(Flight,Reply)> {
    let (action, ticket, departing, proof, hash) = match traffic {
        Traffic::Join(ticket, proof) => (Action::Admit,Some(ticket.challenge.clone()),None,Arc::new(proof.clone()),digest(proof)?),
        Traffic::Notice(subject, proof) => (Action::Depart,None,Some(subject.clone()),Arc::new(proof.clone()),digest(proof)?),
        Traffic::Sync(_) | Traffic::Ssh => {
            let action=if matches!(traffic,Traffic::Ssh) {Action::Ssh} else {Action::Sync};
            let proof=mesh::export_for_snapshot(state,local,&target.endpoint,&target.member,&target.incarnation)?;
            (action,None,None,proof.value,proof.digest)
        }
    };
    // A signed departure can predate a legacy-domain merge. Use the domain
    // of this portable proof, even if the current canonical ID has changed.
    let domain=proof["domain"].as_str().context("织域名册缺少身份。")?.to_owned();
    let hello = Hello { action, domain,
        from:local.endpoint.clone(), member:local.member.clone(), incarnation:local.incarnation.clone(),
        to:target.endpoint.clone(), target_incarnation:target.incarnation.clone(),
        target_member:(action==Action::Depart).then(||target.member.clone()), nonce:nonce()?,
        digest:hash.clone(), ticket };
    let mut flight = Flight::connect(state,&target.endpoint)?;
    let input = flight.input.as_mut().context("设备连接缺少输入。")?;
    input.write_all(MAGIC)?;
    write(input,&hello,HEADER_LIMIT)?;
    let c:Challenge = read(&mut flight.output,HEADER_LIMIT)?;
    if let Some(signature) = &c.ended {
        ensure!(action == Action::Depart, "目标成员已退出。");
        mesh::verify_ended_receipt(target,signature)?;
        return Ok((flight,Reply { projects:None, proof:None, applied:true }));
    }
    ensure!(hex(&c.nonce,64) && (c.digest.is_empty() || hex(&c.digest,64)), "对端挑战无效。");
    mesh::verify(&target.member,&transcript("server",&hello,&c.nonce,&c.digest,"")?,&c.signature)?;
    // Send the roster only after authenticating this recipient's actual key.
    let signature = if action==Action::Depart { String::new() } else {
        sign_for(state,local,&transcript("client",&hello,&c.nonce,&c.digest,&hash)?)?
    };
    // Old peers ignore the optional offer and retain their original signed receipt.
    // Project bytes only follow a receipt from two still-active enrollments.
    let catalog = if action == Action::Sync {
        match projects::snapshot(state, local, target) {
            Ok(catalog) => Some(catalog),
            Err(error) => {
                eprintln!("无法同步项目总表：{error}");
                None
            }
        }
    } else { None };
    let offer = catalog.as_ref().map(|table| -> Result<ProjectOffer> {
        let digest = table.digest.clone();
        let signature = sign_for(state, local, &project_offer(&hello, &c.nonce, &digest)?)?;
        Ok(ProjectOffer {digest, signature})
    }).transpose()?;
    let request = Request { proof:(hash != c.digest).then(|| (*proof).clone()), signature, departing, projects:offer };
    write(input,&request,PROOF_LIMIT)?;
    let signed:SignedReply = read(&mut flight.output,PROOF_LIMIT)?;
    let reply=signed.reply;
    mesh::verify(&target.member,&receipt(&hello,&c.nonce,&reply)?,&signed.signature)?;
    if let Traffic::Sync(node) = traffic {
        if let Some(proof) = &reply.proof {
            if mesh::verify_removal(proof,target)? || mesh::verify_removal(proof,local)? {
                mesh::merge(state,proof)?;
            } else {
                mesh::merge_from_active(state,proof,&target.endpoint,&target.member,&target.incarnation)?;
            }
        }
        // Membership authorization is independent of the bulk exchange. Apply
        // third-party removals before a slow peer can delay closing old streams.
        let _ = node.apply_mesh_cached();
        if let Some(remote_hash) = &reply.projects {
            if let Err(error) = sync_projects(node, local, target, &mut flight, &request, remote_hash, catalog.as_ref()) {
                eprintln!("名册已同步，项目总表等待下次重试：{error}");
            }
        }
    }
    ensure!(action != Action::Ssh || reply.applied,"目标尚未应用织域变更。");
    Ok((flight, reply))
}

fn sync_projects(node: &Node, local: &mesh::Profile, target: &mesh::Profile,
    flight: &mut Flight, request: &Request, remote_hash: &str, catalog: Option<&Arc<projects::CatalogSnapshot>>) -> Result<()> {
    let state = node.state.as_path();
    ensure!(hex(remote_hash, 64) && mesh::enrollments_active(state, local, target)?, "项目同步成员身份已失效。");
    let local_hash = &request.projects.as_ref().context("缺少本机项目摘要。")?.digest;
    if local_hash != remote_hash {
        flight.watch_members(state, local, target);
        let output = flight.input.as_mut().context("设备连接缺少输入。")?;
        catalog.context("缺少本机项目总表。")?.table.send(output)?;
        let remote = projects::Catalog::receive(&mut flight.output)?;
        ensure!(digest(&remote)? == remote_hash, "项目总表与成员签名不匹配。");
        if projects::incorporate(state, local, target, remote)? { node.schedule_project_sync(); }
    }
    Ok(())
}

pub(super) fn join(state:&Path, local:&mesh::Profile, t:&Ticket) -> Result<bool> {
    let proof = mesh::admission_offer(state,local,&t.profile)?;
    let (_,reply) = exchange(state,local,&t.profile,Traffic::Join(t,&proof))?;
    // The applicant has durably adopted this proof and signed the receipt.
    // On a lost receipt it can still converge by ordinary authenticated sync.
    mesh::merge(state,&proof)?;
    ensure!(mesh::active(state)?.iter().any(|p|p.same_enrollment(&t.profile)), "本次入域身份已变化。");
    Ok(reply.applied)
}

pub(super) fn sync(node:&Node, local:&mesh::Profile, target:&mesh::Profile) -> Result<bool> {
    let state = node.state.as_path();
    let active=mesh::active(state)?;
    if !active.iter().any(|p|p.same_enrollment(target)) {
        let proof=mesh::removal_proof(state,target)?.context("目标没有有效的退役记录。")?;
        let (_,reply)=exchange(state,local,target,Traffic::Notice(target,&proof))?;
        let _ = node.apply_mesh();
        return Ok(reply.applied);
    }
    let (_,reply) = exchange(state,local,target,Traffic::Sync(node))?;
    Ok(reply.applied)
}

pub fn proxy(state:&Path, endpoint:&str, incarnation:&str, binding:Option<&str>) -> Result<()> {
    let profiles = mesh::active(state)?;
    let member = mesh::local_member(state)?;
    let local = profiles.iter().find(|p|p.member == member).context("本机已退出织域。")?;
    let target = profiles.iter().find(|p|p.endpoint == endpoint && p.incarnation == incarnation)
        .context("目标成员身份已变化。")?;
    if let Some(binding) = binding {
        ensure!(binding == super::super::transport::ssh_binding(local,target), "织域连接身份已变化。");
    }
    let (flight,reply) = exchange(state,local,target,Traffic::Ssh)?;
    if let Some(proof) = reply.proof {
        // The resident service alone writes and projects roster changes. This
        // helper can still reject an SSH session using newer retirement data.
        let effective = mesh::preview(state,&proof)?;
        ensure!(effective.iter().any(|p|p.same_enrollment(local)) && effective.iter().any(|p|p.same_enrollment(target)),"本次织域访问授权已失效。");
    }
    flight.bridge(state,local,target)
}

pub(super) fn deliver_leave(state:&Path,local:&mesh::Profile,target:&mesh::Profile,_domain:&str,proof:&Value)->Result<()> {
    let (_,reply) = exchange(state,local,target,Traffic::Notice(local,proof))?;
    ensure!(reply.applied,"退出记录已送达，目标尚未完成本机撤权。");
    Ok(())
}
