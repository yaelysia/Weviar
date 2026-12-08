//! Generic MCP routing for deployed node capabilities. The host resolves the
//! selected device through its existing pairing/forwarding policy.
use serde_json::{json, Map, Value};
use std::io::Read;
use std::sync::OnceLock;
use std::time::Duration;

mod ffi;
mod local_http;
mod catalog;
pub(crate) use catalog::component_action;
pub const CLAUDE: &str = "agent.claude-code.console";
const PROTOCOL: &str = "2025-11-25";
const STATELESS: &str = "2026-07-28";
const TASKS: &str = "io.modelcontextprotocol/tasks";
const SESSION_TOOLS: [&str; 6] = [
    "delegate_to_codex",
    "list_codex_devices",
    "list_codex_models",
    "get_codex_output",
    "answer_codex_question",
    "wait_for_github_event",
];

static DEFINITIONS: OnceLock<Value> = OnceLock::new();
static TOOLS: OnceLock<Value> = OnceLock::new();
static HTTP: OnceLock<ureq::Agent> = OnceLock::new();

fn definitions() -> &'static Map<String, Value> {
    DEFINITIONS
        .get_or_init(|| {
            serde_json::from_str(include_str!("../../wevia-capabilities.json"))
                .expect("capability definitions")
        })
        .as_object()
        .expect("capability map")
}
pub fn definition(id: &str) -> Option<&'static Value> {
    definitions().get(id)
}
fn tools() -> &'static Value {
    TOOLS.get_or_init(|| {
        serde_json::from_str(include_str!("../../wevia-mcp-tools.json")).expect("MCP tools")
    })
}

pub trait Host {
    fn devices(&mut self) -> Result<Value, String>;
    // The source-development Python bridge keeps its legacy tool set until
    // it has actual native operation routing; never advertise unusable tools.
    fn native_catalog(&self) -> bool { false }
    fn catalog_devices(&mut self) -> Result<Vec<Value>, String> { Err("未接入原生能力目录".into()) }
    fn native_operation(&mut self, _id: &str, _args: &Value) -> Result<Value, String> { Err("未接入原生能力".into()) }
    /// Must enforce the same component/account and pairing checks as a local
    /// action. The resulting URL belongs to a local or SSH-forwarded listener.
    fn component_url(&mut self, device: &Value, capability: &str) -> Result<String, String>;
}

#[derive(Debug)]
pub enum Failure {
    Unauthorized,
    Http(u16, String),
    Invalid(String),
}

fn backend() -> &'static ureq::Agent {
    HTTP.get_or_init(|| {
        ureq::AgentBuilder::new()
            .try_proxy_from_env(false)
            .redirects(0)
            .build()
    })
}

fn response(
    value: Result<ureq::Response, ureq::Error>,
    business_error: bool,
) -> Result<Value, Failure> {
    let res = match value {
        Ok(v) | Err(ureq::Error::Status(_, v)) => v,
        Err(ureq::Error::Transport(e)) => return Err(Failure::Invalid(e.to_string())),
    };
    if !(200..300).contains(&res.status()) {
        let status = res.status();
        let message = res.status_text().to_owned();
        if business_error {
            let mut data = Vec::new();
            let _ = res.into_reader().take(8192).read_to_end(&mut data);
            if let Ok(v) = serde_json::from_slice::<Value>(&data) {
                if let Some(msg) = v["error"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    return Err(Failure::Invalid(msg.into()));
                }
            }
        }
        return Err(Failure::Http(status, message));
    }
    serde_json::from_reader(res.into_reader()).map_err(|e| Failure::Invalid(e.to_string()))
}

fn display(e: Failure) -> String {
    match e {
        Failure::Http(s, m) => format!("HTTP Error {s}: {m}"),
        Failure::Invalid(m) => m,
        Failure::Unauthorized => "原生会话凭证无效".into(),
    }
}

fn fields<'a>(action: &'a Value, key: &str) -> Vec<&'a str> {
    action[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn invoke(host: &mut impl Host, args: &Map<String, Value>) -> Result<Value, String> {
    let id = args.get("capability").and_then(Value::as_str).unwrap_or("");
    let op = args.get("operation").and_then(Value::as_str).unwrap_or("");
    let def = definitions().get(id).ok_or("未知的 Wevia 能力操作")?;
    let action = def["actions"].get(op).ok_or("未知的 Wevia 能力操作")?;
    let empty = Map::new();
    let params = match args.get("arguments") {
        None => &empty,
        Some(v) => v.as_object().ok_or("未知的 Wevia 能力操作")?,
    };
    let required = fields(action, "required");
    let optional = fields(action, "optional");
    if required.iter().any(|&k| !params.contains_key(k))
        || params
            .keys()
            .any(|k| !required.contains(&k.as_str()) && !optional.contains(&k.as_str()))
    {
        return Err("能力参数不匹配，请先查询能力说明".into());
    }
    for (k, v) in params {
        let schema = &def["parameters"][k];
        let valid = match schema["type"].as_str() {
            Some("integer") => {
                (v.is_i64() || v.is_u64())
                    && schema["minimum"].as_i64().is_none_or(|min| {
                        v.as_u64().is_some_and(|u| min <= 0 || u >= min as u64)
                            || v.as_i64().is_some_and(|i| i >= min)
                    })
            }
            Some("string") => v.is_string(),
            Some("object") => v.is_object(),
            _ => false,
        };
        if !valid
            || schema["enum"]
                .as_array()
                .is_some_and(|values| !values.contains(v))
        {
            return Err(format!("能力参数 {k} 无效"));
        }
    }
    invoke_component(host,&args["device"],id,action,params)
}

// Only statically registered component operations enter this adapter.
// Keep the original HTTP/CSRF and account-aware component transport.
fn invoke_component(host:&mut impl Host,device:&Value,id:&str,action:&Value,params:&Map<String,Value>)->Result<Value,String> {
    let base = host.component_url(device, id)?;
    invoke_component_at(&base,action,params)
}
pub(crate) fn invoke_component_at(base:&str,action:&Value,params:&Map<String,Value>)->Result<Value,String> {
    let path = action["path"].as_str().ok_or("能力路径无效")?;
    let deadline = Duration::from_secs(35);
    if action["method"] == "GET" {
        let mut req = backend().get(&format!("{base}{path}")).timeout(deadline);
        for (k, v) in params {
            let text = v
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string());
            req = req.query(k, &text);
        }
        if action["binary"]==true {
            use base64::{engine::general_purpose::STANDARD,Engine};
            let res=match req.call() {
                Ok(res) if (200..300).contains(&res.status())=>res,
                other=>return response(other,true).map_err(display),
            };
            let mime=res.header("Content-Type").unwrap_or("application/octet-stream").to_owned();
            let mut data=Vec::new();
            res.into_reader().take((2<<20)+1).read_to_end(&mut data).map_err(|e|e.to_string())?;
            if data.len()>2<<20{return Err("工具图片超过 2 MiB，请通过原控制台查看".into());}
            return Ok(json!({"data":STANDARD.encode(&data),"encoding":"base64","media_type":mime,"size":data.len()}));
        }
        let mut result = response(req.call(), true).map_err(display)?;
        if path == "/api/projects" {
            if let Some(obj) = result.as_object_mut() {
                obj.remove("csrf");
            }
        }
        Ok(result)
    } else {
        let projects = response(
            backend()
                .get(&format!("{base}/api/projects"))
                .timeout(deadline)
                .call(),
            true,
        )
        .map_err(display)?;
        let csrf = projects["csrf"].as_str().ok_or("组件缺少会话令牌")?;
        let mut merged = action["defaults"].as_object().cloned().unwrap_or_default();
        merged.extend(params.clone());
        owner_component_post(base, path, "X-Workspace-Token", csrf, &Value::Object(merged), deadline)
    }
}

pub(crate) fn owner_component_post(
    base: &str, path: &str, header: &str, credential: &str, payload: &Value, timeout: Duration,
) -> Result<Value, String> {
    local_http::post(base, path, header, credential, payload, timeout).map_err(display)
}

fn describe(id: &Value) -> Result<Value, String> {
    let def = id
        .as_str()
        .and_then(|k| definitions().get(k))
        .ok_or("此能力暂未开放为 Wevia MCP 操作")?;
    let mut operations = Map::new();
    for (name, action) in def["actions"].as_object().ok_or("能力操作定义无效")? {
        let required = fields(action, "required");
        let optional = fields(action, "optional");
        let props: Map<_, _> = required
            .iter()
            .chain(&optional)
            .map(|&k| (k.into(), def["parameters"][k].clone()))
            .collect();
        operations.insert(name.clone(),json!({"description":action["description"],"required":required,"optional":optional,
            "inputSchema":{"type":"object","additionalProperties":false,"properties":props,"required":required}}));
    }
    Ok(json!({"title":def["title"],"operations":operations}))
}

// A definition hash also changes on rebuilds of the same release.
// Bound sessions include the actual component's private tool revision.
fn toolset_revision(native: bool, version:&str, session_revision:&str) -> String {
    use sha2::{Digest,Sha256};
    let mut hash=Sha256::new();
    hash.update(version.as_bytes());
    hash.update([0]);
    static NATIVE: OnceLock<Vec<u8>> = OnceLock::new();
    static LEGACY: OnceLock<Vec<u8>> = OnceLock::new();
    let definitions = if native { &NATIVE } else { &LEGACY };
    hash.update(definitions.get_or_init(|| {
        let mut digest = Sha256::new();
        digest.update(serde_json::to_vec(if native {catalog::tools()} else {tools()}).expect("static MCP tools"));
        digest.update(serde_json::to_vec(self::definitions()).expect("legacy component definitions"));
        if native {
            digest.update(serde_json::to_vec(&catalog::definitions_for_revision()).expect("native capability definitions"));
        }
        digest.finalize().to_vec()
    }));
    hash.update([0]);
    hash.update(session_revision.as_bytes());
    format!("{:x}",hash.finalize())
}
fn stateless(params: &Value) -> bool {
    params["_meta"]["io.modelcontextprotocol/protocolVersion"] == STATELESS
}
fn session_ticket_client(params:&Value)->bool {
    stateless(params) && params["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"]
        .as_object().is_some_and(|extensions|extensions.contains_key(TASKS))
}

pub fn mutates(request: &Value) -> bool {
    catalog::mutates(request)
}

pub fn rpc(host: &mut impl Host, request: &Value, version: &str) -> Option<Value> {
    let id = request.get("id")?;
    let empty = json!({});
    let params = request.get("params").unwrap_or(&empty);
    let failure = |code, message| {
        Some(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}))
    };
    if !params.is_object() {
        return failure(-32602, "Invalid params");
    }
    let native = host.native_catalog();
    let mut result = match request["method"].as_str() {
        Some("server/discover") => {
            json!({"resultType":"complete","supportedVersions":[STATELESS],"capabilities":{"tools":{}},
            "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"wevia","version":version}},"ttlMs":60000,"cacheScope":"private"})
        }
        Some("initialize") => {
            json!({"protocolVersion":if params["protocolVersion"]=="2025-06-18" {"2025-06-18"} else {PROTOCOL},
            "capabilities":{"tools":{}},"serverInfo":{"name":"wevia","version":version}})
        }
        Some("tools/list") => json!({"tools":if native { catalog::tools() } else { tools() }}),
        Some("ping") => json!({}),
        Some("tools/call") => {
            let args = params.get("arguments").unwrap_or(&empty);
            let value: Result<Value, String> = (|| {
                let args = args.as_object().ok_or("工具参数应为对象")?;
                if native {
                    if let Some(result) = catalog::dispatch(host, params["name"].as_str().unwrap_or(""), args) {
                        return result;
                    }
                }
                match params["name"].as_str() {
                    Some("list_capabilities") if args.is_empty() => Ok(
                        json!({"devices":host.devices()?,"mcp_capabilities":definitions().keys().collect::<Vec<_>>()}),
                    ),
                    Some("describe_capability")
                        if args.len() == 1 && args.contains_key("capability") =>
                    {
                        describe(&args["capability"])
                    }
                    Some("call_capability")
                        if ["device", "capability", "operation"]
                            .iter()
                            .all(|k| args.contains_key(*k))
                            && args.keys().all(|k| {
                                matches!(
                                    k.as_str(),
                                    "device" | "capability" | "operation" | "arguments"
                                )
                            }) =>
                    {
                        invoke(host, args)
                    }
                    _ => Err("工具名称或参数无效".into()),
                }
            })();
            let error = value.is_err();
            let data = value.unwrap_or_else(|msg| json!({"error":msg}));
            json!({"content":[{"type":"text","text":data.to_string()}],"structuredContent":data,"isError":error})
        }
        _ => return failure(-32601, "Method not found"),
    };
    if request["method"]=="server/discover" {
        result["_meta"]["wevia/toolsetRevision"]=json!(toolset_revision(native,version,""));
    }
    if native && matches!(request["method"].as_str(), Some("initialize" | "server/discover")) {
        result["instructions"] = "Wevia exposes device, resource, storage and Agent operations. Use direct tools for core operations; list_capabilities with query or group and detail=schema discovers other operations. local means the connected Wevia node. Shared discovery does not grant access.".into();
    }
    if matches!(
        request["method"].as_str(),
        Some("tools/list" | "tools/call")
    ) && stateless(params)
    {
        result["resultType"] = "complete".into();
    }
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

pub fn session_rpc(
    host: &mut impl Host,
    route: &str,
    bearer: &str,
    request: &Value,
    version: &str,
) -> Result<Option<Value>, Failure> {
    let valid = (1..=64).contains(&route.len())
        && route.as_bytes()[0].is_ascii_alphanumeric()
        && route
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'));
    if !valid || !bearer.starts_with("Bearer ") {
        return Err(Failure::Unauthorized);
    }
    let method = request["method"].as_str();
    let params = &request["params"];
    let discover = method == Some("server/discover");
    // Only clients that negotiated Tasks receive the ticket variants of
    // colliding tools. Other native clients keep the public typed schemas.
    // The Python compatibility host has no native owner tools to fall back to.
    let ticket_client=session_ticket_client(params);
    let listing = method == Some("tools/list") && stateless(params) && (ticket_client || !host.native_catalog());
    let call = method == Some("tools/call")
        && params["name"].as_str().is_some_and(|n| SESSION_TOOLS.contains(&n))
        && (ticket_client || !host.native_catalog());
    let task = matches!(method, Some("tasks/get" | "tasks/update" | "tasks/cancel"))
        && params["taskId"]
            .as_str()
            .is_some_and(|t| t.starts_with("codex_") || t.starts_with("github_"));
    let base = host
        .component_url(&Value::from("local"), CLAUDE)
        .map_err(Failure::Invalid)?;
    let path = format!("/mcp/{route}");
    if request.get("id").is_none() || !(discover || listing || call || task) {
        // Even public/canonical operations invoked through a session URL
        // must validate the real route credential before any business call.
        let proof = local_http::post(&base, &path, "Authorization", bearer,
            &json!({"jsonrpc":"2.0","id":0,"method":"server/discover"}), Duration::from_secs(15))?;
        if !proof["result"].is_object() {
            return Err(Failure::Unauthorized);
        }
        return Ok(rpc(host, request, version));
    }
    let delegated = local_http::post(&base, &path, "Authorization", bearer, request, Duration::from_secs(90))?;
    if delegated.get("result").is_none() || !(listing || discover) {
        return Ok(Some(delegated));
    }
    let mut public =
        rpc(host, request, version).ok_or_else(|| Failure::Invalid("无效的会话请求".into()))?;
    if listing {
        let tools = delegated["result"]["tools"]
            .as_array()
            .ok_or_else(|| Failure::Invalid("组件工具列表无效。".into()))?;
        let public_tools=public["result"]["tools"].as_array_mut()
            .ok_or_else(|| Failure::Invalid("公共工具列表无效。".into()))?;
        // The original Claude-bound names keep their ticket/Tasks contract.
        // Ordinary MCP and canonical calls use owner references instead.
        public_tools.retain(|t| !t["name"].as_str().is_some_and(|n|
            SESSION_TOOLS.contains(&n) && tools.iter().any(|other|other["name"]==n)));
        public_tools.extend(tools.iter().filter(|t|t["name"].as_str().is_some_and(|n|SESSION_TOOLS.contains(&n))).cloned());
    } else {
        public["result"]["capabilities"]["extensions"] = json!({TASKS:{}});
        let instructions = public["result"]["instructions"].as_str().unwrap_or("");
        public["result"]["instructions"] = format!("{instructions} 本原生会话的 Tasks 客户端可使用票据版 delegate_to_codex、wait_for_github_event 及 tasks/get；普通客户端使用实际 tools/list 的结构化工具和 get_task。").into();
        let revision=delegated["result"]["_meta"]["wevia/toolsetRevision"].as_str().unwrap_or("");
        public["result"]["_meta"]["wevia/toolsetRevision"]=json!(toolset_revision(host.native_catalog(),version,revision));
    }
    Ok(Some(public))
}
