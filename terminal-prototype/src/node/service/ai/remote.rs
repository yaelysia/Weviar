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
const RECENT_EVENTS: usize = 100;
const EVENT_TEXT_LIMIT: usize = 32 * 1024;
const PHONE_RESPONSE_LIMIT: usize = 1024 * 1024;
const EVENT_BODY_LIMIT: usize = 64 * 1024;

struct Phone {
    name: String,
    key: String,
}

fn permission(message: &str) -> RpcError {
    RpcError::before(ErrorCode::PermissionDenied, message)
}

fn authorize(state: &std::path::Path, member: &MemberRef) -> std::result::Result<Phone, RpcError> {
    let active = crate::node::mesh::active(state)
        .map_err(|_| permission("无法核验织域成员名册。"))?;
    let profile = active
        .iter()
        .find(|profile| MemberRef::from(*profile) == *member)
        .ok_or_else(|| permission("手机不在织域名册内或入域代次已变化。"))?;
    if profile.native_access.is_none() || profile.ssh_access.is_some() {
        return Err(permission("只有启用原生接入且没有 SSH 账户的手机可以使用中控。"));
    }
    let settings = settings::Settings::load(&state.join("ai/settings.json"))
        .map_err(|_| permission("无法核验手机是否获准使用中控。"))?;
    let key = super::delegate::identity(profile);
    if !settings.phones.iter().any(|value| value == &key) {
        return Err(permission("此手机尚未获准使用本机中控。"));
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
        "请输入有效消息",
        "会话标识无效",
        "手机成员标识",
        "缺少",
        "无效",
        "参数",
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

fn approval_device(rows: &[Value], params: &Value, operation_call: &Value) -> Value {
    let input = approval_input(params, operation_call);
    let device = ["device", "device_id", "endpoint", "owner_device"]
        .iter()
        .find_map(|key| input.get(*key).and_then(Value::as_str))
        .or_else(|| {
            input["task"]["owner_device"]
                .as_str()
        });
    let name = match device {
        Some(device) => Some(device_label(rows, device)),
        None => rows
            .iter()
            .find(|row| row["local"] == true)
            .and_then(|row| row["name"].as_str())
            .map(str::to_owned),
    };
    name.filter(|value| !value.is_empty())
        .map(Value::String)
        .unwrap_or(Value::Null)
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
    let mut view = json!({
        "ticket": ticket,
        "description": describe_operation(operation),
        "device": approval_device(rows, &parsed, &approval["call"]),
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

fn clip_wait(wait: &Value) -> Value {
    let mut row = json!({
        "ticket": wait["ticket"],
        "detail": wait["detail"],
    });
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
    row
}

fn waits_view(waits: &Value) -> Value {
    Value::Array(
        waits
            .as_array()
            .into_iter()
            .flatten()
            .map(clip_wait)
            .collect(),
    )
}

fn phone_view(
    rows: &[Value],
    session: &str,
    requested_after: u64,
    view: Value,
) -> std::result::Result<Value, RpcError> {
    let mut events = view["events"].as_array().cloned().unwrap_or_default();
    let mut earlier = false;
    if requested_after == 0 && events.len() > RECENT_EVENTS {
        events.drain(..events.len() - RECENT_EVENTS);
        earlier = true;
    }
    for event in &mut events {
        if let Some(object) = event.as_object_mut() {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                let (clipped, truncated) = clip_text(text, EVENT_TEXT_LIMIT);
                if truncated {
                    object.insert("text".into(), json!(clipped));
                    object.insert("truncated".into(), json!(true));
                }
            }
        }
        if serde_json::to_vec(&event).map(|bytes| bytes.len()).unwrap_or(usize::MAX) > EVENT_BODY_LIMIT {
            if let Some(object) = event.as_object_mut() {
                object.remove("receipt");
                object.insert("truncated".into(), json!(true));
            }
            if serde_json::to_vec(&event).map(|bytes| bytes.len()).unwrap_or(usize::MAX) > EVENT_BODY_LIMIT {
                let seq = event["seq"].clone();
                let kind = event["kind"].clone();
                let text = event["text"].clone();
                *event = json!({"seq":seq,"kind":kind,"text":text,"truncated":true});
            }
        }
    }
    let next_after = events
        .iter()
        .rev()
        .find_map(|event| event["seq"].as_u64())
        .unwrap_or(requested_after);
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
    let mut out = json!({
        "id": session,
        "version": view["version"],
        "state": view["state"],
        "error": view["error"],
        "draft": draft,
        "after": next_after,
        "earlier": earlier,
        "events": events,
        "approval": approval,
        "waits": waits_view(&view["waits"]),
        "uncertain": uncertain,
        "can_answer": view["budget"]["can_answer"] == true,
    });
    if draft_truncated {
        out["draft_truncated"] = json!(true);
    }
    while serde_json::to_vec(&out).map(|bytes| bytes.len()).unwrap_or(usize::MAX)
        > PHONE_RESPONSE_LIMIT
    {
        let mut shrunk = false;
        if let Some(error) = out["error"].as_str() {
            if error.len() > 1024 {
                let (clipped, _) = clip_text(error, error.len() / 2);
                out["error"] = json!(clipped);
                shrunk = true;
            }
        }
        if !shrunk {
            if let Some(waits) = out["waits"].as_array_mut() {
                if waits.pop().is_some() {
                    out["waits_truncated"] = json!(true);
                    shrunk = true;
                }
            }
        }
        if !shrunk {
            if let Some(events) = out["events"].as_array_mut() {
                if !events.is_empty() {
                    events.remove(0);
                    out["earlier"] = json!(true);
                    shrunk = true;
                }
            }
        }
        if !shrunk {
            break;
        }
    }
    Ok(out)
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
            "draft": view["draft"],
            "draft_truncated": view.get("draft_truncated").cloned().unwrap_or(Value::Null),
        }));
    }
    let rows = operations::snapshot(node).unwrap_or_default();
    phone_view(&rows, session, after.unwrap_or(0), view)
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
    let mut op = "start";
    if session.is_some() {
        let current = call_ai(node, &json!({"op": "get", "session": id}))?;
        if matches!(
            current["state"].as_str(),
            Some("Running" | "WaitingModel" | "WaitingTool" | "Recovering")
        ) {
            op = "append";
        }
    }
    let mut request = json!({
        "op": op,
        "session": id,
        "text": text,
        "phone": phone.name,
        "request_id": request_id,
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
    let phone = authorize(&node.state, &context.member)?;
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
    }
}

pub(super) fn phone_choices(node: &Node) -> Value {
    let Ok(members) = crate::node::mesh::active(&node.state) else {
        return json!([]);
    };
    let local = crate::node::mesh::current_profile(&node.state).ok().flatten();
    let settings = settings::Settings::load(&node.state.join("ai/settings.json")).unwrap_or_default();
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
                let notify = row.is_some_and(|row| {
                    row["capabilities"].as_array().is_some_and(|caps| {
                        caps.iter()
                            .any(|value| value == weviar_core::assistant::NOTIFY_CAPABILITY)
                    })
                });
                json!({
                    "key": key,
                    "name": profile.name,
                    "device": profile.endpoint,
                    "online": online,
                    "notify": notify,
                    "allowed": settings.phones.iter().any(|allowed| allowed == &key),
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

        let choices = phone_choices(&fixture.node);
        let rows = choices.as_array().unwrap();
        assert_eq!(rows.len(), 1, "{choices}");
        assert_eq!(rows[0]["key"], key);
        assert_eq!(rows[0]["name"], "Phone");
        assert_eq!(rows[0]["device"], phone.endpoint);
        assert_eq!(rows[0]["allowed"], true);
        assert_eq!(rows[0]["online"], false);
        assert_eq!(rows[0]["notify"], false);
        assert_ne!(rows[0]["key"], super::super::delegate::identity(&local));
        assert_ne!(rows[0]["key"], super::super::delegate::identity(&both));
    }

    #[test]
    fn session_view_bounds_events_text_params_and_hides_internal_fields() {
        let mut events = (1..=120)
            .map(|seq| json!({"seq":seq,"kind":"status","text":format!("事件{seq}")}))
            .collect::<Vec<_>>();
        events[119]["text"] = json!("x".repeat(EVENT_TEXT_LIMIT + 10));
        let mut view = json!({
            "id":"s".repeat(32),"version":7,"state":"WaitingUser","error":null,
            "draft":"draft","events":events,
            "approval": {
                "ticket":"t1","operation":"terminal.command.run","revision":"r","authority":"auth",
                "call":{"function":{"name":"terminal.command_run","arguments":json!({
                    "device":"a".repeat(64),"command":"echo hi"
                }).to_string()}}
            },
            "waits":[{"ticket":"w1","revision":"r","authority":"auth","detail":"跟踪会话","notice":null,"problem":null,
                "condition":{"device":"a".repeat(64)}}],
            "uncertain":{"operation":"secret"},
            "budget":{"can_answer":true},
            "route":{"worker":"secret"},
        });
        let rows = vec![
            json!({"id":"local","name":"Desk","local":true}),
            json!({"id":"a".repeat(64),"name":"Phone","local":false}),
        ];
        let session = "s".repeat(32);
        let out = phone_view(&rows, &session, 0, view.clone()).unwrap();
        assert_eq!(out["events"].as_array().unwrap().len(), 100);
        assert_eq!(out["earlier"], true);
        assert_eq!(out["events"][0]["seq"], 21);
        assert_eq!(out["events"][99]["truncated"], true);
        assert!(out["events"][99]["text"].as_str().unwrap().len() <= EVENT_TEXT_LIMIT);
        assert_eq!(out["after"], 120);
        assert!(out["approval"].get("revision").is_none());
        assert!(out["approval"].get("authority").is_none());
        assert_eq!(out["approval"]["params"]["command"], "echo hi");
        assert_eq!(out["approval"]["device"], "Phone");
        assert_eq!(out["approval"]["description"], lookup("terminal.command.run").unwrap().summary());
        assert_eq!(out["waits"][0]["ticket"], "w1");
        assert!(out["waits"][0].get("revision").is_none());
        assert!(out["waits"][0].get("authority").is_none());
        assert_eq!(out["uncertain"], "有一项操作结果待核对，请在电脑上处理");
        assert_eq!(out["can_answer"], true);
        assert!(out.get("route").is_none());
        assert!(out.get("revision").is_none());
        // A too-large approval omits parameters and only marks the limit.
        let card = &mut view["approval"];
        card["call"]["function"]["arguments"] =
            Value::String(json!({"command":"x".repeat(PHONE_APPROVAL_PARAM_LIMIT + 10)}).to_string());
        let out = phone_view(&rows, &session, 0, view).unwrap();
        assert_eq!(out["approval"]["too_large"], true);
        assert!(out["approval"].get("params").is_none());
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
    fn session_view_stays_under_one_megabyte_and_keeps_the_cursor_at_the_last_event() {
        let rows = vec![json!({"id":"local","name":"Desk","local":true})];
        let events = (1..=80)
            .map(|seq| json!({"seq":seq,"kind":"assistant","text":"x".repeat(EVENT_TEXT_LIMIT)}))
            .collect::<Vec<_>>();
        let view = json!({"id":"s".repeat(32),"version":3,"state":"Completed","error":null,
            "draft":"","events":events,"approval":null,"waits":[],"uncertain":null,"budget":{}});
        let out = phone_view(&rows, &"s".repeat(32), 0, view).unwrap();
        assert!(serde_json::to_vec(&out).unwrap().len() <= PHONE_RESPONSE_LIMIT);
        assert_eq!(out["earlier"], true);
        assert_eq!(out["after"], 80);
        let kept = out["events"].as_array().unwrap();
        assert!(!kept.is_empty());
        assert_eq!(kept.last().unwrap()["seq"], 80);
        // An oversized non-text payload is dropped before the response can exceed the limit.
        let big = json!({"id":"s".repeat(32),"version":4,"state":"Completed","error":null,
            "draft":"","events":[{"seq":1,"kind":"tool","text":"ok","receipt":{"stdout":"y".repeat(2 * EVENT_BODY_LIMIT)}}],
            "approval":null,"waits":[],"uncertain":null,"budget":{}});
        let out = phone_view(&rows, &"s".repeat(32), 0, big).unwrap();
        assert_eq!(out["events"][0]["seq"], 1);
        assert_eq!(out["events"][0]["text"], "ok");
        assert_eq!(out["events"][0]["truncated"], true);
        assert!(out["events"][0].get("receipt").is_none());
    }
}
