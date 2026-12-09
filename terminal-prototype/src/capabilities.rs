//! Generic MCP routing for deployed node capabilities. The host resolves the
//! selected device through its existing pairing/forwarding policy.
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod ffi;
mod local_http;
mod catalog;
mod media;
pub(crate) use catalog::component_action;
pub const CLAUDE: &str = "agent.claude-code.console";
pub(crate) const PROJECT_AGENT_MCP: &str = "project.agent.mcp.v1";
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

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq)]
pub struct Component {
    pub url: String,
    /// Pairing generation, "local" for the native local component, or None for
    /// an older remote host callback that cannot verify a retry.
    pub pairing: Option<String>,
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
    fn component(&mut self, device: &Value, capability: &str) -> Result<Component, String>;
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

fn business_message(res: ureq::Response) -> Option<String> {
    let mut data = Vec::new();
    res.into_reader().take(8192).read_to_end(&mut data).ok()?;
    let value: Value = serde_json::from_slice(&data).ok()?;
    value["error"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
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
            if let Some(msg) = business_message(res) {
                return Err(Failure::Invalid(msg));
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

type TokenSlot = Arc<OnceLock<Result<String, String>>>;
type TokenCache = Mutex<HashMap<Component, (Instant, TokenSlot)>>;
static COMPONENT_TOKENS: OnceLock<TokenCache> = OnceLock::new();

fn token_slot(target: &Component) -> TokenSlot {
    // A legacy host can give different peers the same forwarded port without
    // exposing the pairing generation. Keep its token within this call.
    if target.pairing.is_none() {
        return TokenSlot::default();
    }
    let mut cache = COMPONENT_TOKENS
        .get_or_init(Default::default)
        .lock()
        .unwrap();
    cache.retain(|_, (used, slot)| {
        used.elapsed() < Duration::from_secs(600) || Arc::strong_count(slot) > 1
    });
    let (used, slot) = cache
        .entry(target.clone())
        .or_insert_with(|| (Instant::now(), TokenSlot::default()));
    *used = Instant::now();
    slot.clone()
}

fn forget_token(target: &Component, slot: &TokenSlot) {
    let mut cache = COMPONENT_TOKENS
        .get_or_init(Default::default)
        .lock()
        .unwrap();
    if cache
        .get(target)
        .is_some_and(|(_, current)| Arc::ptr_eq(current, slot))
    {
        cache.remove(target);
    }
}

fn fetch_token(base: &str, deadline: Duration) -> Result<String, String> {
    let projects = response(
        backend()
            .get(&format!("{base}/api/projects"))
            .timeout(deadline)
            .call(),
        true,
    )
    .map_err(display)?;
    projects["csrf"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "组件缺少会话令牌".into())
}

fn component_token(
    target: &Component,
    deadline: Duration,
    retry: bool,
    validate: &mut impl FnMut() -> Result<(), String>,
) -> Result<(TokenSlot, String), String> {
    let slot = token_slot(target);
    let was_cached = slot.get().is_some();
    let mut fetched_here = false;
    // Concurrent callers share the result of this GET, including failure.
    // A failed fetch is removed so a later request can try again.
    let token = slot
        .get_or_init(|| {
            let token = fetch_token(&target.url, deadline)?;
            // A forwarding port can be reused while the projects GET is in flight.
            validate()?;
            fetched_here = true;
            Ok(token)
        })
        .clone();
    match token {
        Ok(token) => {
            if !fetched_here && (retry || !was_cached) {
                validate()?;
            }
            Ok((slot, token))
        }
        Err(error) => {
            forget_token(target, &slot);
            Err(error)
        }
    }
}

fn component_write(
    target: &Component,
    path: &str,
    body: Value,
    deadline: Duration,
    mut resolve: impl FnMut() -> Result<Component, String>,
) -> Result<Value, String> {
    let base = &target.url;
    let mut validate = || {
        if resolve()? == *target {
            Ok(())
        } else {
            Err("组件地址或设备连接已变化，请重新操作。".into())
        }
    };
    let (mut slot, mut token) = component_token(target, deadline, false, &mut validate)?;
    let mut retried = false;
    loop {
        let result = local_http::post(base, path, "X-Workspace-Token", &token, &body, deadline);
        let Err(Failure::Http(403, message)) = result else {
            return result.map_err(display);
        };
        // The dashboard emits this reply before dispatch for a bad host, origin or token.
        if message != "请求来源校验失败" {
            return Err(message);
        }
        forget_token(target, &slot);
        if retried || target.pairing.is_none() {
            return Err(message);
        }
        let (current, fresh) = component_token(target, deadline, true, &mut validate)?;
        if fresh == token {
            return Err(message);
        }
        slot = current;
        token = fresh;
        retried = true;
    }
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
            Some("boolean") => v.is_boolean(),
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
    let device = &args["device"];
    let target = host.component(device, id)?;
    invoke_component_at(&target, action, params, || host.component(device, id))
}

// Only statically registered component operations enter this adapter.
pub(crate) fn invoke_component_at(
    target: &Component,
    action: &Value,
    params: &Map<String, Value>,
    resolve: impl FnMut() -> Result<Component, String>,
) -> Result<Value, String> {
    let base = &target.url;
    let path = action["path"].as_str().ok_or("能力路径无效")?;
    let deadline = Duration::from_secs(35);
    let mut merged = action["defaults"].as_object().cloned().unwrap_or_default();
    merged.extend(params.clone());
    if action["method"] == "GET" {
        let mut req = backend().get(&format!("{base}{path}")).timeout(deadline);
        for (k, v) in &merged {
            // Older components accept HTTP flags as 1/0, including refresh.
            let text = match v {
                Value::String(value) => value.clone(),
                Value::Bool(value) => if *value { "1" } else { "0" }.to_owned(),
                _ => v.to_string(),
            };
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
            res.into_reader().take((media::INLINE_LIMIT + 1) as u64).read_to_end(&mut data).map_err(|e|e.to_string())?;
            if data.len()>media::INLINE_LIMIT {
                let reader=if path=="/api/tool-image" {"agent.claude.tool_image_read"} else {"agent.claude.attachment_read"};
                return Err(format!("图片超过 2 MiB 内联上限，请使用 {reader} 分片读取"));
            }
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
        component_write(target, path, Value::Object(merged), deadline, resolve)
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
            media::result(value, native && catalog::complete_image(params["name"].as_str().unwrap_or(""), args))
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
        .component(&Value::from("local"), CLAUDE)
        .map_err(Failure::Invalid)?
        .url;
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

#[cfg(test)]
mod query_tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    #[test]
    fn get_boolean_flags_work_with_old_components_and_image_defaults() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let target = Component { url: format!("http://{}", listener.local_addr().unwrap()), pairing: None };
        let server = std::thread::spawn(move || {
            for expected in ["refresh=1", "refresh=0", "inline=1"] {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                assert!(request.contains(expected), "{request}");
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" { break; }
                }
                let (mime, body) = if expected == "inline=1" {
                    ("image/png", b"\x89PNG\r\n\x1a\nfixture".to_vec())
                } else {
                    // Match the pre-upgrade dashboard's literal refresh=1 rule.
                    ("application/json", serde_json::to_vec(&json!({"refreshed":request.contains("refresh=1")})).unwrap())
                };
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
                stream.write_all(&body).unwrap();
            }
        });
        let sessions = &definition(CLAUDE).unwrap()["actions"]["sessions"];
        for refresh in [true, false] {
            let result = invoke_component_at(&target, sessions,
                json!({"id":"fixture","refresh":refresh}).as_object().unwrap(), || unreachable!()).unwrap();
            assert_eq!(result["refreshed"], refresh);
        }
        let (image, _) = component_action("agent.claude.tool_image").unwrap();
        let result = invoke_component_at(&target, image,
            json!({"id":"fixture","session":"session","tool":"tool"}).as_object().unwrap(), || unreachable!()).unwrap();
        assert_eq!(result["media_type"], "image/png");
        assert_eq!(result["size"], 15);
        server.join().unwrap();
    }
}
