//! The panel edits domain membership. SSH, storage and the terminal consume the
//! resulting local grants through their existing connection-generation checks.
mod migration;
use super::*;
mod departures;
use crate::node::{json_file, mesh_keys, write_json};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Runtime {
    projection: Mutex<Option<((String,String,String), mesh_keys::ProjectionStamp)>>,
    departures: Mutex<Option<departures::Queue>>,
    legacy: Mutex<BTreeSet<String>>,
    legacy_error: Mutex<Option<String>>,
    migration_authorization: Mutex<Option<String>>,
    #[cfg(windows)]
    ssh_grants_seen: AtomicBool,
    inbound: Mutex<BTreeSet<String>>,
    // Pre-upgrade SSH keys without a Wevia endpoint tag grant only access to
    // the original sshd challenge. They never become managed grants.
    unlabelled: Mutex<BTreeSet<String>>,
    verified: Mutex<BTreeMap<String,(String,Instant)>>,
    view: Mutex<Value>,
    schedule: Mutex<Schedule>,
}
struct Schedule {
    projects_revision: u64,
    project_sequence: u64,
    project_busy: BTreeMap<String,u64>,
    project_due: BTreeMap<String,(Instant,u32)>,
    project_status: BTreeMap<String,ProjectStatus>,
    busy: BTreeSet<String>,
    sync_errors: BTreeMap<String,String>,
    // Track acknowledged retirement notices independently of normal roster
    // progress. A re-enrollment invalidates exactly that recipient.
    notice_domain: String,
    retired: mesh::Retirements,
    notified: mesh::Retirements,
    native: BTreeSet<String>,
    next: Instant,
    due: BTreeMap<String,(Instant,u32)>,
    migration_errors: BTreeMap<String,String>,
    signature: Vec<(String,String,String,Option<u16>)>,
    confirmed: BTreeSet<String>,
    reconcile: Instant,
}
struct ProjectStatus {
    phase: &'static str,
    error: Option<String>,
    revision: u64,
}
struct ProjectTicket {
    endpoint: String,
    token: u64,
    revision: u64,
    signature: Vec<(String,String,String,Option<u16>)>,
}
pub(in crate::node) struct ProjectTransfer {
    node: Weak<Node>,
    ticket: ProjectTicket,
    local: mesh::Profile,
    target: mesh::Profile,
    finished: bool,
}
impl ProjectTransfer {
    pub(in crate::node) fn start(self, work:impl FnOnce(&Node)->Result<()>+Send+'static) {
        let Some(node)=self.node.upgrade() else {return;};
        // The closure owns the flight, snapshot, watcher and this reservation
        // before the membership scheduler can release its independent busy flag.
        let _=thread::Builder::new().name("mesh-projects".into()).spawn(move || {
            match work(&node) {
                Ok(())=>self.applied(),
                Err(error)=>self.failed(format!("{error:#}")),
            }
        });
    }
    fn finish(&mut self, phase: &'static str, error: Option<String>) {
        if self.finished { return; }
        self.finished=true;
        let Some(node)=self.node.upgrade() else {return;};
        let active=!node.stopping.load(Ordering::Acquire)
            && mesh::enrollments_active(&node.state,&self.local,&self.target).unwrap_or(false);
        node.fabric.schedule.lock().unwrap().finish_project(&self.ticket,active,phase,error,Instant::now());
    }
    pub(in crate::node) fn applied(mut self) {self.finish("applied",None);}
    pub(in crate::node) fn not_confirmed(mut self) {self.finish("not_confirmed",None);}
    pub(in crate::node) fn failed(mut self, error: String) {self.finish("error",Some(error));}
}
impl Drop for ProjectTransfer {
    fn drop(&mut self) {self.finish("error",Some("项目交换中断，等待重试。".into()));}
}
impl Schedule {
    fn update_notices(&mut self,state:&Path,domain:&str,retired:mesh::Retirements) {
        if self.notice_domain!=domain {
            self.notice_domain=domain.to_owned();
            // Only an acknowledgement of this exact domain and enrollment
            // suppresses delivery. Lost or damaged acknowledgements can retry.
            self.notified=json_file(&state.join("mesh/retirement-acks.json")).ok()
                .filter(|saved|saved["domain"]==domain)
                .and_then(|saved|serde_json::from_value(saved["notified"].clone()).ok())
                .unwrap_or_default();
        }
        self.notified.retain(|id,key|retired.get(id)==Some(key));
        self.due.retain(|id,_|retired.contains_key(id) && self.retired.get(id)==retired.get(id));
        self.retired=retired;
    }

    fn acknowledge_notice(&mut self,state:&Path,id:&str,key:(String,String))->Result<()> {
        let mut notified=self.notified.clone();
        notified.insert(id.to_owned(),key);
        let data=json!({"domain":self.notice_domain,"notified":notified});
        mesh::durable_replace(&state.join("mesh/retirement-acks.json"),&serde_json::to_vec(&data)?)?;
        self.notified=notified;
        Ok(())
    }

    fn candidate(&self, tasks:&BTreeSet<String>, now:Instant)->Option<String> {
        // Departure jobs are keyed by exit/<incarnation>/<endpoint>. Recipients
        // of the same departure update a shared file, so keep all notices in
        // one slot and never dial a busy recipient under a second job key.
        let notice=|id:&str|id.starts_with("exit/") || self.retired.contains_key(id);
        let sending_notice=self.busy.iter().any(|id|notice(id));
        tasks.iter().filter(|id| {
            !(sending_notice && notice(id)) &&
                !self.busy.iter().any(|other|other.rsplit('/').next()==id.rsplit('/').next())
        }).filter(|id| {
            self.due.get(*id).is_none_or(|(t,_)|*t<=now) ||
                (self.signature.binary_search_by(|row|row.0.cmp(*id)).is_ok()
                    && self.due.get(*id).is_some_and(|(_,attempts)|*attempts==0)
                    && self.project_ready(id,now))
        }).min_by_key(|id| {
            let membership=self.due.get(*id).map(|(t,_)|*t);
            let projects=self.project_ready(id,now).then(||self.project_due.get(*id).map(|(t,_)|*t));
            (notice(id), projects.map_or(membership,|p|p.min(membership)))
        }).cloned()
    }
    fn project_ready(&self, endpoint:&str, now:Instant)->bool {
        !self.signature.binary_search_by(|row|row.0.as_str().cmp(endpoint)).is_ok_and(|i|self.signature[i].3.is_none())
            && self.project_busy.len()<2 && !self.project_busy.contains_key(endpoint)
            && self.project_due.get(endpoint).is_none_or(|(due,_)|*due<=now)
    }
    fn reserve_project(&mut self, endpoint:&str, now:Instant)->Option<ProjectTicket> {
        if !self.project_ready(endpoint,now) {return None;}
        self.project_sequence=self.project_sequence.wrapping_add(1);
        let token=self.project_sequence;
        self.project_busy.insert(endpoint.to_owned(),token);
        self.project_status.insert(endpoint.to_owned(),ProjectStatus {
            phase:"in_flight",error:None,revision:self.projects_revision});
        Some(ProjectTicket {endpoint:endpoint.to_owned(),token,revision:self.projects_revision,signature:self.signature.clone()})
    }
    fn finish_project(&mut self, ticket:&ProjectTicket, active:bool, phase:&'static str, error:Option<String>, now:Instant) {
        if self.project_busy.get(&ticket.endpoint)!=Some(&ticket.token) {return;}
        self.project_busy.remove(&ticket.endpoint);
        if !active {return;}
        let dirty=ticket.revision!=self.projects_revision || ticket.signature!=self.signature;
        let attempts=if phase=="error" {self.project_due.get(&ticket.endpoint).map_or(1,|(_,n)|n.saturating_add(1))} else {0};
        // A new edit must not disappear under an older successful callback.
        // Existing errors still retain their bounded retry backoff.
        let phase=if dirty && phase!="error" {"pending"} else {phase};
        let delay=if attempts!=0 {(4u64<<attempts.min(6)).min(240)} else if dirty {0} else {180};
        self.project_due.insert(ticket.endpoint.clone(),(now+Duration::from_secs(delay),attempts));
        self.project_status.insert(ticket.endpoint.clone(),ProjectStatus {phase,error,revision:ticket.revision});
        self.next=self.next.min(now);
    }
    fn project_changed(&mut self, now: Instant) {
        self.projects_revision = self.projects_revision.wrapping_add(1);
        // Bring healthy members forward, retaining the ordering of work that
        // was already due. An edit cannot cancel a failed member's backoff.
        for (endpoint, _, _, _) in &self.signature {
            if let Some((due, 0)) = self.project_due.get_mut(endpoint) {
                *due = (*due).min(now);
            }
            if let Some(status)=self.project_status.get_mut(endpoint) {
                if matches!(status.phase,"applied"|"not_confirmed") {status.phase="pending";}
            }
        }
        self.next = now;
    }
}
impl Runtime {
    pub(super) fn new() -> Self {
        Self { projection:Mutex::new(None),departures:Default::default(),legacy:Default::default(),legacy_error:Default::default(),migration_authorization:Default::default(),
            #[cfg(windows)]
            ssh_grants_seen: AtomicBool::new(false),
            inbound:Default::default(),unlabelled:Default::default(),verified:Default::default(),view:Mutex::new(json!({"domain":null,"members":[]})),
            schedule:Mutex::new(Schedule {projects_revision:0,project_sequence:0,project_busy:Default::default(),
                project_due:Default::default(),project_status:Default::default(),busy:Default::default(),sync_errors:Default::default(),
                notice_domain:String::new(),retired:Default::default(),notified:Default::default(),native:Default::default(),next:Instant::now(),due:BTreeMap::new(),
                migration_errors:BTreeMap::new(),signature:vec![],confirmed:BTreeSet::new(),reconcile:Instant::now()}) }
    }
}

impl Node {
    pub(crate) fn mesh_ssh_port(&self)->Option<u16> {
        let life=self.lifecycle.lock().unwrap();
        life.enabled.then_some(life.port)
    }
    pub(super) fn legacy_candidates(&self)->Vec<String> {
        let frozen=self.fabric.legacy.lock().unwrap();
        self.peers.legacy_ids().into_iter().filter(|id|frozen.contains(id)).collect()
    }
    fn legacy_allowed_peer(&self,endpoint:&str)->bool {
        self.legacy_candidates().iter().any(|id|id==endpoint) || self.fabric.inbound.lock().unwrap().contains(endpoint)
    }
    pub(crate) fn mesh_legacy_allowed(&self)->bool {
        if self.fabric.legacy_error.lock().unwrap().is_some() { return false; }
        {
            let view = self.fabric.view.lock().unwrap();
            if view["left"] == true || view["unavailable"] == true || view["conflicted"] == true { return false; }
        }
        !self.legacy_candidates().is_empty() || !self.fabric.inbound.lock().unwrap().is_empty()
    }
    fn mesh_ingress(&self)->Result<()> {
        ensure!(!self.trial.load(Ordering::Acquire) && !self.stopping.load(Ordering::Acquire),
            "节点正在切换。");
        let (port, already_enabled)={
            let mut life=self.lifecycle.lock().unwrap();
            ensure!(!life.busy && !self.transition(&mut life,false)?, "本机接入正在切换。");
            life.busy=true;
            (life.port,life.enabled)
        };
        let mut r=self.receiver.lock().unwrap();
        let result=(||->Result<()> {
            // Enrolling is an explicit request for remote access. Preserve later
            // business pauses on already-enrolled nodes.
            let enable_ssh = !already_enabled && mesh::domain(&self.state)?.is_none();
            r.start_gateway(&self.transport,port,self.gateway.port())?;
            self.mesh_mode.store(true,Ordering::Release);
            if enable_ssh { r.set_ssh_enabled(&self.state,true)?; }
            Ok(())
        })();
        let (running,id)=r.status(&self.state);
        let enabled=r.enabled;
        drop(r);
        let mut life=self.lifecycle.lock().unwrap();
        life.busy=false;
        life.running=running;
        life.enabled=enabled;
        life.endpoint=id;
        result
    }
    pub(crate) fn mesh_profile(&self)->Result<mesh::Profile> {
        let (endpoint,port)={
            let life=self.lifecycle.lock().unwrap();
            (life.endpoint.clone(),life.port)
        };
        let device=self.device();
        let name=device["name"].as_str().filter(|s|!s.is_empty()).unwrap_or(&self.hostname);
        // Before issuing a new application, persist notice of an earlier exit.
        // The new domain can replace the old ledger as soon as this returns.
        let prior = mesh::current_profile(&self.state)?;
        let profile = mesh::profile(&self.state,&endpoint,&self.owner,name,port,self.port)?;
        if prior.as_ref().is_some_and(|old|old.incarnation != profile.incarnation) {
            self.queue_previous_exits()?;
        } else if mesh::domain(&self.state)?.is_some() && !mesh::active(&self.state)?.iter().any(|p|p.same_enrollment(&profile)) {
            // Retry a prior failed queue write, including after process restart.
            self.queue_previous_exits()?;
        }
        Ok(profile)
    }
    pub(super) fn mesh_panel(&self)->Value {
        let mut view=self.fabric.view.lock().unwrap().clone();
        let peers=self.peers.panel();
        let device=self.device();
        for row in view["members"].as_array_mut().into_iter().flatten() {
            let display=if row["local"]==true {device["name"].as_str()} else {
                peers.iter().find(|p|p["endpoint"]==row["endpoint"])
                    .and_then(|p|p["last_node"]["name"].as_str())
            };
            if let Some(name)=display.filter(|s|!s.is_empty()) {row["name"]=name.into();}
        }
        let candidates = self.legacy_candidates();
        view["migration_pending"]=json!(candidates);
        let plan=self.fabric.schedule.lock().unwrap();
        view["migration_errors"]=json!(plan.migration_errors.iter()
            .filter(|(id, _)| candidates.contains(id)).collect::<BTreeMap<_,_>>());
        let local=self.membership_identity();
        let mut pending:BTreeSet<_>=plan.signature.iter().filter(|_|view["domain"].is_string()).map(|(id,_,_,_)|id.clone())
            .filter(|id| id!=&local && !plan.confirmed.contains(id)).collect();
        let now=Instant::now();
        pending.extend(plan.retired.iter().filter(|(id,key)|plan.notified.get(*id)!=Some(*key)).map(|(id,_)|id.clone()));
        view["sync_errors"]=json!(plan.sync_errors);
        view["project_sync"]=json!(plan.signature.iter().filter(|(id,_,_,ssh)|ssh.is_some() && id!=&local && view["domain"].is_string())
            .map(|(id,_,_,_)| {
                let status=plan.project_status.get(id);
                (id,json!({"phase":status.map_or(if plan.project_busy.contains_key(id) {"in_flight"} else {"pending"},|s|s.phase),"error":status.and_then(|s|s.error.as_ref()),
                    "retry_seconds":plan.project_due.get(id).map_or(0,|(due,_)|due.saturating_duration_since(now).as_secs()),
                    "revision":status.map_or(plan.projects_revision,|s|s.revision),
                    "dirty":status.is_none_or(|s|s.revision!=plan.projects_revision)}))
            }).collect::<BTreeMap<_,_>>());
        drop(plan);
        let queue=self.departures();
        pending.extend(queue.pending.into_values().map(|(_,id)|id));
        let migration = self.fabric.migration_authorization.lock().unwrap().clone();
        if migration.as_deref().is_some_and(mesh_keys::needs_shared_admin) {
            view["requires_shared_admin"] = true.into();
        }
        let errors = [
            view["error"].as_str().map(str::to_owned),
            self.fabric.legacy_error.lock().unwrap().clone(),
            migration,
            queue.error,
        ];
        let errors: Vec<_> = errors.into_iter().flatten().collect();
        if !errors.is_empty() { view["error"]=errors.join("；").into(); }
        view["pending_sync"]=json!(pending);
        view["projects_revision"]=json!(self.fabric.schedule.lock().unwrap().projects_revision);
        view
    }
    fn load_legacy_state(&self)->Result<()> {
        let migration_path=self.state.join("mesh-legacy-candidates.json");
        let frozen: BTreeSet<String>=if migration_path.try_exists()? {
            serde_json::from_value(json_file(&migration_path)?)?
        } else {
            let ids:BTreeSet<String>=self.peers.legacy_ids().into_iter().collect();
            write_json(&migration_path,&json!(ids))?;
            ids
        };
        *self.fabric.legacy.lock().unwrap()=frozen;
        let key_path=self.state.join("mesh/legacy-keys.json");
        let keys=if key_path.try_exists()? {
            mesh_keys::load_legacy(&key_path)?
        } else {
            match mesh_keys::legacy_grants(&self.state) {
                Ok(keys)=>{
                    crate::node::private_directory(key_path.parent().unwrap())?;
                    write_json(&key_path,&json!(keys))?;
                    keys
                }
                // Reading an OS authorization file is optional for a local-only node.
                // Outgoing verified legacy edges can still migrate.
                Err(error)=>{eprintln!("无法读取旧 SSH 授权：{error}"); BTreeMap::new()}
            }
        };
        *self.fabric.inbound.lock().unwrap()=keys.into_keys().collect();
        let snapshot = self.state.join("mesh/legacy-unlabelled.json");
        let unlabelled = if snapshot.try_exists()? {
            serde_json::from_value(json_file(&snapshot)?)?
        } else if !mesh::has_history(&self.state)? {
            match mesh_keys::unlabelled_grants(&self.state) {
                Ok(keys) => {
                    crate::node::private_directory(snapshot.parent().unwrap())?;
                    write_json(&snapshot, &json!(keys))?;
                    keys
                }
                Err(e) => { eprintln!("无法读取旧 SSH 公钥：{e}"); BTreeSet::new() }
            }
        } else { BTreeSet::new() };
        *self.fabric.unlabelled.lock().unwrap() = unlabelled;
        Ok(())
    }

    fn refresh_legacy_state(&self) {
        let mut projection = self.fabric.projection.lock().unwrap();
        *projection = None;
        *self.fabric.legacy_error.lock().unwrap() = self.load_legacy_state().err()
            .map(|e|format!("旧连接迁移记录无法读取：{e}"));
    }

    pub(super) fn restore_mesh(&self)->Result<()> {
        self.refresh_legacy_state();
        #[cfg(windows)]
        if mesh_keys::windows_grants::current_binding(&self.state).unwrap_or(false) {
            self.fabric.ssh_grants_seen.store(true, Ordering::Release);
        }
        if mesh::has_history(&self.state)? {
            // Ledger corruption blocks the managed path. Local projection failures
            // (e.g. Windows account ACL) stay visible and are retried by the node.
            let _=self.apply_mesh();
            match mesh::update_control_port(&self.state,self.port) {
                Ok(true) => { let _ = self.apply_mesh(); }
                Err(e) => eprintln!("无法更新成员控制端口：{e}"),
                Ok(false) => {}
            }
        }
        Ok(())
    }
    pub(crate) fn apply_mesh(&self)->Result<()> {
        self.apply_mesh_inner(false)
    }
    pub(crate) fn apply_mesh_cached(&self)->Result<()> {
        self.apply_mesh_inner(true)
    }
    fn apply_mesh_inner(&self, reuse: bool)->Result<()> {
        let mut applied=self.fabric.projection.lock().unwrap();
        let (domain, active, history, conflicts, revision, mut retired) = match mesh::roster_revision(&self.state) {
            Ok(Some(roster)) => roster,
            Ok(None) => {
                *applied = None;
                self.fabric.view.lock().unwrap()["revocations_applied"] = false.into();
                return Ok(());
            }
            Err(e) => {
                *applied = None;
                self.fabric.view.lock().unwrap()["revocations_applied"] = false.into();
                // A damaged ledger cannot authorize live streams. Leave private
                // identities and migration data intact so a restored ledger can recover.
                self.gateway.disconnect_ssh();
                self.gateway.prune(&[]);
                let cleanup = mesh_keys::apply(&self.state, "", &[], &BTreeMap::new());
                for p in self.peers.panel() {
                    if let Some(id) = p["endpoint"].as_str() { self.storage.forget(id); }
                }
                self.peers.suspend_members();
                let detail = match cleanup {
                    Err(cleanup) => format!("名册无法读取：{e}；本机 SSH 撤权：{cleanup}"),
                    Ok(_) => format!("名册无法读取：{e}"),
                };
                *self.fabric.view.lock().unwrap() = json!({"domain":null,"members":[],"error":detail,"unavailable":true});
                bail!("{detail}");
            }
        };
        let mut errors = Vec::new();
        let self_key = match mesh::local_member(&self.state) {
            Ok(key) => key,
            Err(e) => { errors.push(e.to_string()); String::new() }
        };
        let own_profile = mesh::current_profile(&self.state);
        let own_instance = own_profile.as_ref().ok().and_then(Option::as_ref);
        let is_ours = |p: &mesh::Profile| own_instance.is_some_and(|own| own.member == p.member && own.incarnation == p.incarnation);
        let key_available = own_instance.is_some_and(|own| own.member == self_key);
        if !key_available && errors.is_empty() {
            errors.push("本机入域资料与签名身份不一致。".to_owned());
        }
        let conflicted = conflicts.iter().any(is_ours);
        let enrolled = key_available && active.iter().any(is_ours);
        let projection_key = own_instance.map(|p| (revision, p.member.clone(), p.incarnation.clone()));
        // Only successful projections of this exact roster and local identity
        // may be reused on routine handshakes. Explicit reconciliation, changes,
        // failures and retirements still run the full application.
        if reuse && enrolled && applied.as_ref().is_some_and(|(key, stamp)|
            projection_key.as_ref() == Some(key) && stamp.current())
            && self.fabric.schedule.lock().unwrap().reconcile > Instant::now()
            && self.mesh_revocations_applied() {
            return Ok(());
        }
        *applied = None;
        self.fabric.view.lock().unwrap()["revocations_applied"] = false.into();
        let wanted: Vec<_> = active.iter().filter(|p| enrolled && p.member != self_key).cloned().collect();
        let known: HashSet<_> = history.iter().map(|p| p.endpoint.clone()).collect();
        self.fabric.inbound.lock().unwrap().retain(|id| enrolled && !known.contains(id));
        if !enrolled { self.gateway.disconnect_ssh(); }
        self.gateway.prune(&wanted.iter().map(|p|(p.endpoint.clone(),p.member.clone(),p.incarnation.clone())).collect::<Vec<_>>());
        let left = key_available && !enrolled && !conflicted && own_instance.is_some_and(|own|
            history.iter().any(|p| p.incarnation==own.incarnation && p.member==own.member));

        if left {
            // Delivery and local revocation are independent. Always continue
            // cleaning grants even if the outbox is temporarily unwritable.
            if let Err(e) = (|| -> Result<()> {
                if let Some(local) = own_instance { self.queue_leave(local, &domain, &active)?; }
                Ok(())
            })() { errors.push(format!("退出通知：{e}")); }
        }

        let mut revocations_applied = true;
        let legacy_path = self.state.join("mesh/legacy-keys.json");
        let legacy_stamp = mesh_keys::grant_file_stamp(&legacy_path);
        let migrated = match mesh_keys::load_legacy(&legacy_path) {
            Ok(mut keys) => { keys.retain(|id, _| known.contains(id) || left); keys }
            Err(e) => { revocations_applied = false; errors.push(format!("旧 SSH 授权：{e}")); BTreeMap::new() }
        };
        let mut grant_stamp = None;
        let blocked = match mesh_keys::apply(&self.state, &domain, &wanted, &migrated) {
            Ok((blocked, stamp)) => {
                grant_stamp = stamp;
                if !blocked.is_empty() {
                    errors.push(format!("以下成员的 SSH 公钥已由其他配置管理：{}",
                        blocked.iter().map(String::as_str).collect::<Vec<_>>().join("、")));
                }
                blocked
            }
            Err(e) => {
                revocations_applied = false;
                errors.push(format!("本机 SSH 授权：{e}"));
                wanted.iter().filter(|p|p.ssh_access.is_some()).map(|p| p.endpoint.clone()).collect()
            }
        };
        for p in history.iter().filter(|p| p.member == self_key &&
            !active.iter().chain(&conflicts).any(|a| a.member == p.member && a.incarnation == p.incarnation)) {
            if let Err(e) = mesh::identity_path(&self.state, &p.incarnation).and_then(|key| match fs::remove_file(key) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => Ok(other?),
            }) { errors.push(format!("旧登录密钥：{e}")); }
        }

        let mut legacy = self.fabric.legacy.lock().unwrap().clone();
        if self.fabric.legacy_error.lock().unwrap().is_some() {
            // Preserve disk records while migration metadata is unreadable.
            // The frozen registry still controls which legacy connections can run.
            legacy.extend(self.peers.legacy_ids());
        }
        for peer in self.peers.panel() {
            let id = peer["endpoint"].as_str().unwrap_or("");
            let keep = wanted.iter().find(|p| p.endpoint == id);
            if keep.is_some_and(|p| peer["mesh_incarnation"] != p.incarnation.as_str()
                    || peer["control_port"] != json!(p.ssh_access.as_ref().map(|ssh|ssh.control_port)))
                || (keep.is_none() && (!enrolled || known.contains(id) || !legacy.contains(id))) {
                self.storage.forget(id);
            }
        }
        if !enrolled && !left {
            self.peers.suspend_members();
        } else if let Err(e) = self.peers.project_members(&wanted, &known, &legacy, left) {
            revocations_applied = false;
            errors.push(format!("本机设备连接：{e}"));
        }
        let error = (!errors.is_empty()).then(|| errors.join("；"));
        let rows: Vec<_> = active.iter().filter(|_|enrolled).map(|p|json!({
            "endpoint":p.endpoint, "incarnation":p.incarnation, "name":p.name,"member":p.member,
            "ssh_user":p.ssh_access.as_ref().map(|ssh|&ssh.user),"native":p.native_access.is_some(),"status":"active","local":p.member==self_key,"applied":!blocked.contains(&p.endpoint)
        })).collect();
        let mut signature: Vec<_> = active.iter().map(|p|(p.endpoint.clone(),p.member.clone(),p.incarnation.clone(),p.ssh_access.as_ref().map(|ssh|ssh.control_port))).collect();
        signature.sort();
        let native=active.iter().filter(|p|p.native_access.is_some()).map(|p|p.endpoint.clone()).collect();
        if !enrolled {retired.clear();}
        for p in active.iter().chain(&conflicts) {retired.remove(&p.endpoint);}
        let mut schedule = self.fabric.schedule.lock().unwrap();
        if schedule.notice_domain!=domain || schedule.signature != signature || schedule.native!=native || schedule.retired!=retired {
            schedule.native=native;
            schedule.update_notices(&self.state,&domain,retired);
            schedule.signature = signature;
            schedule.confirmed.clear();
            schedule.project_due.clear();
            schedule.project_status.clear();
            schedule.next = Instant::now();
        }
        schedule.reconcile = Instant::now() + Duration::from_secs(if error.is_some() {10} else {60});
        drop(schedule);
        let conflict_rows: Vec<_> = conflicts.iter().filter(|_|enrolled || conflicted).map(|p|json!({
            "endpoint":p.endpoint,"incarnation":p.incarnation,"name":p.name,"member":p.member,
            "ssh_user":p.ssh_access.as_ref().map(|ssh|&ssh.user),"native":p.native_access.is_some(),"local":is_ours(p)
        })).collect();
        *self.fabric.view.lock().unwrap() = json!({"domain":(enrolled || conflicted).then_some(domain),"left":left,
            "revocations_applied":revocations_applied,"unavailable":!key_available,"conflicted":conflicted,"conflicts":conflict_rows,"members":rows,
            "error":error,"requires_shared_admin":error.as_deref().is_some_and(mesh_keys::needs_shared_admin)});
        if let Some(e) = error { bail!("{e}"); }
        if enrolled && revocations_applied && legacy_stamp.is_some()
            && legacy_stamp == mesh_keys::grant_file_stamp(&legacy_path) {
            *applied = projection_key.zip(grant_stamp);
        }
        Ok(())
    }

    pub(crate) fn mesh_revocations_applied(&self) -> bool {
        self.fabric.view.lock().unwrap()["revocations_applied"] == true
    }

    pub(crate) fn mesh_access_applied(&self, endpoint: &str, member: &str, incarnation: &str) -> bool {
        self.fabric.view.lock().unwrap()["members"].as_array().is_some_and(|rows| rows.iter().any(|p|
            p["endpoint"] == endpoint && p["member"] == member && p["incarnation"] == incarnation && p["local"] == false && p["applied"] == true))
    }

    fn membership_identity(&self)->String {
        let endpoint=self.lifecycle.lock().unwrap().endpoint.clone();
        if !endpoint.is_empty(){return endpoint;}
        self.device()["endpoint"].as_str().unwrap_or("").to_owned()
    }
    pub(super) fn mesh_operation(&self,op:&str,v:&Value)->Result<Value> {
        ensure!(!self.trial.load(Ordering::Acquire) && !self.stopping.load(Ordering::Acquire),"节点正在切换。");
        match op {
            "mesh-native-enable" => return self.enable_native(),
            "mesh-create" => {
                self.mesh_ingress()?;
                mesh::create(&self.state,&self.mesh_profile()?)?;
            }
            "mesh-join-request" => {
                self.mesh_ingress()?;
                return self.gateway.request_code(self);
            }
            "mesh-accept" => return self.gateway.admit(self, str_field(v,"code")?),
            "mesh-migrate-status" | "mesh-migrate-offer" => return self.legacy_mesh_operation(op,v),
            "mesh-leave"=>{
                let profile=mesh::current_profile(&self.state)?.context("尚未加入织域。")?;
                mesh::retire_with_member(&self.state,&profile.endpoint,&profile.incarnation,Some(&profile.member))?;
            }
            "mesh-retire"=>{
                let target=str_field(v,"endpoint")?;
                let incarnation = str_field(v,"incarnation")?;
                let member = v["member"].as_str();
                ensure!(!mesh::current_profile(&self.state)?.is_some_and(|p|p.endpoint == target &&
                    p.incarnation == incarnation && member.is_none_or(|m| m == p.member)), "请使用退出织域。");
                mesh::retire_with_member(&self.state,target,incarnation,member)?;
            }
            "mesh-enable-shared-admin"=>{
                #[cfg(not(windows))]
                bail!("仅 Windows 管理员账户使用此设置。");
                #[cfg(windows)]
                {
                    ensure!(mesh_keys::windows_grants::request_install(&self.state)?,
                        "本次没有批准维护共享 SSH 公钥。");
                    self.refresh_after_ssh_grants();
                }
            }
            _=>bail!("未知织域操作。"),
        }
        let applied=self.apply_mesh();
        Ok(json!({"accepted":true,"authorization_error":applied.err().map(|e|e.to_string())}))
    }
    #[cfg(windows)]
    fn refresh_after_ssh_grants(&self) {
        self.refresh_legacy_state();
        *self.fabric.migration_authorization.lock().unwrap() = None;
        let now = Instant::now();
        let mut schedule = self.fabric.schedule.lock().unwrap();
        schedule.due.clear();
        schedule.reconcile = now;
        schedule.next = now;
        self.fabric.ssh_grants_seen.store(true, Ordering::Release);
    }

    pub(in crate::node) fn schedule_project_sync(&self) {
        self.fabric.schedule.lock().unwrap().project_changed(Instant::now());
    }

    pub(in crate::node) fn reserve_project_transfer(&self, local:&mesh::Profile, target:&mesh::Profile)->Option<ProjectTransfer> {
        let mut plan=self.fabric.schedule.lock().unwrap();
        if ![local,target].iter().all(|profile|plan.signature.iter().any(|(id,member,incarnation,_)|
            *id==profile.endpoint && *member==profile.member && *incarnation==profile.incarnation)) {return None;}
        let ticket=plan.reserve_project(&target.endpoint,Instant::now())?;
        Some(ProjectTransfer {node:self.this.clone(),ticket,local:local.clone(),target:target.clone(),finished:false})
    }

    pub(super) fn tick_mesh(&self)->Result<()> {
        #[cfg(windows)]
        if !self.fabric.ssh_grants_seen.load(Ordering::Acquire)
            && mesh_keys::windows_grants::current_binding(&self.state).unwrap_or(false) {
            self.refresh_after_ssh_grants();
        }
        let now=Instant::now();
        if self.fabric.schedule.lock().unwrap().reconcile<=now {
            self.fabric.schedule.lock().unwrap().reconcile=now+Duration::from_secs(60);
            let retry_legacy = self.fabric.legacy_error.lock().unwrap().is_some();
            if retry_legacy { self.refresh_legacy_state(); }
            if mesh::has_history(&self.state)? {let _=self.apply_mesh();}
        }
        let mut plan=self.fabric.schedule.lock().unwrap();
        if plan.busy.len()>=4 || plan.next>now {return Ok(());}
        plan.next=now+Duration::from_secs(2);
        let mut tasks:BTreeSet<String>=self.legacy_candidates().into_iter().collect();
        plan.migration_errors.retain(|id, _| tasks.contains(id));
        if self.fabric.view.lock().unwrap()["domain"].is_string() {
            let local=self.membership_identity();
            tasks.extend(plan.signature.iter().filter(|(id,_,_,_)|id!=&local).map(|(id,_,_,_)|id.clone()));
            tasks.extend(plan.retired.iter().filter(|(id,key)|plan.notified.get(*id)!=Some(*key)).map(|(id,_)|id.clone()));
        }
        let outbox=self.departures().pending;
        {
            let view=self.fabric.view.lock().unwrap();
            if view["left"]==true || view["unavailable"]==true {tasks.clear();}
        }
        tasks.extend(outbox.keys().cloned());
        plan.due.retain(|id,_|tasks.contains(id));
        plan.sync_errors.retain(|id,_|tasks.contains(id));
        while plan.busy.len()<4 {
            let Some(id)=plan.candidate(&tasks,now) else {break};
            let before=plan.signature.clone();
            let native=plan.native.clone();
            let domain=plan.notice_domain.clone();
            let retired=plan.retired.get(&id).cloned();
            let node=self.this.upgrade().context("节点已关闭。")?;
            let departure=outbox.get(&id).cloned();
            plan.busy.insert(id.clone());
            thread::spawn(move || {
            let migrating=departure.is_none() && node.legacy_candidates().contains(&id);
            let was_sync=departure.is_none() && !migrating;
            let result=if let Some((path,recipient))=departure.as_ref() {
                node.deliver_departure(path,recipient)
            } else if !was_sync {
                node.migrate_peer(&id)
            } else {node.gateway.sync(&node,&id)};
            if was_sync && result.is_ok() {node.peers.refresh_member(&id);}
            let now=Instant::now();
            let mut plan=node.fabric.schedule.lock().unwrap();
            plan.busy.remove(&id);
            if domain!=plan.notice_domain || retired.as_ref()!=plan.retired.get(&id)
                || (retired.is_none() && (before!=plan.signature || native!=plan.native)) {return;}
            if migrating {
                if let Err(error) = &result {
                    plan.migration_errors.insert(id.clone(), format!("{error:#}"));
                } else {
                    plan.migration_errors.remove(&id);
                }
            }
            let result=result.and_then(|()| {
                if !was_sync {return Ok(());}
                if let Some(key)=retired {
                    plan.acknowledge_notice(&node.state,&id,key).context("无法保存退役通知回执")?;
                } else {
                    plan.confirmed.insert(id.clone());
                }
                Ok(())
            });
            match &result {
                Ok(()) => {plan.sync_errors.remove(&id);}
                Err(e) if was_sync => {plan.sync_errors.insert(id.clone(),format!("{e:#}"));}
                Err(_) => {}
            }
            let attempts=if result.is_ok(){0}else{plan.due.get(&id).map_or(1,|(_,n)|n.saturating_add(1))};
            let delay=if attempts!=0 {(4u64<<attempts.min(6)).min(240)} else {180};
            plan.due.insert(id,(now+Duration::from_secs(delay),attempts));
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod project_schedule_tests {
    use super::*;
    #[test]
    fn project_edits_do_not_restart_failed_members_or_retirement_delivery() {
        let runtime = Runtime::new();
        let mut schedule = runtime.schedule.lock().unwrap();
        let now = Instant::now();
        let retry = now + Duration::from_secs(120);
        for member in ["ready", "offline", "overdue"] {
            schedule.signature.push((member.into(), String::new(), String::new(), Some(1)));
        }
        let earlier = now - Duration::from_secs(1);
        for (member, due, attempts) in [("ready",retry,0),("offline",retry,2),("old",retry,1),("overdue",earlier,0)] {
            schedule.due.insert(member.into(), (due, attempts));
            schedule.project_due.insert(member.into(), (due, attempts));
        }
        schedule.project_changed(now);
        assert_eq!(schedule.due["ready"], (retry, 0));
        assert_eq!(schedule.due["offline"], (retry, 2));
        assert_eq!(schedule.due["old"], (retry, 1));
        assert_eq!(schedule.due["overdue"], (earlier, 0));
        assert_eq!(schedule.project_due["ready"], (now, 0));
        assert_eq!(schedule.project_due["offline"], (retry, 2));
        assert_eq!(schedule.project_due["old"], (retry, 1));
        assert_eq!(schedule.project_due["overdue"], (earlier, 0));
    }

    #[test]
    fn retirement_ack_survives_restart_but_not_a_new_enrollment_or_domain() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let state=temp.path();
        fs::create_dir(state.join("mesh"))?;
        let old=("member".to_owned(),"old".to_owned());
        let mut retired=BTreeMap::from([("peer".to_owned(),old.clone())]);
        let runtime=Runtime::new();
        let mut plan=runtime.schedule.lock().unwrap();
        plan.update_notices(state,"first",retired.clone());
        assert!(plan.acknowledge_notice(&state.join("missing"),"peer",old.clone()).is_err());
        assert!(plan.notified.is_empty());
        plan.acknowledge_notice(state,"peer",old.clone())?;
        drop(plan);
        let next=Runtime::new();
        let mut plan=next.schedule.lock().unwrap();
        plan.update_notices(state,"first",retired.clone());
        assert_eq!(plan.notified.get("peer"),Some(&old));
        retired.insert("peer".to_owned(),("member".to_owned(),"new".to_owned()));
        plan.update_notices(state,"first",retired.clone());
        assert!(plan.notified.is_empty());
        retired.insert("peer".to_owned(),old);
        plan.update_notices(state,"second",retired);
        assert!(plan.notified.is_empty());
        Ok(())
    }

    #[test]
    fn departures_share_a_single_slot_without_delaying_live_members() {
        let runtime=Runtime::new();
        let mut p=runtime.schedule.lock().unwrap();
        let now=Instant::now();
        let mut tasks:BTreeSet<_>=["exit/old/a","exit/old/b","z"].into_iter().map(str::to_owned).collect();
        assert_eq!(p.candidate(&tasks,now).as_deref(),Some("z"));
        p.busy.insert("z".to_owned());
        assert_eq!(p.candidate(&tasks,now).as_deref(),Some("exit/old/a"));
        p.busy.insert("exit/old/a".to_owned());
        tasks.insert("a".to_owned());
        assert!(p.candidate(&tasks,now).is_none());
        tasks.insert("c".to_owned());
        assert_eq!(p.candidate(&tasks,now).as_deref(),Some("c"));
    }

    #[test]
    fn busy_member_and_native_only_project_do_not_take_the_next_slot() {
        let runtime=Runtime::new();
        let mut p=runtime.schedule.lock().unwrap();
        p.signature.push(("phone".into(),"member".into(),"instance".into(),None));
        let now=Instant::now();
        assert!(p.reserve_project("phone",now).is_none());
        p.busy.insert("a".to_owned());
        let tasks=BTreeSet::from(["phone".to_owned(),"a".to_owned()]);
        assert_eq!(p.candidate(&tasks,now).as_deref(),Some("phone"));
        p.due.insert("phone".into(),(now+Duration::from_secs(180),0));
        assert_eq!(p.candidate(&tasks,now),None);
    }

    #[test]
    fn full_project_slots_do_not_block_membership_or_retry_failed_members_early() {
        let runtime=Runtime::new();
        let mut plan=runtime.schedule.lock().unwrap();
        let now=Instant::now();
        let tasks:BTreeSet<String>=["a","b","c","offline"].into_iter().map(str::to_owned).collect();
        plan.signature=tasks.iter().map(|id|(id.clone(),id.clone(),"first".into(),Some(1))).collect();
        let a=plan.reserve_project("a",now).unwrap();
        let b=plan.reserve_project("b",now).unwrap();
        assert!(plan.reserve_project("a",now).is_none());
        assert!(plan.reserve_project("c",now).is_none());
        for id in ["a","b","offline"] {plan.due.insert(id.into(),(now+Duration::from_secs(120),0));}
        plan.due.get_mut("offline").unwrap().1=2;
        assert_eq!(plan.candidate(&tasks,now).as_deref(),Some("c"));
        plan.due.insert("c".into(),(now+Duration::from_secs(120),0));
        assert!(plan.candidate(&tasks,now).is_none());
        plan.finish_project(&a,true,"applied",None,now);
        assert_eq!(plan.candidate(&tasks,now).as_deref(),Some("c"));
        plan.finish_project(&b,true,"error",Some("return interrupted".into()),now);
        assert_eq!(plan.due["b"].0,now+Duration::from_secs(120));
        assert_eq!(plan.project_due["b"],(now+Duration::from_secs(8),1));
    }

    #[test]
    fn old_peer_and_stale_completion_never_mark_new_projects_applied() {
        let runtime=Runtime::new();
        let mut plan=runtime.schedule.lock().unwrap();
        let now=Instant::now();
        let first=plan.reserve_project("peer",now).unwrap();
        plan.confirmed.insert("peer".into());
        plan.finish_project(&first,true,"not_confirmed",None,now);
        assert!(plan.confirmed.contains("peer"));
        assert_eq!(plan.project_status["peer"].phase,"not_confirmed");
        let second=plan.reserve_project("peer",now+Duration::from_secs(181)).unwrap();
        plan.finish_project(&first,true,"applied",None,now);
        assert_eq!(plan.project_busy["peer"],second.token);
        plan.project_changed(now);
        plan.finish_project(&second,true,"applied",None,now);
        assert_eq!(plan.project_status["peer"].phase,"pending");
        assert_eq!(plan.project_due["peer"],(now,0));
        let third=plan.reserve_project("peer",now).unwrap();
        plan.project_status.clear();
        plan.finish_project(&third,false,"applied",None,now);
        assert!(!plan.project_busy.contains_key("peer"));
        assert!(!plan.project_status.contains_key("peer"));
    }
}
