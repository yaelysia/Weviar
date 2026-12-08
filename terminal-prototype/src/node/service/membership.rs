//! The panel edits domain membership. SSH, storage and the terminal consume the
//! resulting local grants through their existing connection-generation checks.
use super::*;
mod departures;
use crate::node::{json_file, mesh_keys, write_json};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Runtime {
    projection: Mutex<()>,
    view: Mutex<Value>,
    schedule: Mutex<Schedule>,
}
struct Schedule {
    busy: bool,
    next: Instant,
    due: BTreeMap<String,(Instant,u32)>,
    signature: Vec<(String,String)>,
    confirmed: BTreeSet<String>,
    reconcile: Instant,
}
impl Runtime {
    pub(super) fn new() -> Self {
        Self { projection:Mutex::new(()),view:Mutex::new(json!({"domain":null,"members":[]})),
            schedule:Mutex::new(Schedule {busy:false,next:Instant::now(),due:BTreeMap::new(),
                signature:vec![],confirmed:BTreeSet::new(),reconcile:Instant::now()}) }
    }
}

impl Node {
    pub(crate) fn mesh_ssh_port(&self)->Option<u16> {
        let life=self.lifecycle.lock().unwrap();
        life.enabled.then_some(life.port)
    }
    pub(crate) fn mesh_legacy_allowed(&self)->bool {
        !self.peers.legacy_ids().is_empty()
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
            if !already_enabled && mesh::domain(&self.state)?.is_none() {
                r.set_ssh_enabled(&self.state,true)?;
            }
            r.start_gateway(&self.transport,port,self.gateway.port())?;
            self.mesh_mode.store(true,Ordering::Release);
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
        mesh::profile(&self.state,&endpoint,&self.owner,name,port)
    }
    pub(super) fn mesh_panel(&self)->Value {
        let mut view=self.fabric.view.lock().unwrap().clone();
        view["migration_pending"]=json!(self.peers.legacy_ids());
        let plan=self.fabric.schedule.lock().unwrap();
        let local=self.membership_identity();
        let mut pending:BTreeSet<_>=plan.signature.iter().map(|(id,_)|id.clone())
            .filter(|id| id!=&local && !plan.confirmed.contains(id)).collect();
        drop(plan);
        if let Ok(departures)=self.departures() { pending.extend(departures.into_values().map(|(_,id)|id)); }
        view["pending_sync"]=json!(pending);
        view
    }
    pub(super) fn restore_mesh(&self)->Result<()> {
        if mesh::domain(&self.state)?.is_some() {
            // Ledger corruption blocks the managed path. Local projection failures
            // (e.g. Windows account ACL) stay visible and are retried by the node.
            let _=self.apply_mesh();
        }
        Ok(())
    }
    pub(crate) fn apply_mesh(&self)->Result<()> {
        let _apply=self.fabric.projection.lock().unwrap();
        let Some(domain)=mesh::domain(&self.state)? else {return Ok(())};
        let self_key=mesh::local_member(&self.state)?;
        let active=mesh::active(&self.state)?;
        let history=mesh::history(&self.state)?;
        let enrolled=active.iter().any(|p|p.member==self_key);
        if !enrolled {
            // Also completes a self-exit interrupted between ledger commit and queue write.
            if let Some(local)=mesh::current_profile(&self.state)? {
                if history.iter().any(|p|p==&local) {
                    self.queue_leave(&local,&domain,&active)?;
                }
            }
        }
        let wanted:Vec<_>=active.iter().filter(|p|enrolled && p.member!=self_key).cloned().collect();
        let known:HashSet<_>=history.iter().map(|p|p.endpoint.clone()).collect();
        let mut signature:Vec<_>=active.iter().map(|p|(p.endpoint.clone(),p.incarnation.clone())).collect();
        signature.sort();
        self.gateway.prune(&wanted.iter().map(|p|(p.endpoint.clone(),p.incarnation.clone())).collect::<Vec<_>>());
        let projection=(||->Result<()> {
            for id in self.peers.project_members(&wanted,&known,!enrolled)? {self.storage.forget(&id);}
            let path=self.state.join("mesh/legacy-keys.json");
            let legacy:BTreeMap<String,String>=if path.try_exists()? {
                serde_json::from_value(json_file(&path)?)?
            } else {BTreeMap::new()};
            let migrated=legacy.into_iter().filter(|(id,_)|known.contains(id)).collect();
            mesh_keys::apply(&self.state,&domain,&wanted,&migrated)
        })();
        let error=projection.as_ref().err().map(ToString::to_string);
        let rows:Vec<_>=active.iter().filter(|_|enrolled).map(|p|json!({
            "endpoint":p.endpoint, "incarnation":p.incarnation, "name":p.name,"member":p.member,
            "ssh_user":p.ssh_user,"status":"active","local":p.member==self_key,"applied":error.is_none()
        })).collect();
        let mut schedule=self.fabric.schedule.lock().unwrap();
        if schedule.signature!=signature { schedule.signature=signature; schedule.confirmed.clear(); schedule.due.clear(); schedule.next=Instant::now(); }
        schedule.reconcile=Instant::now()+Duration::from_secs(if error.is_some(){10}else{60});
        drop(schedule);
        *self.fabric.view.lock().unwrap()=json!({"domain":enrolled.then_some(domain),"left":!enrolled,"members":rows,
            "error":error,"requires_shared_admin":error.as_deref().is_some_and(|e|e.contains("需要确认使用本机 Windows"))});
        projection
    }
    fn legacy_key(&self,id:&str,key:&Value)->Result<()> {
        let Some(raw)=key.as_str() else{return Ok(())};
        let fields:Vec<_>=raw.split_whitespace().take(2).collect();
        if fields.len()!=2 || fields[0]!="ssh-ed25519" || fields[1].len()>1024 {return Ok(())}
        let _guard=self.fabric.projection.lock().unwrap();
        let path=self.state.join("mesh/legacy-keys.json");
        crate::node::private_directory(path.parent().unwrap())?;
        let mut keys:BTreeMap<String,String>=if path.try_exists()? {serde_json::from_value(json_file(&path)?)?}else{BTreeMap::new()};
        if keys.insert(id.into(),fields.join(" ")).as_deref()!=Some(&fields.join(" ")) {write_json(&path,&json!(keys))?;}
        Ok(())
    }
    fn membership_identity(&self)->String {
        let endpoint=self.lifecycle.lock().unwrap().endpoint.clone();
        if !endpoint.is_empty(){return endpoint;}
        self.device()["endpoint"].as_str().unwrap_or("").to_owned()
    }
    fn migration_candidate(&self)->String {
        self.peers.legacy_ids().into_iter().chain([self.membership_identity()])
            .filter(|id|!id.is_empty()).min().unwrap_or_default()
    }
    fn mesh_operation(&self,op:&str,v:&Value)->Result<Value> {
        ensure!(!self.trial.load(Ordering::Acquire) && !self.stopping.load(Ordering::Acquire),"节点正在切换。");
        match op {
            "mesh-create" => {
                self.mesh_ingress()?;
                mesh::create(&self.state,&self.mesh_profile()?)?;
            }
            "mesh-join-request" | "mesh-migrate-request" =>{
                if op=="mesh-migrate-request" {ensure!(mesh::domain(&self.state)?.is_none(),"已有织域历史，需要显式重新加入。");}
                self.mesh_ingress()?;
                return self.gateway.request_code(self)
            }
            "mesh-accept"=>return self.gateway.admit(self,str_field(v,"code")?),
            "mesh-migrate-admit"=>{
                let id=str_field(v,"endpoint")?;
                ensure!(self.peers.legacy_ids().iter().any(|x|x==id), "设备不在原连接中。");
                return self.gateway.admit_expected(self,str_field(v,"code")?,id)
            }
            "mesh-migrate-status"=>return Ok(json!({"domain":mesh::domain(&self.state)?,
                "active":!self.mesh_panel()["domain"].is_null(),"candidate":self.migration_candidate(),
                "key":self.local()?["ssh_public_key"]})),
            "mesh-leave"=>{
                let profile=mesh::current_profile(&self.state)?.context("尚未加入织域。")?;
                mesh::retire(&self.state,&profile.endpoint,&profile.incarnation)?;
            }
            "mesh-retire"=>{
                let target=str_field(v,"endpoint")?;
                ensure!(self.membership_identity()!=target,"请使用退出织域。");
                mesh::retire(&self.state,target,str_field(v,"incarnation")?)?;
            }
            "mesh-enable-shared-admin"=>{
                ensure!(cfg!(windows),"仅 Windows 管理员账户使用此设置。");
                write_json(&self.state.join("mesh-shared-admin"),&json!(true))?;
            }
            _=>bail!("未知织域操作。"),
        }
        let applied=self.apply_mesh();
        Ok(json!({"accepted":true,"authorization_error":applied.err().map(|e|e.to_string())}))
    }
    fn legacy_rpc(&self,id:&str,user:&str,token:&str,op:&str,params:Value)->Result<Value> {
        let req=json!({"recipient":id,"account":user,"operation":op,"params":params});
        let (status,result)=self.peers.control(id,user,token,&req)?;
        ensure!(status==200 && result["endpoint"]==id,"目标账户尚未接受织域迁入。");
        Ok(result["result"].clone())
    }
    fn migrate_peer(&self,id:&str)->Result<()> {
        let (token,row)=self.peers.pairing(id)?;
        if row["result"]["node"]["mesh_migration_version"]!=1 {return Ok(());}
        let user=str_field(&row,"ssh_user")?;
        let info=self.legacy_rpc(id,user,&token,"legacy-mesh-status",json!({}))?;
        self.legacy_key(id,&info["key"])?;
        let local_id=self.membership_identity();
        ensure!(!local_id.is_empty(),"本机接入尚未就绪。");
        if mesh::domain(&self.state)?.is_none() && info["domain"].is_null() {
            // Only the lowest known existing device initializes the roster.
            // Other upgraded nodes continue to serve authenticated migration requests.
            let candidate=self.migration_candidate();
            if candidate!=local_id || info["candidate"].as_str().is_some_and(|x|x<local_id.as_str()) {return Ok(());}
            self.mesh_operation("mesh-create",&json!({}))?;
        }
        if !self.mesh_panel()["domain"].is_null() && info["domain"].is_null() {
            let response=self.legacy_rpc(id,user,&token,"legacy-mesh-request",json!({}))?;
            self.gateway.admit_expected(self,str_field(&response,"code")?,id)?;
        } else if mesh::domain(&self.state)?.is_none() && info["active"]==true {
            self.mesh_ingress()?;
            let request=self.gateway.request_code(self)?;
            self.legacy_rpc(id,user,&token,"legacy-mesh-admit",json!({"endpoint":local_id,"code":request["code"]}))?;
        } else if info["domain"]!=self.mesh_panel()["domain"] {
            bail!("旧连接的目标已属于另一个织域。");
        }
        Ok(())
    }
    pub(super) fn tick_mesh(&self)->Result<()> {
        let now=Instant::now();
        if self.fabric.schedule.lock().unwrap().reconcile<=now {
            self.fabric.schedule.lock().unwrap().reconcile=now+Duration::from_secs(60);
            if mesh::domain(&self.state)?.is_some() {let _=self.apply_mesh();}
        }
        let mut plan=self.fabric.schedule.lock().unwrap();
        if plan.busy || plan.next>now {return Ok(());}
        plan.next=now+Duration::from_secs(2);
        let mut tasks:BTreeSet<String>=self.peers.legacy_ids().into_iter().collect();
        if mesh::domain(&self.state)?.is_some() {
            let local=self.membership_identity();
            tasks.extend(mesh::history(&self.state)?.into_iter().filter(|p|p.endpoint!=local).map(|p|p.endpoint));
        }
        let outbox=self.departures()?;
        if self.fabric.view.lock().unwrap()["left"]==true {tasks.clear();}
        tasks.extend(outbox.keys().cloned());
        plan.due.retain(|id,_|tasks.contains(id));
        let candidate=tasks.iter().filter(|id|plan.due.get(*id).is_none_or(|(t,_)|*t<=now))
            .min_by_key(|id|plan.due.get(*id).map(|(t,_)|*t)).cloned();
        let Some(id)=candidate else{return Ok(())};
        let before=plan.signature.clone();
        plan.busy=true;
        let node=self.this.upgrade().context("节点已关闭。")?;
        drop(plan);
        thread::spawn(move || {
            let was_sync=!outbox.contains_key(&id) && !node.peers.legacy_ids().contains(&id);
            let result=if let Some((path,recipient))=outbox.get(&id) {
                node.deliver_departure(path,recipient)
            } else if !was_sync {
                node.migrate_peer(&id)
            } else {node.gateway.sync(&node,&id)};
            let now=Instant::now();
            let mut plan=node.fabric.schedule.lock().unwrap();
            if was_sync && result.is_ok() && before==plan.signature {plan.confirmed.insert(id.clone());}
            let attempts=if result.is_ok(){0}else{plan.due.get(&id).map_or(1,|(_,n)|n.saturating_add(1))};
            let delay=if attempts==0 {180} else {(4u64<<attempts.min(6)).min(240)};
            plan.due.insert(id,(now+Duration::from_secs(delay),attempts));
            plan.busy=false;
        });
        Ok(())
    }
}
