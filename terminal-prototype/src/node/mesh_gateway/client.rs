use super::{mesh, wire::*};
use super::super::transport::{quiet, Transport};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

struct Flight {
    input: Option<ChildStdin>,
    output: ChildStdout,
    child: Arc<Mutex<Child>>,
    timer: Option<mpsc::Sender<()>>,
}

impl Flight {
    fn connect(state: &Path, target: &str) -> Result<Self> {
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
        Ok(Self { input, output, child, timer: Some(tx) })
    }

    fn bridge(mut self) -> Result<()> {
        self.timer.take();
        let mut input = self.input.take().context("SSH 管道已关闭。")?;
        thread::spawn(move || { let _ = io::copy(&mut io::stdin().lock(), &mut input); });
        io::copy(&mut self.output, &mut io::stdout().lock())?;
        Ok(())
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.timer.take();
        self.input.take();
        let mut child = self.child.lock().unwrap();
        if !matches!(child.try_wait(),Ok(Some(_))) { let _ = child.kill(); }
        let _ = child.wait();
    }
}

fn exchange(
    state:&Path, local:&mesh::Profile, target:&mesh::Profile, action:Action, ticket:Option<&str>,
    departure:Option<(&str,&Value)>, admission:impl FnOnce() -> Result<()>,
) -> Result<(Flight,Reply)> {
    let (domain,proof) = if let Some((domain,proof)) = departure {
        (domain.to_owned(),proof.clone())
    } else {
        let active = mesh::active(state)?;
        let restricted = if action == Action::Sync && !active.contains(local) {
            Some(mesh::removal_proof(state,local)?.context("缺少本机退出记录。")?)
        } else if action == Action::Sync && !active.contains(target) {
            Some(mesh::removal_proof(state,target)?.context("目标不是当前成员。")?)
        } else { None };
        let proof = match restricted { Some(proof) => proof, None => mesh::export(state)? };
        (mesh::domain(state)?.context("本机尚未加入织域。")?,proof)
    };
    let hello = Hello { action, domain,
        from:local.endpoint.clone(), member:local.member.clone(), incarnation:local.incarnation.clone(),
        to:target.endpoint.clone(), target_incarnation:target.incarnation.clone(), nonce:nonce()?,
        digest:digest(&proof)?, ticket: ticket.map(str::to_owned) };
    let mut flight = Flight::connect(state,&target.endpoint)?;
    let input = flight.input.as_mut().context("设备连接缺少输入。")?;
    input.write_all(MAGIC)?;
    write(input,&hello,HEADER_LIMIT)?;
    let c:Challenge = read(&mut flight.output,HEADER_LIMIT)?;
    ensure!(hex(&c.nonce,64) && (c.digest.is_empty() || hex(&c.digest,64)), "对端挑战无效。");
    mesh::verify(&target.member,&transcript("server",&hello,&c.nonce,&c.digest,"")?,&c.signature)?;
    // The displayed application code alone cannot grant access: the addressed
    // applicant must first prove possession of its member signing key.
    admission()?;
    let proof = if action == Action::Admit { mesh::export(state)? } else { proof };
    let hash = digest(&proof)?;
    let signature = mesh::sign(state,&transcript("client",&hello,&c.nonce,&c.digest,&hash)?)?;
    let request = Request { proof:(hash != c.digest).then_some(proof), signature };
    write(input,&request,PROOF_LIMIT)?;
    let signed:SignedReply = read(&mut flight.output,PROOF_LIMIT)?;
    let reply=signed.reply;
    mesh::verify(&target.member,&receipt(&hello,&c.nonce,&reply)?,&signed.signature)?;
    ensure!(action == Action::Admit || reply.applied,"目标尚未应用织域变更。");
    Ok((flight, reply))
}

pub(super) fn join(state:&Path, local:&mesh::Profile, t:&Ticket, migration:bool) -> Result<bool> {
    let (_,reply)=exchange(state,local,&t.profile,Action::Admit,Some(&t.challenge),None, || {
        if migration { mesh::admit_legacy(state,&t.profile) } else { mesh::admit(state,&t.profile) }
    })?;
    Ok(reply.applied)
}

pub(super) fn sync(state:&Path, local:&mesh::Profile, target:&mesh::Profile) -> Result<()> {
    let (_,reply) = exchange(state,local,target,Action::Sync,None,None, || Ok(()))?;
    if let Some(proof) = reply.proof { mesh::merge(state,&proof)?; }
    Ok(())
}

pub fn proxy(state:&Path, endpoint:&str, incarnation:&str) -> Result<()> {
    let profiles = mesh::active(state)?;
    let member = mesh::local_member(state)?;
    let local = profiles.iter().find(|p|p.member == member).context("本机已退出织域。")?;
    let target = profiles.iter().find(|p|p.endpoint == endpoint && p.incarnation == incarnation)
        .context("目标成员身份已变化。")?;
    let (flight,reply) = exchange(state,local,target,Action::Ssh,None,None, || Ok(()))?;
    if let Some(proof) = reply.proof {
        // The resident service alone writes and projects roster changes. This
        // helper can still reject an SSH session using newer retirement data.
        let effective = mesh::preview(state,&proof)?;
        ensure!(effective.contains(local) && effective.contains(target),"本次织域访问授权已失效。");
    }
    flight.bridge()
}

pub(super) fn deliver_leave(state:&Path,local:&mesh::Profile,target:&mesh::Profile,domain:&str,proof:&Value)->Result<()> {
    exchange(state,local,target,Action::Sync,None,Some((domain,proof)), || Ok(()))?;
    Ok(())
}
