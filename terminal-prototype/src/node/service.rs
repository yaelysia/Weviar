//! Resident node state. Pairings and transfer jobs have their own owners. The
//! lifecycle lock covers admission of operations that must not overlap a switch.
use super::{
    components, manage,
    peers::Peers,
    mesh, mesh_gateway::Gateway,
    resources::{self, Cache},
    transport::{self, Receiver, Transport},
    update,
};
use crate::{
    capabilities,
    storage::{self, runtime},
    terminal_shell,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Child,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant},
};

mod ai;
mod session_sync;
struct Lifecycle {
    updater: Option<(String, Child)>,
    busy: bool,
    enabled: bool,
    running: bool,
    endpoint: String,
    port: u16,
    retry: Instant,
    backoff: u64,
    message: String,
    generation: u64,
}
pub struct Node {
    session_pages: session_sync::Pages,
    pub app: PathBuf,
    pub state: PathBuf,
    pub port: u16,
    pub workbench: bool,
    pub version: String,
    pub csrf: String,
    pub trial: AtomicBool,
    pub exit: AtomicBool,
    #[cfg(windows)]
    pub(super) owner_pipe_version: std::sync::atomic::AtomicU8,
    stopping: AtomicBool,
    slot: Option<String>,
    state_id: String,
    owner: String,
    hostname: String,
    this: Weak<Node>,
    ai: Mutex<Option<Arc<weviar_agent::Runtime>>>,
    ai_worker: ai::Worker,
    external_tools_cache: Mutex<ai::ExternalToolsCache>,
    lifecycle: Mutex<Lifecycle>,
    receiver: Mutex<Receiver>,
    transport: Arc<Transport>,
    peers: Arc<Peers>,
    pub(super) gateway: Arc<Gateway>,
    native_runtime: native::NativeRuntime,
    fabric: membership::Runtime,
    mesh_mode: AtomicBool,
    storage: runtime::Runtime,
    management: manage::Snapshots,
    resources: resources::ResourceCache,
    agents: Arc<Cache>,
    claude: Arc<Cache>,
    storage_ready: AtomicBool,
    resource_recovery: AtomicBool,
    dispatch_recovery: AtomicBool,
    notices: notices::Notices,
    copies: copies::Copies,
    dispatch_checked: Mutex<Option<Instant>>,
    dispatch_index: Mutex<dispatch::DispatchIndex>,
    message_index: Mutex<messages::MessageIndex>,
    cloud_catalogs: cloud_route::Catalogs,
    distribution_jobs: update_distribution::Jobs,
}
fn accepted() -> Value {
    json!({"accepted":true})
}
fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    }
}
fn str_field<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str().context("请求字段无效。")
}
fn active(v: &Value) -> bool {
    matches!(
        v["phase"].as_str(),
        Some("queued" | "running" | "checking" | "downloading" | "switching")
    )
}
fn recover_device(state: &Path) -> Result<()> {
    let path = state.join("device.json");
    let mut device = super::json_file(&path).unwrap_or_else(|_| json!({}));
    if !device.is_object() {
        return Ok(());
    }
    let valid = |s: &str| weviar_core::identity::hex_id(s, 64);
    if device["endpoint"].as_str().is_some_and(valid) {
        return Ok(());
    }
    let Ok(key) = fs::read_to_string(components::home()?.join(".ssh/pigeons_ed25519.pub")) else {
        return Ok(());
    };
    let key = key.trim();
    if key.len() != 52 {
        return Ok(());
    }
    let mut value = 0u16;
    let mut bits = 0;
    let mut bytes = Vec::new();
    for c in key.bytes() {
        let Some(i) = b"ybndrfg8ejkmcpqxot1uwisza345h769"
            .iter()
            .position(|x| *x == c)
        else {
            return Ok(());
        };
        value = ((value & 255) << 5) | i as u16;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((value >> bits) as u8);
        }
    }
    let id = weviar_core::identity::hex(&bytes);
    if transport::logged_endpoint(state).is_none_or(|reported| reported == id) {
        device["endpoint"] = id.into();
        super::write_json(&path, &device)?;
    }
    Ok(())
}

impl Node {
    pub fn open(app: &Path, state: &Path, port: u16, workbench: bool) -> Result<Arc<Self>> {
        super::private_directory(state)?;
        components::install_transport(app, state)?;
        let version = super::version(app)?;
        let slot = app
            .strip_prefix(state.join("updates/versions"))
            .ok()
            .and_then(|p| p.components().next())
            .and_then(|p| p.as_os_str().to_str())
            .filter(|s| update::valid_slot(s, &version))
            .map(str::to_owned);
        let pointer = super::json_file(&state.join("updates/current.json")).unwrap_or_default();
        let trial = slot.as_deref().is_some_and(|s| pointer["slot"] != s);
        recover_device(state)?;
        let gateway = Gateway::open(state)?;
        let mesh_mode = super::json_file(&state.join("receiver.json")).unwrap_or_default()["member_gateway"] == true
            || mesh::has_history(state)?;
        let mut receiver = Receiver::load(state);
        let (running, endpoint) = receiver.status(state);
        let life = Lifecycle {
            updater: None,
            busy: false,
            enabled: receiver.enabled,
            running,
            endpoint,
            port: receiver.port,
            retry: Instant::now(),
            backoff: 2,
            message: String::new(),
            generation: 0,
        };
        let transport = Arc::new(Transport::for_app(state, app));
        let factory = transport.clone();
        let peers = Peers::open(
            state.to_owned(),
            port,
            Arc::new(move |id, user| factory.ssh(id, user)),
        )?;
        let mut random = [0; 32];
        getrandom::getrandom(&mut random).map_err(|e| anyhow::anyhow!("{e}"))?;
        use base64::Engine;
        let csrf = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
        let owner = manage::account_name()?;
        let state_id = super::state_id(state)?;
        let hostname = hostname::get()?.to_string_lossy().into_owned();
        let node = Arc::new_cyclic(|weak| Self {
            session_pages: Default::default(),
            app: app.to_owned(),
            state: state.to_owned(),
            port,
            workbench,
            version,
            csrf,
            trial: trial.into(),
            exit: false.into(),
            stopping: false.into(),
            slot,
            state_id,
            owner,
            hostname,
            this: weak.clone(),
            ai: Mutex::new(None),
            ai_worker: ai::Worker::default(),
            external_tools_cache: Mutex::new(ai::ExternalToolsCache::new()),
            lifecycle: Mutex::new(life),
            receiver: Mutex::new(receiver),
            gateway: gateway.clone(),
            native_runtime: native::NativeRuntime::new(),
            fabric: membership::Runtime::new(),
            mesh_mode: mesh_mode.into(),
            transport,
            peers,
            storage: runtime::Runtime::new(app.to_owned(), state.to_owned()),
            management: Default::default(),
            resources: resources::ResourceCache::new(),
            agents: Cache::new(json!({})),
            claude: Cache::new(json!({"label":"正在检测 Claude Code","message":"","ready":false})),
            storage_ready: false.into(),
            resource_recovery: false.into(),
            dispatch_recovery: false.into(),
            notices: notices::Notices::new(state.join("task-notices")),
            copies: copies::Copies::new(state.join("copy-starts")),
            dispatch_checked: Mutex::new(None),
            dispatch_index: Mutex::default(),
            message_index: Mutex::default(),
            cloud_catalogs: Default::default(),
            distribution_jobs: Default::default(),
            #[cfg(windows)]
            owner_pipe_version: 0.into(),
        });
        gateway.attach(Arc::downgrade(&node));
        let weak = Arc::downgrade(&node);
        node.peers.set_native_probe(Arc::new(move |target,generation| {
            weak.upgrade().context("节点已关闭。")?.probe_native_member(target,generation)
        }))?;
        if !trial {
            node.restore_mesh()?;
            node.install();
        }
        Ok(node)
    }
    fn install(&self) {
        if let Err(e) = update::refresh_launcher(&self.app,&self.state) { eprintln!("Launcher update: {e}"); }
        #[cfg(windows)]
        if let Err(error) = crate::node::mesh_keys::windows_grants::offer_after_upgrade(&self.app) {
            eprintln!("Windows SSH authorization: {error}");
        }
        for (name, outcome) in [
            ("Terminal", components::ensure_terminal(&self.app)),
            ("Devices", self.peers.install_devices()),
            (
                "CLI",
                components::install_cli(&self.app, &self.state, self.port),
            ),
            ("Claude Code MCP", components::restore_claude_mcp(&self.state, self.port)),
        ] {
            if let Err(e) = outcome {
                eprintln!("{name}: {e}");
            }
        }
        if storage::rclone::program(&self.app).is_some() {
            match storage::helper::install(&self.app) {
                Ok(()) => {
                    if let Err(e)=self.storage.start_resource_stream(){eprintln!("Storage stream: {e}");}
                    self.storage_ready.store(true, Ordering::Release);
                },
                Err(e) => eprintln!("Storage helper: {e}"),
            }
        }
        self.probe(false, false);
    }
    fn probe(&self, force_claude: bool, force_agents: bool) {
        let app = self.app.clone();
        let state = self.state.clone();
        self.claude.refresh(force_claude, 60, move || {
            Ok(components::claude(&app, &state, force_claude).unwrap_or_else(|error|
                json!({"ready":false,"label":"Claude Code 检测失败","message":error.to_string()})))
        });
        let provider = super::data_home().map(|p| {
            p.join("bin")
                .join(format!("workbench{}", std::env::consts::EXE_SUFFIX))
        });
        let weak = self.this.clone();
        self.agents.refresh(force_agents, 5, move || {
            let node = weak.upgrade().context("节点已退出。")?;
            let codex = provider.ok().and_then(|p| crate::agent::probe::account(&p, force_agents));
            let term = components::terminal_ready();
            let term_agent = term && components::terminal_agent_ready();
            let claude = (node.claude.value()["ready"] == true).then(|| node
                    .peers
                    .component(
                        "local",
                        capabilities::CLAUDE,
                        &json!({}),
                        &node.owner,
                        &node.app,
                        &node.version,
                    ));
            Ok(json!({"codex":codex==Some(true),"codex_history":codex.is_some(),
                "terminal":term,"terminal_agent":term_agent,"command":components::command_protocol(),"claude":matches!(claude,Some(Ok(_))),
                "claude_error":claude.and_then(Result::err).map(|e|e.to_string())}))
        });
    }
    pub fn resources(&self, force: bool) -> Value {
        self.resources.refresh(force)
    }
    fn device(&self) -> Value {
        self.peers.device()
    }
    pub fn local(&self) -> Result<Value> {
        let (running, endpoint, port, ssh_enabled) = {
            let l = self.lifecycle.lock().unwrap();
            (l.running, l.endpoint.clone(), l.port, l.enabled)
        };
        let mut caps = vec!["node.management.v1", capabilities::PROJECT_AGENT_MCP, manage::EXTERNAL_TOOLS_CAPABILITY];
        #[cfg(unix)]
        caps.push(crate::peer_control::UNIX_MANAGEMENT_RELAY);
        #[cfg(windows)]
        {
            let version = self.owner_pipe_version.load(Ordering::Acquire);
            if version >= 1 { caps.push(crate::peer_control::WINDOWS_MANAGEMENT_PIPE); }
            if version >= 2 { caps.push(crate::peer_control::WINDOWS_NATIVE_MANAGEMENT_PIPE); }
            if version >= 3 {
                caps.push(crate::peer_control::WINDOWS_MANAGEMENT_FORWARD);
                caps.push(crate::peer_control::WINDOWS_PROBE_FORWARD);
            }
        }
        if !endpoint.is_empty() && ssh_enabled {
            caps.push("terminal.ssh");
        }
        if self.storage_ready.load(Ordering::Acquire) {
            caps.push("storage.peer-transfer.v1");
            caps.push("storage.dispatch.v1");
            caps.push("storage.path-proof.v1");
            caps.push("storage.explicit-dispatch.v1");
            caps.push("storage.remote-cloud.v1");
            if cfg!(windows) { caps.push(wsl_storage::CAPABILITY); }
            caps.push("node.update-provider.v1");
            if storage::reservation::server().is_some()
                &&(!cfg!(windows)||self.storage.resource_stream_port().is_some()){
                caps.push("storage.resource-lease.v1");
            }
            if self.storage.resource_stream_port().is_some(){caps.push("storage.resource-stream.v2");}
        }
        // Historical task receipts do not depend on Rclone availability.
        caps.push("storage.task-ref.v1");
        caps.push("node.update-staged.v1");
        caps.push("node.update-alpha.v1");
        let agents = self.agents.value();
        caps.extend(["terminal.command.v1","agent.codex.owned.v1","agent.codex.control.v1","agent.panel.v1","agent.session.sync.v1","agent.codex.prediction.v1"]);
        #[cfg(windows)]
        caps.push(terminal_shell::WSL_CAPABILITY);
        caps.push("node.task-access.v1");
        caps.push("weviar.ai.inference.v1");
        if agents["command"] == true { caps.push(crate::terminal_agent::COMMAND_V2); }
        caps.push("weviar.ai.profiles.v1");
        if agents["terminal"] == true {
            caps.extend(["terminal.sessions","terminal.background.v1"]);
        }
        if agents["terminal_agent"] == true {
            caps.push("terminal.agent.v1");
        }
        let offered = super::json_file(&self.state.join("providers.json")).unwrap_or_default();
        if agents["codex"] == true
            || (offered
                .as_array()
                .is_some_and(|a| a.iter().any(|s| s == "agent.codex"))
                && components::user_executable("codex").is_some())
        {
            caps.push("agent.codex");
        }
        if agents["codex"] == true {
            caps.push("agent.codex.delegate");
        }
        if agents["codex_history"] == true {
            caps.push("agent.codex.history.v1");
            caps.push("agent.codex.limits.v1");
        }
        let discovery = self.claude.value();
        if agents["claude"] == true && discovery["ready"] == true {
            caps.extend(["agent.claude-code", capabilities::CLAUDE]);
            if discovery["agent_panel"]==true {caps.push("agent.claude.panel.v1");}
            if discovery["native_history"] == true {
                caps.push("agent.claude-code.history");
            }
            if discovery["native_rename"]==true {caps.push("agent.claude-code.rename");}
            if discovery["native_fork"]==true {caps.push("agent.claude-code.fork");}
            if discovery["extended_operations"]==true {caps.push("agent.claude-code.extended.v1");}
            if discovery["github_watch_operations"]==true {caps.push("event.github.watch.v1");}
        }
        let device = self.device();
        let name = device["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.hostname);
        Ok(
            json!({"protocol":1,"endpoint":endpoint,"name":name,"platform":platform(),"version":self.version,"capabilities":caps,
            "mode":if self.workbench{"workbench"}else{"node"},"running":running,"ssh_enabled":ssh_enabled,"ssh_port":port,
            "mesh_gateway_port":self.gateway.port(),
            "session_scope":crate::agent::probe::history_scope(),
            "ssh_account":self.owner,"ssh_public_key":fs::read_to_string(self.state.join("ssh_ed25519.pub")).unwrap_or_default().trim()}),
        )
    }
    pub fn health(&self) -> Value {
        let endpoint = self.lifecycle.lock().unwrap().endpoint.clone();
        let mut health=json!({"protocol":1,"version":self.version,"endpoint":endpoint,"state_id":self.state_id});
        if self.mesh_mode.load(Ordering::Acquire) {
            health["mesh_ingress"]=self.receiver.lock().unwrap().routes_gateway(self.gateway.port()).into();
        }
        health
    }
    pub fn info(&self) -> Result<Value> {
        let mut v = self.local()?;
        v.as_object_mut()
            .unwrap()
            .retain(|k, _| !matches!(k.as_str(), "running" | "ssh_port" | "ssh_public_key" | "ssh_account"));
        if v["endpoint"].as_str().is_some_and(|s| !s.is_empty()) {
            if let Ok(d) = self.peers.directory_digest(&v) {
                v["directory_digest"] = d.into();
            }
        }
        v["directory_version"] = 1.into();
        v["directory_retirement_version"] = 1.into();
        if let Ok((_,digest)) = self.peers.retirements(&v) {
            v["directory_retired_digest"] = digest.into();
        }
        v["control_version"] = 1.into();
        v["mesh_migration_version"] = 1.into();
        v["resources"] = self.resources(false);
        Ok(v)
    }
    pub fn directory_post(&self, data: &Value) -> Result<Value> {
        let local = self.local()?;
        ensure!(
            local["endpoint"].as_str().is_some_and(|s| !s.is_empty())
                && data["recipient"] == local["endpoint"],
            "节点身份不匹配。"
        );
        let incoming = data.get("devices").context("缺少设备目录。")?;
        Ok(
            json!({"endpoint":local["endpoint"],"devices":self.peers.directory(&local,Some(incoming))?.0}),
        )
    }
    pub fn panel(&self) -> Result<Value> {
        let local = self.local()?;
        let directory = self.peers.directory(&local, None)?.0;
        let peers = self.peers.panel();
        let device = self.device();
        let owner = if local["endpoint"] == "" {
            device["endpoint"].clone()
        } else {
            local["endpoint"].clone()
        };
        let bound = if self.workbench {
            fs::read_to_string(self.state.join("workbench-endpoint"))
                .ok()
                .map(|s| s.trim_start_matches('\u{feff}').trim().to_ascii_lowercase())
                .filter(|id| peers.iter().any(|p| p["endpoint"] == id.as_str()))
        } else {
            None
        };
        let mut discovery = self.claude.value();
        if self.claude.manual_refresh_in_progress() {
            discovery["label"] = "正在检测 Claude Code".into();
        }
        let devices = self.storage.device_sources(self)?;
        let (busy, message) = {
            let life = self.lifecycle.lock().unwrap();
            (life.busy, life.message.clone())
        };
        let launcher = update::launcher_status(&self.state, &self.app);
        #[cfg(windows)]
        let autostart = self.login_entry().status(&launcher);
        #[cfg(not(windows))]
        let autostart = Value::Null;
        Ok(
            json!({"local":local,"peers":peers,"directory":directory,"directory_self":owner,"csrf":self.csrf,"state_id":self.state_id,"ai_runtime":true,
            "busy":busy,"storage_devices":devices,"message":message,"agent_skills":components::managed_skills(&self.state),
            "custom_name":device["name"].as_str().unwrap_or(""),"claude_discovery":discovery,"update":update::status(&self.state),"launcher_update":launcher,"autostart":autostart,
            "mesh":self.mesh_panel(),"can_exit":true,"workbench_endpoint":bound}),
        )
    }
    pub fn events_panel(&self) -> Result<(Value, bool)> {
        let mut v = self.panel()?;
        v["local_resources"] = self.resources(false);
        v["storage_status"] = self.dispatch_view()?;
        let mut jobs = json!({});
        for kind in ["claude-code", "codex", "power"] {
            jobs[kind] = manage::job_status(&self.state, kind)?;
        }
        let busy = v["busy"] == true
            || active(&v["update"])
            || jobs.as_object().unwrap().values().any(active)
            || v["peers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["checking"] == true)
            || v["storage_status"]["jobs"]
                .as_array()
                .is_some_and(|jobs| jobs.iter().any(active));
        v["management_jobs"] = jobs;
        Ok((v, busy))
    }
    pub fn tick(&self) -> Result<()> {
        if self.stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        // The updater verifies the live receiver identity before committing a
        // slot. Restore the receiver even while shared component installs wait.
        {
            let mut l = self.lifecycle.lock().unwrap();
            if !l.busy {
                let mut r = self.receiver.lock().unwrap();
                (l.running, l.endpoint) = r.status(&self.state);
                l.enabled = r.enabled;
                l.port = r.port;
                let mesh_mode=self.mesh_mode.load(Ordering::Acquire);
                let bound=!mesh_mode || r.routes_gateway(self.gateway.port());
                drop(r);
                if l.enabled || mesh_mode {
                    self.resources(false);
                    if (!l.running || !bound) && Instant::now() >= l.retry {
                        let port = l.port;
                        l.retry = Instant::now() + Duration::from_secs(l.backoff);
                        l.backoff = (l.backoff * 2).min(60);
                        self.receiver_job(&mut l, ReceiverAction::Restore(port));
                    }
                }
            }
        }
        if self.trial.load(Ordering::Acquire) {
            if super::json_file(&self.state.join("updates/current.json")).unwrap_or_default()
                ["slot"]
                .as_str()
                != self.slot.as_deref()
            {
                return Ok(());
            }
            self.restore_mesh()?;
            self.install();
            self.trial.store(false, Ordering::Release);
        }
        #[cfg(unix)]
        components::reap_terminal_launchers();
        self.ai_tick();
        // Settle interrupted starts before their receipts can expire.
        let _ = self.copies.maintain(self);
        self.notices.resume(self);
        self.storage.reap();
        self.distribution_jobs.reap(&self.state);
        self.storage.recover_helpers(self);
        if !self.resource_recovery.load(Ordering::Acquire)
            && storage::dispatch_receipt::has_receipts(&self.state.join("storage-resource-out"))
            && !self.resource_recovery.swap(true,Ordering::AcqRel){
            if let Some(node)=self.this.upgrade(){std::thread::spawn(move||{
                let _=node.storage.release_finished_grants(node.as_ref());
                node.resource_recovery.store(false,Ordering::Release);
            });}else{self.resource_recovery.store(false,Ordering::Release);}
        }
        let dispatch_due={
            let mut last=self.dispatch_checked.lock().unwrap();
            let due=last.is_none_or(|t|t.elapsed()>=Duration::from_secs(2));
            if due{*last=Some(Instant::now());}
            due
        };
        if dispatch_due { self.pump_attachments(); }
        if dispatch_due && !self.dispatch_recovery.load(Ordering::Acquire)
            && storage::dispatch_receipt::has_receipts(&self.state.join("storage-dispatch-out"))
            && !self.dispatch_recovery.swap(true,Ordering::AcqRel){
            if let Some(node)=self.this.upgrade(){std::thread::spawn(move||{
                let _=node.refresh_dispatches();
                node.dispatch_recovery.store(false,Ordering::Release);
            });}else{self.dispatch_recovery.store(false,Ordering::Release);}
        }
        self.probe(false, false);
        let mesh_result = self.tick_mesh();
        let local=self.local()?;
        crate::console::publish_node(self.port,&components::claude_state(&self.state)?,local["endpoint"].as_str().unwrap_or(""))?;
        self.peers.tick(&local)?;
        mesh_result
    }
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        crate::agent::close_reader();
        self.claude.close();
        self.agents.close();
        self.resources.close();
        self.gateway.close();
        self.peers.close();
        self.storage.close();
        let mut receiver = self.receiver.lock().unwrap();
        if !cfg!(windows) || self.exit.load(Ordering::Acquire) || receiver.routes_gateway(self.gateway.port()) {
            let _ = receiver.close();
            if cfg!(windows) {
                let _ = fs::remove_file(self.state.join("roost.pid"));
            }
        }
    }
    fn transition(&self, l: &mut Lifecycle, install_only: bool) -> Result<bool> {
        if let Some((kind, child)) = &mut l.updater {
            if child.try_wait()?.is_none() {
                return Ok(!install_only || kind != "check");
            }
            l.updater = None;
        }
        let status = update::status(&self.state);
        Ok((if install_only {
            matches!(status["phase"].as_str(), Some("downloading" | "switching"))
                || (status["phase"]=="checking"&&status["request_id"].is_string())
        } else {
            active(&status) || self.distribution_jobs.busy()
        }) || active(&manage::job_status(&self.state, "power")?))
    }
    fn idle(&self, l: &mut Lifecycle) -> Result<()> {
        ensure!(
            !self.exit.load(Ordering::Acquire)
                && !l.busy
                && !self.transition(l, false)?
                && !self.copying()?,
            "节点正在更新、复制或变更接入。"
        );
        Ok(())
    }
    fn receiver_job(&self, l: &mut Lifecycle, action: ReceiverAction) {
        l.busy = true;
        l.generation = l.generation.wrapping_add(1);
        l.message.clear();
        let node = self.this.upgrade().unwrap();
        thread::spawn(move || {
            let mut r = node.receiver.lock().unwrap();
            if node.stopping.load(Ordering::Acquire) {
                return;
            }
            let mesh_mode=node.mesh_mode.load(Ordering::Acquire);
            let start=|r:&mut Receiver,p:u16| if mesh_mode { r.start_gateway(&node.transport,p,node.gateway.port()) } else {r.start(&node.transport,p)};
            let result = match action {
                ReceiverAction::Restore(p) => start(&mut r,p),
                ReceiverAction::Enable(p) => start(&mut r,p).and_then(|_|r.set_ssh_enabled(&node.state,true)),
                ReceiverAction::Disable if mesh_mode => r.pause_ssh(&node.state),
                ReceiverAction::Disable => r.disable(&node.state),
                ReceiverAction::Switch(p) => {
                    thread::sleep(Duration::from_secs(2));
                    let (previous, enabled) = (r.port, r.enabled);
                    r.close()
                        .and_then(|_| start(&mut r,p))
                        .map_err(|e| {
                            let _ = r.close();
                            r.port = previous;
                            r.enabled = enabled;
                            if enabled || mesh_mode {
                                if let Err(f) = start(&mut r,previous) {
                                    return anyhow::anyhow!(
                                        "接入切换失败：{e}，原端口恢复失败：{f}"
                                    );
                                }
                            }
                            e
                        })
                }
            };
            let (running, id) = r.status(&node.state);
            let (port, enabled) = (r.port, r.enabled);
            drop(r);
            let mut life = node.lifecycle.lock().unwrap();
            life.running = running;
            life.endpoint = id;
            life.port = port;
            life.enabled = enabled;
            if mesh_mode && !enabled {
                // Publish the paused port before draining. A registration
                // racing this point rechecks it under the live-stream lock.
                drop(life);
                node.gateway.disconnect_ssh();
                life = node.lifecycle.lock().unwrap();
            }
            life.busy = false;
            if let Err(e) = result {
                life.message = e.to_string();
            } else {
                life.backoff = 2;
                life.message = if mesh_mode && running && !enabled {
                    "SSH 接入已暂停，成员同步继续运行。"
                } else if running {
                    "本机接入已启动。"
                } else {
                    "本机接入已关闭。"
                }
                .into();
            }
        });
    }
    fn project_list(&self, selected: Option<&str>) -> Result<Value> {
        let device = self.device();
        super::projects::list(&self.state, &self.peers.panel(), device["name"].as_str().unwrap_or(&self.hostname), selected)
    }

    pub fn project(&self, id: &str) -> Result<Value> {
        self.project_list(Some(id))?["projects"].as_array().and_then(|projects|
            projects.iter().find(|p| p["id"] == id)).cloned().context("项目已删除或不存在。")
    }

    pub fn operate(&self, v: &Value) -> Result<Value> {
        let op = str_field(v, "action")?;
        let id = v["endpoint"].as_str().unwrap_or("");
        if op.starts_with("mesh-") { return self.mesh_operation(op,v); }
        match op {
            "messages-list" | "messages-send" | "messages-read" | "messages-receipt" =>
                self.messages(op, v),
            "android-control" => self.android_control(str_field(v, "id")?, &v["arguments"]),
            "agent-claude" => operations::panel_claude(self, str_field(v,"id")?, &v["arguments"]),
            "session-read" => self.session_read(v),
            "session-cache" => self.session_cache(v),
            "agent-codex" => capabilities::panel_codex(&mut &*self,str_field(v,"id")?,&v["arguments"])
                .map_err(anyhow::Error::msg),
            "project-list" => self.project_list(None),
            "project-create" | "project-rename" | "project-remove" | "project-directory-add"
            | "project-directory-update" | "project-directory-remove" => {
                let (result, changed) = super::projects::edit(&self.state, op, v)?;
                if changed { self.schedule_project_sync(); }
                Ok(result)
            }
            "node-manage" => manage::invoke(
                self,
                id,
                str_field(v, "operation")?,
                &v["params"],
                &v["connection"],
            ),
            "refresh-resources" => {
                self.resources(true);
                self.peers
                    .operate(&json!({"action":"recheck"}), &self.local()?)
            }
            "route-settings" | "route-probe" => super::route_settings::operate(
                &self.state,
                v,
                |endpoint, expected| self.peers.selected_peer(endpoint, expected),
                |endpoint| self.peers.change_route(endpoint),
            ),
            "storage-sources" => self.cloud_sources(v),
            "storage-cloud-summary" => self.cloud_summary(v),
            "storage-browse" | "storage-file-info" | "storage-file-read" |
            "storage-cloud-capacity" | "storage-cloud-policy" => self.cloud_operation(v),
            "storage-cloud-catalog" => self.storage.cloud_catalog(self,v["params"]["refresh"]==true),
            "storage-cloud-route" => self.storage.cloud_owned_operation(self,&v["params"]),
            "storage-wsl-read" => self.wsl_owned_read(&v["params"]),
            "storage-copy" => self.dispatch_copy(v),
            "storage-status" => self.with_starting_copies(self.dispatch_view()?),
            "storage-results" | "storage-cancel" => match self.copy_access(v)? { None => self.dispatch_access(op,v), Some(reply) => Ok(reply) },
            "storage-transfer-prepare" | "storage-transfer-submit" | "storage-transfer-receipt" => self.dispatch_receive(op,&v["params"]),
            "storage-resource-reserve" => {
                let p=&v["params"];
                let executor:storage::reservation::MemberRef=serde_json::from_value(p["executor"].clone())?;
                let scopes:Vec<storage::reservation::WireClaim>=serde_json::from_value(p["scopes"].clone())?;
                let owner:storage::reservation::MemberRef=serde_json::from_value(p["owner"].clone())?;
                ensure!(owner==storage::reservation::MemberRef::local(&self.state)?,"资源所属节点已变化。");
                let proof_only=p.get("proof_only").map(|v|v.as_bool().context("路径证明模式无效。")).transpose()?.unwrap_or(false);
                runtime::Host::authorize_copy(self,&[],||self.storage.reserve_resource(executor,str_field(p,"request_id")?,scopes,proof_only))
            }
            "storage-resource-confirm" | "storage-resource-release" => {
                let p=&v["params"];
                let executor:storage::reservation::MemberRef=serde_json::from_value(p["executor"].clone())?;
                let owner:storage::reservation::MemberRef=serde_json::from_value(p["owner"].clone())?;
                ensure!(owner==storage::reservation::MemberRef::local(&self.state)?,"资源所属节点已变化。");
                let table=storage::reservation::Table::open(&self.state)?;
                let id=str_field(p,"grant")?;
                if op=="storage-resource-confirm" {
                    let grant=table.confirm(&self.state,id,&executor)?;
                    Ok(json!({"grant":grant,"ticket":storage::reservation::ticket(&self.state,id)?,
                        "stream_port":self.storage.resource_stream_port(),"stream_version":2,"managed_archive":true}))
                }else{
                    Ok(json!({"released":table.release(&self.state,id,&executor,p["cancel"]==true,&|g|self.storage.resource_released(g))?}))
                }
            }
            op if op.starts_with("storage-") => self.storage.operate(self, v),
            "authorize-peer-key" => {
                ensure!(mesh::domain(&self.state)?.is_none(), "织域授权由成员名册管理。");
                ensure!(id != self.local()?["endpoint"].as_str().unwrap_or("")
                    && id != self.device()["endpoint"].as_str().unwrap_or(""),"这是本机设备。");
                transport::authorize_invitation(&self.state,id,str_field(v,"public_key")?,v["shared_admin"]==true)
            }
            "update-catalog" => {
                let expected = if v["version"].is_null() { None } else { Some(str_field(v,"version")?) };
                update::catalog(&self.app, expected)
            }
            "update-distribute" => self.distribute_request(v),
            "update-provider-submit" => self.distribute_submit(&v["params"]),
            "update-distribution-status" => self.distribution_status(str_field(v,"request_id")?),
            "update-provider-status" => self.distribution_status(str_field(&v["params"],"request_id")?),
            "update-stage-prepare" | "update-stage-install" | "update-stage-status" | "update-stage-discard" => self.receive_update_stage(op,&v["params"]),
            #[cfg(windows)]
            "set-autostart" => {
                ensure!(v.as_object().is_some_and(|data|data.len()==2), "自动启动只适用于本机。");
                let enabled = v["enabled"].as_bool().context("请选择是否自动启动。")?;
                let mut life = self.lifecycle.lock().unwrap();
                ensure!(!self.exit.load(Ordering::Acquire) && !self.trial.load(Ordering::Acquire)
                    && !self.transition(&mut life, false)?, "节点正在更新或退出，请稍后重试。");
                let launcher = update::launcher_status(&self.state, &self.app);
                if enabled {
                    update::check_registered_launcher(&self.state, &self.app)?;
                }
                self.login_entry().set(&launcher, enabled)?;
                Ok(accepted())
            }
            "launcher-register" | "launcher-refresh" => {
                let mut life=self.lifecycle.lock().unwrap();
                ensure!(!self.transition(&mut life,false)?, "节点正在更新，请稍后重试。");
                if op=="launcher-register" {
                    update::register_launcher(&self.state,Path::new(str_field(v,"path")?),Some(&self.app))?;
                }
                update::refresh_launcher(&self.app,&self.state)?;
                Ok(accepted())
            }
            "update-check" | "update-install" | "node-restart" => {
                let mut l = self.lifecycle.lock().unwrap();
                ensure!(
                    !self.exit.load(Ordering::Acquire) && !self.transition(&mut l, false)?,
                    "已有更新或管理操作在进行。"
                );
                if op != "update-check" {
                    ensure!(
                        !l.busy && !self.copying()?,
                        "请等本机接入或复制操作结束后再更新。"
                    );
                }
                let action = match op {
                    "update-check" => "check",
                    "update-install" => "install",
                    _ => "restart",
                };
                l.updater = Some((
                    action.into(),
                    update::spawn(
                        &self.app,
                        &self.state,
                        action,
                        v["version"].as_str().unwrap_or(""),
                        self.workbench,
                    )?,
                ));
                Ok(accepted())
            }
            "exit-node" => {
                let mut l = self.lifecycle.lock().unwrap();
                ensure!(
                    !self.transition(&mut l, true)?,
                    "织域正在切换，请稍后退出。"
                );
                self.exit.store(true, Ordering::Release);
                Ok(accepted())
            }
            "claude-open" => {
                let target = if id == "local" {
                    self.component_target(id, capabilities::CLAUDE)?
                } else {
                    let (token, peer) = self.peers.selected_peer(id, v.get("connection"))?;
                    self.peers.component_bound(id, capabilities::CLAUDE, &self.local()?, &self.owner, &self.app,
                        &self.version, Some((&token, str_field(&peer, "ssh_user")?)))?
                };
                Ok(json!({"url":format!("{}/", target.url)}))
            }
            "detect-claude" => {
                self.probe(true, false);
                Ok(accepted())
            }
            "rename-node" => {
                self.peers.rename(&v["name"])?;
                self.peers.directory(&self.local()?, None)?;
                Ok(accepted())
            }
            "agent-install" => {
                components::install_cli(&self.app, &self.state, self.port)?;
                self.peers.install_devices()?;
                components::install_agent(&self.app, &self.state, str_field(v, "agent")?, self.port)
            }
            "terminal-shells" => operations::invoke(self, "terminal.shells.list", &json!({"device":id,"connection":v["connection"]})),
            "terminal-new" if v.get("cwd").is_some() || v.get("wsl_distribution").is_some() => {
                let mut args = json!({"device":id,"connection":v["connection"]});
                for key in ["cwd", "wsl_distribution"] {
                    if let Some(value) = v.get(key) { args[key] = value.clone(); }
                }
                operations::invoke(self, "terminal.session.create", &args)
            }
            "terminal" if v.get("wsl_distribution").is_some() => {
                self.terminal(id, op, "", v.get("connection"), Some(str_field(v, "wsl_distribution")?))
            }
            "terminal" | "terminal-list" | "terminal-new" | "terminal-attach"
            | "terminal-close" => self.terminal(id, op, v["session_id"].as_str().unwrap_or(""), v.get("connection"), None),
            "enable" | "disable" => {
                let mut l = self.lifecycle.lock().unwrap();
                ensure!(
                    !l.busy
                        && !self.exit.load(Ordering::Acquire)
                        && !self.transition(&mut l, true)?,
                    "本机接入正在更新。"
                );
                let port = v
                    .get("ssh_port")
                    .map(|v| {
                        v.as_u64()
                            .and_then(|v| u16::try_from(v).ok())
                            .filter(|p| *p > 0)
                            .context("SSH 端口无效。")
                    })
                    .transpose()?
                    .unwrap_or(22);
                self.receiver_job(
                    &mut l,
                    if op == "enable" {
                        ReceiverAction::Enable(port)
                    } else {
                        ReceiverAction::Disable
                    },
                );
                Ok(accepted())
            }
            "retire" | "replace" => {
                let expected = v.get("connection").context("缺少目标设备连接标识，请刷新设备。")?;
                self.change_pair(v, Some(expected))
            }
            "save" | "forget" => self.change_pair(v, None),
            "directory-retirements" => self.peers.exchange_retirements(&self.local()?, &v["retired"]),
            _ => self.peers.operate(v, &self.local()?),
        }
    }
    fn change_pair(&self, request: &Value, expected: Option<&Value>) -> Result<Value> {
        let endpoint = str_field(request, "endpoint")?;
        ensure!(!mesh::known(&self.state,endpoint)?, "此设备的访问由织域成员名册管理。");
        if mesh::domain(&self.state)?.is_some() && request["action"] == "save" {
            anyhow::bail!("请从织域面板加入设备。");
        }
        let previous = self.peers.pairing(endpoint).ok().map(|(key, _)| key);
        let result = self
            .peers
            .operate_bound(request, &self.local()?, expected);
        if previous.is_some() && previous != self.peers.pairing(endpoint).ok().map(|(key, _)| key) {
            self.storage.forget(endpoint);
        }
        result
    }
    fn component_target(&self, id: &str, cap: &str) -> Result<capabilities::Component> {
        self.peers.component(
            id,
            cap,
            &self.local()?,
            &self.owner,
            &self.app,
            &self.version,
        )
    }
    fn terminal(&self, id: &str, action: &str, sid: &str, expected: Option<&Value>, distribution: Option<&str>) -> Result<Value> {
        let op = action.strip_prefix("terminal-").unwrap_or("");
        if matches!(op, "attach" | "close") {
            ensure!(
                weviar_core::identity::hex_id(sid, 16),
                "终端会话 ID 无效。"
            );
        }
        let sid = if matches!(op, "attach" | "close") {
            sid
        } else {
            ""
        };
        let command = if id == "local" {
            ensure!(!op.is_empty(), "请选择已获访问授权的节点。");
            if op != "attach" {
                return components::local_terminal(op, sid);
            }
            let mut args = vec![
                components::terminal_program()?
                    .to_string_lossy()
                    .into_owned(),
                op.into(),
            ];
            if !sid.is_empty() {
                args.push(sid.into());
            }
            args
        } else {
            let (token, peer) = self.peers.selected_peer(id, expected)?;
            let user = str_field(&peer, "ssh_user")?;
            let node = &peer["result"]["node"];
            if op.is_empty() {
                let mut command = self.peers.ssh(id, user, &token)?;
                if let Some(distribution) = distribution {
                    ensure!(node["platform"] == "windows" && node["capabilities"].as_array().is_some_and(|caps|
                        caps.iter().any(|cap| cap == terminal_shell::WSL_CAPABILITY)), "目标设备尚未提供 WSL 终端选择。");
                    command.push(terminal_shell::ssh_command(distribution)?);
                }
                return components::open_terminal(&command);
            }
            ensure!(
                node["capabilities"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == "terminal.sessions")),
                "对端尚未公布终端会话服务。"
            );
            if op != "attach" && node["control_version"] == 1 {
                return manage::invoke(
                    self,
                    id,
                    action,
                    &if op == "close" {
                        json!({"session_id":sid})
                    } else {
                        json!({})
                    },
                    &json!(token),
                );
            }
            let mut args = self.peers.ssh(id, user, &token)?;
            if op != "attach" {
                args.truncate(args.len() - 2);
                args.extend(["-n".into(), "-T".into(), "peer".into()]);
            }
            let tail = if sid.is_empty() {
                op.to_string()
            } else {
                format!("{op} {sid}")
            };
            args.push(match node["platform"].as_str(){
                Some("windows")=>format!(r#"powershell.exe -NoLogo -NoProfile -NonInteractive -Command "& (Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'ClaudeWorkbench\terminal\workbench-terminal.exe') {tail}""#),
                Some("linux"|"darwin")=>format!(r#"exec "$HOME/.local/share/claude-workbench/terminal/workbench-terminal" {tail}"#),_=>bail!("未识别对端终端平台。")
            });
            args
        };
        if op == "attach" {
            components::open_terminal(&command)
        } else {
            components::terminal_command(&command, op)
        }
    }
}
enum ReceiverAction {
    Restore(u16),
    Enable(u16),
    Disable,
    Switch(u16),
}
impl runtime::Host for Node {
    fn native_member(&self, id: &str, connection: &str) -> Result<Option<mesh::MemberRef>> {
        let (_, entry) = self.peers.selected_peer(id, Some(&json!(connection)))?;
        if !entry["ssh_user"].is_null() || entry["native_access"].is_null() { return Ok(None); }
        let member = mesh::MemberRef { endpoint:id.into(),
            member:entry["mesh_member"].as_str().context("原生成员缺少身份。")?.into(),
            incarnation:entry["mesh_incarnation"].as_str().context("原生成员缺少入域代次。")?.into() };
        ensure!(mesh::member_active(&self.state, &member)?,
            "原生成员已撤权。");
        Ok(Some(member))
    }
    fn native_control(&self,id:&str,connection:&str,request_id:&str,operation:Value)->Result<Value> {
        use weviar_core::rpc::{ErrorCode,RpcError};
        let member = runtime::Host::native_member(self,id,connection)
            .and_then(|member|member.context("目标不是已授权的原生成员。"))
            .map_err(|error|crate::storage::native_client::before_submit(ErrorCode::MemberRevoked,error))?;
        let result = self.peers.native_request(&member,connection,request_id,operation)?;
        let current=runtime::Host::native_member(self,id,connection)
            .map_err(|error|RpcError::unknown(ErrorCode::MemberRevoked,error.to_string()))?;
        if current.as_ref()!=Some(&member) {
            return Err(RpcError::unknown(ErrorCode::MemberRevoked,
                "原生连接已变化，执行结果须查询原请求回执。").into());
        }
        Ok(result)
    }
    fn native_read(&self,id:&str,connection:&str,object:&Value,length:u64)->Result<Vec<u8>> {
        let member = runtime::Host::native_member(self,id,connection)?.context("目标不是原生存储成员。")?;
        let result = crate::storage::native_peer::read_bytes(&self.state,member.clone(),object,length)?;
        ensure!(runtime::Host::native_member(self,id,connection)?.as_ref()==Some(&member),"存储授权已变化。");
        Ok(result)
    }
    fn device(&self) -> Value {
        let v = self.device();
        let live = self.lifecycle.lock().unwrap().endpoint.clone();
        let endpoint = if live.is_empty() {
            v["endpoint"].as_str().unwrap_or("")
        } else {
            &live
        };
        json!({"endpoint":endpoint,"name":v["name"].as_str().filter(|s|!s.is_empty()).unwrap_or(&self.hostname),"platform":platform()})
    }
    fn peers(&self) -> Result<Vec<runtime::Peer>> {
        Ok(self.peers.storage_peers())
    }
    fn ssh(&self, id: &str, token: &str) -> Result<Vec<String>> {
        let (_, peer) = self.peers.pairing(id)?;
        self.peers.ssh(id, str_field(&peer, "ssh_user")?, token)
    }
    fn mkdir_on_peer(&self, id: &str, connection: &str, parent: &str, name: &str) -> Result<()> {
        manage::invoke(self, id, "storage-mkdir", &json!({"parent":parent, "name":name}), &json!(connection))?;
        Ok(())
    }
    fn resource_member(&self)->Result<Option<storage::reservation::MemberRef>>{
        if mesh::domain(&self.state)?.is_none(){return Ok(None);}
        Ok(Some(storage::reservation::MemberRef::local(&self.state)?))
    }
    fn resource_supported(&self,peer:&runtime::Peer)->Result<bool>{
        let (generation,entry)=self.peers.pairing(&peer.endpoint)?;
        ensure!(generation==peer.connection,"设备连接已变化。");
        let info=entry["result"].get("node").filter(|v|v.is_object()).unwrap_or(&entry["last_node"]);
        Ok(info["capabilities"].as_array().is_some_and(|caps|caps.iter().any(|v|v=="storage.resource-lease.v1")))
    }
    fn resource_path_proof(&self,peer:&runtime::Peer)->Result<bool>{
        let (generation,entry)=self.peers.pairing(&peer.endpoint)?;
        ensure!(generation==peer.connection,"设备连接已变化。");
        let info=entry["result"].get("node").filter(|v|v.is_object()).unwrap_or(&entry["last_node"]);
        Ok(info["capabilities"].as_array().is_some_and(|caps|caps.iter().any(|v|v=="storage.path-proof.v1")))
    }
    fn connect_ahead(&self,endpoint:&str){
        let (Some(node),id)=(self.this.upgrade(),endpoint.to_owned()) else{return;};
        let Ok((generation,entry))=self.peers.pairing(&id) else{return;};
        if self.peers.control_open(&id,entry["ssh_user"].as_str().unwrap_or(""),&generation){return;}
        // A small read opens the shared channel. The request that needs it
        // waits for this connection instead of starting its own afterwards.
        thread::spawn(move||{let _=manage::invoke(node.as_ref(),&id,"task-management-list",&json!({}),&json!(generation));});
    }
    fn resource_peer(&self,peer:&runtime::Peer,op:&str,params:&Value)->Result<Value>{
        manage::invoke(self,&peer.endpoint,op,params,&json!(peer.connection))
    }
    fn authorize_copy(
        &self,
        bindings: &[(String, String)],
        start: impl FnOnce() -> Result<Value>,
    ) -> Result<Value> {
        let mut l = self.lifecycle.lock().unwrap();
        ensure!(
            !self.exit.load(Ordering::Acquire) && !self.transition(&mut l, true)?,
            "节点正在退出或安装更新。"
        );
        self.peers.with_pairings(bindings, start)
    }
}
impl manage::Host for Node {
    fn ai_inference(&self,p:&Value)->Result<Value>{self.receive_inference(p)}
    fn claude_diagnostic(&self) -> Value {
        let discovery = self.claude.value();
        let agents = self.agents.value();
        if self.claude.manual_refresh_in_progress() {
            json!({"label":"正在重新检测 Claude Code","checking":true})
        } else if discovery["ready"] != true {
            json!({"label":discovery["label"],"message":discovery["message"]})
        } else if agents["claude"] == true {
            Value::Null
        } else if let Some(reason) = agents["claude_error"].as_str() {
            json!({"label":"控制台连接验证失败","message":reason})
        } else {
            json!({"label":"等待验证控制台连接","checking":true})
        }
    }
    fn state(&self) -> &Path {
        &self.state
    }
    fn app(&self) -> &Path {
        &self.app
    }
    fn local(&self) -> Result<Value> {
        Node::local(self)
    }
    fn project_agent(&self, action: &str, params: &Value) -> Result<Value> {
        project_agents::dispatch(self, action, params)
    }
    fn github_owner(&self, params: &Value) -> Result<Value> {
        let base = self.component_target("local", capabilities::CLAUDE)?.owner_url.context("控制台缺少独立 owner 入口。")?;
        let state = components::claude_state(&self.state)?;
        let token: String = serde_json::from_reader(fs::File::open(state.join("github-owner.json"))
            .context("当前 Claude 组件不支持执行账户事件访问，请更新节点")?)?;
        capabilities::owner_component_post(&base, "/api/github-owner", "X-Wevia-Github-Owner",
            &token, params, Duration::from_secs(35)).map_err(anyhow::Error::msg)
    }
    fn management_confirmed(&self, id: &str, generation: &str, timing: Value) {
        self.peers.confirmed(id, generation, "management", timing);
    }
    fn manage_state(&self) -> Value {
        let device = self.device();
        let life = self.lifecycle.lock().unwrap();
        json!({"custom_name":device["name"].as_str().unwrap_or(""),
            "port":life.port,"running":life.running,"ssh_enabled":life.enabled,"busy":life.busy,"message":life.message})
    }
    fn operate(&self, r: &Value) -> Result<Value> {
        Node::operate(self, r)
    }
    fn owned_storage(&self,r:&Value)->Result<Value>{
        if r["action"]=="storage-status" {return self.with_starting_copies(self.storage.operate(self,r)?);}
        match self.copy_access(r)? {None=>self.storage.operate(self,r),Some(reply)=>Ok(reply)}
    }
    fn update_distributions(&self)->Value{self.distributions_snapshot()}
    fn terminal(&self, id: &str, a: &str, sid: &str) -> Result<Value> {
        Node::terminal(self, id, a, sid, None, None)
    }
    fn snapshots(&self) -> &manage::Snapshots {
        &self.management
    }
    fn refresh_agents(&self) {
        self.probe(true, true);
    }
    fn after_agent_job(&self) -> Box<dyn FnOnce() + Send> {
        let weak = self.this.clone();
        Box::new(move || {
            if let Some(node) = weak.upgrade() {
                node.management.invalidate_agents();
                node.probe(true, true);
            }
        })
    }
    fn manage_resources(&self, force: bool) -> Result<Value> {
        Ok(self.resources(force))
    }
    fn manage_peers(&self) -> Vec<Value> {
        self.peers.peer_rows()
    }
    fn manage_flags(&self) -> Result<(bool, bool)> {
        let mut l = self.lifecycle.lock().unwrap();
        Ok((self.transition(&mut l, false)?, self.copying()?))
    }
    fn manage_peer(&self, id: &str) -> Result<Option<(Value, Value)>> {
        Ok(self.peers.pairing(id).ok().map(|(t, p)| (p, json!(t))))
    }
    fn manage_control(&self, id: &str, user: &str, t: &Value, p: &Value) -> Result<(u16, Value, Value)> {
        self.peers
            .control(id, user, t.as_str().context("设备连接标识无效。")?, p)
    }
    fn manage_ssh(&self, id: &str, user: &str, t: &Value) -> Result<Vec<String>> {
        self.peers.ssh(id, user, t.as_str().context("设备连接标识无效。")?)
    }
    fn manage_pair(&self, op: &str, p: &Value) -> Result<Value> {
        let action = if op == "pair-save" { "save" } else { "forget" };
        self.change_pair(&json!({"action":action,"endpoint":str_field(p,"peer")?,"name":p["name"],"ssh_user":p["ssh_user"]}),Some(&p["connection"]))
    }
    fn manage_port(&self, port: u16) -> Result<Value> {
        let (running, old, generation) = {
            let mut l = self.lifecycle.lock().unwrap();
            self.idle(&mut l)?;
            if !l.enabled && (!l.running || self.mesh_mode.load(Ordering::Acquire)) {
                let mut receiver = self.receiver.lock().unwrap();
                super::write_json(
                    &self.state.join("receiver.json"),
                    &json!({"enabled":false,"port":port,"member_gateway":self.mesh_mode.load(Ordering::Acquire)}),
                )?;
                receiver.port = port;
                l.port = port;
                l.generation = l.generation.wrapping_add(1);
                return Ok(json!({"accepted":true,"message":"已保存转发端口，接入仍然关闭。"}));
            }
            if l.running && port == l.port {
                return Ok(accepted());
            }
            (l.running, l.port, l.generation)
        };
        fn keys(port: u16) -> Result<HashSet<(String, String)>> {
            let bytes = transport::scan_local_host_keys(port, 6)?;
            let set: HashSet<_> = String::from_utf8_lossy(&bytes)
                .lines()
                .filter_map(|l| {
                    let mut cols = l.split_whitespace();
                    let host = cols.next()?;
                    if host.starts_with('#') {
                        return None;
                    }
                    let k = cols.next()?;
                    let v = cols.next()?;
                    cols.next()
                        .is_none()
                        .then(|| (k.to_string(), v.to_string()))
                })
                .collect();
            ensure!(!set.is_empty(), "未能读取 SSH 主机密钥。");
            Ok(set)
        }
        let new = keys(port)?;
        if running {
            ensure!(
                keys(old)?.is_subset(&new),
                "无法确认新旧端口提供相同的 SSH 主机密钥。"
            );
        }
        let mut l = self.lifecycle.lock().unwrap();
        self.idle(&mut l)?;
        ensure!(
            l.generation == generation && l.running == running && l.port == old,
            "接入状态已变化，请刷新后重试。"
        );
        self.receiver_job(&mut l, ReceiverAction::Switch(port));
        Ok(accepted())
    }
    fn manage_power(&self, action: &str) -> Result<Value> {
        let mut l = self.lifecycle.lock().unwrap();
        self.idle(&mut l)?;
        manage::start_job(&self.app, &self.state, "power", action, || {})
    }
}
mod dispatch;
#[cfg(windows)]
mod autostart;
mod cloud_route;
mod wsl_storage;
mod update_distribution;
mod operations;
mod notices;
mod copies;
mod workspace_context;
mod project_agents;
mod membership;
mod native;
mod native_storage;
mod messages;
mod native_android;

impl capabilities::Host for &Node {
    fn native_catalog(&self) -> bool { true }
    fn catalog_devices(&mut self) -> std::result::Result<Vec<Value>, String> {
        operations::snapshot(self).map_err(|e| e.to_string())
    }
    fn native_operation(&mut self, id: &str, args: &Value) -> std::result::Result<Value, String> {
        operations::invoke(self, id, args).map_err(|e| e.to_string())
    }
    fn devices(&mut self) -> std::result::Result<Value, String> {
        operations::snapshot(self).map(|rows| json!(rows.into_iter().map(|row| json!({
            "id":row["id"], "name":row["name"], "platform":row["platform"], "capabilities":row["capabilities"]
        })).collect::<Vec<_>>())).map_err(|e| e.to_string())
    }
    fn component(&mut self, device: &Value, cap: &str) -> std::result::Result<capabilities::Component, String> {
        self.component_target(device.as_str().ok_or("设备 ID 无效。")?, cap)
            .map_err(|e| e.to_string())
    }
}
