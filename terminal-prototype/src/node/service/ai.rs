//! Account-bound assistant. Both provider calls and side effects are checked here.
use super::*;
use std::collections::{BTreeMap, HashMap};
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

struct Policy {
    grants: BTreeMap<String, String>,
    events: bool,
    window: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            grants: BTreeMap::new(),
            events: false,
            window: 32768,
        }
    }
}

fn tool_category(id: &str) -> u8 {
    if id.starts_with("device.") || id.starts_with("system.") {
        0
    } else if id.starts_with("terminal.") {
        1
    } else if id.starts_with("storage.") {
        2
    } else if id.starts_with("task.") {
        3
    } else if id.starts_with("project.") {
        4
    } else if id.starts_with("agent.claude.") {
        5
    } else if id.starts_with("agent.codex.") {
        6
    } else {
        7
    }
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
            window: p.window as usize,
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
        let limit = self.window / 8;
        let mut used = 0usize;
        let mut granted: Vec<&Value> = directory()
            .iter()
            .filter(|row| {
                row["direct_tool"].is_string()
                    && row["id"]
                        .as_str()
                        .is_some_and(|id| self.grants.contains_key(id))
            })
            .collect();
        granted.sort_by_key(|row| {
            let id = row["id"].as_str().unwrap_or_default();
            (tool_category(id), id.to_owned())
        });
        for row in granted {
            let id = row["id"].as_str().unwrap_or_default();
            let Some(t) = schema(id) else { continue };
            let tool = json!({"type":"function","function":{
                "name":t["direct_tool"],"description":row["description"],"parameters":t["inputSchema"]
            }});
            let cost = weviar_agent::estimate(&tool);
            if used + cost > limit {
                break;
            }
            used += cost;
            tools.push(tool);
        }
        if !self.grants.is_empty() {
            // Basic directory reads need no dispatcher when all fit. Other
            // grants may have a generic call pending from an earlier turn.
            let needs_dispatch = tools.len() < self.grants.len() || self.grants.keys().any(|id| {
                !matches!(id.as_str(),
                    "device.directory.list" | "device.directory.get" | "project.workspace.list")
            });
            let groups = self
                .grants
                .keys()
                .map(|id| id.rsplit_once('.').unwrap().0)
                .collect::<std::collections::BTreeSet<_>>();
            let names = groups.into_iter().collect::<Vec<_>>().join(", ");
            for (name,description) in [
                ("list_capabilities",format!("按目标和用途搜索已授权操作，支持 device、group、available_only。detail=schema 可直接获取参数，无需逐个查；命中不超过 5 个时直接带参数定义。分组：{names}")),
                ("describe_capability","一次描述一个 id、一组 group 或多个 ids（最多 20 个），已知参数无需重复查询。".into()),
            ]{
                tools.push(json!({"type":"function","function":{"name":name,"description":description,"parameters":capabilities::ai_discovery_schema(name)}}));
            }
            if needs_dispatch {
                let props = json!({"id":{"type":"string"},"arguments":{"type":"object"}});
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
        capability_call(&self.node, id, args)
    }
    fn fill_connection(&self, id: &str, params: &mut Value) {
        let Some(row) = lookup(id) else { return };
        if self.mode(row) == Access::Deny {
            return;
        }
        let Some(definition) = schema(id) else { return };
        let properties = definition["inputSchema"]["properties"].as_object();
        let top = row["annotations"]["readOnlyHint"] != true
            && properties.is_some_and(|p| p.get("connection").is_some());
        let locations = location_fields(&definition);
        if (!top && locations.is_empty()) || !params.is_object() {
            return;
        }
        let Ok(rows) = mcp::snapshot(&self.node) else {
            return;
        };
        if top
            && params
                .get("connection")
                .is_none_or(Value::is_null)
        {
            let connection = {
                let resolved = mcp::resolve(&self.node, params).ok();
                let view = resolved.as_deref().unwrap_or(params);
                default_connection(&rows, view)
            };
            if let Some(connection) = connection {
                if let Some(object) = params.as_object_mut() {
                    object.insert("connection".into(), json!(connection));
                }
            }
        }
        fill_location_connections(&definition, params, |source| {
            connection_for_source(&self.node, &rows, source)
        });
    }
}

fn location_fields(definition: &Value) -> Vec<String> {
    definition["inputSchema"]["properties"]
        .as_object()
        .map(|properties| {
            properties
                .iter()
                .filter(|(_, spec)| {
                    spec["type"] == "object"
                        && spec["properties"].get("source").is_some()
                        && spec["properties"].get("connection").is_some()
                })
                .map(|(name, _)| name.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn fill_location_connections(
    definition: &Value,
    params: &mut Value,
    resolve: impl Fn(&str) -> Option<String>,
) {
    for field in location_fields(definition) {
        let Some(location) = params.get_mut(&field).and_then(Value::as_object_mut) else {
            continue;
        };
        if location
            .get("connection")
            .is_some_and(|value| !value.is_null())
        {
            continue;
        }
        if location
            .get("object")
            .is_some_and(|value| !value.is_null())
        {
            continue;
        }
        let Some(source) = location
            .get("source")
            .and_then(Value::as_str)
            .filter(|source| source.starts_with("peer/"))
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(connection) = resolve(&source) else {
            continue;
        };
        location.insert("connection".into(), json!(connection));
    }
}

fn connection_for_source(node: &Node, rows: &[Value], source: &str) -> Option<String> {
    let probe = json!({"source": source});
    let resolved = mcp::resolve(node, &probe).ok()?;
    let device = resolved["source"].as_str()?.strip_prefix("peer/")?;
    default_connection(rows, &json!({"device": device}))
}

fn canonical_call(name: &str, args: &Value) -> Result<(String, Value)> {
    if name == "call_capability" {
        let id = args
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .context("缺少能力 ID")?;
        lookup(id).context("未知操作")?;
        let params = args.get("arguments").cloned().context("缺少操作参数")?;
        ensure!(params.is_object(), "工具参数必须为对象");
        return Ok((id.to_owned(), params));
    }
    if let Some(row) = directory().iter().find(|row| row["direct_tool"] == name) {
        let id = row["id"].as_str().context("能力 ID 无效")?.to_owned();
        ensure!(args.is_object(), "工具参数必须为对象");
        return Ok((id, args.clone()));
    }
    Ok((name.to_owned(), args.clone()))
}

fn call_device(v: &Value) -> Option<&str> {
    v["device"]
        .as_str()
        .or_else(|| v["owner_device"].as_str())
        .or_else(|| v["task"]["owner_device"].as_str())
}
fn device_label(rows: &[Value], device: &str) -> String {
    rows.iter()
        .find(|row| row["id"] == device || (device == "local" && row["local"] == true))
        .and_then(|row| row["name"].as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(device)
        .to_owned()
}

fn resolve_device_ref(rows: &[Value], device: &str) -> Result<String> {
    let target = diagnostics::target(rows, device, true)?;
    let id = target["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("设备缺少 ID")?;
    ensure!(id != "local", "本机尚未加入织域，无法取得真实设备 ID");
    Ok(id.to_owned())
}

fn default_connection(rows: &[Value], params: &Value) -> Option<String> {
    let device = call_device(params)?;
    if device == "local" {
        return None;
    }
    let target = diagnostics::target(rows, device, true).ok()?;
    if target["local"] == true || target["reachable"] != true {
        return None;
    }
    target["connection"]
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn check_connection(
    definition: &Value,
    read_only: bool,
    rows: &[Value],
    params: &Value,
) -> Result<()> {
    if !read_only
        && definition["inputSchema"]["properties"]
            .get("connection")
            .is_some()
    {
        if let Some(device) = call_device(params).filter(|value| *value != "local") {
            let target = diagnostics::target(rows, device, true)?;
            if target["local"] != true {
                ensure!(
                    params["connection"].is_string() && params["connection"] == target["connection"],
                    "请先查询当前设备连接代次，再使用最新 connection"
                );
            }
        }
    }
    for field in location_fields(definition) {
        let Some(location) = params.get(&field).filter(|value| value.is_object()) else {
            continue;
        };
        if location.get("object").is_some_and(|value| !value.is_null()) {
            continue;
        }
        let Some(peer) = location["source"].as_str().and_then(|source| source.strip_prefix("peer/")) else {
            continue;
        };
        if location["connection"].is_null() {
            continue;
        }
        let target = diagnostics::target(rows, peer, true)?;
        if target["local"] != true {
            ensure!(
                location["connection"].is_string()
                    && location["connection"] == target["connection"],
                "请先查询当前设备连接代次，再使用最新 connection"
            );
        }
    }
    Ok(())
}

fn connection_check_needed(definition: &Value, read_only: bool, params: &Value) -> bool {
    if !read_only
        && definition["inputSchema"]["properties"]
            .get("connection")
            .is_some()
        && call_device(params).is_some_and(|device| device != "local")
    {
        return true;
    }
    location_fields(definition).iter().any(|field| {
        params.get(field).is_some_and(|location| {
            location.is_object()
                && location.get("object").is_none_or(Value::is_null)
                && location["source"]
                    .as_str()
                    .is_some_and(|source| source.starts_with("peer/"))
                && !location["connection"].is_null()
        })
    })
}

fn read_external_tools(node: &Arc<Node>, device: &str, connection: Option<&str>) -> Result<Value> {
    let mut args = json!({"device":device,"limit":64});
    if let Some(connection) = connection {
        args["connection"] = json!(connection);
    }
    capability_call(node.as_ref(), "device.external_tools.list", &args)
}

fn fetch_external_tools(
    jobs: Vec<(usize, String, Option<String>, String)>,
    timeout: Duration,
    fetch: impl Fn(&str, Option<&str>) -> Result<Value> + Send + Sync + 'static,
) -> Vec<(usize, String, Value)> {
    if jobs.is_empty() {
        return vec![];
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let total = jobs.len();
    let fetch = std::sync::Arc::new(fetch);
    for (i, device, connection, key) in jobs {
        let tx = tx.clone();
        let fetch = fetch.clone();
        std::thread::spawn(move || {
            let result = fetch(&device, connection.as_deref());
            let _ = tx.send((i, key, result));
        });
    }
    drop(tx);
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    let mut received = 0usize;
    while received < total {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left) {
            Ok((i, key, Ok(page))) => {
                received += 1;
                out.push((i, key, external_tools_view(&page)));
            }
            Ok((_, _, Err(_))) => {
                received += 1;
            }
            Err(_) => break,
        }
    }
    out
}

fn external_tools_view(page: &Value) -> Value {
    let rows: Vec<Value> = page["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let tool = &entry["tool"];
            Some(json!({
                "id": tool["id"], "name": tool["name"], "description": tool["description"],
                "invocation": tool["invocation"], "skill": tool["skill"], "availability": tool["availability"]
            }))
        })
        .collect();
    Value::Array(rows)
}

pub(super) type ExternalToolsCache = HashMap<String, (Option<String>, Instant, Value)>;
const EXTERNAL_TOOLS_BUDGET: usize = 3000;

fn external_tools_plan(
    rows: &[Value],
    cache: &ExternalToolsCache,
    now: Instant,
    ttl: Duration,
) -> (HashMap<usize, Value>, Vec<(usize, String, Option<String>)>) {
    let mut lists = HashMap::new();
    let mut pending = Vec::new();
    for (i, row) in rows.iter().enumerate() {
        let Some(id) = row["id"].as_str().filter(|id| !id.is_empty()) else {
            continue;
        };
        if row["reachable"] != true {
            continue;
        }
        if !row["capabilities"].as_array().is_some_and(|caps| {
            caps.iter()
                .any(|c| c == manage::EXTERNAL_TOOLS_CAPABILITY)
        }) {
            continue;
        }
        let connection = row["connection"].as_str().map(str::to_owned);
        let fresh = cache.get(id).filter(|(cached, at, _)| {
            *cached == connection && now.saturating_duration_since(*at) < ttl
        });
        if let Some((_, _, tools)) = fresh {
            lists.insert(i, tools.clone());
        } else {
            pending.push((i, id.to_owned(), connection));
        }
    }
    (lists, pending)
}

fn apply_external_tools(
    pending: &[(usize, String, Option<String>)],
    fetched: Vec<(usize, String, Value)>,
    cache: &mut ExternalToolsCache,
    lists: &mut HashMap<usize, Value>,
    now: Instant,
) {
    for (i, key, tools) in fetched {
        let connection = pending
            .iter()
            .find(|(index, _, _)| *index == i)
            .and_then(|(_, _, connection)| connection.clone());
        cache.insert(key, (connection, now, tools.clone()));
        lists.insert(i, tools);
    }
    for (i, id, _) in pending {
        if lists.contains_key(i) {
            continue;
        }
        if let Some((_, _, tools)) = cache.get(id) {
            lists.insert(*i, tools.clone());
        }
    }
}

fn external_tools_short(tool: &Value) -> Value {
    json!({
        "id": tool["id"], "name": tool["name"], "description": tool["description"]
    })
}

// All devices share one budget. Keep the full prefix, downgrade the rest to
// id/name/description, then truncate from the tail if needed.
fn fit_external_tools(lists: &mut HashMap<usize, Value>) -> usize {
    let mut indices: Vec<usize> = lists.keys().copied().collect();
    indices.sort_unstable();
    let entries: Vec<(usize, Value, Value)> = indices
        .iter()
        .flat_map(|index| {
            lists
                .get(index)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .map(|tool| (*index, tool.clone(), external_tools_short(tool)))
        })
        .collect();
    let total = entries.len();
    if total == 0 {
        return 0;
    }
    let mut used = 0usize;
    let mut full_count = 0usize;
    for (_, full, _) in &entries {
        let cost = weviar_agent::estimate(full);
        if used + cost > EXTERNAL_TOOLS_BUDGET {
            break;
        }
        used += cost;
        full_count += 1;
    }
    let mut planned: Vec<(usize, Value)> = entries
        .iter()
        .enumerate()
        .map(|(i, (device, full, short))| {
            (*device, if i < full_count { full.clone() } else { short.clone() })
        })
        .collect();
    let mut cost: usize = planned
        .iter()
        .map(|(_, tool)| weviar_agent::estimate(tool))
        .sum();
    while cost > EXTERNAL_TOOLS_BUDGET {
        let Some((_, removed)) = planned.pop() else {
            break;
        };
        cost -= weviar_agent::estimate(&removed);
    }
    let kept = planned.len();
    for index in indices {
        lists.insert(index, json!([]));
    }
    for (device, tool) in planned {
        if let Some(Value::Array(items)) = lists.get_mut(&device) {
            items.push(tool);
        }
    }
    total - kept
}

fn capability_call(node: &Node, id: &str, args: &Value) -> Result<Value> {
    let mut host = node;
    let reply=capabilities::rpc(&mut host,&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"call_capability","arguments":{"id":id,"arguments":args},"_meta":{"wevia/resultMode":"structured"}
    }}),&node.version).context("未收到能力响应")?;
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
impl Host for PanelHost {
    fn validate_image(&self, url: &str) -> Result<()> {
        capabilities::validate_image_url(url)
    }
    fn environment(&self) -> Value {
        if !self.allowed_read("device.directory.list") {
            return Value::Null;
        }
        let Ok(mut rows) = mcp::snapshot(&self.node) else {
            return Value::Null;
        };
        // Keep the hub host visible even when the directory has many members.
        rows.sort_by_key(|row| row["local"] != true);
        let rows: Vec<Value> = rows.into_iter().take(16).collect();
        let mut lists: HashMap<usize, Value> = HashMap::new();
        let mut omitted = 0usize;
        if self.allowed_read("device.external_tools.list") {
            let now = Instant::now();
            let ttl = Duration::from_secs(600);
            let (mut loaded, pending) = {
                let cache = self
                    .node
                    .external_tools_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                external_tools_plan(&rows, &cache, now, ttl)
            };
            if !pending.is_empty() {
                let node = self.node.clone();
                let jobs: Vec<_> = pending
                    .iter()
                    .map(|(i, id, connection)| (*i, id.clone(), connection.clone(), id.clone()))
                    .collect();
                let fetched = fetch_external_tools(jobs, Duration::from_secs(2), move |device, connection| {
                    read_external_tools(&node, device, connection)
                });
                let mut cache = self
                    .node
                    .external_tools_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                apply_external_tools(&pending, fetched, &mut cache, &mut loaded, Instant::now());
            }
            lists = loaded;
            omitted = fit_external_tools(&mut lists);
        }
        let devices: Vec<Value> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let mut device = json!({
                    "name": row["name"], "platform": row["platform"],
                    "online": row["reachable"] == true, "local": row["local"] == true
                });
                // "local" is only an addressing alias, never a device ID.
                if let Some(id) = row["id"].as_str().filter(|id| *id != "local") {
                    device["id"] = json!(id);
                }
                if let Some(tools) = lists.get(&i) {
                    device["external_tools"] = tools.clone();
                }
                device
            })
            .collect();
        let mut environment = json!({"devices": devices, "events": self.events});
        if omitted > 0 {
            environment["external_tools_omitted"] = json!(omitted);
        }
        environment
    }
    fn authority(&self) -> Result<Value> {
        let member = mesh::current_profile(&self.node.state)?;
        Ok(json!({"account":self.node.owner,"member":member.as_ref().map(mesh::MemberRef::from)}))
    }
    fn canonical(&self, name: &str, args: &Value) -> Result<(String, Value)> {
        canonical_call(name, args)
    }
    fn prepare_message(&self, message: &mut Value) {
        if message["role"] != "assistant" {
            return;
        }
        let Some(calls) = message
            .get_mut("tool_calls")
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        for call in calls {
            let Some(raw) = call["function"]["name"].as_str().map(str::to_owned) else {
                continue;
            };
            let Ok(mut args) = serde_json::from_str::<Value>(
                call["function"]["arguments"].as_str().unwrap_or(""),
            ) else {
                continue;
            };
            if !args.is_object() {
                continue;
            }
            let Ok((id, mut params)) = self.canonical(&raw, &args) else {
                continue;
            };
            if !params.is_object() {
                continue;
            }
            let before = params.clone();
            self.fill_connection(&id, &mut params);
            if params == before {
                continue;
            }
            if raw == "call_capability" {
                args["arguments"] = params;
            } else {
                args = params;
            }
            call["function"]["arguments"] = json!(args.to_string());
        }
    }
    fn can_follow_task(&self) -> bool {
        self.events && self.allowed_read("task.record.get")
    }
    fn device_name(&self, device: &str) -> String {
        mcp::snapshot(&self.node)
            .map(|rows| device_label(&rows, device))
            .unwrap_or_else(|_| device.to_owned())
    }
    fn resolve_device_id(&self, device: &str) -> Result<String> {
        let rows = mcp::snapshot(&self.node)?;
        resolve_device_ref(&rows, device)
    }
    fn preflight(&self, id: &str, params: &Value) -> Result<()> {
        if matches!(
            id,
            "read_result"
                | "list_capabilities"
                | "describe_capability"
                | "wait_for_event"
                | "watch_session"
                | "remember"
                | "recall"
                | "find_sessions"
                | "inspect_device"
                | "inspect_agent"
                | "refresh_agent"
        ) {
            return Ok(());
        }
        let row = lookup(id).context("未知操作")?;
        let params = &*mcp::resolve(&self.node, params)?;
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
        let read_only = row["annotations"]["readOnlyHint"] == true;
        if connection_check_needed(&definition, read_only, params) {
            let rows = mcp::snapshot(&self.node)?;
            check_connection(&definition, read_only, &rows, params)?;
        }
        Ok(())
    }
    fn recover(&self, id: &str, params: &Value) -> Option<Value> {
        if self.validate().is_err() || self.mode(lookup("task.record.get")?) != Access::Read {
            return None;
        }
        let resolved = mcp::resolve(&self.node, params).ok()?;
        let p = &*resolved;
        let request = p["request_id"].as_str()?;
        let (kind, task_id) = match id {
            "agent.codex.submit" => ("codex", format!("codex_{request}")),
            "event.github.watch" => ("github", format!("github_{request}")),
            "terminal.background.start" => ("command", request.to_owned()),
            _ => return None,
        };
        let rows = mcp::snapshot(&self.node).ok()?;
        let device = diagnostics::target(&rows, p["device"].as_str()?, true).ok()?;
        if device["local"] != true
            && (p["connection"].is_null() || p["connection"] != device["connection"])
        {
            return None;
        }
        let task = json!({"kind":kind,"id":task_id,"owner_device":device["id"],"owner_account":device["ssh_account"]});
        let reply = self
            .execute("task.record.get", &json!({"task":task}))
            .ok()?;
        (reply["task"]["id"] == task_id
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
    fn access(&self, id: &str, _params: &Value) -> Access {
        if self.can_inspect(id) || (id == "find_sessions" && self.can_find()) {
            return Access::Read;
        }
        lookup(id).map_or(Access::Deny, |row| self.mode(row))
    }
    fn call(&self, id: &str, params: Value) -> Result<Value> {
        self.validate()?;
        if matches!(id, "list_capabilities" | "describe_capability") {
            if params.get("device").is_some() || params["available_only"] == true {
                ensure!(
                    self.allowed_read("device.directory.get"),
                    "按设备筛选需要持续的设备查询权限"
                );
            }
            return capabilities::ai_discover(
                &mut self.node.as_ref(),
                id,
                &params,
                directory(),
                |id| self.grants.contains_key(id),
            )
            .map_err(anyhow::Error::msg);
        }
        if id == "find_sessions" {
            return self.find_sessions(&params);
        }
        if self.can_inspect(id) {
            return self.inspect(id, &params);
        }
        let row = lookup(id)
            .filter(|r| self.mode(r) != Access::Deny)
            .context("未授权的工具")?;
        ensure!(params.is_object(), "工具参数无效");
        let result = self.execute(row["id"].as_str().unwrap(), &params);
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
        Ok(self.task_observation(&c["task"], &result))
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
        let mut list_revision = None;
        let host;
        if matches!(op, "get" | "list" | "stop" | "resolve-stop") {
            if op == "list" && path.exists() {
                let settings = settings::Settings::load(&path)?;
                config = json!({"revision": settings.runtime_revision()});
                list_revision = Some(settings.revision);
            }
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
        if let Some(revision) = list_revision {
            result["revision"] = json!(revision);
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
        let waiting = rt.waiting_idle()?;
        if waiting.is_empty() {
            return Ok(());
        }
        let settings = settings::Settings::load(&path.join("settings.json"))?;
        let host = Arc::new(PanelHost::create(self, &settings)?);
        let mut cfg = settings.selected().unwrap().config(true)?;
        cfg["revision"] = json!(settings.runtime_revision());
        for (id, wait) in waiting {
            let Some(ticket) = wait["ticket"].as_str().map(str::to_owned) else {
                continue;
            };
            let Some(guard) = self.ai_worker.claim_check(&ticket) else {
                continue;
            };
            let rt = rt.clone();
            let host = host.clone();
            let cfg = cfg.clone();
            thread::spawn(move || {
                let _guard = guard;
                if rt.wake(&id, &wait, host, cfg).is_err() {
                    let _ = rt.note_wait_error(&id, &wait);
                }
            });
        }
        Ok(())
    }
    pub(super) fn receive_inference(&self, p: &Value) -> Result<Value> {
        delegate::receive(self, p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot_rows() -> Vec<Value> {
        vec![
            json!({"id":"a".repeat(64),"name":"Desk","platform":"linux","local":true,"reachable":true,
                "connection":null,"capabilities":["node.external-tools.v1"]}),
            json!({"id":"b".repeat(64),"name":"Server","platform":"windows","local":false,"reachable":true,
                "connection":"gen-1","capabilities":["node.external-tools.v1"]}),
            json!({"id":"c".repeat(64),"name":"Server","platform":"linux","local":false,"reachable":true,
                "connection":"gen-2","capabilities":[]}),
            json!({"id":"d".repeat(64),"name":"Offline","platform":"linux","local":false,"reachable":false,
                "connection":"gen-3","capabilities":[]}),
            json!({"id":"e".repeat(64),"name":"Phone","platform":"android","local":false,"reachable":true,
                "connection":"gen-4","capabilities":[]}),
        ]
    }

    #[test]
    fn direct_tools_follow_stable_category_order_and_window_budget() {
        let direct_ids: Vec<String> = directory()
            .iter()
            .filter_map(|row| {
                row["direct_tool"]
                    .as_str()
                    .map(|_| row["id"].as_str().unwrap().to_owned())
            })
            .collect();
        assert!(direct_ids.len() >= 30, "{}", direct_ids.len());
        let make = |window: usize| {
            let mut policy = Policy::default();
            policy.window = window;
            for id in &direct_ids {
                policy.grants.insert(id.clone(), "allow".into());
            }
            policy
        };
        let full = make(1_000_000);
        let tools = full.tools();
        assert_eq!(full.tools(), tools);
        let direct: Vec<Value> = tools
            .iter()
            .filter(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .is_some_and(|name| directory().iter().any(|row| row["direct_tool"] == name))
            })
            .cloned()
            .collect();
        assert_eq!(direct.len(), direct_ids.len());
        let category = |tool: &Value| {
            let name = tool["function"]["name"].as_str().unwrap();
            let id = directory()
                .iter()
                .find(|row| row["direct_tool"] == name)
                .unwrap()["id"]
                .as_str()
                .unwrap();
            tool_category(id)
        };
        assert!(direct.windows(2).all(|pair| category(&pair[0]) <= category(&pair[1])));
        let mut expected: Vec<&Value> = directory()
            .iter()
            .filter(|row| row["direct_tool"].is_string())
            .collect();
        expected.sort_by_key(|row| {
            let id = row["id"].as_str().unwrap();
            (tool_category(id), id.to_owned())
        });
        let names: Vec<&str> = direct
            .iter()
            .map(|tool| tool["function"]["name"].as_str().unwrap())
            .collect();
        let expected_names: Vec<&str> = expected
            .iter()
            .map(|row| row["direct_tool"].as_str().unwrap())
            .collect();
        assert_eq!(names, expected_names);
        let costs: Vec<usize> = direct.iter().map(weviar_agent::estimate).collect();
        let limit = costs[0] + costs[1];
        let limited = make(limit * 8);
        let limited_tools = limited.tools();
        let limited_names: Vec<String> = limited_tools
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .filter(|name| directory().iter().any(|row| row["direct_tool"] == *name))
            .map(str::to_owned)
            .collect();
        assert_eq!(limited_names, names[..2].iter().map(|n| n.to_string()).collect::<Vec<_>>());
        assert!(limited_tools
            .iter()
            .any(|tool| tool["function"]["name"] == "call_capability"));

        let mut one = Policy::default();
        one.grants.insert("terminal.command.run".into(), "allow".into());
        let names: Vec<String> = one
            .tools()
            .iter()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect();
        assert!(names.contains(&"run_command".to_owned()));
        assert!(names.contains(&"call_capability".to_owned()));
        assert!(!names.contains(&"list_devices".to_owned()));
        assert!(!names.contains(&"write_terminal".to_owned()));
    }

    #[test]
    fn default_connection_fills_only_reachable_remote_and_check_rejects_stale_generation() {
        let rows = snapshot_rows();
        let params = json!({"device":"b".repeat(64),"command":"echo"});
        assert_eq!(default_connection(&rows, &params).as_deref(), Some("gen-1"));
        assert_eq!(
            default_connection(&rows, &json!({"device":"phone","command":"echo"})).as_deref(),
            Some("gen-4")
        );
        assert_eq!(
            default_connection(&rows, &json!({"task":{"owner_device":"b".repeat(64)}})).as_deref(),
            Some("gen-1")
        );
        for skipped in [
            json!({"device":"local","command":"echo"}),
            json!({"device":"Desk","command":"echo"}),
            json!({"device":"Server","command":"echo"}),
            json!({"device":"Offline","command":"echo"}),
            json!({"device":"missing","command":"echo"}),
        ] {
            assert_eq!(default_connection(&rows, &skipped), None, "{skipped}");
        }
        let definition = schema("terminal.command.run").unwrap();
        let fresh = json!({"device":"b".repeat(64),"command":"echo","connection":"gen-1"});
        assert!(check_connection(&definition, false, &rows, &fresh).is_ok());
        let stale = json!({"device":"b".repeat(64),"command":"echo","connection":"gen-old"});
        let error = check_connection(&definition, false, &rows, &stale)
            .unwrap_err()
            .to_string();
        assert!(error.contains("连接代次"), "{error}");
        assert!(check_connection(&definition, true, &rows, &stale).is_ok());
        let ambiguous = json!({"device":"Server","command":"echo","connection":"gen-1"});
        let error = check_connection(&definition, false, &rows, &ambiguous)
            .unwrap_err()
            .to_string();
        assert!(error.contains("设备名称不唯一"), "{error}");
        let task = json!({"task":{"owner_device":"b".repeat(64)},"connection":"gen-1"});
        assert!(check_connection(&schema("task.record.cancel").unwrap(), false, &rows, &task).is_ok());
    }

    #[test]
    fn external_tools_fetch_is_bounded_and_drops_failures() {
        let started = Instant::now();
        let out = fetch_external_tools(
            vec![
                (0, "fast".into(), None, "k0".into()),
                (1, "slow".into(), None, "k1".into()),
                (2, "fail".into(), None, "k2".into()),
            ],
            Duration::from_millis(120),
            |device, _| match device {
                "slow" => {
                    std::thread::sleep(Duration::from_millis(300));
                    Ok(json!({"tools":[]}))
                }
                "fail" => bail!("offline"),
                _ => Ok(json!({"tools":[{"tool":{"id":"browser","name":"浏览器","description":"用途",
                    "invocation":"调用说明","version":"1","skill":"skills/browser","availability":"available"}}]})),
            },
        );
        assert!(started.elapsed() < Duration::from_millis(250), "{:?}", started.elapsed());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, 0);
        assert_eq!(
            out[0].2,
            json!([{"id":"browser","name":"浏览器","description":"用途","invocation":"调用说明",
                "skill":"skills/browser","availability":"available"}])
        );
    }

    #[test]
    fn wrapped_call_capability_only_accepts_catalog_operations() {
        for id in ["refresh_agent", "find_sessions", "wait_for_event"] {
            let error = canonical_call("call_capability", &json!({"id": id, "arguments": {}}))
                .unwrap_err()
                .to_string();
            assert!(error.contains("未知操作"), "{id}: {error}");
        }
        let (id, params) = canonical_call(
            "call_capability",
            &json!({"id": "terminal.command.run", "arguments": {"device": "local", "command": "echo"}}),
        )
        .unwrap();
        assert_eq!(id, "terminal.command.run");
        assert_eq!(params["command"], "echo");
        let (name, row) = directory()
            .iter()
            .find_map(|row| row["direct_tool"].as_str().map(|name| (name, row)))
            .unwrap();
        let (id, _) = canonical_call(name, &json!({})).unwrap();
        assert_eq!(Some(id.as_str()), row["id"].as_str());
    }

    #[test]
    fn storage_locations_fill_from_schema_and_stale_generation_is_rejected() {
        let id = "b".repeat(64);
        let resolve = |source: &str| {
            if source == format!("peer/{id}") || source == "peer/Desk" {
                Some("gen-1".into())
            } else {
                None
            }
        };
        let transfer = schema("storage.transfer.start").unwrap();
        let mut params = json!({
            "source": {"source": format!("peer/{id}"), "path": "/a"},
            "destination": {"source": "peer/Desk", "path": "/b"},
            "directory": false
        });
        fill_location_connections(&transfer, &mut params, resolve);
        assert_eq!(params["source"]["connection"], "gen-1");
        assert_eq!(params["destination"]["connection"], "gen-1");

        let mut fixed = json!({
            "source": {"source": format!("peer/{id}"), "path": "/a", "connection": "kept"},
            "destination": {"source": "cloud/drive", "path": "/b"},
            "directory": false
        });
        fill_location_connections(&transfer, &mut fixed, resolve);
        assert_eq!(fixed["source"]["connection"], "kept");
        assert!(fixed["destination"].get("connection").is_none());

        let mut local = json!({"location": {"source": "local", "path": "/x"}});
        let browse = schema("storage.directory.browse").unwrap();
        fill_location_connections(&browse, &mut local, resolve);
        assert!(local["location"].get("connection").is_none());

        let mut read = json!({"location": {"source": "peer/Desk", "path": "/x"}});
        fill_location_connections(&browse, &mut read, resolve);
        assert_eq!(read["location"]["connection"], "gen-1");

        let object = json!({"owner": {"endpoint": id, "member": "m", "incarnation": "i"},
            "root": "/r", "grant_version": 1, "object_id": "o"});
        let mut native = json!({"location": {"source": format!("peer/{id}"), "object": object}});
        fill_location_connections(&browse, &mut native, resolve);
        assert!(native["location"].get("connection").is_none());

        for source in ["peer/Server", "peer/Offline"] {
            let mut skipped = json!({"location": {"source": source, "path": "/x"}});
            fill_location_connections(&browse, &mut skipped, resolve);
            assert!(skipped["location"].get("connection").is_none(), "{source}");
        }

        let mut bare = browse.clone();
        bare["inputSchema"]["properties"]["location"]["properties"]
            .as_object_mut()
            .unwrap()
            .remove("connection");
        let mut no_schema = json!({"location": {"source": "peer/Desk", "path": "/x"}});
        fill_location_connections(&bare, &mut no_schema, resolve);
        assert!(no_schema["location"].get("connection").is_none());

        let rows = snapshot_rows();
        let fresh = json!({"location": {"source": format!("peer/{id}"), "path": "/x", "connection": "gen-1"}});
        let stale = json!({"location": {"source": format!("peer/{id}"), "path": "/x", "connection": "gen-old"}});
        assert!(check_connection(&browse, true, &rows, &fresh).is_ok());
        let error = check_connection(&browse, true, &rows, &stale)
            .unwrap_err()
            .to_string();
        assert!(error.contains("连接代次"), "{error}");
        assert!(connection_check_needed(&browse, true, &stale));
        assert!(connection_check_needed(&browse, true, &fresh));
    }

    #[test]
    fn external_tools_limit_downgrades_then_truncates_deterministically() {
        let make = |count: usize, invocation: usize, description: usize, per_device: usize| {
            let mut lists: HashMap<usize, Value> = HashMap::new();
            for i in 0..count {
                let device = i / per_device;
                let tool = json!({
                    "id": format!("tool-{i:03}"),
                    "name": format!("工具{i}"),
                    "description": "d".repeat(description),
                    "invocation": "i".repeat(invocation),
                    "skill": "skills/x",
                    "availability": "available"
                });
                lists
                    .entry(device)
                    .or_insert_with(|| json!([]))
                    .as_array_mut()
                    .unwrap()
                    .push(tool);
            }
            lists
        };
        let flatten = |lists: &HashMap<usize, Value>| -> Vec<Value> {
            let mut indices: Vec<usize> = lists.keys().copied().collect();
            indices.sort_unstable();
            indices
                .into_iter()
                .flat_map(|i| lists[&i].as_array().unwrap().iter().cloned())
                .collect()
        };

        let mut lists = make(12, 1000, 20, 6);
        let original = flatten(&lists);
        assert!(
            original.iter().map(weviar_agent::estimate).sum::<usize>() > EXTERNAL_TOOLS_BUDGET
        );
        let omitted = fit_external_tools(&mut lists);
        let kept = flatten(&lists);
        assert_eq!(omitted, 0);
        assert_eq!(kept.len(), original.len());
        let cut = kept
            .iter()
            .position(|tool| tool.get("invocation").is_none())
            .unwrap();
        assert!(cut > 0 && cut < kept.len());
        assert!(kept[..cut].iter().all(|tool| tool["invocation"].is_string()));
        assert!(kept[cut..].iter().all(|tool| {
            tool.as_object()
                .unwrap()
                .keys()
                .all(|key| matches!(key.as_str(), "id" | "name" | "description"))
        }));
        assert!(kept.iter().map(weviar_agent::estimate).sum::<usize>() <= EXTERNAL_TOOLS_BUDGET);
        let mut again = make(12, 1000, 20, 6);
        assert_eq!(fit_external_tools(&mut again), omitted);
        assert_eq!(flatten(&again), kept);

        let mut truncated = make(14, 1200, 800, 5);
        let original = flatten(&truncated);
        let omitted = fit_external_tools(&mut truncated);
        let kept = flatten(&truncated);
        assert!(omitted > 0);
        assert_eq!(kept.len(), original.len() - omitted);
        let original_ids: Vec<&str> = original
            .iter()
            .map(|tool| tool["id"].as_str().unwrap())
            .collect();
        let kept_ids: Vec<&str> = kept
            .iter()
            .map(|tool| tool["id"].as_str().unwrap())
            .collect();
        assert_eq!(kept_ids, original_ids[..kept.len()]);
        assert!(kept.iter().map(weviar_agent::estimate).sum::<usize>() <= EXTERNAL_TOOLS_BUDGET);
        let mut again = make(14, 1200, 800, 5);
        assert_eq!(fit_external_tools(&mut again), omitted);
        assert_eq!(flatten(&again), kept);
    }

    #[test]
    fn external_tools_fallback_uses_old_cache_but_not_offline_or_never_seen() {
        let now = Instant::now();
        let old = now - Duration::from_secs(3600);
        let ttl = Duration::from_secs(600);
        let cap = manage::EXTERNAL_TOOLS_CAPABILITY;
        let rows = vec![
            json!({"id":"b","reachable":true,"connection":"gen-2","capabilities":[cap]}),
            json!({"id":"c","reachable":false,"connection":"gen-c","capabilities":[cap]}),
            json!({"id":"d","reachable":true,"connection":"gen-d","capabilities":[cap]}),
            json!({"id":"e","reachable":true,"connection":"gen-e","capabilities":[]}),
            json!({"id":"f","reachable":true,"connection":"gen-f","capabilities":[cap]}),
        ];
        let mut cache = ExternalToolsCache::new();
        cache.insert("b".into(), (Some("gen-1".into()), old, json!([{"id":"old-b"}])));
        cache.insert("c".into(), (Some("gen-c".into()), now, json!([{"id":"old-c"}])));
        cache.insert("f".into(), (Some("gen-f".into()), old, json!([{"id":"old-f"}])));
        let (mut lists, pending) = external_tools_plan(&rows, &cache, now, ttl);
        assert!(lists.is_empty());
        assert!(pending.iter().any(|(i, id, c)| *i == 0 && id == "b" && c.as_deref() == Some("gen-2")));
        assert!(pending.iter().any(|(i, id, _)| *i == 2 && id == "d"));
        assert!(pending.iter().any(|(i, id, _)| *i == 4 && id == "f"));
        assert!(!pending.iter().any(|(i, ..)| *i == 1 || *i == 3));
        apply_external_tools(&pending, vec![], &mut cache, &mut lists, now);
        assert_eq!(lists[&0], json!([{"id":"old-b"}]));
        assert_eq!(lists[&4], json!([{"id":"old-f"}]));
        assert!(!lists.contains_key(&1));
        assert!(!lists.contains_key(&2));
        assert!(!lists.contains_key(&3));
        let (_, retry) = external_tools_plan(&rows, &cache, now + Duration::from_secs(1), ttl);
        assert!(retry.iter().any(|(i, ..)| *i == 0));
        assert!(retry.iter().any(|(i, ..)| *i == 4));
        let fetched = vec![(0usize, "b".to_owned(), json!([{"id":"new-b"}]))];
        apply_external_tools(&retry, fetched, &mut cache, &mut lists, now + Duration::from_secs(1));
        assert_eq!(lists[&0], json!([{"id":"new-b"}]));
        let (fresh, next) = external_tools_plan(&rows, &cache, now + Duration::from_secs(2), ttl);
        assert_eq!(fresh[&0], json!([{"id":"new-b"}]));
        assert!(next.iter().all(|(i, ..)| *i != 0));
        assert!(next.iter().any(|(i, ..)| *i == 4));
    }

    #[test]
    fn worker_claim_limits_deduplicates_and_releases_on_panic() {
        let worker = Worker::default();
        let mut guards: Vec<_> = (0..16)
            .map(|i| worker.claim_check(&format!("t{i}")).unwrap())
            .collect();
        assert_eq!(worker.checking_len(), 16);
        assert!(worker.claim_check("t0").is_none());
        assert!(worker.claim_check("over").is_none());
        guards.pop();
        assert_eq!(worker.checking_len(), 15);
        let panic_guard = worker.claim_check("boom").unwrap();
        assert_eq!(worker.checking_len(), 16);
        assert!(worker.claim_check("boom").is_none());
        let joined = thread::spawn(move || {
            let _guard = panic_guard;
            panic!("fixture panic");
        })
        .join();
        assert!(joined.is_err());
        assert_eq!(worker.checking_len(), 15);
        let again = worker.claim_check("boom").unwrap();
        assert!(worker.claim_check("boom").is_none());
        drop(again);
        drop(guards);
        assert_eq!(worker.checking_len(), 0);
    }

    #[test]
    fn device_labels_resolve_local_alias_ids_and_missing() {
        let rows = snapshot_rows();
        assert_eq!(device_label(&rows, "local"), "Desk");
        assert_eq!(device_label(&rows, &"a".repeat(64)), "Desk");
        assert_eq!(device_label(&rows, &"b".repeat(64)), "Server");
        assert_eq!(device_label(&rows, "missing"), "missing");
    }

    #[test]
    fn device_refs_resolve_names_local_and_report_ambiguous_or_missing() {
        let rows = snapshot_rows();
        assert_eq!(resolve_device_ref(&rows, "local").unwrap(), "a".repeat(64));
        assert_eq!(
            resolve_device_ref(&rows, "Phone").unwrap(),
            "e".repeat(64)
        );
        assert_eq!(
            resolve_device_ref(&rows, "desk").unwrap(),
            "a".repeat(64)
        );
        let ambiguous = resolve_device_ref(&rows, "Server").unwrap_err().to_string();
        assert!(ambiguous.contains("设备名称不唯一"), "{ambiguous}");
        let missing = resolve_device_ref(&rows, "missing").unwrap_err().to_string();
        assert!(missing.contains("没有找到指定设备"), "{missing}");
        let solo = vec![json!({"id":"local","name":"Solo","local":true})];
        let unresolved = resolve_device_ref(&solo, "local").unwrap_err().to_string();
        assert!(unresolved.contains("尚未加入织域"), "{unresolved}");
    }
}
