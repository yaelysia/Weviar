use super::{mesh, projects, routes::{Routes, Window}, wire::*, Node};
use super::super::transport::{broker, quiet, Transport};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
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

// A preferred policy path gets a bounded head start before the ordinary route
// race takes over. Strict proxy mode uses its full path budget instead.
const PREFERENCE_WINDOW: Duration = Duration::from_secs(5);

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
    reused: bool,
}

impl Flight {
    pub(super) fn connect(state: &Path, target: &str) -> Result<Self> {
        Self::connect_for(state, target, Duration::from_secs(30))
    }

    pub(super) fn connect_for(state: &Path, target: &str, timeout: Duration) -> Result<Self> {
        Self::connect_before(state, target, timeout, None)
    }

    pub(super) fn connect_spare(state: &Path, target: &str, timeout: Duration) -> Result<Self> {
        Self::dial(state,target,timeout,None,None,broker::Class::Bulk)
    }

    pub(super) fn connect_before(state: &Path, target: &str, timeout: Duration, until: Option<Instant>) -> Result<Self> {
        Self::dial(state,target,timeout,until,None,broker::Class::Normal)
    }

    fn dial(state:&Path, target:&str, timeout:Duration, until:Option<Instant>, attempt:Option<&Attempt>, class:broker::Class) -> Result<Self> {
        ensure!(hex(target,64), "织域设备地址无效。");
        let maximum = Instant::now() + timeout;
        let end = until.map_or(maximum, |until| until.min(maximum));
        Self::dial_policy(state, target, end, attempt, class)
    }

    fn dial_policy(state:&Path, target:&str, end:Instant, attempt:Option<&Attempt>, class:broker::Class) -> Result<Self> {
        ensure!(hex(target,64), "织域设备地址无效。");
        let (mode, proxy) = crate::node::route_settings::policy(state, target)?;
        match mode.as_str() {
            "auto" => Self::dial_auto(state, target, end, attempt, class),
            "direct" => {
                let preferred = end.min(Instant::now() + PREFERENCE_WINDOW);
                match Self::dial_forced(state, target, preferred, attempt, class, &broker::Force::Direct) {
                    Ok(flight) => Ok(flight),
                    Err(error) if attempt.is_some_and(|a| a.claimed()) => Err(error),
                    Err(_) => Self::dial_auto(state, target, end, attempt, class),
                }
            }
            "proxy" => {
                let force = broker::Force::Proxy(proxy);
                let preferred = end.min(Instant::now() + PREFERENCE_WINDOW);
                match Self::dial_forced(state, target, preferred, attempt, class, &force) {
                    Ok(flight) => Ok(flight),
                    Err(error) if attempt.is_some_and(|a| a.claimed()) => Err(error),
                    Err(_) => Self::dial_auto(state, target, end, attempt, class),
                }
            }
            "only" => {
                let force = broker::Force::Proxy(proxy);
                Self::dial_forced(state, target, end, attempt, class, &force)
            }
            _ => anyhow::bail!("线路策略无效。"),
        }
    }

    fn dial_auto(state:&Path, target:&str, end:Instant, attempt:Option<&Attempt>, class:broker::Class) -> Result<Self> {
        ensure!(hex(target,64), "织域设备地址无效。");
        let started = Instant::now();
        if let Some((socket, route, reused)) = broker::open(state, target, end, class, |socket| {
            if let Some(a) = attempt { a.track(Arc::new(Link::Socket(socket.try_clone()?)))?; }
            Ok(())
        })? {
            return Self::resident(socket,route,reused,started,end);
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
        let flight = Self { input, output, link, timer: Some(timer), member_watch: None, idle_watch:None, relay:None, native_path:b'?', reused:false };
        if let Some(a) = attempt { a.track(flight.link.clone())?; }
        Ok(flight)
    }

    fn dial_forced(state:&Path, target:&str, end:Instant, attempt:Option<&Attempt>,
        class:broker::Class, force:&broker::Force) -> Result<Self> {
        ensure!(hex(target,64), "织域设备地址无效。");
        let started = Instant::now();
        let (socket, route, reused) = broker::open_forced(state, target, end, class, force, |socket| {
            if let Some(a) = attempt { a.track(Arc::new(Link::Socket(socket.try_clone()?)))?; }
            Ok(())
        })?;
        Self::resident(socket,route,reused,started,end)
    }

    fn resident(socket:TcpStream, route:u8, reused:bool, started:Instant, end:Instant)->Result<Self> {
        network_stage("resident_open", started);
        if std::env::var_os("WEVIAR_NETWORK_TRACE").as_deref() == Some(std::ffi::OsStr::new("1")) {
            eprintln!("Weviar network connection {}", if reused { "reused" } else { "new" });
        }
        let input = FlightInput::Socket(socket.try_clone()?);
        let output = FlightOutput::Socket(socket.try_clone()?);
        let link = Arc::new(Link::Socket(socket));
        let watched = link.clone();
        let timer = deadline(broker::remaining(end)?, move || watched.abort());
        Ok(Self { input: Some(input), output, link, timer: Some(timer),
            member_watch: None, idle_watch: None, relay: None, native_path: route, reused })
    }

    fn projects(&mut self, state:&Path, local:&mesh::Profile, target:&mesh::Profile) {
        self.timer.take();
        self.watch_members(state,local,target,None,None);
        let link=self.link.clone();
        self.idle_watch=Some(IdleWatch::new(Duration::from_secs(15),move || link.abort()));
    }

    pub(super) fn watch_members(&mut self, state: &Path, local: &mesh::Profile, target: &mesh::Profile,
        relay: Option<&mesh::Profile>, spare_input: Option<TcpStream>) {
        // Revocation also stops outgoing project bytes if the other node has
        // not yet received the new roster.
        let (done, stopped) = mpsc::channel();
        self.member_watch = Some(done);
        let (state, local, target) = (state.to_path_buf(), local.clone(), target.clone());
        let relay = relay.cloned();
        let link = self.link.clone();
        thread::spawn(move || {
            let mut verified = Instant::now();
            let interval = if spare_input.is_some() { Duration::from_millis(250) } else { Duration::from_secs(1) };
            while stopped.recv_timeout(interval) == Err(mpsc::RecvTimeoutError::Timeout) {
                if let Some(input) = &spare_input {
                    if !super::relay::free_of_transfers(&state) {
                        // Release both directions, even if the requester
                        // stopped draining its end of the tunnel.
                        let _ = input.shutdown(Shutdown::Both);
                        link.abort();
                        break;
                    }
                }
                if verified.elapsed() < Duration::from_secs(1) { continue; }
                verified = Instant::now();
                let live = mesh::enrollments_active(&state, &local, &target).unwrap_or(false)
                    && relay.as_ref().is_none_or(|p| mesh::enrollments_active(&state, &local, p).unwrap_or(false));
                if !live {
                    link.abort();
                    break;
                }
            }
        });
    }

    fn bridge(mut self, state: &Path, local: &mesh::Profile, target: &mesh::Profile, routes: &Routes) -> Result<()> {
        self.timer.take();
        let relay = self.relay.take();
        self.watch_members(state, local, target, relay.as_ref(), None);
        if let Some(hop) = &relay {
            announce(format_args!("Weviar member relay {}", hop.endpoint));
        } else {
            self.report_native();
        }
        let upload = routes.upload;
        let window = routes.transfer(target, relay.as_ref());
        if upload { self.copy_duplex(window, None, Some(state)) } else { self.copy_duplex(None,window,Some(state)) }
    }

    fn report_native(&self) {
        match self.native_path {
            b'D' => announce(format_args!("Weviar native path direct")),
            b'R' => announce(format_args!("Weviar native path relay")),
            b'P' => announce(format_args!("Weviar native path proxy")),
            _ => {},
        }
    }

    pub(super) fn copy_legacy(mut self) -> Result<()> {
        self.timer.take();
        self.report_native();
        self.copy_duplex(None, None, None)
    }

    pub(super) fn forward(mut self, mut socket: std::net::TcpStream, spare: Option<&Path>) -> Result<()> {
        self.timer.take();
        socket.set_read_timeout(None)?;
        socket.set_write_timeout(None)?;
        let mut upstream = self.input.take().context("中转连接缺少输入。")?;
        let mut incoming = socket.try_clone()?;
        let link = self.link.clone();
        let read = thread::spawn(move || {
            let result = pump(&mut incoming, &mut upstream, None, None);
            // A resident stream can carry a response after the source has
            // closed its send half. Preserve the old process cancellation
            // behavior for the legacy adapter.
            if result.is_err() || matches!(&*link, Link::Child(_)) { link.abort(); }
            drop(upstream);
            result
        });
        let result = if let Some(state)=spare {
            let mut source = super::relay::SpareReader {input:&mut self.output,state,next:Instant::now()};
            pump(&mut source,&mut socket,None,None)
        } else { pump(&mut self.output, &mut socket, None, None) };
        let _ = socket.shutdown(std::net::Shutdown::Both);
        drop(self);
        let _ = read.join();
        result?;
        Ok(())
    }

    fn copy_duplex(mut self, upload: Option<Window>, window: Option<Window>, state: Option<&Path>) -> Result<()> {
        let mut input = self.input.take().context("SSH 管道已关闭。")?;
        let tx = state.map(super::relay::Activity::new);
        thread::spawn(move || { let _ = pump(&mut io::stdin().lock(), &mut input, upload, tx); });
        // StdoutLock is line buffered. SSH key exchange and interactive input
        // include short binary packets with no newline.
        Ok(pump(&mut self.output, &mut io::stdout().lock(), window, state.map(super::relay::Activity::new))?)
    }
}

pub(super) fn pump(input: &mut impl Read, output: &mut impl Write, mut window: Option<Window>,
    mut activity: Option<super::relay::Activity>) -> io::Result<()> {
    let mut buffer = [0; 32 * 1024];
    loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if let Some(a) = &mut activity { a.observe(); }
        output.write_all(&buffer[..count])?;
        output.flush()?;
        if let Some(w) = window.as_mut() { w.observe(count); }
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
    let class = if matches!(traffic,Traffic::Sync(_)) {broker::Class::Bulk} else {broker::Class::Normal};
    let flight = Flight::dial(state,&target.endpoint,Duration::from_secs(30),None,None,class)?;
    exchange_on(state, local, target, traffic, flight, None)
}

fn exchange_on(
    state: &Path, local: &mesh::Profile, target: &mesh::Profile, traffic: Traffic<'_>,
    mut flight: Flight, attempt: Option<&Attempt>,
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
    // Exactly one path may cross the target challenge boundary. Even an
    // invalid signature on this path terminates the operation.
    if let Some(a) = attempt { a.claim()?; }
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
    if matches!(action,Action::Sync|Action::Ssh) {flight.timer.take();}
    ensure!(action != Action::Ssh || reply.applied,"目标尚未应用织域变更。");
    if let Some(minutes) = signed.account_locked.filter(|_|action == Action::Ssh) {
        eprintln!("{}", super::locked_notice(&target.name, minutes));
    }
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
    ssh_route(state,local,target,&profiles,&routes,deadline)
}

pub fn probe(state:&Path, expected:&mesh::Profile, path:&str, proxy:&str) -> Result<Value> {
    let endpoint = expected.endpoint.as_str();
    ensure!(matches!(path, "direct" | "relay" | "member" | "proxy"), "探测线路无效。");
    let profiles = mesh::active(state)?;
    let member = mesh::local_member(state)?;
    let local = profiles.iter().find(|p|p.member == member).context("本机已退出织域。")?;
    let target = profiles.iter().find(|p|p.same_enrollment(expected)).context("目标成员身份已变化。")?;
    let routes = Routes::new(state, local, target);
    let raw = raw_ssh_deadline()?;
    let started = Instant::now();
    let (flight, reused) = match path {
        "direct" | "relay" | "proxy" => {
            let force = match path {
                "direct" => broker::Force::Direct,
                "relay" => broker::Force::Relay,
                _ => broker::Force::Proxy(proxy.to_owned()),
            };
            let limit = if path == "relay" { Duration::from_secs(super::RELAY_HANDSHAKE_SECS) }
                else { Duration::from_secs(super::DIRECT_HANDSHAKE_SECS) };
            let end = raw.map_or(started + limit, |until| until.min(started + limit));
            let flight = Flight::dial_forced(state, endpoint, end, None, broker::Class::ssh(), &force)?;
            let reused = flight.reused;
            let (flight, _reply) = exchange_on(state, local, target, Traffic::Ssh, flight, None)?;
            (flight, reused)
        }
        "member" => {
            let hops:Vec<_> = routes.order(local,target,&profiles).into_iter().flatten().collect();
            ensure!(!hops.is_empty(),"没有可用的织域成员中转。");
            let limit = Duration::from_secs(super::RELAY_HANDSHAKE_SECS);
            race_and_use(&vec![limit;hops.len()],RELAY_RACE_GAP,raw,|attempt,end|{
                let hop=hops[attempt.index];
                let flight=Flight::dial_policy(state,&hop.endpoint,end,Some(attempt),broker::Class::ssh())?;
                let reused=flight.reused;
                let flight=super::relay::handshake(state,local,hop,target,flight,false)?;
                let (flight,_)=exchange_on(state,local,target,Traffic::Ssh,flight,Some(attempt))?;
                Ok((flight,reused))
            },Ok)?
        }
        _ => unreachable!(),
    };
    // Authentication succeeded; close the transport without sending SSH bytes
    // or running any command.
    let ms = started.elapsed().as_millis().clamp(1, 600_000) as u64;
    drop(flight);
    Ok(json!({
        "path": path,
        "ms": ms,
        "reused": reused,
        "reason": "",
        "at": super::now()?,
    }))
}

fn route_label(native_path: u8, member_relay: bool) -> &'static str {
    if member_relay { "member" } else {
        match native_path {
            b'P' => "proxy",
            b'R' => "relay",
            b'D' | b'W' => "direct",
            _ => "unknown",
        }
    }
}

fn fallback_reason(direct:bool, error:&anyhow::Error, elapsed:Duration) -> &'static str {
    let timed_out = elapsed >= PREFERENCE_WINDOW || error.downcast_ref::<io::Error>()
        .is_some_and(|e|e.kind() == io::ErrorKind::TimedOut);
    match (direct,timed_out) {
        (true,true) => "首选直连超时",
        (true,false) => "首选直连建立失败",
        (false,true) => "首选代理超时",
        (false,false) => "首选代理建立失败",
    }
}

fn bridge_verified(state:&Path,local:&mesh::Profile,target:&mesh::Profile,routes:&Routes,
    (flight,reply,started):(Flight,Reply,Instant), route_start:Instant, reason:&str) -> Result<()> {
    if let Some(proof) = reply.proof {
        // The resident service alone writes and projects roster changes. This
        // helper can still reject an SSH session using newer retirement data.
        let effective = mesh::preview(state,&proof)?;
        ensure!(effective.iter().any(|p|p.same_enrollment(local)) && effective.iter().any(|p|p.same_enrollment(target)),"本次织域访问授权已失效。");
        if let Some(hop) = &flight.relay {
            ensure!(effective.iter().any(|p|p.same_enrollment(hop)), "中转成员已失效。");
        }
    }
    let path = route_label(flight.native_path, flight.relay.is_some());
    let now = Instant::now();
    let ms = |from| now.duration_since(from).as_millis().clamp(1, 600_000) as u64;
    crate::node::route_settings::record(state, target, path, ms(route_start), ms(started), flight.reused, reason);
    flight.bridge(state,local,target,routes)
}

/// Probes read the route from stderr. For a raw command stderr belongs to the
/// command, whose reader would take this line for its output.
fn announce(route: std::fmt::Arguments) {
    if std::env::var_os(super::RAW_SSH_DEADLINE_ENV).is_none() { eprintln!("{route}"); }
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

#[derive(Default)]
struct Race {
    winner: Option<usize>,
    links: Vec<(usize, Arc<Link>)>,
}

struct Attempt<'a> {
    race: &'a Mutex<Race>,
    index: usize,
    public_path: &'a (dyn Fn() + Sync),
}
impl Attempt<'_> {
    // Opening a cached QUIC stream is local work on older brokers. If
    // Iroh selected a relay, let an alternate compete before waiting for
    // the remote challenge. This signal cannot claim or cancel any path.
    fn transport_ready(&self, path: u8) {
        if self.index == 0 && path == b'R' {
            (self.public_path)();
        }
    }

    fn track(&self, link: Arc<Link>) -> Result<()> {
        let mut race = self.race.lock().unwrap();
        ensure!(race.winner.is_none(), "已选择其他连接路径。");
        race.links.push((self.index,link));
        Ok(())
    }

    fn claim(&self) -> Result<()> {
        let mut race = self.race.lock().unwrap();
        ensure!(race.winner.is_none(), "已选择其他连接路径。");
        race.winner = Some(self.index);
        for (index, link) in &race.links {
            if *index != self.index { link.abort(); }
        }
        Ok(())
    }

    fn claimed(&self) -> bool {
        self.race.lock().unwrap().winner == Some(self.index)
    }
}

// Keep the normal head start on direct IP. On a public relay, stagger
// alternatives by at most 250 ms, including the second member candidate.
const RELAY_RACE_GAP: Duration = Duration::from_millis(250);

enum RaceEvent<T> {
    PublicPath,
    Finished(usize, Result<T>),
}

// Start subsequent dials only after a head start or an early failure.
// Socket shutdown also cancels the broker's pre-ACK dial. Scoped workers
// cannot outlive this proxy or leave a fallback Pigeons child behind.
fn race_and_use<T: Send,R>(limits: &[Duration], delay: Duration, deadline: Option<Instant>,
    connect: impl Fn(&Attempt, Instant) -> Result<T> + Sync, use_winner:impl FnOnce(T)->Result<R>) -> Result<R> {
    let race = Mutex::new(Race::default());
    let (send, recv) = mpsc::channel();
    let public_path = || { let _ = send.send(RaceEvent::PublicPath); };
    let mut stagger = delay;
    let mut running = 0;
    let mut next = 0;
    let mut launch_at = Instant::now();
    let mut last = None;
    thread::scope(|scope| {
        loop {
            let now = Instant::now();
            let winner = race.lock().unwrap().winner;
            if winner.is_none() && next < limits.len() && (running == 0 || now >= launch_at)
                && deadline.is_none_or(|end| now < end) {
                let attempt = Attempt { race: &race, index: next, public_path: &public_path };
                let limit = now + limits[next];
                let end = deadline.map_or(limit, |d| d.min(limit));
                let (tx, dial) = (send.clone(), &connect);
                scope.spawn(move || {
                    let result = dial(&attempt, end);
                    let _ = tx.send(RaceEvent::Finished(attempt.index, result));
                });
                running += 1;
                next += 1;
                let gap = deadline.map_or(stagger, |end| stagger.min(end.saturating_duration_since(now)/3));
                launch_at = now + gap;
                continue;
            }
            if running == 0 { break; }
            let wait = if next < limits.len() && winner.is_none() && deadline.is_none_or(|d| d > now) {
                launch_at.saturating_duration_since(now)
            } else { Duration::from_secs(super::DIRECT_HANDSHAKE_SECS + 1) };
            let (index, result) = match recv.recv_timeout(wait) {
                Ok(RaceEvent::PublicPath) => {
                    stagger = stagger.min(RELAY_RACE_GAP);
                    launch_at = launch_at.min(Instant::now() + stagger);
                    continue;
                }
                Ok(RaceEvent::Finished(index, result)) => (index, result),
                Err(_) => {
                    if next < limits.len() && winner.is_none() && deadline.is_none_or(|d| d > now) { continue; }
                    for (_, link) in &race.lock().unwrap().links { link.abort(); }
                    anyhow::bail!("等待 SSH 路径超时。");
                }
            };
            running -= 1;
            // A losing dial may still be unwinding a blocking socket read.
            // Start forwarding now, before the scoped threads are joined.
            let won=race.lock().unwrap().winner == Some(index);
            if won { return use_winner(result?); }
            if let Err(e) = result { last = Some(e); }
            launch_at = Instant::now();
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("SSH 连接期限已耗尽。")))
            .context("无法直达目标，也未找到可用的织域成员中转。")
    })
}

struct ForcedFailure {
    error: anyhow::Error,
    claimed: bool,
}

fn ssh_try_forced(
    state: &Path, local: &mesh::Profile, target: &mesh::Profile,
    force: broker::Force, limit: Duration, deadline: Option<Instant>,
) -> std::result::Result<(Flight, Reply, Instant), ForcedFailure> {
    let claimed = std::sync::atomic::AtomicBool::new(false);
    let result: Result<(Flight, Reply, Instant)> = race_and_use(&[limit], Duration::ZERO, deadline,
        |attempt, end| {
            let started = Instant::now();
            let flight = Flight::dial_forced(state, &target.endpoint, end, Some(attempt), broker::Class::ssh(), &force);
            let outcome = flight.and_then(|flight| exchange_on(state, local, target, Traffic::Ssh, flight, Some(attempt)));
            match outcome {
                Ok((flight, reply)) => {
                    network_stage("route_forced", started);
                    Ok((flight, reply, started))
                }
                Err(error) => {
                    if attempt.claimed() {
                        claimed.store(true, std::sync::atomic::Ordering::Release);
                    }
                    if attempt.race.lock().unwrap().winner.is_none() {
                        network_stage("route_failed", started);
                    }
                    Err(error)
                }
            }
        }, |pair| Ok::<_, anyhow::Error>(pair));
    result.map_err(|error| ForcedFailure {
        error,
        claimed: claimed.load(std::sync::atomic::Ordering::Acquire),
    })
}

fn ssh_route_race(
    state: &Path, local: &mesh::Profile, target: &mesh::Profile,
    profiles: &[mesh::Profile], routes: &Routes, deadline: Option<Instant>, reason: &str, route_start: Instant,
) -> Result<()> {
    let paths = if routes.spare {
        let requested = std::env::var("WEVIAR_SPARE_HOP").context("缺少中转成员代次。")?;
        let hop = routes.spare_hop(state, local, target, profiles, |id| id == requested)
            .context("没有近期可用的空闲中转。")?;
        vec![Some(hop)]
    } else { routes.order(local, target, profiles) };
    let limits: Vec<_> = paths.iter().map(|relay| {
        if routes.spare {super::relay::SPARE_HANDSHAKE}
        else if relay.is_some() {Duration::from_secs(super::RELAY_HANDSHAKE_SECS)}
        else {Duration::from_secs(super::DIRECT_HANDSHAKE_SECS)}
    }).collect();
    race_and_use(&limits, routes.delay(target,&paths), deadline, |attempt, end| {
        let relay = paths[attempt.index];
        let started = Instant::now();
        let class = if routes.spare { broker::Class::Bulk } else { broker::Class::ssh() };
        // ssh_route already applied the target's policy to this candidate list;
        // a member hop still obeys the policy of the hop endpoint it dials.
        let flight = match relay {
            Some(hop) => Flight::dial_policy(state, &hop.endpoint, end, Some(attempt), class),
            None => Flight::dial_auto(state, &target.endpoint, end, Some(attempt), class),
        };
        let outcome = flight.and_then(|flight| match relay {
            Some(hop) => super::relay::handshake(state,local,hop,target,flight,routes.spare),
            None => {
                if paths.len() > 1 { attempt.transport_ready(flight.native_path); }
                Ok(flight)
            }
        }).and_then(|flight| exchange_on(state,local,target,Traffic::Ssh,flight,Some(attempt)));
        match outcome {
            Ok((flight, reply)) => {
                network_stage(if relay.is_some() { "route_member" } else { "route_native" }, started);
                routes.record(target, relay, Some(started.elapsed()));
                Ok((flight, reply, started))
            }
            Err(error) => {
                if attempt.race.lock().unwrap().winner.is_none() {
                    network_stage("route_failed", started);
                    routes.record(target, relay, None);
                }
                Err(error)
            }
        }
    }, |winner| bridge_verified(state, local, target, routes, winner, route_start, reason))
}

fn ssh_route(
    state: &Path, local: &mesh::Profile, target: &mesh::Profile,
    profiles: &[mesh::Profile], routes: &Routes, deadline: Option<Instant>,
) -> Result<()> {
    let route_start=Instant::now();
    let (mode, proxy) = crate::node::route_settings::policy(state, &target.endpoint)?;
    // A spare download must actually use the selected member hop. Never
    // count an ordinary connection to the destination as borrowed bandwidth.
    if routes.spare {
        ensure!(mode!="only","仅代理线路不使用成员协作下载。");
        return ssh_route_race(state,local,target,profiles,routes,deadline,"",route_start);
    }
    match mode.as_str() {
        "auto" => ssh_route_race(state, local, target, profiles, routes, deadline,"",route_start),
        "direct" => {
            match ssh_try_forced(state, local, target, broker::Force::Direct, PREFERENCE_WINDOW, deadline) {
                Ok(winner) => bridge_verified(state, local, target, routes, winner, route_start, ""),
                Err(failure) if failure.claimed => Err(failure.error),
                Err(failure) => {
                    let reason = fallback_reason(true, &failure.error, route_start.elapsed());
                    if !proxy.is_empty() {
                        match ssh_try_forced(state,local,target,broker::Force::Proxy(proxy),PREFERENCE_WINDOW,deadline) {
                            Ok(winner) => return bridge_verified(state,local,target,routes,winner,route_start,reason),
                            Err(failure) if failure.claimed => return Err(failure.error),
                            Err(_) => {}
                        }
                    }
                    ssh_route_race(state,local,target,profiles,routes,deadline,reason,route_start)
                }
            }
        }
        "proxy" => {
            match ssh_try_forced(state, local, target, broker::Force::Proxy(proxy), PREFERENCE_WINDOW, deadline) {
                Ok(winner) => bridge_verified(state, local, target, routes, winner, route_start, ""),
                Err(failure) if failure.claimed => Err(failure.error),
                Err(failure) => ssh_route_race(state, local, target, profiles, routes, deadline,
                    fallback_reason(false, &failure.error, route_start.elapsed()), route_start),
            }
        }
        "only" => {
            // Strictly one proxy path. No member relay (including a spare
            // download hop) may bypass the policy.
            let winner = ssh_try_forced(state, local, target,
                broker::Force::Proxy(proxy), Duration::from_secs(super::DIRECT_HANDSHAKE_SECS), deadline)
                .map_err(|failure| failure.error)?;
            bridge_verified(state, local, target, routes, winner, route_start, "")
        }
        _ => anyhow::bail!("线路策略无效。"),
    }
}

pub(super) fn deliver_leave(state:&Path,local:&mesh::Profile,target:&mesh::Profile,_domain:&str,proof:&Value)->Result<()> {
    let (_,reply) = exchange(state,local,target,Traffic::Notice(local,proof))?;
    ensure!(reply.applied,"退出记录已送达，目标尚未完成本机撤权。");
    Ok(())
}

#[cfg(test)]
mod route_budget_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn authenticated_stream_starts_before_a_slow_loser_joins() {
        let (wake,wait)=mpsc::channel();
        let wait=Mutex::new(wait);
        let drained=std::sync::atomic::AtomicBool::new(false);
        race_and_use(&[Duration::from_secs(2);2],Duration::ZERO,None,|attempt,_|{
            if attempt.index==0 {
                let _=wait.lock().unwrap().recv_timeout(Duration::from_secs(2));
                drained.store(true,Ordering::Release);
                anyhow::bail!("cancelled dial")
            }
            attempt.claim()
        },|()|{
            assert!(!drained.load(Ordering::Acquire));
            wake.send(())?;
            Ok(())
        }).unwrap();
        assert!(drained.load(Ordering::Acquire));
    }

    fn race_routes<T:Send>(limits:&[Duration],delay:Duration,deadline:Option<Instant>,
        connect:impl Fn(&Attempt,Instant)->Result<T>+Sync)->Result<T> {
        race_and_use(limits,delay,deadline,connect,Ok)
    }

    // Even candidate 3 must get a chance before the original 1.8s head start expires.
    #[test]
    fn relay_open_wakes_both_fallbacks_without_cancelling_the_original() {
        let (a,b) = super::progress_tests::pair();
        b.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let primary = Arc::new(Link::Socket(a));
        let start = Instant::now();
        let index = race_routes(&[Duration::from_secs(4); 3], Duration::from_millis(1800), None,
            |attempt, _| {
                if attempt.index == 0 {
                    attempt.track(primary.clone())?;
                    attempt.transport_ready(b'R');
                    let _ = (&b).read(&mut [0])?;
                    anyhow::bail!("cancelled");
                }
                if attempt.index == 1 {
                    let (socket, peer) = super::progress_tests::pair();
                    peer.set_read_timeout(Some(Duration::from_secs(2)))?;
                    attempt.track(Arc::new(Link::Socket(socket)))?;
                    let _ = (&peer).read(&mut [0])?;
                    anyhow::bail!("cancelled");
                }
                attempt.claim()?;
                Ok(attempt.index)
            }).unwrap();
        assert_eq!(index, 2);
        assert!(start.elapsed() < Duration::from_millis(1500));
    }

    #[test]
    fn slow_first_route_is_cancelled_before_business_bytes() {
        let (a,b) = super::progress_tests::pair();
        b.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let link = Arc::new(Link::Socket(a));
        let end = Instant::now() + Duration::from_secs(1);
        let selected = race_routes(&[Duration::from_secs(30); 3], Duration::from_millis(40), Some(end), |attempt, until| {
            assert!(until <= end);
            if attempt.index == 0 {
                attempt.track(link.clone())?;
                let _ = (&b).read(&mut [0])?;
            }
            attempt.claim()?;
            Ok(attempt.index)
        }).unwrap();
        assert_eq!(selected,1);
        assert!(Instant::now() < end);
    }

    #[test]
    fn quick_success_or_invalid_challenge_never_attempts_another_path() {
        for reject in [true,false] {
            let calls = AtomicUsize::new(0);
            let result = race_routes(&[Duration::from_secs(4); 3], Duration::from_secs(1), None, |attempt, _| {
                calls.fetch_add(1,Ordering::Relaxed);
                attempt.transport_ready(b'R');
                attempt.claim()?;
                ensure!(!reject, "invalid member signature");
                Ok(())
            });
            assert_eq!(result.is_err(), reject);
            assert_eq!(calls.load(Ordering::Relaxed),1);
        }
    }

    #[test]
    fn early_failure_accelerates_backup_without_resetting_budget() {
        let end = Instant::now() + Duration::from_secs(1);
        let index = race_routes(&[Duration::from_secs(30); 3], Duration::from_secs(2), Some(end), |a, until| {
            assert!(until <= end);
            ensure!(a.index == 2, "offline");
            a.claim()?;
            Ok(a.index)
        }).unwrap();
        assert_eq!(index,2);
    }

}

#[cfg(test)]
mod route_policy_tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener};

    const TOKEN: &str = "abababababababababababababababababababababababababababababababab";

    fn descriptor(state: &Path, listener: &TcpListener) {
        std::fs::write(state.join("network-broker-v1"),
            format!("WVN2 {} {TOKEN}\n", listener.local_addr().unwrap().port())).unwrap();
    }

    #[test]
    fn early_refusal_is_not_reported_as_a_timeout() {
        let error = io::Error::from(io::ErrorKind::ConnectionRefused).into();
        assert_eq!(fallback_reason(true, &error, Duration::from_millis(100)), "首选直连建立失败");
        assert_eq!(fallback_reason(false, &error, PREFERENCE_WINDOW), "首选代理超时");
    }

    #[test]
    fn route_labels_distinguish_proxy_relay_member_and_direct() {
        assert_eq!(route_label(b'P', false), "proxy");
        assert_eq!(route_label(b'R', false), "relay");
        assert_eq!(route_label(b'D', false), "direct");
        assert_eq!(route_label(b'W', false), "direct");
        assert_eq!(route_label(b'?', false), "unknown");
        assert_eq!(route_label(b'P', true), "member");
    }

    #[test]
    fn forced_dial_uses_proxy_path_ack_and_reuse() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        descriptor(temp.path(), &listener);
        let url = "http://127.0.0.1:8080";
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut socket, _) = listener.accept()?;
            socket.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut header = [0u8; 104];
            socket.read_exact(&mut header)?;
            assert_eq!(&header[..4], b"WVP1");
            let mut length = [0u8; 2];
            socket.read_exact(&mut length)?;
            let mut payload = vec![0u8; u16::from_be_bytes(length) as usize];
            socket.read_exact(&mut payload)?;
            assert_eq!(payload, url.as_bytes());
            socket.write_all(b"OP1")?;
            Ok(())
        });
        let flight = Flight::dial_forced(temp.path(), &"a".repeat(64),
            Instant::now() + Duration::from_secs(3), None, broker::Class::Normal,
            &broker::Force::Proxy(url.into()))?;
        assert_eq!((flight.native_path, flight.reused), (b'P', true));
        drop(flight);
        server.join().expect("broker fixture panicked")?;
        Ok(())
    }

    #[test]
    fn forced_dial_errors_instead_of_degrading_a_mismatched_ack() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        descriptor(temp.path(), &listener);
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut socket, _) = listener.accept()?;
            let mut header = [0u8; 104];
            socket.read_exact(&mut header)?;
            assert_eq!(&header[..4], b"WVP1");
            let mut length = [0u8; 2];
            socket.read_exact(&mut length)?;
            let mut payload = vec![0u8; u16::from_be_bytes(length) as usize];
            socket.read_exact(&mut payload)?;
            socket.write_all(b"OD1")?;
            Ok(())
        });
        let started = Instant::now();
        let error = Flight::dial_forced(temp.path(), &"a".repeat(64),
            Instant::now() + Duration::from_secs(3), None, broker::Class::Normal,
            &broker::Force::Proxy("http://127.0.0.1:8080".into())).err().context("must reject mismatch")?;
        assert!(error.to_string().contains("指定线路"), "{error:#}");
        assert!(started.elapsed() < Duration::from_secs(2));
        server.join().expect("broker fixture panicked")?;
        Ok(())
    }

    #[test]
    fn default_policy_dial_keeps_broker_direct_and_reuse() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        descriptor(temp.path(), &listener);
        let server = std::thread::spawn(move || -> Result<()> {
            let (mut socket, _) = listener.accept()?;
            socket.set_read_timeout(Some(Duration::from_secs(3)))?;
            let mut header = [0u8; 104];
            socket.read_exact(&mut header)?;
            assert_eq!(&header[..4], b"WVN1");
            socket.write_all(b"OD1")?;
            Ok(())
        });
        let flight = Flight::connect_for(temp.path(), &"a".repeat(64), Duration::from_secs(3))?;
        assert_eq!((flight.native_path, flight.reused), (b'D', true));
        drop(flight);
        server.join().expect("broker fixture panicked")?;
        Ok(())
    }

    #[test]
    fn claimed_attempt_is_visible_and_cannot_start_another_path() {
        let race = Mutex::new(Race::default());
        let public = || {};
        let attempt = Attempt { race: &race, index: 0, public_path: &public };
        assert!(!attempt.claimed());
        attempt.claim().unwrap();
        assert!(attempt.claimed());
        // A different path must not be able to claim after the challenge
        // boundary was crossed.
        assert!(Attempt { race: &race, index: 1, public_path: &public }.claim().is_err());
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    use std::net::{Ipv4Addr,Shutdown,TcpListener,TcpStream};
    use std::sync::atomic::{AtomicBool,Ordering};

    pub(super) fn pair()->(TcpStream,TcpStream) {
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
