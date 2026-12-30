//! Agent-facing catalog. The declared schema is shared by discovery, direct
//! tools and generic calls. Existing business modules retain their own checks.
use super::{definition, fields, media::Format, Host, CLAUDE};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, sync::{LazyLock, OnceLock}};

// Independent of the HTTP verb: some providers use POST even for a read.
#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Effect {
    Read,
    Write,
    #[default]
    Destructive,
}

#[derive(Deserialize, Default)]
pub(crate) struct Operation {
    pub(crate) id: String,
    description: String,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    keywords: Vec<String>,
    #[serde(default)]
    tags: Vec<String>,
    scope: String,
    #[serde(default)]
    required_capabilities: Vec<String>,
    #[serde(default)]
    requires_rclone: bool,
    pub(crate) direct_tool: Option<String>,
    effect: Effect,
    pub(crate) schema: Value,
    #[serde(default)]
    component: Option<Value>,
    #[serde(default)]
    result_format: Option<String>,
    #[serde(skip)]
    search: OnceLock<(String, String)>,
}
impl Operation {
    pub(crate) fn summary(&self) -> &str {
        self.summary.as_deref().unwrap_or(&self.description)
    }
    fn domain(&self) -> &str {
        self.id.split('.').next().unwrap()
    }
    fn group(&self) -> &str {
        self.id.rsplit_once('.').unwrap().0
    }
    pub(crate) fn panel(name: &str, description: &str, fields: &str) -> Self {
        let required = fields.split_whitespace().collect::<Vec<_>>();
        let mut properties = json!({});
        for key in &required {
            properties[*key] = json!({"type": if *key == "enabled" { "boolean" } else { "string" }});
        }
        Self {
            id: format!("panel.local.{name}"),
            description: description.into(),
            tags: vec!["panel".into()],
            scope: "access_node".into(),
            effect: if name.starts_with("mesh-") { Effect::Destructive } else { Effect::Write },
            schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            ..Self::default()
        }
    }
    pub(crate) fn read_only(&self) -> bool {
        self.effect == Effect::Read
    }
    fn destructive(&self) -> bool {
        self.effect == Effect::Destructive
    }
    pub(crate) fn confirm(&self) -> bool {
        self.destructive() && self.id.starts_with("panel.local.")
    }
    pub(crate) fn grant_row(&self) -> Value {
        if self.id.starts_with("panel.local.") {
            json!({"id":self.id,"description":self.description,"confirm":self.confirm(),
                "annotations":self.annotations(),"inputSchema":self.schema})
        } else {
            self.brief()
        }
    }
    fn annotations(&self) -> Value {
        json!({"readOnlyHint":self.read_only(),"destructiveHint":self.destructive()})
    }
    fn brief(&self) -> Value {
        let mut row = json!({"id":self.id, "scope":self.scope,
            "description":self.summary(), "annotations":self.annotations()});
        if let Some(name) = &self.direct_tool { row["direct_tool"] = json!(name); }
        row
    }
    fn entry(&self, schema: bool) -> Value {
        let mut row = json!({
            "id": self.id, "domain": self.domain(), "group": self.group(),
            "description": self.description, "tags": self.tags, "scope": self.scope,
            "required_capabilities": self.required_capabilities,
            "requires_rclone": self.requires_rclone,
            "annotations": self.annotations()
        });
        if let Some(name) = &self.direct_tool {
            row["direct_tool"] = json!(name);
        }
        if let Some(format) = &self.result_format { row["result_format"] = format.clone().into(); }
        if schema {
            row["inputSchema"] = self.schema.clone();
        }
        row
    }
    fn score(&self, query: &str, normalized: &str) -> Option<u32> {
        if query.is_empty() {
            return Some(0);
        }
        if self.id == query {
            return Some(100);
        }
        if self.direct_tool.as_deref()==Some(query) {
            return Some(98);
        }
        if self.group() == query || self.domain() == query {
            return Some(90);
        }
        let (desc, direct) = self.search.get_or_init(|| (
            self.description.to_lowercase(),
            self.direct_tool.as_deref().map(search_words).unwrap_or_default(),
        ));
        let keywords = &self.keywords;
        if !normalized.is_empty() && direct==normalized {
            return Some(95);
        }
        if keywords.iter().any(|s| s == query) {
            return Some(80);
        }
        if self.id.contains(query) {
            return Some(70);
        }
        if desc.contains(query) || keywords.iter().any(|s| s.contains(query)) {
            return Some(60);
        }
        // Chinese queries need not be separated by spaces. A meaningful
        // contained keyword is a lower-ranked match, not a promise of support.
        if keywords.iter().any(|s| s.chars().nth(1).is_some() && query.contains(s.as_str())) {
            return Some(40);
        }
        if !normalized.is_empty() && normalized.split_whitespace().all(|word|
            self.id.contains(word) || direct.contains(word) || desc.contains(word) ||
            keywords.iter().any(|s| s.contains(word)) ||
            self.tags.iter().any(|s| s.contains(word))) {
            return Some(30);
        }
        None
    }
}
fn search_words(value:&str)->String {
    value.split(|c:char|c.is_whitespace()||matches!(c,'_'|'-'|'.'|'/'))
        .filter(|s|!s.is_empty()).collect::<Vec<_>>().join(" ").to_lowercase()
}
static OPERATIONS: OnceLock<Vec<Operation>> = OnceLock::new();
static TOOLS: OnceLock<Value> = OnceLock::new();

pub(crate) fn operations() -> &'static [Operation] {
    OPERATIONS.get_or_init(|| {
        let mut ops: Vec<Operation> = serde_json::from_str(
            include_str!(concat!(env!("OUT_DIR"), "/catalog.json")),
        ).expect("native capability catalog");
        // The pre-existing Claude manifest remains the source of its exact
        // parameters and component routes. Canonical IDs are aliases, not new
        // implementations or a second manifest.
        let def = definition(CLAUDE).expect("Claude manifest");
        for (action, name, direct, keywords) in [
            ("projects", "projects", Some("list_claude_projects"), "Claude 项目,Claude projects"),
            ("register_project", "register_project", None, "登记工作目录,register project"),
            ("sessions", "sessions", Some("list_claude_sessions"), "Claude 会话,Claude sessions"),
            ("new_session", "create", None, "创建会话,new session"),
            ("resume_session", "resume", None, "恢复会话,resume session"),
            ("send", "send", Some("send_claude_message"), "发送消息,send message"),
            ("session_state", "state", Some("get_claude_session"), "会话状态,session state"),
            ("history", "history", None, "历史消息,session history"),
            ("respond", "respond", Some("respond_to_claude"), "回答审批,answer permission"),
            ("interrupt", "interrupt", Some("interrupt_claude"), "中断回合,interrupt turn"),
        ] {
            let a = &def["actions"][action];
            let required = fields(a, "required");
            let optional = fields(a, "optional");
            let mut props: Map<String, Value> = required.iter().chain(&optional)
                .map(|&key| (key.to_owned(), def["parameters"][key].clone())).collect();
            props.insert("device".into(), json!({"type":"string","description":"Full device ID or local."}));
            let mut req = vec!["device"];
            req.extend(required);
            let mut caps = vec![CLAUDE.to_owned()];
            if action == "history" {
                caps.push("agent.claude-code.history".into());
            }
            ops.push(Operation {
                id: format!("agent.claude.{name}"),
                description: a["description"].as_str().unwrap().into(),
                keywords: keywords.split(',').map(str::to_owned).collect(),
                tags: vec!["development".into(), "agent".into()],
                scope: "device".into(), required_capabilities: caps,
                direct_tool: direct.map(str::to_owned),
                effect: if a["method"] == "GET" { Effect::Read } else { Effect::Destructive },
                component: Some(a.clone()),
                schema: json!({"type":"object","properties":props,"required":req,"additionalProperties":false}),
                ..Operation::default()
            });
        }
        for op in ops.iter_mut().filter(|op| op.component.is_some()) {
            op.schema["properties"]["owner_account"] = json!({
                "type":"string",
                "description":"Keep the original session account."
            });
            op.schema["properties"]["connection"] = json!({
                "type":"string",
                "description":"Remote writes require current connection. Omit locally."
            });
        }
        // Keywords are private search data, not part of the returned definitions.
        for keyword in ops.iter_mut().flat_map(|op| &mut op.keywords) {
            *keyword = keyword.to_lowercase();
        }
        ops.sort_by(|a,b| a.id.cmp(&b.id));
        ops
    })
}
fn object(properties: Value) -> Value {
    json!({"type":"object","properties":properties,"additionalProperties":false})
}
fn text() -> Value { json!({"type":"string"}) }
static SCHEMA_LIST: LazyLock<Value> = LazyLock::new(|| {
    object(json!({
        "query": {"type":"string","description":"Chinese or English keyword, action ID, or use case."},
        "domain":text(), "group":text(), "tag":text(),
        "device":{"type":"string","description":"Target for device-scoped availability; access-node operations remain local."},
        "available_only":{"type":"boolean","description":"Filter by cached support, not authorization."},
        "detail":{"type":"string","enum":["brief","summary","schema"]},
        "limit":{"type":"integer","minimum":1,"maximum":50},
        "cursor":{"type":"integer","minimum":0}
    }))
});
static SCHEMA_DESCRIBE: LazyLock<Value> = LazyLock::new(|| {
    object(json!({"id":text(),"group":text(),"ids":{"type":"array","items":text(),"minItems":1,"maxItems":20},
        "capability":{"type":"string","description":"Legacy component ID; use id or group for the canonical catalog."}}))
});
static SCHEMA_CALL: LazyLock<Value> = LazyLock::new(|| {
    object(json!({"id":{"type":"string","description":"Canonical domain.group.operation ID."},
        "arguments":{"type":"object","description":"Parameters from the operation inputSchema, including its own target fields when needed."},
        "device":{"type":"string","description":"Legacy form only."},
        "capability":{"type":"string","description":"Legacy component ID."},"operation":text()}))
});
pub(super) fn definitions_for_revision() -> Value {
    Value::Array(operations().iter().map(|op| op.entry(true)).collect())
}

pub(super) fn tools() -> &'static Value {
    TOOLS.get_or_init(|| {
        let mut result = vec![
            json!({"name":"list_capabilities","description":"Find tools or operations. Use detail=brief for discovery, schema for parameters.","inputSchema":&*SCHEMA_LIST,"annotations":{"readOnlyHint":true}}),
            json!({"name":"describe_capability","description":"Describe one operation (id), a group, multiple ids, or a legacy component (capability).","inputSchema":&*SCHEMA_DESCRIBE,"annotations":{"readOnlyHint":true}}),
            json!({"name":"call_capability","description":"Call by id and arguments (including target), or legacy device/capability/operation.","inputSchema":&*SCHEMA_CALL}),
        ];
        result.extend(operations().iter().filter_map(|op| op.direct_tool.as_ref().map(|name|
            json!({"name":name,"description":op.summary(),"inputSchema":op.schema,"annotations":op.annotations()}))));
        Value::Array(result)
    })
}

// Validate the small schema subset actually used by this catalog. Cursor
// internals and business semantics (paths, permissions, IDs) remain with the
// original service; this is not a general JSON Schema implementation.
fn kind(v: &Value, k: &str) -> bool {
    match k {
        "object" => v.is_object(), "array" => v.is_array(),
        "string" => v.is_string(), "boolean" => v.is_boolean(),
        "integer" => v.is_i64() || v.is_u64(), "number" => v.is_number(),
        "null" => v.is_null(), _ => false,
    }
}
fn validate(v: &Value, s: &Value, path: &str) -> Result<(), String> {
    let fail = || format!("参数 {path} 不符合能力定义");
    if let Some(choices) = s["anyOf"].as_array() {
        if !choices.iter().any(|choice| validate(v, choice, path).is_ok()) { return Err(fail()); }
    }
    if let Some(k) = s["type"].as_str() {
        if !kind(v,k) { return Err(fail()); }
    } else if let Some(ks) = s["type"].as_array() {
        if !ks.iter().filter_map(Value::as_str).any(|k| kind(v,k)) { return Err(fail()); }
    }
    if s["enum"].as_array().is_some_and(|items| !items.contains(v)) {
        return Err(fail());
    }
    if let Some(n) = v.as_f64() {
        if s["minimum"].as_f64().is_some_and(|m| n < m) ||
            s["maximum"].as_f64().is_some_and(|m| n > m) {
            return Err(fail());
        }
    }
    if let Some(values) = v.as_array() {
        if s["minItems"].as_u64().is_some_and(|n| (values.len() as u64) < n) ||
            s["maxItems"].as_u64().is_some_and(|n| (values.len() as u64) > n) {
            return Err(fail());
        }
        if s["items"].is_object() {
            for (i, value) in values.iter().enumerate() {
                validate(value, &s["items"], &format!("{path}[{i}]"))?;
            }
        }
    }
    if let Some(values) = v.as_object() {
        if fields(s, "required").iter().any(|key| !values.contains_key(*key)) {
            return Err(format!("参数 {path} 缺少必填字段"));
        }
        for (key,value) in values {
            if let Some(field) = s["properties"].get(key) {
                validate(value, field, &format!("{path}.{key}"))?;
            } else if s["additionalProperties"] == false {
                return Err(format!("未知参数 {path}.{key}"));
            } else if s["additionalProperties"].is_object() {
                validate(value,&s["additionalProperties"],&format!("{path}.{key}"))?;
            }
        }
    }
    Ok(())
}
pub(crate) fn find(id: &str) -> Result<&'static Operation,String> {
    let ops = operations();
    ops.binary_search_by(|op| op.id.as_str().cmp(id))
        .map(|i| &ops[i]).map_err(|_| format!("未知能力操作：{id}"))
}
fn row_for<'a>(rows: &'a [Value], id: &str) -> Option<&'a Value> {
    rows.iter().find(|row| row["id"] == id || (id == "local" && row["local"] == true))
}
fn support(op: &Operation, row: &Value) -> (&'static str, bool) {
    let caps = &row["capabilities"];
    let raw_ssh=op.id=="terminal.command.run" && row["paired"]==true && row["reachable"]==true;
    let state = if row["connection_state"] == "unpaired" {
        "unpaired"
    } else if row["connection_state"] == "offline" {
        "unreachable"
    } else if raw_ssh {
        // Older nodes and SSH-only accounts can execute raw SSH commands;
        // the structured helper and its working-directory option are not implied.
        "candidate"
    } else if row["connection_state"] != "local" && row["connection_state"] != "online" {
        "unknown"
    } else if !op.required_capabilities.iter().all(|cap|
        caps.as_array().is_some_and(|items| items.iter().any(|v| v == cap.as_str()))) {
        "not_reported"
    } else if op.requires_rclone && row["local"] == true && row["rclone_present"] != true {
        "not_ready"
    } else if op.requires_rclone && row["local"] != true &&
        !caps.as_array().is_some_and(|items| items.iter().any(|v| v == "storage.peer-transfer.v1")) {
        "unknown"
    } else {
        "candidate"
    };
    (state,raw_ssh)
}
fn availability(op: &Operation, row: &Value) -> Value {
    let (state,raw_ssh) = support(op,row);
    json!({"device":row["id"],"state":state,"checked_at":row["checked_at"],
        "capability_source":row["capability_source"],
        "note":if raw_ssh {"Raw SSH is a candidate; structured execution requires the target account's helper. Actual conditions are checked when called."}else{"Cached support/connection only; target account, paths and actual execution conditions are checked by the operation."}})
}
fn list(host: &mut impl Host, args: &Value) -> Result<Value,String> {
    list_scoped(host, args, operations().iter(), true)
}
fn list_scoped<'a>(host:&mut impl Host,args:&Value,ops:impl Iterator<Item=&'a Operation>, public:bool)->Result<Value,String>{
    validate(args, &SCHEMA_LIST, "arguments")?;
    let q = args.get("query").and_then(Value::as_str).unwrap_or("").trim().to_lowercase();
    let normalized = search_words(&q);
    let filter = |key: &str| args.get(key).and_then(Value::as_str);
    let only = args.get("available_only") == Some(&Value::Bool(true));
    let rows = if filter("device").is_some() || only { Some(host.catalog_devices()?) } else { None };
    let selected = if let Some(rows) = rows.as_ref() {
        Some(row_for(rows, filter("device").unwrap_or("local")).ok_or("未找到设备")?)
    } else { None };
    let mut items = Vec::new();
    let overview=q.is_empty() && filter("group").is_none() && filter("detail")!=Some("schema")
        && args.get("cursor").and_then(Value::as_u64).unwrap_or(0)==0;
    let mut groups:BTreeMap<&str,(&str,usize,usize)>=BTreeMap::new();
    for op in ops {
        if filter("domain").is_some_and(|v| v != op.domain()) ||
            filter("group").is_some_and(|v| v != op.group()) ||
            filter("tag").is_some_and(|v| !op.tags.iter().any(|t| t == v)) { continue; }
        let Some(score) = op.score(&q, &normalized) else { continue };
        let effective = if let (Some(rows),Some(target)) = (&rows, selected) {
            let row = if op.scope == "access_node" { row_for(rows,"local").ok_or("未找到本机节点")? } else { target };
            if only && support(op,row).0 != "candidate" { continue; }
            Some(row)
        } else { None };
        if overview {
            let stats=groups.entry(op.group()).or_insert((op.domain(),0,0));
            stats.1+=1;
            stats.2+=if op.direct_tool.is_some(){1}else{0};
        }
        // Keep high-level entry points ahead of attachment and maintenance
        // operations on broad assistant searches. Preserve public MCP ordering.
        let primary=!public && matches!(op.id.as_str(),"agent.claude.projects"|"agent.claude.sessions"|
            "agent.provider.list"|"agent.codex.sessions"|"agent.provider.refresh");
        items.push((score,primary,op,effective));
    }
    // Stable sort keeps the catalog's ID order within each rank.
    if !q.is_empty() {
        items.sort_by_key(|(score,primary,..)| std::cmp::Reverse((*score,*primary)));
    }
    let detail = filter("detail").or_else(|| (!public).then_some("brief"));
    let with_schema = detail == Some("schema") || (!public && items.len() <= 5);
    let (mut result, page) = crate::node::offset_page(items, args["cursor"].as_u64().unwrap_or(0),
        args["limit"].as_u64().unwrap_or(20) as usize);
    // Sort references and materialize only the requested page. A one-row
    // schema lookup must not clone every matching operation or device report.
    let matches: Vec<_> = page.map(|(_,_,op,effective)| {
        let mut row = if detail == Some("brief") && !with_schema { op.brief() } else { op.entry(with_schema) };
        if let Some(device) = effective {
            row["availability"] = if detail == Some("brief") {
                let (state,raw_ssh) = support(op, device);
                json!({"state":state,"raw_ssh":raw_ssh})
            } else { availability(op,device) };
        }
        row
    }).collect();
    result["matches"] = Value::Array(matches);
    if detail == Some("brief") && selected.is_some() {
        result["availability_note"] = "Cached support only. raw_ssh does not imply helper access.".into();
    }
    if overview {
        result["groups"] = Value::Array(groups.into_iter().map(|(group,(domain,total,direct_tools))|
            json!({"domain":domain,"group":group,"total":total,"direct_tools":direct_tools})).collect());
    }
    if public && args.as_object().is_some_and(Map::is_empty) {
        // Preserve the exact legacy directory field and component IDs.
        result["devices"] = host.devices()?;
        result["mcp_capabilities"] = json!([CLAUDE]);
    }
    Ok(result)
}
fn describe(args: &Value) -> Result<Value,String> {
    describe_scoped(args,operations().iter(),true)
}
fn describe_scoped<'a>(args:&Value,ops:impl Iterator<Item=&'a Operation>,public:bool)->Result<Value,String>{
    validate(args, &SCHEMA_DESCRIBE, "arguments")?;
    if !args.as_object().is_some_and(|obj| obj.len() == 1) { return Err("请指定 id、group 或 ids 中的一项".into()); }
    // Check grants once per operation even for a request with 20 IDs.
    let visible: Vec<_> = if public && !args["group"].is_string() { Vec::new() } else { ops.collect() };
    let resolve = |id: &str| {
        if public {return find(id)}
        visible.iter().copied().find(|op|op.id==id || op.direct_tool.as_deref()==Some(id))
            .ok_or_else(||"操作不存在或未授权，请按关键词查找可用操作".to_owned())
    };
    let ops: Vec<&Operation> = if let Some(id) = args.get("id").and_then(Value::as_str) {
        let op = resolve(id)?;
        if !public {
            return Ok(op.entry(true));
        }
        vec![op]
    } else if let Some(group) = args.get("group").and_then(Value::as_str) {
        let ops: Vec<_> = visible.into_iter().filter(|op| op.group() == group).collect();
        if ops.is_empty() { return Err("未知能力组".into()); }
        ops
    } else if let Some(ids) = args.get("ids").and_then(Value::as_array) {
        ids.iter().map(|id| resolve(id.as_str().unwrap())).collect::<Result<_,_>>()?
    } else { return Err("请指定 id、group 或 ids 中的一项".into()); };
    let rows = Value::Array(ops.into_iter().map(|op| op.entry(true)).collect());
    Ok(Value::Object(Map::from_iter([("operations".into(), rows)])))
}
impl Operation {
    pub(crate) fn validate(&self, args: &Value) -> Result<(), String> {
        validate(args, &self.schema, "arguments")
    }

    fn execute(&self, host: &mut impl Host, args: &Value) -> Result<Value, String> {
        self.validate(args)?;
        host.native_operation(&self.id, args)
    }

    fn format(&self) -> Format {
        if self.result_format.as_deref() == Some("android") { Format::Android }
        else if self.component.as_ref().is_some_and(|action| action["image"] == true) { Format::Image }
        else { Format::Json }
    }
}

// The caller applies grants and account binding. Only public operation IDs can
// enter this path. Private panel intents and legacy component names stay out.
pub(crate) fn assistant_call(host: &mut impl Host, id: &str, args: &Value) -> Result<Value, String> {
    let op = find(id)?;
    op.format().assistant(op.execute(host, args))
}

// Assistant-only overlay. Authorization is applied BEFORE scoring, counting,
// grouping and paging. Never pass legacy component IDs through this view.
pub(crate) fn ai_discovery_schema(name:&str)->Value{
    if name=="list_capabilities" {return SCHEMA_LIST.clone()}
    let mut s=SCHEMA_DESCRIBE.clone();
    s["properties"].as_object_mut().unwrap().remove("capability");
    s
}
pub(crate) fn ai_discover(
    host: &mut impl Host,
    name: &str,
    args: &Value,
    panel: &[Operation],
    allow: impl Fn(&str) -> bool,
) -> Result<Value, String> {
    let ops = operations().iter().chain(panel).filter(|op| allow(&op.id));
    if name == "list_capabilities" {
        list_scoped(host, args, ops, false)
    } else if args.get("capability").is_some() {
        Err("请选择规范操作 ID".into())
    } else {
        describe_scoped(args, ops, false)
    }
}

pub(crate) fn android_write(id: &str) -> Option<bool> {
    let op = find(id).ok()?;
    (op.format() == Format::Android && id.starts_with("android.")).then(|| !op.read_only())
}

// The panel has a restricted set of extra Claude routes. Read-only POSTs
// (options, usage, extensions) need no state broadcast.
pub(crate) fn panel_mutates(id: &str) -> bool {
    if matches!(id, "agent.claude.messages" | "agent.claude.live" | "agent.claude.options"
        | "agent.claude.limits" | "agent.claude.tool") {
        return false;
    }
    !find(id).is_ok_and(|op| op.read_only())
}

pub(crate) fn panel_codex(host: &mut impl Host, id: &str, args: &Value) -> Result<Value,String> {
    if !matches!(id,"agent.codex.sessions"|"agent.codex.history"|"agent.codex.submit"|"agent.codex.models"|"agent.codex.limits") {
        return Err("未知 Codex 操作".into());
    }
    if !args.is_object() { return Err("Codex 参数无效".into()); }
    find(id)?.execute(host, args)
}

// The panel and approved phones share these fixed Claude routes and their
// trimmed results. An operation outside this list has no session view.
const PANEL_CLAUDE: &[&str] = &["agent.claude.projects","agent.claude.sessions","agent.claude.state",
    "agent.claude.messages","agent.claude.live","agent.claude.tool","agent.claude.options","agent.claude.limits",
    "agent.claude.register_project","agent.claude.create","agent.claude.resume","agent.claude.send","agent.claude.attach",
    "agent.claude.configure","agent.claude.interrupt","agent.claude.respond","agent.claude.rename","agent.claude.fork",
    "agent.claude.stop","agent.claude.extensions","agent.claude.mcp_reconnect"];

pub(crate) fn is_panel_claude(id: &str) -> bool { PANEL_CLAUDE.contains(&id) }

// Reuse the MCP contract for project/session identity. cc-messages is the
// existing console's tail reader.
pub(crate) fn panel_claude_action(id: &str, args: &Value) -> Result<Value,String> {
    if !is_panel_claude(id) { return Err("未知 Claude Code 操作".into()); }
    // The panel can neither select a URL nor forward arbitrary CLI controls.
    let extra = match id {
        "agent.claude.options" => Some(("POST","/api/agent-options")),
        "agent.claude.configure" => Some(("POST","/api/agent-configure")),
        "agent.claude.live" => Some(("GET","/api/agent-live")),
        "agent.claude.tool" => Some(("GET","/api/agent-tool")),
        "agent.claude.limits" => Some(("POST","/api/quota")),
        "agent.claude.attach" => Some(("POST","/api/agent-attach")),
        _ => None,
    };
    if let Some((method,path))=extra {
        let mut schema=find("agent.claude.state")?.schema.clone();
        let props=&mut schema["properties"];
        match id {
            "agent.claude.live" => {
                for field in ["after","revision"] {
                    props[field]=json!({"type":"integer","minimum":0});
                }
                props["source"]=json!({"type":"string","maxLength":8192});
            }
            "agent.claude.options" => {
                props["refresh"]=json!({"type":"boolean"});
                schema["required"]=json!(["device"]);
            }
            "agent.claude.limits" => schema=find("agent.claude.projects")?.schema.clone(),
            "agent.claude.configure" => {
                props["mode"]=json!({"enum":["auto","default","acceptEdits","plan"]});
                props["effort"]=json!({"enum":["low","medium","high","xhigh","max",null]});
                props["model"]=json!({"type":["string","null"]});
            }
            "agent.claude.tool" => {
                props["tool"]=json!({"type":"string"});
                schema["required"]=json!(["device","id","session","tool"]);
            }
            "agent.claude.attach" => {
                schema=find("agent.claude.send")?.schema.clone();
                schema["properties"]["files"]=json!({"type":"array","maxItems":8,"minItems":1,
                    "items":{"type":"object","properties":{"name":{"type":"string"},"data":{"type":"string"}},
                        "required":["name","data"],"additionalProperties":false}});
                schema["required"]=json!(["device","id","session","files","text"]);
            }
            _=>{}
        }
        validate(args,&schema,"arguments")?;
        return Ok(json!({"method":method,"path":path}));
    }
    let chat = id == "agent.claude.messages";
    let op = find(if chat { "agent.claude.state" } else { id })?;
    if chat {
        let mut schema = op.schema.clone();
        schema["properties"]["before"] = json!({"type":"integer","minimum":0});
        schema["properties"]["source"] = json!({"type":"string","maxLength":8192});
        validate(args,&schema,"arguments")?;
        return Ok(json!({"method":"GET","path":"/api/cc-messages"}));
    }
    op.validate(args)?;
    let mut action = op.component.clone().ok_or("缺少 Claude Code 组件")?;
    if id == "agent.claude.register_project" {
        // A new Agent chat must not change the dedicated console's active project.
        action["defaults"]["select"] = false.into();
    }
    Ok(action)
}

pub(crate) fn component_action(id: &str) -> Option<(&'static Value, bool)> {
    let op = find(id).ok()?;
    Some((op.component.as_ref()?, !op.read_only()))
}
pub(crate) fn direct(name: &str) -> Option<&'static Operation> {
    operations().iter().find(|op| op.direct_tool.as_deref() == Some(name))
}
fn requested(name: &str, args: &Value) -> Option<&'static Operation> {
    if name == "call_capability" { find(args["id"].as_str()?).ok() } else { direct(name) }
}

pub(super) fn result(name: &str, args: &Value, value: Result<Value,String>, structured: bool) -> Value {
    requested(name, args).map_or(Format::Json, Operation::format).mcp(value, structured)
}

pub(super) fn mutates(request: &Value) -> bool {
    if request["method"] != "tools/call" { return false; }
    let params = &request["params"];
    let args = &params["arguments"];
    let Some(name) = params["name"].as_str() else { return false };
    if name == "call_capability" && !args["id"].is_string() {
        return args["capability"].as_str().and_then(definition)
            .and_then(|def| args["operation"].as_str().and_then(|op| def["actions"].get(op)))
            .is_some_and(|action| action["method"] == "POST");
    }
    requested(name, args).is_some_and(|op| !op.read_only())
}

pub(super) fn dispatch(host: &mut impl Host, name: &str, args: &Value) -> Option<Result<Value,String>> {
    let object = args.as_object()?;
    match name {
        "list_capabilities" => Some(list(host, args)),
        "describe_capability" if !object.contains_key("capability") => Some(describe(args)),
        "call_capability" if object.contains_key("id") => Some((|| {
            validate(args, &SCHEMA_CALL, "arguments")?;
            if object.keys().any(|k| !matches!(k.as_str(),"id"|"arguments")) {
                return Err("正式能力 ID 不能与旧式调用参数混用".into());
            }
            let op = find(args["id"].as_str().ok_or("能力 ID 无效")?)?;
            op.execute(host, args.get("arguments").unwrap_or(&json!({})))
        })()),
        _ => direct(name).map(|op| op.execute(host, args)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Fake;
    impl Host for Fake {
        fn devices(&mut self) -> Result<Value,String> { Ok(json!([{"id":"local"}])) }
        fn component(&mut self, _: &Value, _: &str) -> Result<super::super::Component, String> {
            Err("no component".into())
        }
        fn catalog_devices(&mut self) -> Result<Vec<Value>,String> {
            Ok(vec![json!({"id":"local","local":true,"connection_state":"local","rclone_present":true,
                "capabilities":["node.management.v1"]}),
                json!({"id":"shared","local":false,"connection_state":"unpaired","capabilities":[CLAUDE]})])
        }
        fn native_operation(&mut self,id:&str,args:&Value)->Result<Value,String> { Ok(json!({"id":id,"args":args})) }
    }
    fn call(name:&str,args:Value)->Result<Value,String> {
        dispatch(&mut Fake, name, &args).unwrap()
    }
    #[test]
    fn the_phone_leaves_the_connection_out_of_exactly_the_reads_that_refuse_it() {
        // The phone adds the current connection for every further device. Only a
        // remote device shows a mismatch, so compare both lists here.
        let source = include_str!("../../../android/app/src/main/java/org/weviar/android/ConsolePolicy.kt");
        let list = source.split_once("readsWithoutConnection = setOf(").unwrap().1.split_once("\n)").unwrap().0;
        let phone = list.split('"').skip(1).step_by(2).collect::<std::collections::BTreeSet<_>>();
        let refused = operations().iter().filter(|op| {
            let fields = &op.schema["properties"];
            fields["device"].is_object() && !fields["connection"].is_object()
        }).map(|op| op.id.as_str()).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(phone, refused);
    }

    #[test]
    fn the_phone_repeats_only_operations_that_read() {
        // After a broken connection the phone sends these again by their last word.
        let source = include_str!("../../../android/app/src/main/java/org/weviar/android/ConsolePolicy.kt");
        let list = source.split_once("readWords = setOf(").unwrap().1.split_once("\n)").unwrap().0;
        let words = list.split('"').skip(1).step_by(2).collect::<Vec<_>>();
        assert!(words.len() > 10);
        let writes = operations().iter().map(|op| op.id.as_str()).chain(PANEL_CLAUDE.iter().copied())
            .filter(|id| words.contains(&id.rsplit('.').next().unwrap()) && panel_mutates(id)).collect::<Vec<_>>();
        assert!(writes.is_empty(), "{writes:?}");
    }

    #[test]
    fn codex_panel_and_mcp_accept_same_account_bound_queries() {
        for (id, args) in [
            ("agent.codex.sessions", json!({"device":"local","owner_account":"fixture","query":"reply"})),
            ("agent.codex.history", json!({"device":"local","owner_account":"fixture","thread_id":"thread","limit":5})),
            ("agent.codex.models", json!({"device":"local","owner_account":"fixture"})),
            ("agent.codex.limits", json!({"device":"local","owner_account":"fixture"})),
        ] {
            let result=panel_codex(&mut Fake,id,&args).unwrap();
            assert_eq!(result,call("call_capability",json!({"id":id,"arguments":args})).unwrap());
        }
        let args=json!({"device":"local","thread_id":"thread"});
        assert!(panel_codex(&mut Fake,"agent.codex.history",&args).is_err());
        assert!(panel_codex(&mut Fake,"agent.codex.devices",&json!({})).is_err());
    }
    #[test]
    fn claude_panel_reuses_session_contract_and_only_allows_scoped_routes() {
        let mut args=json!({"device":"peer","owner_account":"user","connection":"generation","id":"project","session":"sid"});
        assert!(!panel_mutates("agent.claude.extensions"));
        assert!(!panel_mutates("agent.claude.live"));
        assert!(panel_mutates("agent.claude.configure"));
        assert!(panel_mutates("agent.claude.mcp_reconnect"));
        let route=panel_claude_action("agent.claude.messages",&args).unwrap();
        assert_eq!(route["path"],"/api/cc-messages");
        let mut stream=args.clone();
        stream["source"]=json!("log");
        stream["after"]=json!(42);
        stream["revision"]=json!(5);
        assert_eq!(panel_claude_action("agent.claude.live",&stream).unwrap()["path"],"/api/agent-live");
        stream["after"]=json!(-1);
        assert!(panel_claude_action("agent.claude.live",&stream).is_err());
        assert_eq!(route["method"],"GET");
        assert!(panel_claude_action("agent.claude.send",&args).is_err());
        args["text"]="prompt".into();
        assert_eq!(panel_claude_action("agent.claude.send",&args).unwrap()["path"],"/api/message");
        assert!(panel_claude_action("agent.claude.interrupt",&args).is_err());
        assert!(panel_claude_action("agent.claude.messages",&args).is_err());
        let session=json!({"device":"peer","owner_account":"user","connection":"generation","id":"project","session":"sid"});
        let with=|key:&str,value:&str|{let mut v=session.clone();v[key]=value.into();v};
        assert_eq!(panel_claude_action("agent.claude.fork",&session).unwrap()["path"],"/api/session-fork");
        assert_eq!(panel_claude_action("agent.claude.stop",&session).unwrap()["path"],"/api/stop");
        assert_eq!(panel_claude_action("agent.claude.extensions",&session).unwrap()["path"],"/api/extensions");
        assert_eq!(panel_claude_action("agent.claude.rename",&with("title","名称")).unwrap()["path"],"/api/session-rename");
        assert!(panel_claude_action("agent.claude.rename",&session).is_err());
        let reconnect=panel_claude_action("agent.claude.mcp_reconnect",&with("server","wevia")).unwrap();
        assert_eq!((reconnect["path"].as_str(),reconnect["defaults"]["action"].as_str()),(Some("/api/extension-action"),Some("reconnect")));
        // The page cannot turn a reconnect into another extension action.
        let mut other=with("server","wevia");
        other["action"]="reload-plugins".into();
        assert!(panel_claude_action("agent.claude.mcp_reconnect",&other).is_err());
        for id in ["agent.claude.connect","agent.claude.reload_plugins","agent.claude.set_project_settings"] {
            assert!(panel_claude_action(id,&session).is_err(),"{id}");
        }
        let register = json!({"device":"peer","owner_account":"user","connection":"generation","workspace":"/tmp/project"});
        let action = panel_claude_action("agent.claude.register_project", &register).unwrap();
        assert_eq!(action["defaults"]["select"], false);
    }
    #[test]
    fn external_tools_registry_is_read_only_discoverable_and_version_gated() {
        let id="device.external_tools.list";
        let op=find(id).unwrap();
        assert!(op.read_only() && !op.destructive() && op.direct_tool.is_none());
        let mut row=json!({"id":"local","local":true,"connection_state":"local","capabilities":["node.management.v1"]});
        assert_eq!(availability(op,&row)["state"],"not_reported");
        row["capabilities"].as_array_mut().unwrap().push(json!("node.external-tools.v1"));
        assert_eq!(availability(op,&row)["state"],"candidate");
        let list=call("list_capabilities",json!({"query":"playwright","detail":"schema"})).unwrap();
        assert!(list["matches"].as_array().unwrap().iter().any(|v|v["id"]==id));
        let args=json!({"id":id,"arguments":{"device":"local","limit":20,"query":"browser"}});
        assert!(call("call_capability",args.clone()).is_ok());
        assert!(!mutates(&json!({"method":"tools/call","params":{"name":"call_capability","arguments":args}})));
        for bad in [json!({"device":"local","limit":0}),json!({"device":"local","cursor":65}),json!({"device":"local","execute":true})] {
            assert!(call("call_capability",json!({"id":id,"arguments":bad})).is_err());
        }
        assert!(call("call_capability",json!({"id":"device.external_tools.put","arguments":{"device":"local"}})).is_err());
    }
    #[test]
    fn direct_tools_and_catalog_share_one_schema_and_dispatch() {
        let mut names = std::collections::HashSet::new();
        for tool in tools().as_array().unwrap() {
            assert!(names.insert(tool["name"].as_str().unwrap()));
        }
        let mut ids = std::collections::HashSet::new();
        for op in operations() {
            assert!(ids.insert(op.id.as_str()));
            if let Some(name) = &op.direct_tool {
                let tool = tools().as_array().unwrap().iter().find(|v| v["name"] == name.as_str()).unwrap();
                assert_eq!(tool["inputSchema"],op.schema);
            }
        }
        let args = json!({"location":{"source":"local","path":"/"},"refresh":false,"project_directory":true,"after":[true,"a"]});
        assert_eq!(call("browse_files",args.clone()).unwrap(),
            call("call_capability",json!({"id":"storage.directory.browse","arguments":args})).unwrap());
        for invalid in [
            json!({"location":{"source":"local"}}),
            json!({"location":{"source":"local","path":"/","oops":1}}),
            json!({"location":{"source":"local","path":"/"},"refresh":"yes"}),
            json!({"location":{"source":"local","path":"/"},"order":"wrong"}),
            json!({"location":{"source":"local","path":"/"},"after":4}),
        ] {
            assert!(call("browse_files",invalid).is_err());
        }
        assert!(call("call_capability",json!({"id":"future.operation.not_implemented"})).is_err());
        assert!(call("call_capability",json!({"id":"device.directory.list","device":"local"})).is_err());
    }
    #[test]
    fn project_and_directory_tools_keep_identity_guards_and_mutation_annotations() {
        let args = json!({"name":"项目","device_id":"a".repeat(64),"member":"b".repeat(64),
            "incarnation":"c".repeat(32),"local_incarnation":"d".repeat(32),"request_id":"e".repeat(32),"path":"/fixture"});
        assert_eq!(call("create_project", args.clone()).unwrap(),
            call("call_capability", json!({"id":"project.workspace.create","arguments":args})).unwrap());
        for required in ["member", "incarnation", "local_incarnation", "request_id"] {
            let mut missing = args.clone();
            missing.as_object_mut().unwrap().remove(required);
            assert!(call("create_project", missing).is_err(), "{required}");
        }
        assert!(call("list_projects", json!({})).is_ok());
        assert!(call("get_project_workspace", json!({"project_id":"fixture"})).is_ok());
        assert!(call("create_directory", json!({"location":{"source":"local","path":"/fixture"},"name":"child"})).is_ok());
        assert!(call("create_directory", json!({"location":{"source":"local","path":"/fixture"},"name":"child","recursive":true})).is_err());
        assert!(mutates(&json!({"method":"tools/call","params":{"name":"create_project","arguments":args}})));
        assert!(!mutates(&json!({"method":"tools/call","params":{"name":"list_projects"}})));
        assert!(find("device.mesh.status").unwrap().read_only());
        assert!(find("project.workspace.remove").unwrap().destructive());
        assert!(!find("storage.directory.create").unwrap().destructive());
        assert_eq!(availability(find("storage.directory.create").unwrap(),
            &json!({"id":"local","local":true,"connection_state":"local","rclone_present":false}))["state"],
            "candidate", "ordinary local mkdir must remain discoverable without Rclone");
    }
    #[test]
    fn m1_direct_and_generic_use_the_same_validation_and_annotations() {
        let args=json!({"source":{"source":"local","path":"/a"},"destination":{"source":"local","path":"/b"},"directory":false});
        let direct=call("copy_files",args.clone()).unwrap();
        let registered=json!({"source":"peer/fixture","path":r"\\wsl.localhost\Demo\home\项目","native_path":true,"connection":"fixture"});
        assert!(call("browse_files",json!({"location":registered})).is_ok());
        for (src,dst) in [(&registered,&args["destination"]),(&args["source"],&registered)] {
            assert!(call("copy_files",json!({"source":src,"destination":dst,"directory":true})).is_ok());
        }
        assert_eq!(direct,call("call_capability",json!({"id":"storage.transfer.start","arguments":args})).unwrap());
        let def=call("describe_capability",json!({"id":"storage.transfer.start"})).unwrap();
        assert_eq!(def["operations"][0]["annotations"]["readOnlyHint"],false);
        assert_eq!(def["operations"][0]["annotations"]["destructiveHint"],true);
        assert!(mutates(&json!({"method":"tools/call","params":{"name":"copy_files","arguments":args}})));
        assert!(mutates(&json!({"method":"tools/call","params":{"name":"call_capability","arguments":{"id":"device.lifecycle.rename"}}})));
        assert!(!mutates(&json!({"method":"tools/call","params":{"name":"list_devices"}})));
        assert!(call("copy_files",json!({"source":{"source":"local","path":"/a"},"destination":{"source":"local","path":"/b"},"directory":"false"})).is_err());
        assert!(call("call_capability",json!({"id":"system.process.terminate","arguments":{"device":"local","pid":1,"identity":"invalid"}})).is_err());
        for id in ["device.connection.pair", "device.connection.unpair", "device.connection.authorize_key",
            "device.lifecycle.invite", "device.lifecycle.retire", "device.lifecycle.replace"] {
            assert!(find(id).is_err());
            assert!(call("call_capability", json!({"id":id, "arguments":{}})).is_err());
        }
        let policy=crate::storage::cloud::default_policy();
        assert!(call("call_capability",json!({"id":"storage.cloud.set_policy","arguments":{"device":"local","remote":"fixture","policy":policy}})).is_ok());
        assert!(call("call_capability",json!({"id":"storage.cloud.set_policy","arguments":{"device":"local","remote":"fixture","policy":{"upload_limit":0}}})).is_err());
    }
    #[test]
    fn native_objects_and_content_use_existing_tools_and_discovered_operations() {
        let object=json!({"owner":{"endpoint":"a".repeat(64),"member":"b".repeat(64),"incarnation":"c".repeat(32)},
            "root":"grant","grant_version":7,"object_id":"opaque","version":null});
        let location=json!({"source":format!("peer/{}","a".repeat(64)),"connection":"selected","object":object});
        let browse=json!({"location":location});
        assert_eq!(call("browse_files",browse.clone()).unwrap(),
            call("call_capability",json!({"id":"storage.directory.browse","arguments":browse})).unwrap());
        let copy=json!({"source":location,"destination":{"source":"local","path":"/receive"},"directory":false,"request_id":"d".repeat(32)});
        assert!(call("copy_files",copy).is_ok());
        for field in ["owner","root","grant_version","object_id"] {
            let mut invalid=browse.clone();
            invalid["location"]["object"].as_object_mut().unwrap().remove(field);
            assert!(call("browse_files",invalid).is_err(),"{field}");
        }
        let descriptions=call("list_capabilities",json!({"domain":"content","limit":20,"detail":"schema"})).unwrap();
        assert_eq!(descriptions["total"],4);
        for id in ["content.item.send","content.inbox.list","content.item.mark_read","content.item.receipt"] {
            assert!(find(id).unwrap().direct_tool.is_none(),"content stays in the discovered catalog");
        }
        let send=json!({"id":"content.item.send","arguments":{"device":"local","request_id":"e".repeat(32),
            "item":{"kind":"text","text":"fixture"}}});
        assert!(call("call_capability",send.clone()).is_ok());
        assert!(mutates(&json!({"method":"tools/call","params":{"name":"call_capability","arguments":send}})));
        assert!(call("call_capability",json!({"id":"content.item.send","arguments":{"device":"local","item":{"kind":"text","text":"missing receipt ID"}}})).is_err());
        assert!(call("call_capability",json!({"id":"content.item.receipt","arguments":{"device":"local","original_request_id":"e".repeat(32)}})).is_ok());
    }

    #[test]
    fn m2_task_reference_does_not_depend_on_pairing_generation() {
        let task=json!({"kind":"command","owner_device":"device","owner_account":"fixture","id":"a".repeat(32)});
        assert!(call("get_task",json!({"task":task})).is_ok());
        assert!(call("cancel_task",json!({"task":task,"connection":"current-generation"})).is_ok());
        assert!(call("get_task",json!({"task":{"kind":"command","owner_device":"device"}})).is_err());
        assert!(call("run_command",json!({"device":"local","command":"exit 7","timeout_seconds":31})).is_err());
        assert!(call("create_terminal",json!({"device":"local","rows":0})).is_err());
        assert!(call("call_capability",json!({"id":"task.record.respond","arguments":{"task":task}})).is_err());
        let codex=json!({"kind":"codex","owner_device":"device","owner_account":"fixture","id":"codex_".to_owned()+&"a".repeat(24)});
        assert!(call("respond_to_task",json!({"task":codex,"connection":"gen","request_id":"question","answers":null})).is_ok());
    }
    #[test]
    fn transfer_task_binding_fields_are_scoped_to_task_references() {
        let task=json!({"kind":"transfer","owner_device":"device","owner_account":"fixture",
            "id":"a".repeat(32),"owner_member":"b".repeat(64),"owner_incarnation":"c".repeat(32)});
        assert!(call("get_task",json!({"task":task})).is_ok());
        assert!(call("get_task_output",json!({"task":task,"stream":"results"})).is_ok());
        assert!(call("cancel_task",json!({"task":task,"connection":"current"})).is_ok());
        for op in operations().iter().filter(|op|op.id.starts_with("terminal.")){
            assert!(op.schema["properties"].get("owner_member").is_none(), "{}",op.id);
            assert!(op.schema["properties"].get("owner_incarnation").is_none(), "{}",op.id);
        }
    }
    #[test]
    fn project_agent_tools_require_selected_identity_and_share_the_canonical_schema() {
        for id in ["project.agent.sessions","agent.claude.project_open"] {
            assert!(find(id).unwrap().required_capabilities.iter().any(|cap|cap==super::super::PROJECT_AGENT_MCP));
        }
        assert!(!find("agent.codex.submit").unwrap().required_capabilities.iter()
            .any(|cap|cap==super::super::PROJECT_AGENT_MCP),"plain delegation remains available on older nodes");
        let project=json!({"project_id":"p","directory_id":"d","working_directory":"/fixture",
            "member":"member","incarnation":"first"});
        let args=json!({"device":"local","owner_account":"fixture","request_id":"a".repeat(24),
            "task":"inspect","weviar_project":project,"model":"fixture","write":false});
        assert_eq!(call("delegate_to_codex",args.clone()).unwrap(),
            call("call_capability",json!({"id":"agent.codex.submit","arguments":args})).unwrap());
        for key in ["working_directory","member","incarnation"] {
            let mut missing=args.clone();missing["weviar_project"].as_object_mut().unwrap().remove(key);
            assert!(call("delegate_to_codex",missing).is_err(),"{key}");
        }
        let mut injected=args.clone();injected["weviar_project"]["mcp_url"]=json!("http://elsewhere");
        assert!(call("delegate_to_codex",injected).is_err());
        let open=json!({"device":"local","project_id":"p","main_directory":"d","working_directory":"/fixture",
            "member":"member","incarnation":"first","request_id":"a".repeat(24)});
        assert_eq!(call("open_project_claude_session",open.clone()).unwrap(),
            call("call_capability",json!({"id":"agent.claude.project_open","arguments":open})).unwrap());
        let mut prompt=open.clone();prompt["text"]=json!("must not start a turn");
        assert!(call("open_project_claude_session",prompt).is_err());
        let handle=json!({"device":"local","owner_account":"fixture","id":"p","session":"s"});
        for (name,id) in [("get_claude_session","agent.claude.state"),("interrupt_claude","agent.claude.interrupt")] {
            assert_eq!(call(name,handle.clone()).unwrap(),
                call("call_capability",json!({"id":id,"arguments":handle})).unwrap());
        }
    }
    #[test]
    fn m4_watch_uses_shared_task_contract_and_typed_schema() {
        let args=json!({"device":"local","id":"project","session":"session","request_id":"a".repeat(32),
            "repo":"owner/project","event":"pull_request","actions":["opened"]});
        assert_eq!(call("wait_for_github_event",args.clone()).unwrap(),
            call("call_capability",json!({"id":"event.github.watch","arguments":args})).unwrap());
        let task=json!({"kind":"github","owner_device":"device","owner_account":"fixture","id":format!("github_{}","a".repeat(32))});
        assert!(call("get_task",json!({"task":task})).is_ok());
        assert!(call("get_task_output",json!({"task":task,"stream":"events","offset":2,"limit":10})).is_ok());
        assert!(call("cancel_task",json!({"task":task,"connection":"current"})).is_ok());
        assert!(call("respond_to_task",json!({"task":task,"request_id":"q","answers":null})).is_err());
    }
    #[test]
    fn m5_exact_tool_names_and_group_overview() {
        for op in operations().iter().filter(|op|op.direct_tool.is_some()) {
            let name=op.direct_tool.as_deref().unwrap();
            let result=call("list_capabilities",json!({"query":name,"limit":1,"detail":"schema"})).unwrap();
            assert_eq!(result["matches"][0]["id"],op.id,"{name}");
            assert_eq!(result["matches"][0]["inputSchema"],op.schema);
        }
        let a=call("list_capabilities",json!({"query":"copy-files","limit":1})).unwrap();
        assert_eq!(a["matches"][0]["id"],"storage.transfer.start");
        let first=call("list_capabilities",json!({"limit":1})).unwrap();
        for domain in [None,Some("storage")] {
            let args=match domain {
                Some(domain)=>json!({"domain":domain,"limit":1}),
                None=>json!({"limit":1}),
            };
            let listed=call("list_capabilities",args).unwrap();
            let mut grouped:BTreeMap<&str,Vec<&Operation>>=BTreeMap::new();
            for op in operations().iter().filter(|op|domain.is_none_or(|d|op.domain()==d)) {
                grouped.entry(op.group()).or_default().push(op);
            }
            let expected:Vec<_>=grouped.iter().map(|(group,ops)|json!({
                "group":group,"domain":ops[0].domain(),"total":ops.len(),
                "direct_tools":ops.iter().filter(|op|op.direct_tool.is_some()).count(),
            })).collect();
            assert_eq!(listed["groups"],json!(expected));
            assert_eq!(listed["total"],json!(grouped.values().map(Vec::len).sum::<usize>()));
        }
        let next=call("list_capabilities",json!({"limit":1,"cursor":first["next_cursor"]})).unwrap();
        assert!(next.get("groups").is_none());
    }
    #[test]
    fn hub_discovery_includes_schema_for_five_or_fewer_matches() {
        let allow = |id: &str| !id.starts_with("panel.");
        for detail in [None, Some("brief")] {
            let mut args = json!({"query":"device.directory.list"});
            if let Some(detail) = detail {
                args["detail"] = json!(detail);
            }
            let small = ai_discover(&mut Fake, "list_capabilities", &args, &[], allow).unwrap();
            assert!(small["total"].as_u64().unwrap() <= 5);
            let row = small["matches"].as_array().unwrap().iter()
                .find(|row| row["id"] == "device.directory.list").unwrap();
            assert_eq!(row["inputSchema"], find("device.directory.list").unwrap().schema);
        }
        let many = ai_discover(
            &mut Fake,
            "list_capabilities",
            &json!({"domain":"storage","limit":6}),
            &[],
            allow,
        )
        .unwrap();
        assert!(many["total"].as_u64().unwrap() > 5);
        assert!(many["matches"][0].get("inputSchema").is_none());
        let public = call("list_capabilities", json!({"query":"device.directory.list"})).unwrap();
        assert!(public["matches"][0].get("inputSchema").is_none());
    }
    #[test]
    fn panel_intents_require_a_grant_and_stay_out_of_public_discovery() {
        let panel = [Operation::panel("mesh-fixture", "测试", "code")];
        let id = panel[0].id.as_str();
        assert!(panel[0].confirm());
        let args = json!({"group":"panel.local"});
        let list = |permit| ai_discover(&mut Fake, "list_capabilities", &args, &panel,
            |op| permit && op == id).unwrap();
        assert_eq!(list(true)["matches"][0]["id"], id);
        assert_eq!(list(false)["total"], 0);
        assert!(ai_discover(&mut Fake, "describe_capability", &json!({"id":id}), &panel, |_| false).is_err());
        assert_eq!(call("list_capabilities", args).unwrap()["total"], 0);
        assert!(call("describe_capability", json!({"id":id})).is_err());
    }

    #[test]
    fn brief_discovery_keeps_ranking_pagination_and_availability() {
        for query in ["", "copy_files", "android"] {
            let mut args = json!({"query":query,"device":"local","limit":4});
            let full=call("list_capabilities",args.clone()).unwrap();
            args["detail"]="brief".into();
            let brief=call("list_capabilities",args).unwrap();
            for field in ["total","next_cursor","groups"] { assert_eq!(brief[field],full[field]); }
            assert_eq!(brief["matches"].as_array().unwrap().len(),full["matches"].as_array().unwrap().len());
            for (index, row) in brief["matches"].as_array().unwrap().iter().enumerate() {
                let original=&full["matches"][index];
                for key in ["id","scope","annotations","direct_tool"] { assert_eq!(row[key],original[key]); }
                assert_eq!(row["availability"]["state"],original["availability"]["state"]);
                assert!(row.get("inputSchema").is_none());
            }
            assert!(brief.to_string().len() < full.to_string().len());
        }
    }

    #[test]
    fn search_group_and_pagination_with_honest_availability() {
        let r=call("list_capabilities",json!({"query":"云盘容量","detail":"schema","limit":1})).unwrap();
        assert_eq!(r["matches"][0]["id"],"storage.cloud.capacity");
        assert!(r["matches"][0]["inputSchema"].is_object());
        let all=call("list_capabilities",json!({"domain":"storage","limit":2})).unwrap();
        let expected=operations().iter().filter(|op|op.domain()=="storage")
            .map(|op|op.id.clone()).collect::<std::collections::HashSet<_>>();
        assert_eq!(all["matches"].as_array().unwrap().len(),2);
        assert_eq!(all["total"],json!(expected.len()));
        let mut cursor=all["next_cursor"].clone();
        let mut ids=all["matches"].as_array().unwrap().iter()
            .map(|row|row["id"].as_str().unwrap().to_owned()).collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(),all["matches"].as_array().unwrap().len());
        while !cursor.is_null() {
            let next=call("list_capabilities",json!({"domain":"storage","limit":2,"cursor":cursor})).unwrap();
            assert_eq!(next["total"],all["total"]);
            let page=next["matches"].as_array().unwrap();
            assert!(!page.is_empty() && page.len()<=2);
            for row in page {
                assert!(ids.insert(row["id"].as_str().unwrap().to_owned()));
            }
            cursor=next["next_cursor"].clone();
        }
        assert_eq!(ids,expected);
        let group=call("describe_capability",json!({"group":"agent.claude"})).unwrap();
        let rows=group["operations"].as_array().unwrap();
        let ids=rows.iter().map(|row|row["id"].as_str().unwrap())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(ids.len(),rows.len());
        let expected=operations().iter().filter(|op|op.group()=="agent.claude")
            .map(|op|op.id.as_str()).collect::<std::collections::HashSet<_>>();
        assert_eq!(ids,expected);
        assert!(ids.contains("agent.claude.project_open"));
        let denied=call("list_capabilities",json!({"device":"shared","group":"agent.claude","available_only":true})).unwrap();
        assert_eq!(denied["total"],0);
        let old=call("list_capabilities",json!({})).unwrap();
        assert_eq!(old["mcp_capabilities"],json!([CLAUDE]));
        assert!(old["devices"].is_array());
    }

    #[test]
    fn android_operations_use_discovery_and_keep_strict_input_contracts() {
        let native = weviar_core::android_control::capability_entries();
        assert_eq!(native.len(), 6);
        assert_eq!(operations().iter().filter(|op| op.format() == Format::Android).count(), native.len());
        for entry in native {
            let id = entry["id"].as_str().unwrap();
            assert_eq!(android_write(id), Some(!entry["read_only"].as_bool().unwrap()));
            let op = find(id).unwrap();
            assert!(op.direct_tool.is_none());
            assert!(op.component.is_none());
            assert_eq!(op.result_format.as_deref(), Some("android"));
            assert_eq!(op.required_capabilities, [id]);
            // A bad screenshot degrades just the image, never the whole observation.
            let observation = json!({"nodes":[1],"image":{"data":"not-base64"}});
            let reply = result("call_capability", &json!({"id":id}), Ok(observation), false);
            assert_eq!(reply["isError"], false);
            assert_eq!(reply["structuredContent"]["nodes"], json!([1]));
            assert_eq!(reply["structuredContent"]["image"]["available"], false);
        }
        let mut args=json!({"device":"phone","connection":"generation","request_id":"original",
            "session_id":"session","observation_id":"obs","actions":[{"kind":"click","node_ref":"node"}]});
        assert!(call("call_capability",json!({"id":"android.input.execute","arguments":args})).is_ok());
        args["actions"][0]=json!({"kind":"tap","node_ref":"node"});
        assert!(call("call_capability",json!({"id":"android.input.execute","arguments":args})).is_err());
        assert!(call("call_capability",json!({"id":"android.control.open",
            "arguments":{"device":"phone","connection":"generation"}})).is_err());
        assert!(call("call_capability",json!({"id":"android.input.receipt",
            "arguments":{"device":"phone","connection":"generation","original_request_id":"original"}})).is_ok());
        assert!(mutates(&json!({"method":"tools/call","params":{"name":"call_capability",
            "arguments":{"id":"android.input.execute"}}})));
        assert!(!mutates(&json!({"method":"tools/call","params":{"name":"call_capability",
            "arguments":{"id":"android.input.receipt"}}})));
    }

}
