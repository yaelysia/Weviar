//! One authenticated Android input session. Platform observation and input stay
//! in the service-owned SDK adapter; uncertain mutations are never replayed.
use crate::{identity::{self, MemberRef},
    request_receipt::{digest, persist, read_record, Record},
    rpc::{ErrorCode, RpcError, MAX_RESPONSE_BYTES}};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, future::Future, path::{Path, PathBuf}, pin::Pin,
    sync::{Arc, Mutex}, time::{SystemTime, UNIX_EPOCH}};
use tokio::sync::Semaphore;

fn nodes() -> u16 { 300 }
fn depth() -> u8 { 16 }
fn press_duration() -> u32 { 600 }
fn invalid(message: &str) -> RpcError { RpcError::before(ErrorCode::InvalidRequest, message) }
fn internal(error: impl std::fmt::Display) -> RpcError {
    RpcError::unknown(ErrorCode::Internal, format!("控制收据不可用：{error}"))
}
fn id(value: &str) -> bool { crate::storage::identifier(value) }
fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectOptions {
    #[serde(default = "nodes")] pub max_nodes: u16,
    #[serde(default = "depth")] pub max_depth: u8,
    #[serde(default)] pub screenshot: bool,
}
impl Default for InspectOptions {
    fn default() -> Self { Self { max_nodes:nodes(), max_depth:depth(), screenshot:false } }
}
impl InspectOptions {
    fn validate(&self) -> std::result::Result<(), RpcError> {
        if !(1..=500).contains(&self.max_nodes) || !(1..=24).contains(&self.max_depth) {
            return Err(invalid("观察范围超过限制。"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputPrecondition {
    pub current_package: String,
    /// Clockwise display rotation in degrees, not Android's integer constant.
    pub rotation: u16,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection { Forward, Backward }
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Navigation { Back, Home, Recents }

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum InputAction {
    Click { node_ref: String },
    LongClick { node_ref: String },
    Scroll { node_ref: String, direction: ScrollDirection },
    SetText { node_ref: String, text: String },
    Tap { x: f64, y: f64 },
    LongPress { x: f64, y: f64, #[serde(default = "press_duration")] duration_ms: u32 },
    Swipe { from_x: f64, from_y: f64, to_x: f64, to_y: f64, duration_ms: u32 },
    Navigate { action: Navigation },
}
impl InputAction {
    fn validate(&self, observed: bool) -> std::result::Result<(), RpcError> {
        let coordinate = |x: f64, y: f64| x.is_finite() && y.is_finite()
            && (0.0..=32767.0).contains(&x) && (0.0..=32767.0).contains(&y);
        let reference = match self {
            Self::Click { node_ref } | Self::LongClick { node_ref } |
            Self::Scroll { node_ref, .. } | Self::SetText { node_ref, .. } => Some(node_ref),
            _ => None,
        };
        if reference.is_some_and(|value| !observed || !crate::storage::opaque(value, 256)) {
            return Err(invalid("元素动作需要原观察及其节点引用。"));
        }
        let valid = match self {
            Self::SetText { text, .. } => text.len() <= 16 * 1024 && !text.contains('\0'),
            Self::Tap { x, y } => coordinate(*x, *y),
            Self::LongPress { x, y, duration_ms } => coordinate(*x, *y) && (200..=2000).contains(duration_ms),
            Self::Swipe { from_x, from_y, to_x, to_y, duration_ms } =>
                coordinate(*from_x, *from_y) && coordinate(*to_x, *to_y) && (50..=2000).contains(duration_ms),
            _ => true,
        };
        if !valid { return Err(invalid("输入坐标、时长或文字超过限制。")); }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", deny_unknown_fields)]
pub enum AndroidOperation {
    #[serde(rename = "android.control.open")] Open,
    #[serde(rename = "android.control.status")] Status,
    #[serde(rename = "android.control.close")] Close { session_id: String },
    #[serde(rename = "android.screen.inspect")]
    Inspect {
        #[serde(default = "nodes")] max_nodes: u16,
        #[serde(default = "depth")] max_depth: u8,
        #[serde(default)] screenshot: bool,
    },
    #[serde(rename = "android.input.execute")]
    Execute {
        session_id: String,
        #[serde(default)] observation_id: Option<String>,
        #[serde(default)] precondition: Option<InputPrecondition>,
        actions: Vec<InputAction>,
        #[serde(default)] observe_after: Option<InspectOptions>,
    },
    #[serde(rename = "android.input.receipt")] Receipt { original_request_id: String },
}
impl AndroidOperation {
    pub fn is_mutation(&self) -> bool { matches!(self, Self::Open | Self::Close { .. } | Self::Execute { .. }) }
    pub fn validate(&self) -> std::result::Result<(), RpcError> {
        match self {
            Self::Open | Self::Status => {}
            Self::Close { session_id } if !id(session_id) => return Err(invalid("控制会话标识无效。")),
            Self::Close { .. } => {}
            Self::Receipt { original_request_id } if !id(original_request_id) =>
                return Err(invalid("原请求标识无效。")),
            Self::Receipt { .. } => {}
            Self::Inspect { max_nodes, max_depth, screenshot } =>
                InspectOptions { max_nodes:*max_nodes, max_depth:*max_depth, screenshot:*screenshot }.validate()?,
            Self::Execute { session_id, observation_id, precondition, actions, observe_after } => {
                if !id(session_id) || observation_id.as_ref().is_some_and(|value| !id(value)) {
                    return Err(invalid("控制会话或观察标识无效。"));
                }
                if observation_id.is_none() && precondition.is_none() {
                    return Err(invalid("输入需要原观察或明确的页面条件。"));
                }
                if let Some(value) = precondition {
                    if value.current_package.is_empty() || value.current_package.len() > 255
                        || !value.current_package.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
                        || !matches!(value.rotation, 0 | 90 | 180 | 270) {
                        return Err(invalid("页面条件中的应用或方向无效。"));
                    }
                }
                if actions.is_empty() || actions.len() > 16 { return Err(invalid("短输入序列需要 1 到 16 个动作。")); }
                for action in actions { action.validate(observation_id.is_some())?; }
                if let Some(options) = observe_after { options.validate()?; }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AndroidControlContext {
    #[serde(rename = "caller")] pub member: MemberRef,
    pub owner_account: String,
    pub request_id: String,
    pub deadline_unix_ms: u64,
    /// Internal cancellation generation. Never deserialized from RPC arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub control_generation: Option<u64>,
}
pub type AndroidControlFuture =
    Pin<Box<dyn Future<Output = std::result::Result<Value, RpcError>> + Send + 'static>>;
pub trait AndroidControlProvider: Send + Sync + 'static {
    /// Only status/inspect/execute are sent to the registered SDK adapter.
    fn control(&self, context: AndroidControlContext, operation: Value) -> AndroidControlFuture;
    /// Invalidate queued work immediately and best-effort cancel the active
    /// gesture. Must not call back into the core or wait for an input to finish.
    fn stop(&self);
}
struct Session { id: String, caller: MemberRef, opened_at_ms: u64 }
#[derive(Default)]
struct ControlState {
    session: Option<Session>, generation: u64,
    members: Option<(BTreeSet<MemberRef>, bool)>, revoked: BTreeSet<MemberRef>,
}

pub struct AndroidControlDispatcher {
    provider: Arc<dyn AndroidControlProvider>,
    directory: PathBuf,
    journal: Mutex<()>,
    state: Mutex<ControlState>,
    input: Arc<Semaphore>,
}
impl AndroidControlDispatcher {
    pub fn new(state_dir: impl AsRef<Path>, provider: Arc<dyn AndroidControlProvider>) -> Result<Self> {
        let directory = state_dir.as_ref().join("native-android-control-receipts");
        fs::create_dir_all(&directory)?;
        #[cfg(unix)] {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        }
        Ok(Self { provider, directory, journal:Mutex::new(()), state:Mutex::new(ControlState::default()),
            input:Arc::new(Semaphore::new(1)) })
    }
    fn end_locked(&self, state: &mut ControlState) {
        state.session = None;
        state.generation = state.generation.wrapping_add(1);
        // Kept under the short lifecycle lock so a new open cannot overtake
        // stop. The platform stop callback only invalidates/posts cancellation.
        self.provider.stop();
    }
    pub fn changed(&self) {
        if let Ok(mut state) = self.state.lock() { self.end_locked(&mut state); }
    }
    pub(crate) fn revoke_member(&self, caller: &MemberRef) {
        if let Ok(mut state) = self.state.lock() {
            state.revoked.insert(caller.clone());
            if state.session.as_ref().is_some_and(|session| &session.caller == caller) { self.end_locked(&mut state); }
        }
    }
    pub(crate) fn retain_members(&self, active: &BTreeSet<MemberRef>, local_active: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.members = Some((active.clone(),local_active));
            if state.session.as_ref().is_some_and(|session| !local_active || !active.contains(&session.caller)) {
                self.end_locked(&mut state);
            }
        }
    }
    /// Local UI summary deliberately contains no usable input token.
    pub fn local_status(&self) -> Value {
        let Ok(state) = self.state.lock() else { return json!({"active":false,"available":false}); };
        json!({"active":state.session.is_some(),"busy":self.input.available_permits()==0,
            "owner":state.session.as_ref().map(|s|&s.caller),
            "opened_at_ms":state.session.as_ref().map(|s|s.opened_at_ms)})
    }
    fn record_path(&self, member: &MemberRef, request_id: &str) -> Result<PathBuf> {
        Ok(self.directory.join(format!("request-{}.json", digest(&(member, request_id))?)))
    }
    fn claim(&self, context: &AndroidControlContext, operation: &AndroidOperation)
        -> std::result::Result<Option<std::result::Result<Value, RpcError>>, RpcError> {
        let _guard = self.journal.lock().map_err(internal)?;
        let path = self.record_path(&context.member, &context.request_id).map_err(internal)?;
        let fingerprint = digest(&json!({"android":operation})).map_err(internal)?;
        if let Some(record) = read_record(&path).map_err(internal)? {
            if record.caller != context.member || record.request_id != context.request_id || record.fingerprint != fingerprint {
                return Err(RpcError::before(ErrorCode::RequestConflict, "同一 request_id 已用于不同参数。"));
            }
            return Ok(Some(record.response.unwrap_or_else(|| Err(RpcError::unknown(
                ErrorCode::ResultUnknown, "原输入请求结果未知；请查询原回执，不自动重放。")))));
        }
        persist(&path, &Record {version:1,caller:context.member.clone(),request_id:context.request_id.clone(),
            fingerprint,response:None}).map_err(internal)?;
        Ok(None)
    }
    fn complete(&self, context: &AndroidControlContext, response: std::result::Result<Value, RpcError>)
        -> std::result::Result<Value, RpcError> {
        let _guard = self.journal.lock().map_err(internal)?;
        let path = self.record_path(&context.member, &context.request_id).map_err(internal)?;
        let mut record = read_record(&path).map_err(internal)?.ok_or_else(||internal("缺少已受理请求。"))?;
        let response = if serde_json::to_vec(&response).map_err(internal)?.len() > MAX_RESPONSE_BYTES - 4096 {
            Err(RpcError::unknown(ErrorCode::PayloadTooLarge, "输入回执超过控制面大小限制。"))
        } else { response };
        let mut saved = response.clone();
        if let Ok(result) = &mut saved {
            if let Some(observation) = result.get_mut("observation").and_then(Value::as_object_mut) {
                if let Some(image) = observation.get_mut("image").and_then(Value::as_object_mut) {
                    if image.remove("data").is_some() {
                        image.insert("available".into(), false.into());
                        image.insert("reason".into(), "not_retained".into());
                        observation.insert("partial".into(), true.into());
                        observation.insert("image_error".into(), "screenshot_not_retained".into());
                    }
                }
            }
        }
        // The live reply still includes its requested screenshot. The durable
        // execution receipt keeps metadata without growing by an image on each
        // click; callers obtain current pixels with a fresh inspect request.
        record.response = Some(saved);
        persist(&path, &record).map_err(internal)?;
        response
    }
    fn receipt(&self, caller: &MemberRef, request_id: &str) -> std::result::Result<Value, RpcError> {
        let _guard = self.journal.lock().map_err(internal)?;
        let path = self.record_path(caller, request_id).map_err(internal)?;
        Ok(match read_record(&path).map_err(internal)? {
            None => json!({"original_request_id":request_id,"state":"not_found"}),
            Some(record) => match record.response {
                Some(Ok(result)) => json!({"original_request_id":request_id,"state":"completed","result":result}),
                Some(Err(error)) => json!({"original_request_id":request_id,"state":"completed","error":error}),
                None => json!({"original_request_id":request_id,"state":"unknown"}),
            },
        })
    }
    fn available(status: &Value) -> bool {
        ["supported","granted","enabled","available"].iter().all(|key| status[*key] == true) && status["locked"] == false
    }
    pub async fn control(self: &Arc<Self>, context: AndroidControlContext, operation: AndroidOperation)
        -> std::result::Result<Value, RpcError> {
        operation.validate()?;
        if !id(&context.request_id) { return Err(invalid("request_id 无效。")); }
        if let AndroidOperation::Receipt { original_request_id } = &operation {
            return self.receipt(&context.member, original_request_id);
        }
        if operation.is_mutation() {
            if let Some(response) = self.claim(&context, &operation)? { return response; }
            // Dropping an RPC waiter does not drop the actual input, its permit,
            // or its receipt writer. It never creates an automatic retry.
            let this = self.clone();
            return tokio::spawn(async move {
                let response = this.mutate(context.clone(), operation).await;
                this.complete(&context, response)
            }).await.map_err(internal)?;
        }
        match operation {
            AndroidOperation::Status => {
                let platform = self.provider.control(context.clone(), json!({"method":"status"})).await?;
                let mut state = self.state.lock().map_err(internal)?;
                if !Self::available(&platform) && state.session.is_some() { self.end_locked(&mut state); }
                let own = state.session.as_ref().filter(|s|s.caller==context.member);
                Ok(json!({"active":state.session.is_some(),"owned":own.is_some(),
                    "session_id":own.map(|s|s.id.as_str()),"busy":self.input.available_permits()==0,
                    "opened_at_ms":own.map(|s|s.opened_at_ms),"platform":platform}))
            }
            AndroidOperation::Inspect { .. } => {
                let mut request = serde_json::to_value(operation).map_err(internal)?;
                request["method"] = json!("inspect");
                self.provider.control(context, request).await
            }
            _ => Err(invalid("未知控制操作。")),
        }
    }
    async fn mutate(&self, mut context: AndroidControlContext, operation: AndroidOperation)
        -> std::result::Result<Value, RpcError> {
        if context.deadline_unix_ms <= unix_ms() {
            return Err(RpcError::before(ErrorCode::DeadlineExceeded,"输入请求已过期，未交给系统。"));
        }
        match operation {
            AndroidOperation::Open => {
                let generation = self.state.lock().map_err(internal)?.generation;
                let platform = self.provider.control(context.clone(), json!({"method":"status"})).await?;
                if !Self::available(&platform) {
                    return Err(RpcError::before(ErrorCode::CapabilityUnavailable, "Android 控制未开放、授权不可用或设备已锁定。"));
                }
                let mut state = self.state.lock().map_err(internal)?;
                Self::check_caller(&state, &context.member)?;
                if context.deadline_unix_ms <= unix_ms() {
                    return Err(RpcError::before(ErrorCode::DeadlineExceeded,"打开控制会话已超时，未创建会话。"));
                }
                if state.generation != generation {
                    return Err(RpcError::before(ErrorCode::Cancelled, "控制条件已变化，请重新查询状态。"));
                }
                if state.session.is_some() || self.input.available_permits() == 0 {
                    return Err(RpcError::before(ErrorCode::Conflict, "已有控制会话或输入尚未结束。"));
                }
                let mut bytes = [0u8;16];
                getrandom::getrandom(&mut bytes).map_err(internal)?;
                let session = Session {id:identity::hex(&bytes),caller:context.member,opened_at_ms:unix_ms()};
                let result = json!({"state":"opened","session_id":session.id,"opened_at_ms":session.opened_at_ms});
                state.session = Some(session);
                Ok(result)
            }
            AndroidOperation::Close { session_id } => {
                let mut state = self.state.lock().map_err(internal)?;
                Self::check_session(&state, &context.member, &session_id)?;
                self.end_locked(&mut state);
                Ok(json!({"state":"closed","session_id":session_id}))
            }
            AndroidOperation::Execute { ref session_id, .. } => {
                let session_id = session_id.clone();
                let (generation, _permit) = {
                    let state = self.state.lock().map_err(internal)?;
                    Self::check_session(&state, &context.member, &session_id)?;
                    let permit = self.input.clone().try_acquire_owned().map_err(|_|RpcError::before(
                        ErrorCode::Conflict,"已有输入正在执行；未加入新的输入队列。"))?;
                    (state.generation, permit)
                };
                context.control_generation = Some(generation);
                let mut request = serde_json::to_value(operation).map_err(internal)?;
                request["method"] = json!("execute");
                let result = self.provider.control(context.clone(), request).await.and_then(|value| {
                    if !value.is_object() || !matches!(value["state"].as_str(),
                        Some("not_started"|"submitted"|"system_completed"|"cancelled"|"failed"|"unknown")) {
                        return Err(internal("输入结果没有有效系统状态。"));
                    }
                    Ok(value)
                });
                let uncertain = result.as_ref().map(|value|value["state"]=="unknown")
                    .unwrap_or_else(|error|error.execution==crate::rpc::ExecutionState::Unknown);
                if uncertain {
                    let mut state = self.state.lock().map_err(internal)?;
                    if state.generation == generation { self.end_locked(&mut state); }
                }
                let mut result = result?;
                let fields = result.as_object_mut().expect("validated input result");
                fields.insert("request_id".into(),json!(context.request_id));
                fields.insert("session_id".into(),json!(session_id));
                Ok(result)
            }
            _ => Err(invalid("此操作没有输入副作用。")),
        }
    }
    fn check_caller(state: &ControlState, caller: &MemberRef) -> std::result::Result<(),RpcError> {
        if state.revoked.contains(caller) || state.members.as_ref().is_some_and(|(active,local)| !local || !active.contains(caller)) {
            return Err(RpcError::before(ErrorCode::MemberRevoked,"调用成员或本机入域身份已失效。"));
        }
        Ok(())
    }
    fn check_session(state: &ControlState, caller: &MemberRef, session_id: &str)
        -> std::result::Result<(),RpcError> {
        Self::check_caller(state, caller)?;
        let session = state.session.as_ref().ok_or_else(||RpcError::before(ErrorCode::Conflict,"控制会话已结束，请重新打开。"))?;
        if &session.caller != caller || session.id != session_id {
            return Err(RpcError::before(ErrorCode::PermissionDenied,"控制会话不属于当前调用成员及入域代次。"));
        }
        Ok(())
    }
}

pub fn capability_entries() -> Vec<Value> {
    [("android.control.open",false),("android.control.status",true),("android.control.close",false),
        ("android.screen.inspect",true),("android.input.execute",false),("android.input.receipt",true)]
        .into_iter().map(|(id,read_only)|json!({"id":id,"read_only":read_only,
            "description":"Android 受控观察、输入及原请求回执"})).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use tokio::{sync::Notify, time::{timeout, Duration}};

    #[derive(Default)]
    struct Platform {
        calls: AtomicUsize, stops: AtomicUsize, generation: AtomicU64,
        pause_input: AtomicBool, pause_status: AtomicBool, screenshot: AtomicBool,
        entered: Notify, release: Notify,
    }
    struct Provider(Arc<Platform>);
    impl AndroidControlProvider for Provider {
        fn control(&self, context: AndroidControlContext, operation: Value) -> AndroidControlFuture {
            let state = self.0.clone();
            Box::pin(async move {
                match operation["method"].as_str().unwrap() {
                    "status" => {
                        if state.pause_status.load(Ordering::SeqCst) {
                            state.entered.notify_one();
                            state.release.notified().await;
                        }
                        Ok(json!({"supported":true,"granted":true,"enabled":true,"available":true,"locked":false,"reason":null}))
                    }
                    "execute" => {
                        state.calls.fetch_add(1, Ordering::SeqCst);
                        state.entered.notify_one();
                        if state.pause_input.load(Ordering::SeqCst) { state.release.notified().await; }
                        let mut result = json!({"state":if context.control_generation == Some(state.generation.load(Ordering::SeqCst)) {
                            "system_completed"
                        } else { "cancelled" }});
                        if state.screenshot.load(Ordering::SeqCst) {
                            result["observation"] = json!({"observation_id":"fixture-picture","partial":false,
                                "nodes":[{"node_ref":"fixture-node"}],
                                "image":{"data":"synthetic-image-data".repeat(16*1024),"width":100,"height":80,
                                    "media_type":"image/png","image_to_screen":[1,0,0,1,0,0]}});
                        }
                        Ok(result)
                    }
                    "inspect" => Ok(json!({"observation_id":"fixture-observation","nodes":[]})),
                    _ => panic!("unexpected platform operation"),
                }
            })
        }
        fn stop(&self) {
            self.0.generation.fetch_add(1, Ordering::SeqCst);
            self.0.stops.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn caller(n: u8) -> MemberRef {
        MemberRef { endpoint:format!("{n:02x}").repeat(32),member:format!("{n:02x}").repeat(32),
            incarnation:format!("{n:02x}").repeat(16) }
    }
    fn context(n: u8, request: &str) -> AndroidControlContext {
        AndroidControlContext {member:caller(n),owner_account:"fixture-account".into(),
            request_id:request.into(),deadline_unix_ms:unix_ms()+30_000,control_generation:None}
    }
    fn dispatcher(path: &Path, platform: &Arc<Platform>) -> Arc<AndroidControlDispatcher> {
        Arc::new(AndroidControlDispatcher::new(path,Arc::new(Provider(platform.clone()))).unwrap())
    }
    fn execute(session: &str) -> AndroidOperation {
        AndroidOperation::Execute {session_id:session.into(),observation_id:Some("fixture-observation".into()),
            precondition:None,actions:vec![InputAction::Tap {x:10.5,y:20.25}],observe_after:None}
    }
    async fn open(control: &Arc<AndroidControlDispatcher>) -> String {
        control.control(context(1,"open"),AndroidOperation::Open).await.unwrap()["session_id"].as_str().unwrap().into()
    }
    async fn settled(control: &Arc<AndroidControlDispatcher>, request: &str) -> Value {
        timeout(Duration::from_secs(2), async {
            loop {
                let value = control.receipt(&caller(1),request).unwrap();
                if value["state"]=="completed" { return value; }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }).await.unwrap()
    }

    #[test]
    fn android_control_contract_rejects_forged_fields_and_unbound_elements() {
        assert!(serde_json::from_value::<AndroidOperation>(json!({
            "method":"android.input.execute","session_id":"s","observation_id":"o",
            "actions":[{"kind":"tap","x":1,"y":2}],"control_generation":1})).is_err());
        let parsed: AndroidOperation = serde_json::from_value(json!({"method":"android.screen.inspect"})).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap()["max_nodes"],300);
        parsed.validate().unwrap();
        let mut value=json!({"method":"android.input.execute","session_id":"s",
            "precondition":{"current_package":"org.synthetic.app","rotation":90},
            "actions":[{"kind":"click","node_ref":"observation:17"}]});
        assert!(serde_json::from_value::<AndroidOperation>(value.clone()).unwrap().validate().is_err());
        value["observation_id"]=json!("observation");
        serde_json::from_value::<AndroidOperation>(value.clone()).unwrap().validate().unwrap();
        value["actions"]=json!([{"kind":"swipe","from_x":0,"from_y":0,"to_x":1,"to_y":2,"duration_ms":2001}]);
        assert!(serde_json::from_value::<AndroidOperation>(value).unwrap().validate().is_err());
    }

    #[tokio::test]
    async fn android_control_binds_single_session_and_hides_other_member_token() {
        let temp=tempfile::tempdir().unwrap();let platform=Arc::new(Platform::default());
        let control=dispatcher(temp.path(),&platform);let session=open(&control).await;
        assert!(control.local_status().get("session_id").is_none());
        let status=control.control(context(2,"other-status"),AndroidOperation::Status).await.unwrap();
        assert_eq!(status["active"],true);assert_eq!(status["owned"],false);assert!(status["session_id"].is_null());
        let error=control.control(context(2,"other-execute"),execute(&session)).await.unwrap_err();
        assert_eq!(error.code,ErrorCode::PermissionDenied);
        assert_eq!(control.control(context(2,"other-open"),AndroidOperation::Open).await.unwrap_err().code,ErrorCode::Conflict);
        let result=control.control(context(1,"execute"),execute(&session)).await.unwrap();
        assert_eq!(result["state"],"system_completed");
        assert_eq!(control.control(context(1,"execute"),execute(&session)).await.unwrap(),result);
        let changed=AndroidOperation::Close {session_id:session.clone()};
        assert_eq!(control.control(context(1,"execute"),changed).await.unwrap_err().code,ErrorCode::RequestConflict);
        assert_eq!(platform.calls.load(Ordering::SeqCst),1);
        control.control(context(1,"close"),AndroidOperation::Close {session_id:session.clone()}).await.unwrap();
        assert_eq!(control.local_status()["active"],false);
        assert_eq!(platform.stops.load(Ordering::SeqCst),1);
        assert_eq!(control.control(context(1,"stale"),execute(&session)).await.unwrap_err().code,ErrorCode::Conflict);
    }

    #[tokio::test]
    async fn input_receipts_keep_results_without_persisting_each_screenshot() {
        let temp=tempfile::tempdir().unwrap();let platform=Arc::new(Platform::default());
        platform.screenshot.store(true,Ordering::SeqCst);
        let control=dispatcher(temp.path(),&platform);let session=open(&control).await;
        let result=control.control(context(1,"pictured-input"),execute(&session)).await.unwrap();
        assert!(result["observation"]["image"]["data"].as_str().unwrap().len()>100_000);
        assert_eq!(result["observation"]["partial"],false);
        let receipt=control.receipt(&caller(1),"pictured-input").unwrap();
        assert_eq!(receipt["result"]["state"],"system_completed");
        assert_eq!(receipt["result"]["session_id"],session);
        assert_eq!(receipt["result"]["observation"]["nodes"],result["observation"]["nodes"]);
        assert!(receipt["result"]["observation"]["image"].get("data").is_none());
        assert_eq!(receipt["result"]["observation"]["image"]["width"],100);
        assert_eq!(receipt["result"]["observation"]["image_error"],"screenshot_not_retained");
        assert!(fs::metadata(control.record_path(&caller(1),"pictured-input").unwrap()).unwrap().len()<4096);
        assert_eq!(control.control(context(1,"pictured-input"),execute(&session)).await.unwrap(),receipt["result"]);
        assert_eq!(platform.calls.load(Ordering::SeqCst),1);
        drop(control);
        let restored=dispatcher(temp.path(),&Arc::new(Platform::default()));
        assert_eq!(restored.receipt(&caller(1),"pictured-input").unwrap(),receipt);
    }

    #[tokio::test]
    async fn android_control_waiter_cancellation_retains_input_and_durable_receipt() {
        let temp=tempfile::tempdir().unwrap();let platform=Arc::new(Platform::default());
        platform.pause_input.store(true,Ordering::SeqCst);
        let control=dispatcher(temp.path(),&platform);let session=open(&control).await;
        let (running, action)=(control.clone(),execute(&session));
        let waiter=tokio::spawn(async move {running.control(context(1,"input-once"),action).await});
        timeout(Duration::from_secs(1),platform.entered.notified()).await.unwrap();
        waiter.abort();let _=waiter.await;
        assert_eq!(control.local_status()["busy"],true);
        assert_eq!(control.control(context(1,"input-once"),execute(&session)).await.unwrap_err().code,ErrorCode::ResultUnknown);
        assert_eq!(control.control(context(1,"second-input"),execute(&session)).await.unwrap_err().code,ErrorCode::Conflict);
        platform.release.notify_one();
        let receipt=settled(&control,"input-once").await;
        assert_eq!(receipt["result"]["state"],"system_completed");
        assert_eq!(platform.calls.load(Ordering::SeqCst),1);
        drop(control);
        let next_platform=Arc::new(Platform::default());
        let restored=dispatcher(temp.path(),&next_platform);
        assert_eq!(restored.local_status()["active"],false);
        assert_eq!(restored.control(context(1,"input-once"),execute(&session)).await.unwrap(),receipt["result"]);
        assert_eq!(next_platform.calls.load(Ordering::SeqCst),0);
        assert_eq!(restored.receipt(&caller(2),"input-once").unwrap()["state"],"not_found");
        assert_eq!(restored.control(context(1,"new-input"),execute(&session)).await.unwrap_err().code,ErrorCode::Conflict);
    }

    #[tokio::test]
    async fn android_control_stop_invalidates_queued_generation_and_pending_claim_survives_restart() {
        let temp=tempfile::tempdir().unwrap();let platform=Arc::new(Platform::default());
        platform.pause_input.store(true,Ordering::SeqCst);
        let control=dispatcher(temp.path(),&platform);let session=open(&control).await;
        let running=control.clone();let action=execute(&session);
        let waiter=tokio::spawn(async move {running.control(context(1,"stopped-input"),action).await});
        timeout(Duration::from_secs(1),platform.entered.notified()).await.unwrap();
        control.changed();
        assert_eq!(control.local_status()["active"],false);assert_eq!(control.local_status()["busy"],true);
        assert_eq!(control.control(context(2,"early-open"),AndroidOperation::Open).await.unwrap_err().code,ErrorCode::Conflict);
        platform.release.notify_one();
        assert_eq!(waiter.await.unwrap().unwrap()["state"],"cancelled");
        let pending=execute(&session);
        assert!(control.claim(&context(1,"crash-pending"),&pending).unwrap().is_none());
        drop(control);
        let restored=dispatcher(temp.path(),&Arc::new(Platform::default()));
        assert_eq!(restored.control(context(1,"crash-pending"),pending).await.unwrap_err().code,ErrorCode::ResultUnknown);
        assert_eq!(restored.receipt(&caller(1),"crash-pending").unwrap()["state"],"unknown");
    }

    #[tokio::test]
    async fn late_status_after_open_deadline_leaves_a_receipt_and_no_session() {
        let temp=tempfile::tempdir().unwrap();
        let platform=Arc::new(Platform::default());
        platform.pause_status.store(true,Ordering::SeqCst);
        let control=dispatcher(temp.path(),&platform);
        let running=control.clone();
        let mut request=context(1,"late-open");
        let deadline=unix_ms()+500;
        request.deadline_unix_ms=deadline;
        let waiter=tokio::spawn(async move {running.control(request,AndroidOperation::Open).await});
        timeout(Duration::from_secs(2),platform.entered.notified()).await.unwrap();
        waiter.abort();
        let _=waiter.await;
        tokio::time::sleep(Duration::from_millis(deadline.saturating_sub(unix_ms())+1)).await;
        platform.pause_status.store(false,Ordering::SeqCst);
        platform.release.notify_one();
        let receipt=settled(&control,"late-open").await;
        assert_eq!(receipt["error"]["code"],json!(ErrorCode::DeadlineExceeded));
        assert_eq!(control.local_status()["active"],false);
        assert!(!open(&control).await.is_empty());
    }

    #[tokio::test]
    async fn android_control_revocation_while_open_waits_cannot_create_session() {
        let temp=tempfile::tempdir().unwrap();let platform=Arc::new(Platform::default());
        platform.pause_status.store(true,Ordering::SeqCst);
        let control=dispatcher(temp.path(),&platform);let running=control.clone();
        let waiter=tokio::spawn(async move {running.control(context(1,"opening"),AndroidOperation::Open).await});
        timeout(Duration::from_secs(1),platform.entered.notified()).await.unwrap();
        control.revoke_member(&caller(1));
        platform.release.notify_one();
        assert_eq!(waiter.await.unwrap().unwrap_err().code,ErrorCode::MemberRevoked);
        assert_eq!(control.local_status()["active"],false);
    }
}
