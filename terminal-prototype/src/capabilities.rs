//! Generic MCP routing for deployed node capabilities. The host resolves the
//! selected device through its existing pairing/forwarding policy.
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod ffi;
pub const CLAUDE: &str = "agent.claude-code.console";
const PROTOCOL: &str = "2025-11-25";
const STATELESS: &str = "2026-07-28";
const TASKS: &str = "io.modelcontextprotocol/tasks";
const CODEX_TOOLS: [&str; 5] = [
    "delegate_to_codex",
    "list_codex_devices",
    "list_codex_models",
    "get_codex_output",
    "answer_codex_question",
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
            Err("组件地址或设备配对已变化，请重新操作。".into())
        }
    };
    let (mut slot, mut token) = component_token(target, deadline, false, &mut validate)?;
    let mut retried = false;
    loop {
        let result = backend()
            .post(&format!("{base}{path}"))
            .timeout(deadline)
            .set("Origin", base)
            .set("X-Workspace-Token", &token)
            .send_json(&body);
        let Err(ureq::Error::Status(403, denied)) = result else {
            return response(result, true).map_err(display);
        };
        let reason = denied.status_text().to_owned();
        let message =
            business_message(denied).ok_or_else(|| display(Failure::Http(403, reason)))?;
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
    let target = host.component(&args["device"], id)?;
    let base = &target.url;
    let path = action["path"].as_str().ok_or("能力路径无效")?;
    let deadline = Duration::from_secs(15);
    if action["method"] == "GET" {
        let mut req = backend().get(&format!("{base}{path}")).timeout(deadline);
        for (k, v) in params {
            let text = v
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string());
            req = req.query(k, &text);
        }
        let mut result = response(req.call(), true).map_err(display)?;
        if path == "/api/projects" {
            if let Some(obj) = result.as_object_mut() {
                obj.remove("csrf");
            }
        }
        Ok(result)
    } else {
        let mut merged = action["defaults"].as_object().cloned().unwrap_or_default();
        merged.extend(params.clone());
        component_write(&target, path, Value::Object(merged), deadline, || {
            host.component(&args["device"], id)
        })
    }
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

fn stateless(params: &Value) -> bool {
    params["_meta"]["io.modelcontextprotocol/protocolVersion"] == STATELESS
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
    let mut result = match request["method"].as_str() {
        Some("server/discover") => {
            json!({"resultType":"complete","supportedVersions":[STATELESS],"capabilities":{"tools":{}},
            "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"wevia","version":version}},"ttlMs":60000,"cacheScope":"private"})
        }
        Some("initialize") => {
            json!({"protocolVersion":if params["protocolVersion"]=="2025-06-18" {"2025-06-18"} else {PROTOCOL},
            "capabilities":{"tools":{}},"serverInfo":{"name":"wevia","version":version}})
        }
        Some("tools/list") => json!({"tools":tools()}),
        Some("ping") => json!({}),
        Some("tools/call") => {
            let args = params.get("arguments").unwrap_or(&empty);
            let value: Result<Value, String> = (|| {
                let args = args.as_object().ok_or("工具参数应为对象")?;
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
    if request.get("id").is_none() {
        return Ok(None);
    }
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
    let listing = method == Some("tools/list") && stateless(params);
    let call = method == Some("tools/call")
        && params["name"]
            .as_str()
            .is_some_and(|n| CODEX_TOOLS.contains(&n));
    let task = matches!(method, Some("tasks/get" | "tasks/update" | "tasks/cancel"))
        && params["taskId"]
            .as_str()
            .is_some_and(|t| t.starts_with("codex_"));
    if !(discover || listing || call || task) {
        return Ok(rpc(host, request, version));
    }
    let base = host
        .component(&Value::from("local"), CLAUDE)
        .map_err(Failure::Invalid)?
        .url;
    let delegated = response(
        backend()
            .post(&format!("{base}/mcp/{route}"))
            .timeout(Duration::from_secs(30))
            .set("Authorization", bearer)
            .send_json(request),
        false,
    )?;
    if delegated.get("result").is_none() || !(listing || discover) {
        return Ok(Some(delegated));
    }
    let mut public =
        rpc(host, request, version).ok_or_else(|| Failure::Invalid("无效的会话请求".into()))?;
    if listing {
        let tools = delegated["result"]["tools"]
            .as_array()
            .ok_or_else(|| Failure::Invalid("组件工具列表无效。".into()))?;
        public["result"]["tools"]
            .as_array_mut()
            .ok_or_else(|| Failure::Invalid("公共工具列表无效。".into()))?
            .extend(
                tools
                    .iter()
                    .filter(|t| t["name"].as_str().is_some_and(|n| CODEX_TOOLS.contains(&n)))
                    .cloned(),
            );
    } else {
        public["result"]["capabilities"]["extensions"] = json!({TASKS:{}});
        public["result"]["instructions"] =
            "本原生会话可使用 delegate_to_codex 派单，并经 tasks/get 跟进。".into();
    }
    Ok(Some(public))
}
