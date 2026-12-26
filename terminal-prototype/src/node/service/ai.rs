//! Account-bound assistant. Both provider calls and side effects are checked here.
use super::*;
use std::collections::BTreeMap;
use weviar_agent::{Access, Host, Runtime as Assistant};
mod delegate;
mod diagnostics;
mod sessions;
mod settings;
mod sharing;
mod vault;
pub(super) use delegate::Worker;

fn directory() -> &'static [Value] {
    static ROWS: std::sync::OnceLock<Vec<Value>> = std::sync::OnceLock::new();
    ROWS.get_or_init(||{
        let mut rows=capabilities::ai_catalog().to_vec();
        // These are local panel intents, never public MCP methods. Membership
        // changes always come back to the panel for a specific user decision.
        for (op,description,keys) in [
            ("refresh-resources","刷新本机与成员资源状态",""),
            ("detect-claude","重新检测本机 Claude Code 控制台，未完成前不能视为已恢复",""),
            ("set-autostart","Windows 登录时自动启动本机节点","enabled"),
            ("mesh-create","在本机创建织域",""),
            ("mesh-join-request","生成本机入域申请码，申请码只在面板显示",""),
            ("mesh-accept","接纳申请码对应的新成员","code"),
            ("mesh-leave","本机退出当前织域",""),
            ("mesh-retire","退役指定代次的织域成员","endpoint member incarnation"),
            ("mesh-native-enable","启用手机原生接入",""),
            ("mesh-enable-shared-admin","请求安装 Windows SSH 授权助手",""),
        ]{
            if !cfg!(windows) && matches!(op,"set-autostart"|"mesh-enable-shared-admin"){continue}
            let id=format!("panel.local.{op}");
            let required=keys.split_whitespace().collect::<Vec<_>>();
            let mut props=json!({});
            for k in &required{props[*k]=json!({"type":if *k=="enabled"{"boolean"}else{"string"}})}
            rows.push(json!({"id":id,"description":description,"confirm":op.starts_with("mesh-"),
                "annotations":{"readOnlyHint":false,"destructiveHint":op.starts_with("mesh-")},
                "inputSchema":{"type":"object","properties":props,"required":required,"additionalProperties":false}}));
        }
        rows
    })
}
fn lookup(id: &str) -> Option<&'static Value> {
    directory().iter().find(|row| row["id"] == id)
}
fn schema(id: &str) -> Option<Value> {
    if id.starts_with("panel.") {
        lookup(id).cloned()
    } else {
        capabilities::ai_schema(id)
    }
}

#[derive(Default)]
struct Policy {
    grants: BTreeMap<String, String>,
    events: bool,
}

impl Policy {
    fn from_profile(p: &settings::Profile) -> Self {
        let mut grants = p.grants.clone();
        if p.devices {
            for id in ["device.directory.list", "device.directory.get"] {
                grants.insert(id.into(), "allow".into());
            }
        }
        if p.projects {
            grants.insert("project.workspace.list".into(), "allow".into());
        }
        Self {
            grants,
            events: p.events,
        }
    }
    fn mode(&self, row: &Value) -> Access {
        match self
            .grants
            .get(row["id"].as_str().unwrap())
            .map(String::as_str)
        {
            Some("ask") => Access::Ask,
            Some("allow") if row["confirm"] == true => Access::Ask,
            Some("allow") if row["annotations"]["readOnlyHint"] == true => Access::Read,
            Some("allow") => Access::Write,
            _ => Access::Deny,
        }
    }
    fn tools(&self) -> Vec<Value> {
        let mut tools = Vec::new();
        // Keep high-frequency entry points small. Everything else is discoverable.
        for id in [
            "device.directory.list",
            "device.directory.get",
            "project.workspace.list",
        ] {
            if !self.grants.contains_key(id) {
                continue;
            }
            let t = schema(id).unwrap();
            tools.push(json!({"type":"function","function":{"name":t["direct_tool"],"description":lookup(id).unwrap()["description"],"parameters":t["inputSchema"]}}));
        }
        if !self.grants.is_empty() {
            let groups = self
                .grants
                .keys()
                .map(|id| id.rsplit_once('.').unwrap().0)
                .collect::<std::collections::BTreeSet<_>>();
            let names = groups.into_iter().collect::<Vec<_>>().join(", ");
            for (name,description) in [
                ("list_capabilities",format!("按目标和用途搜索已授权操作，支持 device、group、available_only。detail=schema 可直接获取参数，无需逐个查。分组：{names}")),
                ("describe_capability","一次描述一个 id、一组 group 或多个 ids（最多 20 个），已知参数无需重复查询。".into()),
            ]{
                tools.push(json!({"type":"function","function":{"name":name,"description":description,"parameters":capabilities::ai_discovery_schema(name)}}));
            }
            if self.grants.keys().any(|k| {
                !matches!(
                    k.as_str(),
                    "device.directory.list" | "device.directory.get" | "project.workspace.list"
                )
            }) {
                let mut props = json!({"id":{"type":"string"},"arguments":{"type":"object"}});
                if self.events && self.allowed_read("task.record.get") {
                    props["follow_task"] = json!({"type":"boolean","description":"需要等待结果时设为 true，单独提交复制、Codex、后台命令、GitHub 监听或 Agent 安装任务。直接按原回执跟进，结束或需要输入时继续。"});
                }
                tools.push(json!({"type":"function","function":{"name":"call_capability","description":"按规范 id 执行已授权操作。arguments 使用其 inputSchema，保留节点、连接和任务引用。","parameters":{"type":"object","properties":props,"required":["id","arguments"],"additionalProperties":false}}}));
            }
            self.add_inspections(&mut tools);
            tools.extend(self.session_tools());
        }
        tools
    }
}

impl std::ops::Deref for PanelHost {
    type Target = Policy;
    fn deref(&self) -> &Policy {
        &self.policy
    }
}
struct PanelHost {
    node: Arc<Node>,
    revision: String,
    policy: Policy,
    workers: Vec<String>,
}
impl PanelHost {
    fn create(node: &Arc<Node>, settings: &settings::Settings) -> Result<Self> {
        let p = settings
            .selected()
            .context("还没有可用的模型配置，请在「设置 → 中控 AI」里填写并保存。")?;
        if let Some(s) = &p.share {
            s.check(node)?
        }

        Ok(Self {
            node: node.clone(),
            revision: settings.runtime_revision().to_string(),
            policy: Policy::from_profile(p),
            workers: p
                .share
                .as_ref()
                .map(|s| s.hosts())
                .unwrap_or_else(|| p.workers.clone()),
        })
    }
    fn operation(&self, name: &str, args: &Value) -> Option<&'static Value> {
        if name == "call_capability" {
            lookup(args["id"].as_str()?)
        } else {
            directory().iter().find(|row| row["direct_tool"] == name)
        }
    }

    fn device(&self, id: &str) -> Result<Value> {
        mcp::snapshot(&self.node)?
            .into_iter()
            .find(|row| row["id"] == id || (id == "local" && row["local"] == true))
            .context("设备已不在当前目录中")
    }
    fn bound(&self, device: &str) -> Result<Value> {
        let row = self.device(device)?;
        ensure!(
            row["local"] == true || (row["member"].is_string() && row["incarnation"].is_string()),
            "等待对象必须是有效成员"
        );
        Ok(json!([
            row["id"],
            row["member"],
            row["incarnation"],
            row["ssh_account"]
        ]))
    }
    fn execute(&self, id: &str, args: &Value) -> Result<Value> {
        if let Some(action) = id.strip_prefix("panel.local.") {
            let entry = lookup(id).context("未知面板操作")?;
            let props = entry["inputSchema"]["properties"].as_object().unwrap();
            ensure!(
                args.as_object().is_some_and(|a| a.len() == props.len())
                    && props.iter().all(|(k, p)| if p["type"] == "boolean" {
                        args[k].is_boolean()
                    } else {
                        args[k].is_string()
                    }),
                "面板参数不匹配"
            );
            let mut request = args.clone();
            request["action"] = json!(action);
            return self.node.operate(&request);
        }
        let mut node = self.node.as_ref();
        let reply=capabilities::rpc(&mut node,&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"call_capability","arguments":{"id":id,"arguments":args},"_meta":{"wevia/resultMode":"structured"}
        }}),&self.node.version).context("未收到能力响应")?;
        let result = &reply["result"];
        ensure!(
            reply["error"].is_null() && result["isError"] != true,
            "{}",
            result["content"][0]["text"]
                .as_str()
                .or_else(|| reply["error"]["message"].as_str())
                .unwrap_or("能力调用失败")
        );
        let mut value = result
            .get("structuredContent")
            .unwrap_or(&result["content"])
            .clone();
        // Only accept media validated and emitted by the MCP image adapter.
        if let Some(object) = value.as_object_mut() {
            object.remove("_weviar_images");
            let images: Vec<_> = result["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["type"] == "image")
                .collect();
            if !images.is_empty() {
                if object.get("encoding").is_some_and(|v| v == "base64") {
                    object.remove("data");
                }
                object.insert("_weviar_images".into(), json!(images));
            }
        }
        Ok(value)
    }
}
impl Host for PanelHost {
    fn validate_image(&self, url: &str) -> Result<()> {
        capabilities::validate_image_url(url)
    }
    fn environment(&self) -> Value {
        if !self.allowed_read("device.directory.list") {
            return Value::Null;
        }
        let Ok(rows) = mcp::snapshot(&self.node) else {
            return Value::Null;
        };
        let devices: Vec<_> = rows
            .iter()
            .filter(|r| r["local"] == true || r["reachable"] == true)
            .take(16)
            .map(|r| json!({"name":r["name"],"origin":r["local"]}))
            .collect();
        json!({"online_sample":devices,"events":self.events})
    }
    fn focus(&self, input: &str) -> Option<String> {
        if !self.allowed_read("device.directory.list") {
            return None;
        }
        diagnostics::focus(&mcp::snapshot(&self.node).ok()?, input)
    }
    fn authority(&self) -> Result<Value> {
        let member = mesh::current_profile(&self.node.state)?;
        Ok(json!({"account":self.node.owner,"member":member.as_ref().map(mesh::MemberRef::from)}))
    }
    fn preflight(&self, name: &str, args: &Value) -> Result<()> {
        let row = self.operation(name, args).context("未知操作")?;
        let id = row["id"].as_str().context("能力 ID 无效")?;
        let params = &*mcp::resolve(&self.node, &args["arguments"])?;
        if args["follow_task"] == true {
            ensure!(
                self.events && self.allowed_read("task.record.get"),
                "自动跟进需要事件等待与持续的任务查询权限"
            );
            ensure!(
                matches!(
                    id,
                    "storage.transfer.start"
                        | "agent.codex.submit"
                        | "terminal.background.start"
                        | "event.github.watch"
                        | "device.component.agent_cli"
                ),
                "该操作不支持自动跟进"
            );
        }
        let definition = schema(id).context("未知操作")?;
        capabilities::ai_validate(params, &definition["inputSchema"])
            .map_err(anyhow::Error::msg)?;
        // Only a new local request can be ruled out before submission.
        // Existing receipts remain readable after a worker is removed.
        if id == "terminal.background.start"
            && self.device(params["device"].as_str().unwrap_or("local"))?["local"] == true
            && super::super::components::bin(&self.node.app, "workbench").is_err()
        {
            let request = params["request_id"].as_str().context("缺少后台任务 ID")?;
            ensure!(
                crate::terminal_agent::job_dir(request)?.join("status.json").try_exists()?,
                "当前执行账户缺少 Workbench 工作进程组件，命令未提交"
            );
        }
        if let Some(device) = params["device"].as_str().filter(|v| *v != "local") {
            if definition["inputSchema"]["properties"]
                .get("connection")
                .is_some()
                && row["annotations"]["readOnlyHint"] != true
            {
                let target = self.device(device)?;
                if target["local"] != true {
                    ensure!(
                        params["connection"].is_string()
                            && params["connection"] == target["connection"],
                        "请先查询当前设备连接代次，再使用最新 connection"
                    );
                }
            }
        }
        Ok(())
    }
    fn recover(&self, name: &str, args: &Value) -> Option<Value> {
        if self.validate().is_err() || self.mode(lookup("task.record.get")?) != Access::Read {
            return None;
        }
        let p = &*mcp::resolve(&self.node, &args["arguments"]).ok()?;
        let request = p["request_id"].as_str()?;
        let (kind, id) = match self.operation(name, args)?["id"].as_str()? {
            "agent.codex.submit" => ("codex", format!("codex_{request}")),
            "event.github.watch" => ("github", format!("github_{request}")),
            "terminal.background.start" => ("command", request.to_owned()),
            _ => return None,
        };
        let device = self.device(p["device"].as_str()?).ok()?;
        if device["local"] != true
            && (p["connection"].is_null() || p["connection"] != device["connection"])
        {
            return None;
        }
        let task = json!({"kind":kind,"id":id,"owner_device":device["id"],"owner_account":device["ssh_account"]});
        let reply = self
            .execute("task.record.get", &json!({"task":task}))
            .ok()?;
        (reply["task"]["id"] == id
            && reply["task"]["owner_account"] == task["owner_account"]
            && reply["task"]["owner_device"] == task["owner_device"])
            .then_some(reply)
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.node.exit.load(Ordering::Acquire) && !self.node.stopping.load(Ordering::Acquire),
            "节点正在停止"
        );
        let current = settings::Settings::load(&self.node.state.join("ai/settings.json"))?;
        if let Some(share) = current.selected().and_then(|p| p.share.as_ref()) {
            share.check(&self.node)?
        }
        ensure!(
            current.runtime_revision() == self.revision,
            "中控 AI 的设置或权限已变化，请按当前授权恢复"
        );
        Ok(())
    }
    fn tools(&self) -> Vec<Value> {
        self.policy.tools()
    }
    fn access(&self, name: &str, args: &Value) -> Access {
        if self.can_inspect(name) || (name == "find_sessions" && self.can_find()) {
            return Access::Read;
        }
        self.operation(name, args)
            .map_or(Access::Deny, |row| self.mode(row))
    }
    fn call(&self, name: &str, args: Value) -> Result<Value> {
        self.validate()?;
        if matches!(name, "list_capabilities" | "describe_capability") {
            if args.get("device").is_some() || args["available_only"] == true {
                ensure!(
                    self.allowed_read("device.directory.get"),
                    "按设备筛选需要持续的设备查询权限"
                );
            }
            return capabilities::ai_discover(
                &mut self.node.as_ref(),
                name,
                &args,
                directory(),
                |id| self.grants.contains_key(id),
            )
            .map_err(anyhow::Error::msg);
        }
        if name == "find_sessions" {
            return self.find_sessions(&args);
        }
        if self.can_inspect(name) {
            return self.inspect(name, &args);
        }
        let row = self
            .operation(name, &args)
            .filter(|r| self.mode(r) != Access::Deny)
            .context("未授权的工具")?;
        let parameters = if name == "call_capability" {
            &args["arguments"]
        } else {
            &args
        };
        ensure!(parameters.is_object(), "工具参数无效");
        let result = self.execute(row["id"].as_str().unwrap(), parameters);
        if row["annotations"]["readOnlyHint"] == true {
            return Ok(result.unwrap_or_else(|e| json!({"error":e.to_string()})));
        }
        result
    }
    fn bind_condition(&self, args: &Value) -> Result<Value> {
        if args["kind"] == "session" {
            return self.bind_session(args);
        }
        if args["kind"] == "agent_ready" {
            return self.bind_agent(args);
        }
        let (op, device) = if args["kind"] == "task" {
            ("task.record.get", args["task"]["owner_device"].as_str())
        } else {
            ("device.directory.get", args["device"].as_str())
        };
        ensure!(
            self.mode(lookup(op).unwrap()) == Access::Read,
            "等待事件需要持续的对应查询权限"
        );
        let mut condition = args.clone();
        condition["identity"] = self.bound(device.context("缺少目标设备")?)?;
        if args["kind"] == "task" {
            let task = &args["task"];
            let spec = schema(op).context("缺少任务查询定义")?;
            capabilities::ai_validate(&json!({"task":task}), &spec["inputSchema"])
                .map_err(anyhow::Error::msg)?;
            ensure!(
                task["owner_account"] == condition["identity"][3],
                "原任务账户与当前设备账户不一致"
            );
            if task.get("owner_member").is_some() || task.get("owner_incarnation").is_some() {
                ensure!(
                    task["owner_member"].is_string()
                        && task["owner_incarnation"].is_string()
                        && task["owner_member"] == condition["identity"][1]
                        && task["owner_incarnation"] == condition["identity"][2],
                    "原任务的成员身份已变化"
                );
            }
            ensure!(
                (task["kind"] == "management") == task["category"].is_string(),
                "管理任务须保留 category，其他任务不应携带该字段"
            );
        }
        Ok(condition)
    }
    fn condition(&self, c: &Value) -> Result<Option<Value>> {
        self.validate()?;
        ensure!(
            self.bind_condition(c)?["identity"] == c["identity"],
            "等待对象的身份已变更"
        );
        if c["kind"] == "session" {
            return self.session_condition(c);
        }
        if c["kind"] == "agent_ready" {
            return self.agent_ready(c);
        }
        if c["kind"] == "online" {
            let row = self.device(c["device"].as_str().unwrap())?;
            return Ok((row["reachable"] == true).then(
                || json!({"online":true,"device":row["id"],"connection":row["connection"]}),
            ));
        }
        let result = self.execute("task.record.get", &json!({"task":c["task"]}))?;
        let phase = result["phase"]
            .as_str()
            .or_else(|| result["record"]["state"].as_str())
            .unwrap_or("");
        Ok(matches!(
            phase,
            "completed"
                | "complete"
                | "done"
                | "success"
                | "succeeded"
                | "failed"
                | "error"
                | "cancelled"
                | "canceled"
                | "exited"
                | "stopped"
                | "timed_out"
                | "question"
                | "waiting_input"
        )
        .then(|| json!({"task":c["task"],"phase":phase})))
    }
    fn candidates(&self) -> Vec<String> {
        delegate::candidates(&self.node, &self.workers)
    }
    fn remote(
        &self,
        worker: &str,
        request: &weviar_agent::Inference,
        emit: &mut dyn FnMut(&str),
    ) -> Result<Value> {
        delegate::submit(self, worker, request, emit)
    }
}
impl Node {
    fn assistant(&self) -> Result<Arc<Assistant>> {
        let mut slot = self.ai.lock().map_err(|_| anyhow::anyhow!("中控不可用"))?;
        if slot.is_none() {
            let dir = self.state.join("ai");
            crate::node::private_directory(&dir)?;
            *slot = Some(Assistant::open(&dir.join("sessions.sqlite3"))?);
        }
        Ok(slot.clone().unwrap())
    }
    fn assistant_settings(&self, mut data: Value) -> Value {
        data["catalog"] = json!(directory());
        data["members"] = delegate::choices(self);
        data
    }
    pub(crate) fn ai_request(self: &Arc<Self>, v: &Value) -> Result<Value> {
        let op = v["op"].as_str().context("缺少中控操作。")?;
        ensure!(op != "wake", "内部事件不可手动提交");
        let dir = self.state.join("ai");
        crate::node::private_directory(&dir)?;
        let path = dir.join("settings.json");
        if matches!(op, "save" | "delete" | "use-profile") {
            return Ok(self.assistant_settings(sharing::save(self, v)?));
        }
        let failed = if op == "sync" {
            sharing::sync(self)?
        } else {
            0
        };
        let mut config = Value::Null;
        let host;
        if matches!(op, "get" | "list" | "stop" | "resolve-stop") {
            host = PanelHost {
                node: self.clone(),
                revision: String::new(),
                policy: Policy::default(),
                workers: vec![],
            };
        } else {
            let guard = self.ai.lock().map_err(|_| anyhow::anyhow!("中控不可用"))?;
            let mut settings = settings::Settings::load(&path)?;
            settings.migrate(&path)?;
            match op {
                "settings" | "sync" => {
                    sharing::reconcile(self, &mut settings, &path)?;
                    drop(guard);
                    let mut public = self.assistant_settings(settings.public());
                    if op == "sync" {
                        public["failed"] = json!(failed)
                    }
                    return Ok(public);
                }
                "models" | "probe" => {
                    drop(guard);
                    return settings.preview(self, v);
                }
                _ => {
                    if v.get("revision").is_some() && v["revision"] != settings.runtime_revision() {
                        settings.check(v)?
                    }
                    if settings.selected().is_none()
                        && settings.profiles.iter().any(|p| p.share.is_some())
                    {
                        bail!("请在中控首页选择要使用的共享模型");
                    }
                    host = PanelHost::create(self, &settings)?;
                    // Pin only the chosen service ID on first use. Discovery of another
                    // provider must not invalidate this turn, its approvals or its waits.
                    if op == "start" && settings.active.is_empty() {
                        let before = settings.clone();
                        settings.active = settings.selected().unwrap().id.clone();
                        settings.sync_write(&path, &before)?;
                    }
                    config = settings.selected().unwrap().config(
                        !op.starts_with("memory-") && !matches!(op, "append" | "tool-detail"),
                    )?;
                    config["revision"] = json!(settings.runtime_revision());
                }
            }
        }
        let mut result = self.assistant()?.request(v, Arc::new(host), config)?;
        if op == "list" && path.exists() {
            result["revision"] = json!(settings::Settings::load(&path)?.revision);
        }
        Ok(result)
    }

    pub(super) fn ai_tick(&self) {
        if !self.ai_worker.due() {
            return;
        }
        if let Ok(mut last) = self.ai_worker.last_sync.lock() {
            if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(45))
                && !self.ai_worker.syncing.swap(true, Ordering::AcqRel)
            {
                *last = Some(Instant::now());
                if let Some(node) = self.this.upgrade() {
                    thread::spawn(move || {
                        let _ = sharing::sync(&node);
                        node.ai_worker.syncing.store(false, Ordering::Release);
                    });
                }
            }
        }
        if !self.state.join("ai/sessions.sqlite3").exists() {
            self.ai_worker.scanning.store(false, Ordering::Release);
            return;
        }
        let Some(node) = self.this.upgrade() else {
            return;
        };
        thread::spawn(move || {
            let _ = node.wake_waiters();
            node.ai_worker.scanning.store(false, Ordering::Release);
        });
    }
    fn wake_waiters(self: &Arc<Self>) -> Result<()> {
        let path = self.state.join("ai");
        let rt = self.assistant()?;
        let waiting = rt.waiting()?;
        if waiting.is_empty() {
            return Ok(());
        }
        let settings = settings::Settings::load(&path.join("settings.json"))?;
        let host = Arc::new(PanelHost::create(self, &settings)?);
        let mut cfg = settings.selected().unwrap().config(true)?;
        cfg["revision"] = json!(settings.runtime_revision());
        for (id, wait) in waiting {
            if rt.wake(&id, &wait, host.clone(), cfg.clone()).is_err() {
                rt.note_wait_error(&id, &wait)?;
            }
        }
        Ok(())
    }
    pub(super) fn receive_inference(&self, p: &Value) -> Result<Value> {
        delegate::receive(self, p)
    }
}
