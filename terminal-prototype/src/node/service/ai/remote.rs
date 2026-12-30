//! Desktop side of the phone assistant entry. Every request re-checks the
//! roster, enrollment generation and phone authorization before touching the
//! existing assistant session logic through ai_request.
use super::*;
use std::sync::Weak;
use weviar_agent::phone_approval_too_large;
use weviar_core::assistant::{
    AssistantContext, AssistantFuture, AssistantOperation, AssistantProvider,
};
use weviar_core::identity::MemberRef;
use weviar_core::rpc::{ErrorCode, RpcError};

const PHONE_LIST_PAGE: usize = 50;
const PHONE_TITLE_LIMIT: usize = 200;
const RECENT_EVENTS: usize = 100;
const EVENT_TEXT_LIMIT: usize = 32 * 1024;
const PHONE_RESPONSE_LIMIT: usize = 1024 * 1024;

pub(super) struct Phone {
    name: String,
    key: String,
}

fn permission(message: &str) -> RpcError {
    RpcError::before(ErrorCode::PermissionDenied, message)
}

// Separate grants on this computer. Driving the assistant stays inside its own
// tool permissions, direct operation reaches everything the local panel can do.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum PhoneAccess {
    Assistant,
    Console,
}

pub(super) fn authorize(
    state: &std::path::Path,
    member: &MemberRef,
    access: PhoneAccess,
) -> std::result::Result<Phone, RpcError> {
    let active = crate::node::mesh::active(state)
        .map_err(|_| permission("无法核验织域成员名册。"))?;
    let profile = active
        .iter()
        .find(|profile| MemberRef::from(*profile) == *member)
        .ok_or_else(|| permission("手机不在织域名册内或入域代次已变化。"))?;
    if profile.native_access.is_none() || profile.ssh_access.is_some() {
        return Err(permission("只有启用原生接入且没有 SSH 账户的手机可以使用本机。"));
    }
    let settings = settings::Settings::load(&state.join("ai/settings.json"))
        .map_err(|_| permission("无法核验手机的使用权限。"))?;
    let key = super::delegate::identity(profile);
    let (allowed, refusal) = match access {
        PhoneAccess::Assistant => (&settings.phones, "此手机尚未获准使用本机中控。"),
        PhoneAccess::Console => (&settings.console_phones, "此手机尚未获准直接操作设备。"),
    };
    if !allowed.contains(&key) {
        return Err(permission(refusal));
    }
    let name = profile.name.trim();
    Ok(Phone {
        name: if name.is_empty() { "未命名手机".into() } else { name.into() },
        key,
    })
}

fn map_error(error: anyhow::Error) -> RpcError {
    if let Some(typed) = error.downcast_ref::<RpcError>() {
        return typed.clone();
    }
    let message = error.to_string();
    let full = format!("{error:#}");
    let code = if message.contains("未找到会话") {
        ErrorCode::NotFound
    } else if message.contains("参数超过 48 KB") {
        ErrorCode::PayloadTooLarge
    } else if [
        "授权已失效",
        "授权配置已经更改",
        "等待已变化",
        "等待或授权已变化",
        "当前没有运行中的轮次",
        "当前没有可停止的任务",
        "当前不可恢复",
        "当前没有可整理的已确认结果",
        "请先核对原操作",
        "请先核对已提交操作的结果",
        "请先恢复或停止当前轮次",
        "发送编号已用于其他消息",
    ]
    .iter()
    .any(|needle| full.contains(needle))
    {
        ErrorCode::Conflict
    } else if [
        "还没有可用的模型配置",
        "请先在「设置 → 中控 AI」",
        "请选择要使用的共享模型",
        "模型、地址或数据授权已更改",
    ]
    .iter()
    .any(|needle| full.contains(needle))
    {
        ErrorCode::CapabilityUnavailable
    } else if [
        "请输入有效消息（最多 32000 字节）",
        "会话标识无效",
        "缺少等待票据",
    ]
    .iter()
    .any(|needle| full.contains(needle))
    {
        ErrorCode::InvalidRequest
    } else {
        ErrorCode::Internal
    };
    RpcError::before(code, message)
}

fn call_ai(node: &Arc<Node>, request: &Value) -> std::result::Result<Value, RpcError> {
    node.ai_request(request).map_err(map_error)
}

fn status(node: &Node) -> std::result::Result<Value, RpcError> {
    let settings = settings::Settings::load(&node.state.join("ai/settings.json")).map_err(|error| {
        RpcError::before(ErrorCode::Internal, format!("本机中控设置不可读：{error}"))
    })?;
    let Some(profile) = settings.selected() else {
        return Ok(json!({
            "available": false,
            "model": Value::Null,
            "missing": "还没有选择模型"
        }));
    };
    let missing = if profile.url.is_empty() || profile.model.is_empty() {
        Some("请先在电脑的「设置 → 中控 AI」里填写地址和模型并保存。".to_owned())
    } else {
        match profile.config(true) {
            Ok(_) => None,
            Err(error) => Some(error.to_string()),
        }
    };
    let missing = missing.or_else(|| {
        profile
            .share
            .as_ref()
            .and_then(|share| share.check(node).err().map(|error| error.to_string()))
    });
    match missing {
        Some(missing) => Ok(json!({
            "available": false,
            "model": profile.model,
            "missing": missing
        })),
        None => Ok(json!({
            "available": true,
            "model": profile.model,
            "missing": Value::Null
        })),
    }
}

fn list(
    node: &Arc<Node>,
    before: Option<i64>,
    open: bool,
) -> std::result::Result<Value, RpcError> {
    let mut request = json!({"op": "list"});
    if let Some(value) = before {
        request["before"] = json!(value);
    }
    if open {
        request["open"] = json!(true);
    }
    let result = call_ai(node, &request)?;
    let mut rows = result["sessions"].as_array().cloned().unwrap_or_default();
    for row in &mut rows {
        if row.get("title").is_some() {
            let title = phone_title(&row["title"]);
            row["title"] = json!(title);
        }
    }
    let next = if rows.len() > PHONE_LIST_PAGE {
        let next = rows[PHONE_LIST_PAGE - 1]["version"].clone();
        rows.truncate(PHONE_LIST_PAGE);
        next
    } else {
        Value::Null
    };
    Ok(json!({"next": next, "sessions": rows}))
}

fn clip_text(value: &str, limit: usize) -> (String, bool) {
    if value.len() <= limit {
        return (value.to_owned(), false);
    }
    let mut end = limit;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    (value[..end].to_owned(), true)
}

// The session list and assistant.get expose the same title bytes; new sessions
// start with at most 50 characters (200 UTF-8 bytes), and older records are
// clipped at the same boundary.
fn phone_title(value: &Value) -> String {
    clip_text(value.as_str().unwrap_or_default(), PHONE_TITLE_LIMIT).0
}

fn clip_draft(view: &mut Value, limit: usize) {
    if let Some(draft) = view["draft"].as_str() {
        let (clipped, truncated) = clip_text(draft, limit);
        if truncated {
            view["draft"] = json!(clipped);
            view["draft_truncated"] = json!(true);
        }
    }
}

fn describe_operation(operation: &str) -> String {
    lookup(operation)
        .map(|row| row.summary().to_owned())
        .unwrap_or_else(|| operation.to_owned())
}

fn approval_input(params: &Value, operation_call: &Value) -> Value {
    let generic = operation_call["function"]["name"] == "call_capability";
    if generic {
        params.get("arguments").cloned().unwrap_or_else(|| json!({}))
    } else {
        params.clone()
    }
}

fn known_device_name(rows: &[Value], value: &str) -> Option<String> {
    let name = if value == "local" {
        rows.iter()
            .find(|row| row["local"] == true)
            .and_then(|row| row["name"].as_str())
            .map(str::to_owned)
            .unwrap_or_else(|| "本机".into())
    } else {
        rows.iter()
            .find(|row| row["id"] == value || row["name"] == value)
            .and_then(|row| row["name"].as_str())
            .map(str::to_owned)?
    };
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn location_device(rows: &[Value], location: &Value) -> Option<String> {
    let source = if location.is_object() {
        if !location["object"].is_null() {
            return None;
        }
        peer_source(location)
            .or_else(|| location["source"].as_str().filter(|s| *s == "local"))?
    } else {
        location.as_str()?
    };
    if source == "local" {
        known_device_name(rows, "local")
    } else if let Some(id) = source.strip_prefix("peer/") {
        known_device_name(rows, id)
    } else {
        None
    }
}

fn approval_devices(rows: &[Value], params: &Value, operation_call: &Value) -> Vec<String> {
    let input = approval_input(params, operation_call);
    let mut devices = Vec::new();
    for key in [
        "device",
        "device_id",
        "endpoint",
        "owner_device",
        "executor_device",
        "execution_device",
        "provider_device",
    ] {
        if let Some(value) = input[key].as_str() {
            push_device(&mut devices, known_device_name(rows, value));
        }
    }
    if let Some(value) = input["task"]["owner_device"].as_str() {
        push_device(&mut devices, known_device_name(rows, value));
    }
    if devices.is_empty() {
        for field in ["location", "source", "destination"] {
            if let Some(location) = input.get(field) {
                push_device(&mut devices, location_device(rows, location));
            }
        }
    }
    devices
}

fn push_device(devices: &mut Vec<String>, name: Option<String>) {
    if let Some(name) = name {
        if !devices.contains(&name) {
            devices.push(name);
        }
    }
}

fn approval_view(rows: &[Value], approval: &Value) -> Option<Value> {
    if !approval.is_object() {
        return None;
    }
    let ticket = approval["ticket"].as_str()?;
    let operation = approval["operation"].as_str().unwrap_or("");
    let arguments = &approval["call"]["function"]["arguments"];
    let parsed = match arguments.as_str() {
        Some(raw) => serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_owned())),
        None => arguments.clone(),
    };
    let devices = approval_devices(rows, &parsed, &approval["call"]);
    let device = match devices.as_slice() {
        [] => Value::Null,
        [one] => json!(one),
        many => json!(many.join(if operation == "storage.transfer.start" { " 到 " } else { "、" })),
    };
    let mut view = json!({
        "ticket": ticket,
        "operation": operation,
        "description": describe_operation(operation),
        "device": device,
        "devices": devices,
    });
    if phone_approval_too_large(approval) {
        view["too_large"] = json!(true);
    } else {
        view["params"] = if parsed.is_object() {
            approval_input(&parsed, &approval["call"])
        } else {
            parsed
        };
    }
    Some(view)
}

fn wait_is_stale(wait: &Value, current: Option<(&str, &Value)>) -> bool {
    let Some((revision, authority)) = current else {
        return true;
    };
    wait["revision"].as_str() != Some(revision) || wait["authority"] != *authority
}

/// The Codex task behind a receipt or a wait, reduced to what the phone needs to open it.
fn codex_ref(task: &Value) -> Option<Value> {
    let (id, device) = (task["id"].as_str()?, task["owner_device"].as_str()?);
    (task["kind"] == "codex").then(|| json!({"provider":"codex","device":device,"task":id}))
}

/// The Agent session a wait refers to. Account and authority fields stay on the computer.
fn wait_session(condition: &Value) -> Option<Value> {
    match condition["kind"].as_str()? {
        "task" => codex_ref(&condition["task"]),
        "session" => {
            let claude = &condition["target"]["session_ref"];
            let Some(session) = claude["session"].as_str() else {
                return codex_ref(&condition["target"]["task"]);
            };
            let device = condition["device"].as_str().or(claude["device"].as_str())?;
            Some(json!({"provider":"claude","device":device,"id":session,"project":claude["id"].as_str()?}))
        }
        _ => None,
    }
}

fn clip_wait(wait: &Value, current: Option<(&str, &Value)>) -> Value {
    let mut row = json!({
        "ticket": wait["ticket"],
        "detail": wait["detail"],
    });
    if let Some(session) = wait_session(&wait["condition"]) {
        row["session"] = session;
    }
    for field in ["problem", "notice"] {
        if !wait[field].is_null() {
            row[field] = wait[field].clone();
        }
    }
    for field in ["detail", "problem", "notice"] {
        if let Some(text) = row[field].as_str() {
            let (clipped, truncated) = clip_text(text, EVENT_TEXT_LIMIT);
            if truncated {
                row[field] = json!(clipped);
                row["truncated"] = json!(true);
            }
        }
    }
    if wait_is_stale(wait, current) {
        row["stale"] = json!(true);
    }
    row
}

fn waits_view(waits: &Value, current: Option<(&str, &Value)>) -> Value {
    Value::Array(
        waits
            .as_array()
            .into_iter()
            .flatten()
            .map(|wait| clip_wait(wait, current))
            .collect(),
    )
}

fn phone_event(event: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for key in ["seq", "kind", "text", "note", "elapsed_ms"] {
        if let Some(value) = event.get(key) {
            if !value.is_null() {
                out.insert(key.into(), value.clone());
            }
        }
    }
    if let Some(session) = codex_ref(&event["receipt"]["task"]) {
        out.insert("session".into(), session);
    }
    let mut truncated = event["truncated"] == true;
    for key in ["text", "note"] {
        if let Some(text) = out.get(key).and_then(Value::as_str) {
            let (clipped, cut) = clip_text(text, EVENT_TEXT_LIMIT);
            if cut {
                out.insert(key.into(), json!(clipped));
                truncated = true;
            }
        }
    }
    if truncated {
        out.insert("truncated".into(), json!(true));
    }
    Value::Object(out)
}

fn shrink_base(out: &mut Value, mut size: usize, reserve: usize) -> usize {
    while size.saturating_add(reserve) > PHONE_RESPONSE_LIMIT {
        let mut shrunk = false;
        if let Some(waits) = out["waits"].as_array_mut() {
            if waits.pop().is_some() {
                out["waits_truncated"] = json!(true);
                shrunk = true;
            }
        }
        if !shrunk {
            if let Some(draft) = out["draft"].as_str() {
                if !draft.is_empty() {
                    let (clipped, _) = clip_text(draft, draft.len() / 2);
                    out["draft"] = json!(clipped);
                    out["draft_truncated"] = json!(true);
                    shrunk = true;
                }
            }
        }
        if !shrunk {
            if let Some(error) = out["error"].as_str() {
                if !error.is_empty() {
                    let (clipped, _) = clip_text(error, error.len() / 2);
                    out["error"] = json!(clipped);
                    shrunk = true;
                }
            }
        }
        if !shrunk {
            if let Some(approval) = out["approval"].as_object_mut() {
                if approval.remove("params").is_some() {
                    approval.insert("too_large".into(), json!(true));
                    shrunk = true;
                }
            }
        }
        if !shrunk {
            break;
        }
        size = serde_json::to_vec(out).map(|bytes| bytes.len()).unwrap_or(usize::MAX);
    }
    size
}

fn phone_view(
    rows: &[Value],
    session: &str,
    requested_after: u64,
    current: Option<(&str, &Value)>,
    view: Value,
) -> std::result::Result<Value, RpcError> {
    let returned_after = view["after"].as_u64().unwrap_or(0);
    let first = returned_after == 0;
    let reset = requested_after > 0 && first;
    let all = view["events"]
        .as_array()
        .into_iter()
        .flatten()
        .map(phone_event)
        .collect::<Vec<_>>();
    let mut earlier = false;
    let candidates = if first && all.len() > RECENT_EVENTS {
        earlier = true;
        all[all.len() - RECENT_EVENTS..].to_vec()
    } else {
        all
    };
    let approval = approval_view(rows, &view["approval"]);
    let uncertain = if view["uncertain"].is_null() {
        Value::Null
    } else {
        json!("有一项操作结果待核对，请在电脑上处理")
    };
    let mut draft = view["draft"].as_str().unwrap_or_default().to_owned();
    let mut draft_truncated = false;
    if draft.len() > EVENT_TEXT_LIMIT {
        let clipped = clip_text(&draft, EVENT_TEXT_LIMIT);
        draft = clipped.0;
        draft_truncated = clipped.1;
    }
    let mut error = view["error"].clone();
    if let Some(text) = error.as_str() {
        let (clipped, cut) = clip_text(text, EVENT_TEXT_LIMIT);
        if cut {
            error = json!(clipped);
        }
    }
    let base_after = returned_after;
    let mut out = json!({
        "id": session,
        "version": view["version"],
        "title": phone_title(&view["title"]),
        "state": view["state"],
        "error": error,
        "draft": draft,
        "after": base_after,
        "earlier": earlier,
        "reset": reset,
        "more": false,
        "events": Vec::<Value>::new(),
        "approval": approval,
        "waits": waits_view(&view["waits"], current),
        "uncertain": uncertain,
        "can_answer": view["budget"]["can_answer"] == true,
    });
    if draft_truncated {
        out["draft_truncated"] = json!(true);
    }
    let sizes = candidates
        .iter()
        .map(|event| serde_json::to_vec(event).map_or(usize::MAX, |bytes| bytes.len()))
        .collect::<Vec<_>>();
    let reserve = if first {
        sizes.last().copied().unwrap_or(0)
    } else {
        sizes.first().copied().unwrap_or(0)
    };
    let base_size = serde_json::to_vec(&out).map_or(usize::MAX, |bytes| bytes.len());
    let mut used = shrink_base(&mut out, base_size, reserve);
    let mut selected = Vec::new();
    let mut more = false;
    if first {
        for index in (0..candidates.len()).rev() {
            let cost = sizes[index] + usize::from(!selected.is_empty());
            if !selected.is_empty() && used.saturating_add(cost) > PHONE_RESPONSE_LIMIT {
                break;
            }
            selected.push(candidates[index].clone());
            used = used.saturating_add(cost);
        }
        selected.reverse();
        if selected.len() < candidates.len() {
            earlier = true;
        }
    } else {
        for index in 0..candidates.len() {
            let cost = sizes[index] + usize::from(!selected.is_empty());
            if !selected.is_empty() && used.saturating_add(cost) > PHONE_RESPONSE_LIMIT {
                more = true;
                break;
            }
            selected.push(candidates[index].clone());
            used = used.saturating_add(cost);
        }
        if selected.len() < candidates.len() {
            more = true;
        }
    }
    let after = selected
        .last()
        .and_then(|event| event["seq"].as_u64())
        .unwrap_or(base_after);
    out["events"] = Value::Array(selected);
    out["after"] = json!(after);
    out["earlier"] = json!(earlier);
    out["more"] = json!(more);
    if more {
        out["version"] = Value::Null;
    }
    Ok(out)
}

fn current_wait_state(node: &Node) -> (Option<String>, Value) {
    let revision = settings::Settings::load(&node.state.join("ai/settings.json"))
        .ok()
        .map(|settings| settings.runtime_revision().to_owned());
    let member = crate::node::mesh::current_profile(&node.state).ok().flatten();
    let authority = json!({"account": node.owner, "member": member.as_ref().map(MemberRef::from)});
    (revision, authority)
}

fn get(
    node: &Arc<Node>,
    session: &str,
    after: Option<u64>,
    known_version: Option<i64>,
) -> std::result::Result<Value, RpcError> {
    let mut request = json!({"op": "get", "session": session});
    if let Some(value) = after {
        request["after"] = json!(value);
    }
    if let Some(value) = known_version {
        request["known_version"] = json!(value);
    }
    let mut view = call_ai(node, &request)?;
    if view["same"] == true {
        clip_draft(&mut view, EVENT_TEXT_LIMIT);
        return Ok(json!({
            "id": session,
            "version": view["version"],
            "same": true,
            "title": phone_title(&view["title"]),
            "draft": view["draft"],
            "draft_truncated": view.get("draft_truncated").cloned().unwrap_or(Value::Null),
        }));
    }
    let rows = if view["approval"].is_object() {
        operations::snapshot(node).unwrap_or_default()
    } else {
        Vec::new()
    };
    let (revision, authority) = if view["waits"].as_array().is_some_and(|waits| !waits.is_empty()) {
        current_wait_state(node)
    } else {
        (None, Value::Null)
    };
    phone_view(
        &rows,
        session,
        after.unwrap_or(0),
        revision.as_deref().map(|revision| (revision, &authority)),
        view,
    )
}

fn derived_session_id(member_key: &str, request_id: &str) -> String {
    let digest = weviar_core::identity::hash(format!("{member_key}{request_id}").as_bytes());
    digest[..32].to_owned()
}

fn send(
    node: &Arc<Node>,
    phone: &Phone,
    request_id: &str,
    session: Option<String>,
    text: String,
) -> std::result::Result<Value, RpcError> {
    let new_id = derived_session_id(&phone.key, request_id);
    let id = session.clone().unwrap_or_else(|| new_id.clone());
    let op = if session.is_some() { "append" } else { "start" };
    let mut request = json!({
        "op": op,
        "session": id,
        "text": text,
        "phone": phone.name,
        "request_id": new_id,
        "request_digest": weviar_core::identity::hash(text.as_bytes()),
    });
    match node.ai_request(&request) {
        Ok(result) => Ok(result),
        Err(error) if op == "append" && error.to_string().contains("当前没有运行中的轮次") => {
            request["op"] = json!("start");
            node.ai_request(&request).map_err(map_error)
        }
        Err(error) => Err(map_error(error)),
    }
}

fn decide(
    node: &Arc<Node>,
    phone: &Phone,
    session: String,
    ticket: String,
    allow: bool,
) -> std::result::Result<Value, RpcError> {
    let request = json!({
        "op": if allow { "approve" } else { "deny" },
        "session": session,
        "ticket": ticket,
        "phone": phone.name,
    });
    call_ai(node, &request)
}

fn session_op(
    node: &Arc<Node>,
    phone: &Phone,
    op: &str,
    session: String,
    ticket: Option<String>,
) -> std::result::Result<Value, RpcError> {
    let mut request = json!({
        "op": op,
        "session": session,
        "phone": phone.name,
    });
    if let Some(ticket) = ticket {
        request["ticket"] = json!(ticket);
    }
    call_ai(node, &request)
}

fn handle(
    node: &Arc<Node>,
    context: AssistantContext,
    operation: AssistantOperation,
) -> std::result::Result<Value, RpcError> {
    let phone = authorize(&node.state, &context.member, PhoneAccess::Assistant)?;
    if context.deadline_unix_ms <= weviar_core::clock::unix_ms() {
        return Err(RpcError::before(ErrorCode::DeadlineExceeded, "请求到达时已经过期。"));
    }
    match operation {
        AssistantOperation::Status {} => status(node),
        AssistantOperation::List { before, open } => list(node, before, open),
        AssistantOperation::Get {
            session,
            after,
            known_version,
        } => get(node, &session, after, known_version),
        AssistantOperation::Send { session, text } => {
            send(node, &phone, &context.request_id, session, text)
        }
        AssistantOperation::Decide {
            session,
            ticket,
            allow,
        } => decide(node, &phone, session, ticket, allow),
        AssistantOperation::Stop { session } => {
            session_op(node, &phone, "stop", session, None)
        }
        AssistantOperation::Resume { session } => {
            session_op(node, &phone, "resume", session, None)
        }
        AssistantOperation::Answer { session } => {
            session_op(node, &phone, "answer", session, None)
        }
        AssistantOperation::Unwait { session, ticket } => {
            session_op(node, &phone, "unwait", session, Some(ticket))
        }
        AssistantOperation::Notify { .. } | AssistantOperation::Withdraw { .. } => Err(
            RpcError::before(ErrorCode::InvalidRequest, "通知只能由电脑发送给手机。"),
        ),
    }
}

pub(super) fn notify_support(row: Option<&Value>) -> Option<bool> {
    let row = row?;
    let known = matches!(
        row["capability_source"].as_str(),
        Some("verified_probe" | "last_probe" | "shared_directory")
    ) && row["capabilities"].is_array();
    known.then(|| {
        row["capabilities"].as_array().is_some_and(|caps| {
            caps.iter()
                .any(|value| value == weviar_core::assistant::NOTIFY_CAPABILITY)
        })
    })
}

pub(super) fn phone_choices(node: &Node) -> Value {
    let Ok(members) = crate::node::mesh::active(&node.state) else {
        return json!([]);
    };
    let local = crate::node::mesh::current_profile(&node.state).ok().flatten();
    let settings = settings::Settings::load(&node.state.join("ai/settings.json")).unwrap_or_default();
    let reasons = if settings.phones.is_empty() {
        json!({})
    } else {
        node.assistant()
            .and_then(|runtime| runtime.phone_notice_reasons(&settings.phones))
            .unwrap_or_else(|_| json!({}))
    };
    let rows = operations::snapshot(node).unwrap_or_default();
    let rows = rows
        .iter()
        .filter(|row| row["id"].is_string())
        .collect::<Vec<_>>();
    Value::Array(
        members
            .iter()
            .filter(|profile| {
                profile.native_access.is_some()
                    && profile.ssh_access.is_none()
                    && local
                        .as_ref()
                        .is_none_or(|current| current.endpoint != profile.endpoint)
            })
            .map(|profile| {
                let key = super::delegate::identity(profile);
                let row = rows.iter().find(|row| {
                    row["id"] == profile.endpoint
                        && row["member"] == profile.member
                        && row["incarnation"] == profile.incarnation
                });
                let online = row.is_some_and(|row| row["connection_state"] == "online");
                let row = row.copied();
                let notify = notify_support(row);
                json!({
                    "key": key,
                    "name": profile.name,
                    "device": profile.endpoint,
                    "online": online,
                    "known": notify.is_some(),
                    "notify": notify,
                    "notice_reason": reasons.get(&key).cloned().unwrap_or(Value::Null),
                    "allowed": settings.phones.contains(&key),
                    "console": settings.console_phones.contains(&key),
                })
            })
            .collect(),
    )
}

struct NativeAssistantProvider {
    node: Weak<Node>,
}

impl AssistantProvider for NativeAssistantProvider {
    fn call(&self, context: AssistantContext, operation: AssistantOperation) -> AssistantFuture {
        let node = self.node.clone();
        Box::pin(async move {
            if context.deadline_unix_ms <= weviar_core::clock::unix_ms() {
                return Err(RpcError::before(ErrorCode::DeadlineExceeded, "请求到达时已经过期。"));
            }
            let node = node
                .upgrade()
                .ok_or_else(|| RpcError::before(ErrorCode::ConnectionClosed, "节点已关闭。"))?;
            tokio::task::spawn_blocking(move || handle(&node, context, operation))
                .await
                .map_err(|_| RpcError::unknown(ErrorCode::Internal, "中控处理线程异常。"))?
        })
    }
}

pub(super) fn provider(node: Weak<Node>) -> Arc<dyn AssistantProvider> {
    Arc::new(NativeAssistantProvider { node })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use weviar_agent::PHONE_APPROVAL_PARAM_LIMIT;
    use weviar_core::identity::{Profile as Member, SshAccess};
    use weviar_core::tls::NativeCredentials;

    fn native_member(seed: u8, name: &str) -> Member {
        Member::native(
            MemberRef {
                endpoint: format!("{seed:02x}").repeat(32),
                member: format!("{:02x}", seed.wrapping_add(0x40)).repeat(32),
                incarnation: format!("{:02x}", seed.wrapping_add(0x80)).repeat(16),
            },
            name.into(),
            NativeCredentials::generate().unwrap().native_access().unwrap(),
        )
        .unwrap()
    }

    fn mesh_with_phone() -> (tempfile::TempDir, Member, Member, Member) {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        crate::node::private_directory(&state.join("mesh")).unwrap();
        let member = crate::node::mesh::local_member(state).unwrap();
        let key = crate::node::mesh::fixture::key(1);
        let local = Member {
            endpoint: "11".repeat(32),
            member,
            incarnation: "22".repeat(16),
            name: "Desk".into(),
            ssh_access: Some(SshAccess {
                user: "fixture".into(),
                control_port: 18769,
                public_key: key.clone(),
                host_keys: vec![key.clone()],
            }),
            native_access: None,
        };
        crate::node::write_json(
            &state.join("mesh/profile.json"),
            &serde_json::to_value(&local).unwrap(),
        )
        .unwrap();
        crate::node::mesh::create(state, &local).unwrap();
        let phone = native_member(0x33, "Phone");
        let mut both = native_member(0x66, "Desktop with phone access");
        let own_key = crate::node::mesh::fixture::key(2);
        both.ssh_access = Some(SshAccess {
            user: "fixture2".into(),
            control_port: 18770,
            public_key: own_key.clone(),
            host_keys: vec![own_key],
        });
        crate::node::mesh::admit(state, &phone).unwrap();
        crate::node::mesh::admit(state, &both).unwrap();
        (temp, local, phone, both)
    }

    fn write_settings(state: &Path, phones: Vec<String>) {
        crate::node::private_directory(&state.join("ai")).unwrap();
        crate::console::write_private_record(
            &state.join("ai/settings.json"),
            &json!({"active":"","revision":"r","profiles":[],"phones":phones}),
        )
        .unwrap();
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        node: Arc<Node>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            self.node.shutdown();
        }
    }

    fn open_node(temp: tempfile::TempDir) -> Fixture {
        let state = temp.path();
        crate::node::write_json(
            &state.join("device.json"),
            &json!({"endpoint":"11".repeat(32),"name":"Desk"}),
        )
        .unwrap();
        let app = state
            .join("updates/versions")
            .join(format!("v0.1.0-{}", "a".repeat(32)))
            .join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            app.join("wevia-release.json"),
            r#"{"version":"0.1.0","node_runtime":"rust"}"#,
        )
        .unwrap();
        let node = Node::open(&app, state, 0, false).unwrap();
        Fixture { _temp: temp, node }
    }

    fn context(member: &Member, request_id: &str) -> AssistantContext {
        AssistantContext {
            member: MemberRef::from(member),
            owner_account: "fixture".into(),
            request_id: request_id.into(),
            deadline_unix_ms: weviar_core::clock::unix_ms() + 10_000,
        }
    }

    fn send_op() -> AssistantOperation {
        AssistantOperation::Send {
            session: None,
            text: "你好".into(),
        }
    }

    fn assert_denied_without_session(node: &Arc<Node>, member: &Member, request_id: &str) {
        let error = handle(node, context(member, request_id), send_op()).unwrap_err();
        assert_eq!(error.code, ErrorCode::PermissionDenied, "{error:?}");
        assert!(!node.state.join("ai/sessions.sqlite3").exists());
    }

    #[test]
    fn phone_authorization_rejects_unauthorized_revoked_new_generation_and_desktop_members() {
        // Not in the phone allow list.
        let (temp, _, phone, _) = mesh_with_phone();
        write_settings(temp.path(), vec![]);
        let fixture = open_node(temp);
        assert_denied_without_session(&fixture.node, &phone, "unauthorized");

        // Allowed, then retired from the roster.
        let (temp, _, phone, _) = mesh_with_phone();
        write_settings(temp.path(), vec![super::super::delegate::identity(&phone)]);
        crate::node::mesh::retire(temp.path(), &phone.endpoint, &phone.incarnation).unwrap();
        let fixture = open_node(temp);
        assert_denied_without_session(&fixture.node, &phone, "revoked");

        // The same endpoint re-enrolled with a new incarnation keeps the old
        // authorization only; the new generation must be approved again.
        let (temp, _, phone, _) = mesh_with_phone();
        let mut old = phone.clone();
        old.member = "99".repeat(32);
        old.incarnation = "aa".repeat(16);
        write_settings(temp.path(), vec![super::super::delegate::identity(&old)]);
        let fixture = open_node(temp);
        assert_denied_without_session(&fixture.node, &phone, "generation");

        // A desktop member (SSH account) cannot use the phone entry, even if
        // its identity was written into the allow list.
        let (temp, local, _, _) = mesh_with_phone();
        write_settings(temp.path(), vec![super::super::delegate::identity(&local)]);
        let fixture = open_node(temp);
        assert_denied_without_session(&fixture.node, &local, "desktop");

        // A member with both SSH and native access is still not a phone.
        let (temp, _, _, both) = mesh_with_phone();
        write_settings(temp.path(), vec![super::super::delegate::identity(&both)]);
        let fixture = open_node(temp);
        assert_denied_without_session(&fixture.node, &both, "dual");
    }

    #[test]
    fn allowed_phone_reads_assistant_and_choices_report_online_notify_and_allowed() {
        let (temp, local, phone, both) = mesh_with_phone();
        let key = super::super::delegate::identity(&phone);
        write_settings(temp.path(), vec![key.clone()]);
        let fixture = open_node(temp);
        let listed = handle(
            &fixture.node,
            context(&phone, "list"),
            AssistantOperation::List {
                before: None,
                open: false,
            },
        )
        .unwrap();
        assert_eq!(listed, json!({"next": null, "sessions": []}));
        let status = handle(&fixture.node, context(&phone, "status"), AssistantOperation::Status {}).unwrap();
        assert_eq!(status["available"], false);
        assert_eq!(status["missing"], "还没有选择模型");
        assert!(status.get("profile").is_none() && status.get("url").is_none());
        let wrong_direction = handle(
            &fixture.node,
            context(&phone, "notify"),
            AssistantOperation::Notify {
                id: "notice-1".into(),
                kind: weviar_core::assistant::AssistantNoticeKind::Message,
                session: "s".repeat(32),
                title: "标题".into(),
                summary: "摘要".into(),
            },
        )
        .unwrap_err();
        assert_eq!(wrong_direction.code, ErrorCode::InvalidRequest);

        let choices = phone_choices(&fixture.node);
        let rows = choices.as_array().unwrap();
        assert_eq!(rows.len(), 1, "{choices}");
        assert_eq!(rows[0]["key"], key);
        assert_eq!(rows[0]["name"], "Phone");
        assert_eq!(rows[0]["device"], phone.endpoint);
        assert_eq!(rows[0]["allowed"], true);
        assert_eq!(rows[0]["online"], false);
        assert_eq!(rows[0]["known"], false);
        assert_eq!(rows[0]["notify"], Value::Null);
        let settings =
            settings::Settings::load(&fixture.node.state.join("ai/settings.json")).unwrap();
        assert!(!super::super::authorized_phones(&fixture.node, &settings).is_empty());
        assert_ne!(rows[0]["key"], super::super::delegate::identity(&local));
        assert_ne!(rows[0]["key"], super::super::delegate::identity(&both));
    }

    #[test]
    fn phone_runs_catalogue_operations_only_with_its_own_grant() {
        use crate::node::service::native::call_capability;
        use weviar_core::rpc::{CallContext, ExecutionState};
        let (temp, local, phone, both) = mesh_with_phone();
        let key = super::super::delegate::identity(&phone);
        write_settings(temp.path(), vec![key.clone()]);
        let fixture = open_node(temp);
        let context = CallContext { member: MemberRef::from(&phone), owner_account: fixture.node.owner.clone(),
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(30) };
        let call = |id: &str, arguments| call_capability(&fixture.node, &context, id, arguments);
        let grant = |allow: bool| fixture.node
            .ai_request(&json!({"op":"phones","access":"console","member":key,"allow":allow})).unwrap();

        let refused = call("project.workspace.list", json!({})).unwrap_err();
        assert_eq!(refused.code, ErrorCode::PermissionDenied, "the assistant grant is not enough");
        let settings = grant(true);
        assert_eq!(settings["phone_members"][0]["console"], true);

        let folder = fixture.node.state.join("phone-project");
        std::fs::create_dir(&folder).unwrap();
        let create = json!({"name":"Phone project","path":folder,
            "request_id":"ab".repeat(16),"local_incarnation":local.incarnation,
            "device_id":local.endpoint,"member":local.member,"incarnation":local.incarnation});
        let expired = CallContext { deadline: std::time::Instant::now(), ..context.clone() };
        let error = call_capability(&fixture.node, &expired, "project.workspace.create", create.clone()).unwrap_err();
        assert_eq!((error.code, error.execution), (ErrorCode::DeadlineExceeded, ExecutionState::NotStarted));
        assert!(!call("project.workspace.list", json!({})).unwrap().to_string().contains("Phone project"));
        call("project.workspace.create", create).unwrap();
        let listed = call("project.workspace.list", json!({})).unwrap();
        assert!(listed.to_string().contains("Phone project"), "{listed}");

        // Cold first pages use the phone grant and the same account as direct panel reads.
        for (id,mut args) in [
            ("agent.codex.sessions",json!({"query":"","archived":false})),
            ("agent.codex.history",json!({"thread_id":"thread","limit":5})),
            ("agent.claude.projects",json!({})),
            ("agent.claude.sessions",json!({"id":"project","refresh":false})),
            ("agent.claude.messages",json!({"id":"project","session":"session"})),
        ] {
            args["device"]=json!(local.endpoint);
            args["owner_account"]=json!(fixture.node.owner);
            let mut request=json!({"id":id,"cached":true,"arguments":args});
            assert_eq!(call("agent.session.read",request.clone()).unwrap(),json!({}),"{id}");
            request["arguments"]["owner_account"]=json!("wrong");
            assert!(call("agent.session.read",request).is_err());
        }
        assert!(call("agent.session.read",json!({"id":"agent.codex.submit","arguments":{}})).is_err());

        // Session pages also reach the panel's own reads, never its local controls.
        let workspace = call("agent.workspace.view", json!({"device":local.endpoint,"workspace":folder,"view":"summary"})).unwrap();
        assert_eq!((&workspace["git"], &workspace["device"]), (&json!(false), &json!(local.endpoint)), "{workspace}");

        for (id, arguments, code) in [
            ("panel.local.mesh-leave", json!({}), ErrorCode::UnsupportedCapability),
            ("agent.claude.live", json!({"device":"local","id":"project"}), ErrorCode::InvalidRequest),
            ("agent.codex.task_delete", json!({"device":"local"}), ErrorCode::UnsupportedCapability),
            ("shell.execute", json!({}), ErrorCode::UnsupportedCapability),
            ("project.workspace.list", json!({"owner_account":"other"}), ErrorCode::InvalidRequest),
        ] {
            let error = call(id, arguments).unwrap_err();
            assert_eq!((error.code, error.execution), (code, weviar_core::rpc::ExecutionState::NotStarted), "{id}");
        }
        let desktop = call_capability(&fixture.node, &CallContext { member: MemberRef::from(&both), ..context.clone() },
            "project.workspace.list", json!({}));
        assert_eq!(desktop.unwrap_err().code, ErrorCode::PermissionDenied);
        grant(false);
        assert_eq!(call("project.workspace.list", json!({})).unwrap_err().code, ErrorCode::PermissionDenied);
    }

    #[test]
    fn phone_choices_notify_is_unknown_until_capabilities_are_reported() {
        assert_eq!(notify_support(None), None);
        assert_eq!(
            notify_support(Some(&json!({"capability_source":"membership","capabilities":[]}))),
            None
        );
        assert_eq!(
            notify_support(Some(&json!({"capability_source":"shared_directory","capabilities":["other"]}))),
            Some(false)
        );
        assert_eq!(
            notify_support(Some(&json!({"capability_source":"verified_probe","capabilities":[weviar_core::assistant::NOTIFY_CAPABILITY]}))),
            Some(true)
        );
        assert_eq!(
            notify_support(Some(&json!({"capability_source":"last_probe","capabilities":[weviar_core::assistant::NOTIFY_CAPABILITY]}))),
            Some(true)
        );
    }

    #[test]
    fn session_view_bounds_events_text_params_and_hides_internal_fields() {
        let mut events = (1..=120)
            .map(|seq| json!({"seq":seq,"kind":"status","text":format!("事件{seq}")}))
            .collect::<Vec<_>>();
        events[119]["text"] = json!("x".repeat(EVENT_TEXT_LIMIT + 10));
        events[119]["note"] = json!("提示");
        events[119]["elapsed_ms"] = json!(12);
        events[119]["trace"] = json!({"worker":"secret"});
        events[119]["receipt"] = json!({"stdout":"secret"});
        events[119]["secret"] = json!("leak");
        let mut view = json!({
            "id":"s".repeat(32),"version":7,"state":"WaitingUser","error":null,
            "draft":"draft","events":events,
            "approval": {
                "ticket":"t1","operation":"terminal.command.run","revision":"r","authority":"auth",
                "call":{"function":{"name":"terminal.command_run","arguments":json!({
                    "device":"a".repeat(64),"command":"echo hi"
                }).to_string()}}
            },
            "waits":[
                {"ticket":"w1","revision":"r","authority":"auth","detail":"跟踪会话","notice":null,"problem":null,
                    "condition":{"device":"a".repeat(64)}},
                {"ticket":"w2","revision":"old","authority":"auth","detail":"旧等待","notice":null,"problem":null}
            ],
            "uncertain":{"operation":"secret"},
            "budget":{"can_answer":true},
            "route":{"worker":"secret"},
        });
        let rows = vec![
            json!({"id":"local","name":"Desk","local":true}),
            json!({"id":"a".repeat(64),"name":"Phone","local":false}),
        ];
        let session = "s".repeat(32);
        let authority = json!("auth");
        let current = Some(("r", &authority));
        let out = phone_view(&rows, &session, 0, current, view.clone()).unwrap();
        assert_eq!(out["events"].as_array().unwrap().len(), 100);
        assert_eq!(out["earlier"], true);
        assert_eq!(out["reset"], false);
        assert_eq!(out["events"][0]["seq"], 21);
        assert_eq!(out["events"][99]["truncated"], true);
        assert!(out["events"][99]["text"].as_str().unwrap().len() <= EVENT_TEXT_LIMIT);
        let mut keys = out["events"][99]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec!["elapsed_ms", "kind", "note", "seq", "text", "truncated"]
        );
        assert_eq!(out["after"], 120);
        assert!(out["approval"].get("revision").is_none());
        assert!(out["approval"].get("authority").is_none());
        assert_eq!(out["approval"]["operation"], "terminal.command.run");
        assert_eq!(out["approval"]["params"]["command"], "echo hi");
        assert_eq!(out["approval"]["device"], "Phone");
        assert_eq!(out["approval"]["description"], lookup("terminal.command.run").unwrap().summary());
        assert_eq!(out["waits"][0]["ticket"], "w1");
        assert!(out["waits"][0].get("revision").is_none());
        assert!(out["waits"][0].get("authority").is_none());
        assert!(out["waits"][0].get("stale").is_none());
        assert_eq!(out["waits"][1]["stale"], true);
        assert!(out["waits"][1].get("revision").is_none());
        assert_eq!(out["uncertain"], "有一项操作结果待核对，请在电脑上处理");
        assert_eq!(out["can_answer"], true);
        assert!(out.get("route").is_none());
        assert!(out.get("revision").is_none());
        // A too-large approval omits parameters and only marks the limit.
        let card = &mut view["approval"];
        card["call"]["function"]["arguments"] =
            Value::String(json!({"command":"x".repeat(PHONE_APPROVAL_PARAM_LIMIT + 10)}).to_string());
        let out = phone_view(&rows, &session, 0, current, view).unwrap();
        assert_eq!(out["approval"]["too_large"], true);
        assert!(out["approval"].get("params").is_none());
    }

    #[test]
    fn events_and_waits_point_to_their_agent_session_without_account_fields() {
        let (desk, peer) = ("a".repeat(64), "b".repeat(64));
        let codex = json!({"kind":"codex","id":"codex_1","owner_device":desk,"owner_account":"demo"});
        let event = phone_event(&json!({"seq":1,"kind":"tool","text":"已返回","receipt":{"ticket":"t","call_id":"c","task":codex}}));
        assert_eq!(event["session"], json!({"provider":"codex","device":desk,"task":"codex_1"}));
        assert!(event.get("receipt").is_none());
        // Only Agent sessions can be opened. A command task has no conversation page.
        for task in [Value::Null, json!({"kind":"terminal","id":"x","owner_device":desk})] {
            assert!(phone_event(&json!({"seq":1,"receipt":{"task":task}})).get("session").is_none());
        }

        let view = |condition: Value| clip_wait(&json!({"ticket":"w","detail":"跟踪","condition":condition}), None);
        assert_eq!(view(json!({"kind":"task","task":codex}))["session"], event["session"]);
        assert_eq!(view(json!({"kind":"session","device":desk,"target":{"task":codex}}))["session"], event["session"]);
        let claude = json!({"device":peer,"id":"native","session":"session-1","owner_account":"demo"});
        let row = view(json!({"kind":"session","device":peer,"identity":[peer,"demo"],"target":{"session_ref":claude}}));
        assert_eq!(row["session"], json!({"provider":"claude","device":peer,"id":"session-1","project":"native"}));
        assert!(row.get("condition").is_none());
        assert!(view(json!({"kind":"delay","until":1})).get("session").is_none());
    }

    #[test]
    fn session_view_resets_when_requested_cursor_gets_all_events() {
        let rows = vec![json!({"id":"local","name":"Desk","local":true})];
        let events = (1..=120)
            .map(|seq| json!({"seq":seq,"kind":"status","text":format!("事件{seq}")}))
            .collect::<Vec<_>>();
        let view = json!({"id":"s".repeat(32),"after":0,"version":5,"state":"Completed","error":null,
            "draft":"","events":events,"approval":null,"waits":[],"uncertain":null,"budget":{}});
        let out = phone_view(&rows, &"s".repeat(32), 50, None, view).unwrap();
        assert_eq!(out["reset"], true);
        assert_eq!(out["earlier"], true);
        assert_eq!(out["events"].as_array().unwrap().len(), 100);
        assert_eq!(out["events"][0]["seq"], 21);
        assert_eq!(out["events"][99]["seq"], 120);
        assert_eq!(out["after"], 120);
        assert_eq!(out["version"], 5);
    }

    #[test]
    fn session_view_incremental_pages_cover_more_than_one_megabyte_without_gaps() {
        let rows = vec![json!({"id":"local","name":"Desk","local":true})];
        let session = "s".repeat(32);
        let events = (2..=42)
            .map(|seq| json!({"seq":seq,"kind":"assistant","text":"x".repeat(EVENT_TEXT_LIMIT)}))
            .collect::<Vec<_>>();
        assert!(serde_json::to_vec(&events).unwrap().len() > PHONE_RESPONSE_LIMIT);
        let mut cursor = 1u64;
        let mut seen = Vec::new();
        let mut pages = 0;
        loop {
            let pending = events
                .iter()
                .filter(|event| event["seq"].as_u64().unwrap() > cursor)
                .cloned()
                .collect::<Vec<_>>();
            let view = json!({"id":session,"after":cursor,"version":9,"state":"Completed","error":null,
                "draft":"","events":pending,"approval":null,"waits":[],"uncertain":null,"budget":{}});
            let out = phone_view(&rows, &session, cursor, None, view).unwrap();
            assert!(serde_json::to_vec(&out).unwrap().len() <= PHONE_RESPONSE_LIMIT);
            let page = out["events"].as_array().unwrap();
            assert!(!page.is_empty());
            for event in page {
                seen.push(event["seq"].as_u64().unwrap());
            }
            let after = out["after"].as_u64().unwrap();
            assert!(after > cursor);
            assert_eq!(after, page.last().unwrap()["seq"].as_u64().unwrap());
            pages += 1;
            if out["more"] == true {
                assert!(out["version"].is_null());
                cursor = after;
                assert!(pages < 50);
            } else {
                assert_eq!(out["version"], 9);
                assert_eq!(after, 42);
                break;
            }
        }
        assert!(pages >= 2);
        assert_eq!(seen, (2..=42).collect::<Vec<_>>());
    }

    #[test]
    fn phone_view_flattens_wrapped_operation_parameters_and_maps_errors() {
        let rows = vec![json!({"id":"local","name":"Desk","local":true})];
        let wrapped = json!({
            "ticket":"t1","operation":"terminal.command.run",
            "call":{"function":{"name":"call_capability","arguments":json!({
                "id":"terminal.command.run",
                "arguments":{"device":"local","command":"echo hi"}
            }).to_string()}}
        });
        let view = approval_view(&rows, &wrapped).unwrap();
        assert_eq!(view["params"], json!({"device":"local","command":"echo hi"}));
        assert_eq!(view["device"], "Desk");
        assert_eq!(view["operation"], "terminal.command.run");
        assert_eq!(
            map_error(anyhow::anyhow!("授权已失效")).code,
            ErrorCode::Conflict
        );
        assert_eq!(
            map_error(anyhow::anyhow!("参数超过 48 KB，请在电脑上确认")).code,
            ErrorCode::PayloadTooLarge
        );
        assert_eq!(map_error(anyhow::anyhow!("未找到会话")).code, ErrorCode::NotFound);
        assert_eq!(
            map_error(anyhow::anyhow!("请先在「设置 → 中控 AI」里填写地址和模型并保存。")).code,
            ErrorCode::CapabilityUnavailable
        );
        assert_eq!(
            map_error(RpcError::before(ErrorCode::PermissionDenied, "拒绝").into()).code,
            ErrorCode::PermissionDenied
        );
        assert_eq!(
            map_error(anyhow::anyhow!("请输入有效消息（最多 32000 字节）")).code,
            ErrorCode::InvalidRequest
        );
        for internal in ["内部缺少缓存条目", "无效的内部指针", "参数解析失败"] {
            assert_eq!(
                map_error(anyhow::anyhow!(internal.to_owned())).code,
                ErrorCode::Internal,
                "{internal}"
            );
        }
    }

    #[test]
    fn approval_view_names_peer_targets_copy_pair_or_null() {
        let rows = vec![
            json!({"id":"local","name":"Desk","local":true}),
            json!({"id":"a".repeat(64),"name":"Phone","local":false}),
            json!({"id":"b".repeat(64),"name":"Server","local":false}),
        ];
        let card = |params: Value| {
            json!({
                "ticket":"t1","operation":"storage.transfer.start",
                "call":{"function":{"name":"call_capability","arguments":json!({
                    "id":"storage.transfer.start","arguments":params
                }).to_string()}}
            })
        };
        let removed = approval_view(
            &rows,
            &card(json!({"location":{"source":format!("peer/{}", "b".repeat(64)),"path":"/gone"}})),
        )
        .unwrap();
        assert_eq!(removed["operation"], "storage.transfer.start");
        assert_eq!(removed["device"], "Server");
        assert_eq!(removed["devices"], json!(["Server"]));

        let copied = approval_view(
            &rows,
            &card(json!({
                "source":{"source":format!("peer/{}", "b".repeat(64)),"path":"/a"},
                "destination":{"source":format!("peer/{}", "a".repeat(64)),"path":"/b"}
            })),
        )
        .unwrap();
        assert_eq!(copied["devices"], json!(["Server", "Phone"]));
        assert_eq!(copied["device"], "Server 到 Phone");

        let local_target = approval_view(
            &rows,
            &card(json!({"location":{"source":"local","path":"/x"}})),
        )
        .unwrap();
        assert_eq!(local_target["device"], "Desk");

        let unknown = approval_view(&rows, &card(json!({"command":"echo hi"}))).unwrap();
        assert!(unknown["device"].is_null());
        assert_eq!(unknown["devices"], json!([]));

        let other = approval_view(
            &rows,
            &json!({
                "ticket":"t2","operation":"terminal.command.run",
                "call":{"function":{"name":"call_capability","arguments":json!({
                    "id":"terminal.command.run","arguments":{"device":"local","endpoint":"a".repeat(64)}
                }).to_string()}}
            }),
        )
        .unwrap();
        assert_eq!(other["devices"], json!(["Desk", "Phone"]));
        assert_eq!(other["device"], "Desk、Phone");
    }

    #[test]
    fn derived_session_id_is_member_and_request_bound() {
        let member = format!("{}{}", "a".repeat(64), "b".repeat(32));
        let first = derived_session_id(&member, "request-one");
        assert_eq!(first.len(), 32);
        assert_eq!(first, derived_session_id(&member, "request-one"));
        assert_ne!(first, derived_session_id(&member, "request-two"));
        assert_ne!(first, derived_session_id(&format!("{}{}", "a".repeat(64), "c".repeat(32)), "request-one"));
    }

    #[test]
    fn phone_get_and_list_share_the_clipped_session_title() {
        let (temp, _, phone, _) = mesh_with_phone();
        let key = super::super::delegate::identity(&phone);
        write_settings(temp.path(), vec![key]);
        let session = "a".repeat(32);
        let long_title = "长".repeat(120);
        let db_path = temp.path().join("ai/sessions.sqlite3");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        db.execute_batch("CREATE TABLE sessions(id TEXT UNIQUE NOT NULL, body TEXT NOT NULL);")
            .unwrap();
        let body = json!({
            "id": session,
            "title": long_title,
            "state": "Completed",
            "messages": [{"role": "assistant", "content": "好"}],
            "events": [{"seq": 1, "kind": "assistant", "text": "你好"}]
        });
        db.execute(
            "INSERT INTO sessions(id,body) VALUES(?1,?2)",
            rusqlite::params![session, body.to_string()],
        )
        .unwrap();
        drop(db);
        let fixture = open_node(temp);
        let expected_title = "长".repeat(PHONE_TITLE_LIMIT / '长'.len_utf8());
        assert_eq!(expected_title.len(), 198);
        let view = handle(
            &fixture.node,
            context(&phone, "get"),
            AssistantOperation::Get {
                session: session.clone(),
                after: None,
                known_version: None,
            },
        )
        .unwrap();
        assert_eq!(view["title"], expected_title);
        let same = handle(
            &fixture.node,
            context(&phone, "get-same"),
            AssistantOperation::Get {
                session: session.clone(),
                after: None,
                known_version: Some(view["version"].as_i64().unwrap()),
            },
        )
        .unwrap();
        assert_eq!(same["same"], true);
        assert_eq!(same["title"], expected_title);
        let list = handle(
            &fixture.node,
            context(&phone, "list"),
            AssistantOperation::List {
                before: None,
                open: false,
            },
        )
        .unwrap();
        assert_eq!(list["sessions"][0]["id"], session);
        assert_eq!(list["sessions"][0]["title"], expected_title);
    }

    #[test]
    fn session_view_stays_under_one_megabyte_and_keeps_the_cursor_at_the_last_event() {
        let rows = vec![json!({"id":"local","name":"Desk","local":true})];
        let events = (1..=80)
            .map(|seq| json!({"seq":seq,"kind":"assistant","text":"x".repeat(EVENT_TEXT_LIMIT)}))
            .collect::<Vec<_>>();
        let view = json!({"id":"s".repeat(32),"version":3,"state":"Completed","error":null,
            "draft":"","events":events,"approval":null,"waits":[],"uncertain":null,"budget":{}});
        let out = phone_view(&rows, &"s".repeat(32), 0, None, view).unwrap();
        assert!(serde_json::to_vec(&out).unwrap().len() <= PHONE_RESPONSE_LIMIT);
        assert_eq!(out["earlier"], true);
        assert_eq!(out["after"], 80);
        let kept = out["events"].as_array().unwrap();
        assert!(!kept.is_empty());
        assert_eq!(kept.last().unwrap()["seq"], 80);
        // Internal payload fields never reach the phone.
        let big = json!({"id":"s".repeat(32),"version":4,"state":"Completed","error":null,
            "draft":"","events":[{"seq":1,"kind":"tool","text":"ok","receipt":{"stdout":"y".repeat(2 * EVENT_TEXT_LIMIT)}}],
            "approval":null,"waits":[],"uncertain":null,"budget":{}});
        let out = phone_view(&rows, &"s".repeat(32), 0, None, big).unwrap();
        assert_eq!(out["events"][0]["seq"], 1);
        assert_eq!(out["events"][0]["text"], "ok");
        assert!(out["events"][0].get("receipt").is_none());
        assert!(out["events"][0].get("truncated").is_none());
    }
}
