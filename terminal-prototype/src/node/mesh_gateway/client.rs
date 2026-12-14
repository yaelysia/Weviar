use super::{mesh, projects, routes::{Routes, Window}, wire::*, Node};
use super::super::transport::{broker, quiet, Transport};
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration,Instant};

// Opt-in diagnostic output for the local benchmark. Never include addresses,
// identifiers, roster data or command arguments in these timing records.
fn network_stage(name: &str, start: Instant) {
    if std::env::var_os("WEVIAR_NETWORK_TRACE").as_deref() == Some(std::ffi::OsStr::new("1")) {
        eprintln!("Weviar network stage {name} {}", start.elapsed().as_micros());
    }
}

fn deadline(timeout:Duration, abort:impl FnOnce()+Send+'static)->mpsc::Sender<()> {
    deadline_before(timeout,None,abort)
}
fn deadline_before(timeout:Duration, until:Option<Instant>, abort:impl FnOnce()+Send+'static)->mpsc::Sender<()> {
    let (tx,rx)=mpsc::channel();
    thread::spawn(move || {
        let remaining=until.map_or(timeout,|until|until.saturating_duration_since(Instant::now()));
        if rx.recv_timeout(remaining)==Err(mpsc::RecvTimeoutError::Timeout) {abort();}
    });
    tx
}

#[derive(Default)]
struct Progress {
    active: Option<Instant>,
    timed_out: bool,
}
struct IdleWatch {
    progress: Arc<Mutex<Progress>>,
    _done: mpsc::Sender<()>,
}
impl IdleWatch {
    fn new(timeout:Duration, abort:impl FnOnce()+Send+'static)->Self {
        let progress=Arc::new(Mutex::new(Progress::default()));
        let watched=progress.clone();
        let (done,stop)=mpsc::channel();
        thread::spawn(move || {
            let interval=(timeout/4).min(Duration::from_millis(100));
            while stop.recv_timeout(interval)==Err(mpsc::RecvTimeoutError::Timeout) {
                let mut state=watched.lock().unwrap();
                if state.active.is_some_and(|since|since.elapsed()>=timeout) {
                    state.timed_out=true;
                    drop(state);
                    abort();
                    break;
                }
            }
        });
        Self {progress,_done:done}
    }
}
fn with_io<T>(progress:&Arc<Mutex<Progress>>, operation:impl FnOnce()->io::Result<T>)->io::Result<T> {
    {
        let mut state=progress.lock().unwrap();
        if state.timed_out {return Err(io::Error::new(io::ErrorKind::TimedOut,"项目传输长时间没有字节进展。"));}
        state.active=Some(Instant::now());
    }
    let result=operation();
    let mut state=progress.lock().unwrap();
    state.active=None;
    if state.timed_out {Err(io::Error::new(io::ErrorKind::TimedOut,"项目传输长时间没有字节进展。"))} else {result}
}
struct TimedIo<'a,T> {inner:&'a mut T,progress:Arc<Mutex<Progress>>}
impl<T:Read> Read for TimedIo<'_,T> {
    fn read(&mut self, data:&mut [u8])->io::Result<usize> {with_io(&self.progress,||self.inner.read(data))}
}
impl<T:Write> Write for TimedIo<'_,T> {
    fn write(&mut self, data:&[u8])->io::Result<usize> {with_io(&self.progress,||self.inner.write(data))}
    fn flush(&mut self)->io::Result<()> {with_io(&self.progress,||self.inner.flush())}
}

pub(super) enum FlightInput {
    Pipe(ChildStdin),
    Socket(TcpStream),
}
impl Write for FlightInput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self { Self::Pipe(pipe) => pipe.write(bytes), Self::Socket(socket) => socket.write(bytes) }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self { Self::Pipe(pipe) => pipe.flush(), Self::Socket(socket) => socket.flush() }
    }
}
impl Drop for FlightInput {
    fn drop(&mut self) {
        if let Self::Socket(socket) = self { let _ = socket.shutdown(Shutdown::Write); }
    }
}
pub(super) enum FlightOutput {
    Pipe(ChildStdout),
    Socket(TcpStream),
}
impl Read for FlightOutput {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        match self { Self::Pipe(pipe) => pipe.read(bytes), Self::Socket(socket) => socket.read(bytes) }
    }
}
enum Link {
    Child(Mutex<Child>),
    Socket(TcpStream),
}
impl Link {
    fn abort(&self) {
        match self {
            Self::Child(child) => { let _ = child.lock().unwrap().kill(); }
            Self::Socket(socket) => { let _ = socket.shutdown(Shutdown::Both); }
        }
    }
    fn reap(&self) {
        if let Self::Child(child) = self { let _ = child.lock().unwrap().wait(); }
    }
}

pub(super) struct Flight {
    pub(super) input: Option<FlightInput>,
    pub(super) output: FlightOutput,
    link: Arc<Link>,
    timer: Option<mpsc::Sender<()>>,
    member_watch: Option<mpsc::Sender<()>>,
    idle_watch: Option<IdleWatch>,
    pub(super) relay: Option<mesh::Profile>,
    native_path: u8,
}

impl Flight {
    pub(super) fn connect(state: &Path, target: &str) -> Result<Self> {
        Self::connect_for(state, target, Duration::from_secs(30))
    }

    pub(super) fn connect_for(state: &Path, target: &str, timeout: Duration) -> Result<Self> {
        Self::connect_before(state, target, timeout, None)
    }

    pub(super) fn connect_before(state: &Path, target: &str, timeout: Duration, until: Option<Instant>) -> Result<Self> {
        ensure!(hex(target,64), "织域设备地址无效。");
        let maximum = Instant::now() + timeout;
        let end = until.map_or(maximum, |until| until.min(maximum));
        let started = Instant::now();
        if let Some((socket, route, reused)) = broker::open(state, target, end)? {
            network_stage("resident_open", started);
            if std::env::var_os("WEVIAR_NETWORK_TRACE").as_deref() == Some(std::ffi::OsStr::new("1")) {
                eprintln!("Weviar network connection {}", if reused { "reused" } else { "new" });
            }
            let input = FlightInput::Socket(socket.try_clone()?);
            let output = FlightOutput::Socket(socket.try_clone()?);
            let link = Arc::new(Link::Socket(socket));
            let watched = link.clone();
            let timer = deadline(broker::remaining(end)?, move || watched.abort());
            return Ok(Self { input: Some(input), output, link, timer: Some(timer),
                member_watch: None, idle_watch: None, relay: None, native_path: route });
        }
        let started = Instant::now();
        let binary = Transport::new(state).ensure()?;
        network_stage("pigeons_ensure", started);
        broker::remaining(end)?;
        let started = Instant::now();
        let mut child = quiet(Command::new(binary).args(["fly","--stdio",target]))
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn()?;
        network_stage("pigeons_spawn", started);
        let input = child.stdin.take().map(FlightInput::Pipe);
        let output = FlightOutput::Pipe(child.stdout.take().context("设备连接缺少输出。")?);
        let link = Arc::new(Link::Child(Mutex::new(child)));
        let watched = link.clone();
        let timer=deadline(end.saturating_duration_since(Instant::now()), move || watched.abort());
        Ok(Self { input, output, link, timer: Some(timer), member_watch: None, idle_watch:None, relay:None, native_path:b'?' })
    }

    fn projects(&mut self, state:&Path, local:&mesh::Profile, target:&mesh::Profile) {
        self.timer.take();
        self.watch_members(state,local,target,None);
        let link=self.link.clone();
        self.idle_watch=Some(IdleWatch::new(Duration::from_secs(15),move || link.abort()));
    }

    pub(super) fn watch_members(&mut self, state: &Path, local: &mesh::Profile, target: &mesh::Profile,
        relay: Option<&mesh::Profile>) {
        // Revocation also stops outgoing project bytes if the other node has
        // not yet received the new roster.
        let (done, stopped) = mpsc::channel();
        self.member_watch = Some(done);
        let (state, local, target) = (state.to_path_buf(), local.clone(), target.clone());
        let relay = relay.cloned();
        let link = self.link.clone();
        thread::spawn(move || {
            while stopped.recv_timeout(Duration::from_secs(1)) == Err(mpsc::RecvTimeoutError::Timeout) {
                let live = mesh::enrollments_active(&state, &local, &target).unwrap_or(false)
                    && relay.as_ref().is_none_or(|p| mesh::enrollments_active(&state, &local, p).unwrap_or(false));
                if !live {
                    link.abort();
                    break;
                }
            }
        });
    }

    fn bridge(mut self, state: &Path, local: &mesh::Profile, target: &mesh::Profile, routes: Routes) -> Result<()> {
        self.timer.take();
        let relay = self.relay.take();
        self.watch_members(state, local, target, relay.as_ref());
        if let Some(hop) = &relay {
            eprintln!("Weviar member relay {}", hop.endpoint);
        } else {
            self.report_native();
        }
        self.copy_stdio(routes.download(target, relay.as_ref()))
    }

    fn report_native(&self) {
        match self.native_path {
            b'D' => eprintln!("Weviar native path direct"),
            b'R' => eprintln!("Weviar native path relay"),
            _ => {},
        }
    }

    pub(super) fn copy_legacy(mut self) -> Result<()> {
        self.timer.take();
        self.report_native();
        self.copy_stdio(None)
    }

    pub(super) fn forward(mut self, mut socket: std::net::TcpStream) -> Result<()> {
        self.timer.take();
        socket.set_read_timeout(None)?;
        socket.set_write_timeout(None)?;
        let mut upstream = self.input.take().context("中转连接缺少输入。")?;
        let mut incoming = socket.try_clone()?;
        let link = self.link.clone();
        let read = thread::spawn(move || {
            let result = pump(&mut incoming, &mut upstream, None);
            // A resident stream can carry a response after the source has
            // closed its send half. Preserve the old process cancellation
            // behavior for the legacy adapter.
            if result.is_err() || matches!(&*link, Link::Child(_)) { link.abort(); }
            drop(upstream);
            result
        });
        let result = pump(&mut self.output, &mut socket, None);
        let _ = socket.shutdown(std::net::Shutdown::Both);
        drop(self);
        let _ = read.join();
        result?;
        Ok(())
    }

    fn copy_stdio(mut self, window: Option<Window>) -> Result<()> {
        let mut input = self.input.take().context("SSH 管道已关闭。")?;
        thread::spawn(move || { let _ = io::copy(&mut io::stdin().lock(), &mut input); });
        // StdoutLock is line buffered. SSH key exchange and interactive input
        // include short binary packets with no newline.
        Ok(pump(&mut self.output, &mut io::stdout().lock(), window)?)
    }
}

fn pump(input: &mut impl Read, output: &mut impl Write, mut window: Option<Window>) -> io::Result<()> {
    let mut buffer = [0; 32 * 1024];
    loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        output.write_all(&buffer[..count])?;
        output.flush()?;
        if window.as_mut().is_some_and(|w| w.observe(count)) { window = None; }
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.timer.take();
        self.member_watch.take();
        self.idle_watch.take();
        self.input.take();
        self.link.abort();
        self.link.reap();
    }
}

enum Traffic<'a> {
    Join(&'a Ticket, &'a Value),
    Sync(Option<&'a Arc<projects::CatalogSnapshot>>),
    Ssh,
    Notice(&'a mesh::Profile, &'a Value),
}

fn exchange(
    state:&Path, local:&mesh::Profile, target:&mesh::Profile, traffic:Traffic<'_>,
) -> Result<(Flight,Reply)> {
    let flight = Flight::connect(state,&target.endpoint)?;
    exchange_on(state, local, target, traffic, flight, &mut false)
}

fn exchange_on(
    state: &Path, local: &mesh::Profile, target: &mesh::Profile, traffic: Traffic<'_>,
    mut flight: Flight, received_challenge: &mut bool,
) -> Result<(Flight, Reply)> {
    let preparing = Instant::now();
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
    network_stage("member_prepare", preparing);
    let challenging = Instant::now();
    let input = flight.input.as_mut().context("设备连接缺少输入。")?;
    input.write_all(MAGIC)?;
    write(input,&hello,HEADER_LIMIT)?;
    let c:Challenge = read(&mut flight.output,HEADER_LIMIT)?;
    network_stage("member_challenge", challenging);
    let authenticating = Instant::now();
    *received_challenge = true;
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
    let catalog = if let Traffic::Sync(catalog)=traffic {catalog} else {None};
    let offer = catalog.map(|table| -> Result<ProjectOffer> {
        let digest = table.digest.clone();
        let signature = sign_for(state, local, &project_offer(&hello, &c.nonce, &digest)?)?;
        Ok(ProjectOffer {digest, signature})
    }).transpose()?;
    let request = Request { proof:(hash != c.digest).then(|| (*proof).clone()), signature, departing, projects:offer };
    write(input,&request,PROOF_LIMIT)?;
    let signed:SignedReply = read(&mut flight.output,PROOF_LIMIT)?;
    let reply=signed.reply;
    mesh::verify(&target.member,&receipt(&hello,&c.nonce,&reply)?,&signed.signature)?;
    network_stage("member_auth", authenticating);
    if action==Action::Sync {flight.timer.take();}
    ensure!(action != Action::Ssh || reply.applied,"目标尚未应用织域变更。");
    Ok((flight, reply))
}

fn sync_projects(node: &Node, local: &mesh::Profile, target: &mesh::Profile,
    flight: &mut Flight, remote_hash: &str, catalog: &Arc<projects::CatalogSnapshot>) -> Result<()> {
    let state = node.state.as_path();
    ensure!(hex(remote_hash, 64) && mesh::enrollments_active(state, local, target)?, "项目同步成员身份已失效。");
    let local_hash = &catalog.digest;
    if local_hash != remote_hash {
        let progress=flight.idle_watch.as_ref().context("项目传输计时器未就绪。")?.progress.clone();
        let output = flight.input.as_mut().context("设备连接缺少输入。")?;
        catalog.table.send(&mut TimedIo {inner:output,progress:progress.clone()})?;
        let remote = projects::Catalog::receive(&mut TimedIo {inner:&mut flight.output,progress})?;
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
    // Reserve before advertising an offer. Never leave a peer waiting for a
    // table while this side queues behind its own two outbound transfer slots.
    let mut transfer=node.reserve_project_transfer(local,target);
    // Preparing/digesting a local catalog consumes no handshake budget.
    let catalog=if transfer.is_some() {
        match projects::snapshot(state,local,target) {
            Ok(catalog)=>Some(catalog),
            Err(error)=>{transfer.take().unwrap().failed(format!("无法准备项目总表：{error:#}"));None}
        }
    } else {None};
    let (mut flight,reply) = match exchange(state,local,target,Traffic::Sync(catalog.as_ref())) {
        Ok(value)=>value,
        Err(error)=>{
            if let Some(transfer)=transfer {transfer.failed(format!("项目同步握手未完成：{error:#}"));}
            return Err(error);
        }
    };
    if let Some(proof) = &reply.proof {
        if mesh::verify_removal(proof,target)? || mesh::verify_removal(proof,local)? {
            mesh::merge(state,proof)?;
        } else {
            mesh::merge_from_active(state,proof,&target.endpoint,&target.member,&target.incarnation)?;
        }
    }
    // Membership is applied before handing bulk bytes to independent work.
    let _=node.apply_mesh_cached();
    if let Some(transfer)=transfer {
        if let Some(remote_hash)=reply.projects.clone() {
            let catalog=catalog.context("缺少本机项目总表。")?;
            flight.projects(state,local,target);
            let (local,target)=(local.clone(),target.clone());
            transfer.start(move |node|sync_projects(node,&local,&target,&mut flight,&remote_hash,&catalog));
        } else {
            transfer.not_confirmed();
        }
    }
    Ok(reply.applied)
}

pub fn proxy(state:&Path, endpoint:&str, incarnation:&str, binding:Option<&str>) -> Result<()> {
    let deadline = raw_ssh_deadline()?;
    let profiles = mesh::active(state)?;
    let member = mesh::local_member(state)?;
    let local = profiles.iter().find(|p|p.member == member).context("本机已退出织域。")?;
    let target = profiles.iter().find(|p|p.endpoint == endpoint && p.incarnation == incarnation)
        .context("目标成员身份已变化。")?;
    if let Some(binding) = binding {
        ensure!(binding == super::super::transport::ssh_binding(local,target), "织域连接身份已变化。");
    }
    let routes = Routes::new(state, local, target);
    let (flight,reply) = ssh_route(state,local,target,&profiles,&routes,deadline)?;
    if let Some(proof) = reply.proof {
        // The resident service alone writes and projects roster changes. This
        // helper can still reject an SSH session using newer retirement data.
        let effective = mesh::preview(state,&proof)?;
        ensure!(effective.iter().any(|p|p.same_enrollment(local)) && effective.iter().any(|p|p.same_enrollment(target)),"本次织域访问授权已失效。");
    }
    flight.bridge(state,local,target,routes)
}

// Raw commands carry their caller's deadline through OpenSSH to this
// ProxyCommand only. Other callers keep the existing per-route budgets.
fn raw_ssh_deadline() -> Result<Option<Instant>> {
    let value = match std::env::var(super::RAW_SSH_DEADLINE_ENV) {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(error) => return Err(error).context("原生 SSH 连接期限无效。"),
    };
    let until: u128 = value.parse().context("原生 SSH 连接期限无效。")?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis();
    // This private hint can only shorten a raw command's <=30-second window.
    let remaining = until.saturating_sub(now).min(30_000) as u64;
    Ok(Some(Instant::now() + Duration::from_millis(remaining)))
}

fn try_ssh_routes<R, T>(
    paths: &[(R, Duration)], deadline: Option<Instant>,
    mut now: impl FnMut() -> Instant,
    mut connect: impl FnMut(&R, Duration, Option<Instant>, &mut bool) -> Result<T>,
) -> Result<(T, usize)> {
    let mut last_error = None;
    for (index, (route, maximum)) in paths.iter().enumerate() {
        let started = now();
        let timeout = if let Some(deadline) = deadline {
            let remaining = deadline.checked_duration_since(started)
                .filter(|time| !time.is_zero()).context("原生 SSH 连接期限已耗尽。")?;
            let weight: f64 = paths[index..].iter().map(|(_, limit)| limit.as_secs_f64()).sum();
            // Preserve the existing relative budgets while reserving a real
            // share for every later route. Fast attempts return immediately.
            (*maximum).min(remaining.mul_f64(maximum.as_secs_f64() / weight))
        } else { *maximum };
        let until = deadline.map(|_| started + timeout);
        let mut received_challenge = false;
        match connect(route, timeout, until, &mut received_challenge) {
            Ok(connection) => return Ok((connection, index)),
            Err(error) if received_challenge => return Err(error),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.expect("direct path must be tried"))
        .context("无法直达目标，也未找到可用的织域成员中转。")
}

fn ssh_route(
    state: &Path, local: &mesh::Profile, target: &mesh::Profile,
    profiles: &[mesh::Profile], routes: &Routes, deadline: Option<Instant>,
) -> Result<(Flight, Reply)> {
    let paths: Vec<_> = routes.order(local, target, profiles).into_iter().map(|relay| {
        let seconds = if relay.is_some() { super::RELAY_HANDSHAKE_SECS } else { super::DIRECT_HANDSHAKE_SECS };
        (relay, Duration::from_secs(seconds))
    }).collect();
    let (connection, _) = try_ssh_routes(&paths, deadline, Instant::now, |relay, timeout, until, challenged| {
        let started = Instant::now();
        let flight = match relay {
            Some(relay) => super::relay::open_for(state, local, relay, target, timeout, until),
            None => Flight::connect_before(state, &target.endpoint, timeout, until),
        };
        let result = flight.and_then(|flight| exchange_on(state, local, target, Traffic::Ssh, flight, challenged));
        match &result {
            Ok(_) => {
                network_stage(if relay.is_some() { "route_member" } else { "route_native" }, started);
                routes.record(target, *relay, Some(started.elapsed()));
            }
            Err(error) => {
                network_stage("route_failed", started);
                if !*challenged { routes.record(target, *relay, None); }
                let route = if relay.is_some() { "member-relay" } else { "direct" };
                eprintln!("Weviar SSH route={route} elapsed_ms={} budget_ms={} cause={error:#}",
                    started.elapsed().as_millis(), timeout.as_millis());
            }
        }
        result
    })?;
    Ok(connection)
}

pub(super) fn deliver_leave(state:&Path,local:&mesh::Profile,target:&mesh::Profile,_domain:&str,proof:&Value)->Result<()> {
    let (_,reply) = exchange(state,local,target,Traffic::Notice(local,proof))?;
    ensure!(reply.applied,"退出记录已送达，目标尚未完成本机撤权。");
    Ok(())
}

#[cfg(test)]
mod route_budget_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn pending_direct_can_fall_back_within_raw_budget() {
        let clock = Cell::new(Instant::now());
        let end = clock.get() + Duration::from_secs(4);
        let paths = [("direct", Duration::from_secs(9)), ("relay", Duration::from_secs(3))];
        let mut attempted = Vec::new();
        let (_, index) = try_ssh_routes(&paths, Some(end), || clock.get(), |route, timeout, until, _| {
            attempted.push(*route);
            let until = until.unwrap();
            assert_eq!(until, clock.get() + timeout);
            if *route == "direct" {
                assert_eq!(timeout, Duration::from_secs(3));
                // Component checks consume the same absolute attempt deadline.
                clock.set(clock.get() + Duration::from_secs(1));
                assert_eq!(until.duration_since(clock.get()), Duration::from_secs(2));
                clock.set(until);
                Err(anyhow::anyhow!("route did not answer"))
            } else {
                assert_eq!(timeout, Duration::from_secs(1));
                assert_eq!(until, end);
                Ok(())
            }
        }).unwrap();
        assert_eq!(index, 1);
        assert_eq!(attempted, ["direct", "relay"]);
        assert!(clock.get() < end);
    }

    #[test]
    fn retries_do_not_restart_or_multiply_the_total_budget() {
        let clock = Cell::new(Instant::now());
        let total = Duration::from_secs(4);
        let end = clock.get() + total;
        let paths = [(0, Duration::from_secs(6)), (1, Duration::from_secs(3)), (2, Duration::from_secs(3))];
        let mut allotted = Vec::new();
        let result: Result<((), usize)> = try_ssh_routes(&paths, Some(end), || clock.get(), |_, timeout, until, _| {
            allotted.push(timeout);
            assert_eq!(until, Some(clock.get() + timeout));
            clock.set(until.unwrap());
            Err(anyhow::anyhow!("route did not answer"))
        });
        assert!(result.is_err());
        assert_eq!(allotted, [Duration::from_secs(2), Duration::from_secs(1), Duration::from_secs(1)]);
        assert_eq!(allotted.iter().copied().sum::<Duration>(), total);
        assert_eq!(clock.get(), end);
    }

    #[test]
    fn quick_direct_returns_without_waiting_and_default_budget_is_unchanged() {
        let paths = [(0, Duration::from_secs(24)), (1, Duration::from_secs(5))];
        for limited in [false, true] {
            let started = Instant::now();
            let clock = Cell::new(started);
            let deadline = limited.then_some(started + Duration::from_secs(5));
            let mut calls = 0;
            let (_, index) = try_ssh_routes(&paths, deadline, || clock.get(), |_, timeout, until, _| {
                calls += 1;
                if limited {
                    assert!(until.unwrap() <= deadline.unwrap());
                } else {
                    assert_eq!(timeout, Duration::from_secs(24));
                    assert_eq!(until, None);
                }
                Ok(())
            }).unwrap();
            assert_eq!((index, calls), (0, 1));
            assert_eq!(clock.get(), started);
        }
    }

    #[test]
    fn a_member_challenge_error_does_not_try_another_route() {
        let paths = [(0, Duration::from_secs(24)), (1, Duration::from_secs(5))];
        let now = Instant::now();
        let mut calls = 0;
        let result: Result<((), usize)> = try_ssh_routes(&paths, Some(now + Duration::from_secs(1)), || now, |_, _, _, challenged| {
            calls += 1;
            *challenged = true;
            Err(anyhow::anyhow!("invalid member signature"))
        });
        assert_eq!(calls, 1);
        assert_eq!(result.unwrap_err().to_string(), "invalid member signature");
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use std::net::{Ipv4Addr,Shutdown,TcpListener,TcpStream};
    use std::sync::atomic::{AtomicBool,Ordering};

    fn pair()->(TcpStream,TcpStream) {
        let listener=TcpListener::bind((Ipv4Addr::LOCALHOST,0)).unwrap();
        let peer=TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        (listener.accept().unwrap().0,peer)
    }

    #[test]
    fn sustained_bytes_outlive_auth_deadline_and_cpu_gaps_do_not_count() {
        let (mut input,mut output)=pair();
        let timeout=Duration::from_millis(200);
        let aborted=Arc::new(AtomicBool::new(false));
        let signal=aborted.clone();
        let socket=input.try_clone().unwrap();
        let auth=deadline(Duration::from_millis(100),move || {signal.store(true,Ordering::Release);let _=socket.shutdown(Shutdown::Both);});
        // The signed receipt ends the absolute authentication deadline.
        drop(auth);
        let socket=input.try_clone().unwrap();
        let watch=IdleWatch::new(timeout,move || {let _=socket.shutdown(Shutdown::Both);});
        let started=Instant::now();
        let sender=thread::spawn(move || {
            for byte in 0..8 {output.write_all(&[byte]).unwrap();thread::sleep(Duration::from_millis(60));}
        });
        let mut timed=TimedIo {inner:&mut input,progress:watch.progress.clone()};
        for expected in 0..8 {
            let mut byte=[0];timed.read_exact(&mut byte).unwrap();assert_eq!(byte[0],expected);
            if expected==2 {thread::sleep(timeout+Duration::from_millis(50));}
        }
        sender.join().unwrap();
        assert!(started.elapsed()>Duration::from_millis(400));
        assert!(!aborted.load(Ordering::Acquire));
        assert!(!watch.progress.lock().unwrap().timed_out);
    }

    #[test]
    fn blocked_read_has_an_idle_deadline() {
        let (mut input,_peer)=pair();
        input.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let socket=input.try_clone().unwrap();
        let watch=IdleWatch::new(Duration::from_millis(100),move || {let _=socket.shutdown(Shutdown::Both);});
        let mut timed=TimedIo {inner:&mut input,progress:watch.progress.clone()};
        assert_eq!(timed.read(&mut [0]).unwrap_err().kind(),io::ErrorKind::TimedOut);
        assert!(watch.progress.lock().unwrap().timed_out);
    }

    #[cfg(unix)]
    #[test]
    fn blocked_write_has_an_idle_deadline() {
        use std::os::fd::AsRawFd;
        let (_peer,mut output)=pair();
        let bytes:libc::c_int=8192;
        assert_eq!(unsafe {libc::setsockopt(output.as_raw_fd(),libc::SOL_SOCKET,libc::SO_SNDBUF,
            (&bytes as *const libc::c_int).cast(),std::mem::size_of_val(&bytes) as libc::socklen_t)},0);
        output.set_write_timeout(Some(Duration::from_secs(2))).unwrap();
        let socket=output.try_clone().unwrap();
        let watch=IdleWatch::new(Duration::from_millis(100),move || {let _=socket.shutdown(Shutdown::Both);});
        let mut timed=TimedIo {inner:&mut output,progress:watch.progress.clone()};
        assert_eq!(timed.write_all(&vec![0;4*1024*1024]).unwrap_err().kind(),io::ErrorKind::TimedOut);
    }
}
