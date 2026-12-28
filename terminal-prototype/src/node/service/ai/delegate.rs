//! One model request per signed, bounded, account-bound grant. Never execute a tool here.
use super::super::super::mesh;
use super::*;
use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use weviar_agent::Inference;

const CAP: &str = "weviar.ai.inference.v1";
const LIMIT: usize = 2 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(105);
const RESERVATION: Duration = Duration::from_secs(20);
const REPLAY: Duration = Duration::from_secs(15);
type Output = Arc<Mutex<(String, Option<Value>)>>;
struct Job {
    created: Instant,
    caller: String,
    stamp: Value,
    revision: String,
    output: Output,
    cancel: Arc<AtomicBool>,
    started: bool,
    replied: Option<Instant>,
}
impl Job {
    fn retain(&self) -> bool {
        let valid = match self.replied {
            Some(sent) => sent.elapsed() < REPLAY,
            None if self.started => self.created.elapsed() < TTL,
            None => self.created.elapsed() < RESERVATION,
        };
        if !valid {
            self.cancel.store(true, Ordering::Release);
        }
        valid
    }

    fn poll(&mut self, offset: usize, response: &mut Value) -> Result<()> {
        let state = self.output.lock().unwrap();
        response["chunk"] = json!(state.0.get(offset..).context("错误的推理偏移")?);
        match &state.1 {
            Some(Value::Null) => response["error"] = json!(true),
            Some(result) => response["result"] = result.clone(),
            None => return Ok(()),
        }
        // Replaying a lost final packet must not extend its retention indefinitely.
        self.replied.get_or_insert_with(Instant::now);
        Ok(())
    }
}
pub(super) const MAX_WAKE_CHECKS: usize = 16;
pub(super) struct CheckGuard {
    set: Arc<Mutex<HashSet<String>>>,
    key: String,
}
impl Drop for CheckGuard {
    fn drop(&mut self) {
        let mut set = self.set.lock().unwrap_or_else(|error| error.into_inner());
        set.remove(&self.key);
    }
}
#[derive(Default)]
pub(in crate::node::service) struct Worker {
    jobs: Mutex<BTreeMap<String, Job>>,
    last: Mutex<Option<Instant>>,
    pub(super) scanning: AtomicBool,
    pub(super) sync: Mutex<()>,
    pub(super) syncing: AtomicBool,
    pub(super) last_sync: Mutex<Option<Instant>>,
    checking: Arc<Mutex<HashSet<String>>>,
    sending: Arc<Mutex<HashSet<String>>>,
}
impl Worker {
    pub(super) fn claim_check(&self, ticket: &str) -> Option<CheckGuard> {
        let mut set = self.checking.lock().unwrap_or_else(|error| error.into_inner());
        if set.contains(ticket) || set.len() >= MAX_WAKE_CHECKS {
            return None;
        }
        set.insert(ticket.to_owned());
        Some(CheckGuard {
            set: self.checking.clone(),
            key: ticket.to_owned(),
        })
    }
    pub(super) fn claim_send(&self, phone: &str) -> Option<CheckGuard> {
        let mut set = self.sending.lock().unwrap_or_else(|error| error.into_inner());
        if !set.insert(phone.to_owned()) {
            return None;
        }
        Some(CheckGuard {
            set: self.sending.clone(),
            key: phone.to_owned(),
        })
    }
    #[cfg(test)]
    pub(super) fn checking_len(&self) -> usize {
        self.checking
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len()
    }
    pub(super) fn due(&self) -> bool {
        let mut last = self.last.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(4)) {
            return false;
        }
        *last = Some(Instant::now());
        self.jobs.lock().unwrap().retain(|_, job| job.retain());
        !self.scanning.swap(true, Ordering::AcqRel)
    }
}
pub(super) fn identity(p: &mesh::Profile) -> String {
    format!("{}{}", p.member, p.incarnation)
}
pub(super) fn endpoint(p: &mesh::Profile) -> Value {
    json!({"identity":mesh::MemberRef::from(p),"account":p.ssh_access.as_ref().map(|ssh|&ssh.user)})
}
pub(super) fn participants(node: &Node) -> Result<(mesh::Profile, Vec<mesh::Profile>)> {
    let local = mesh::current_profile(&node.state)?.context("本机未入域")?;
    let members = mesh::active(&node.state)?;
    ensure!(
        members.contains(&local)
            && local
                .ssh_access
                .as_ref()
                .is_some_and(|ssh| ssh.user == node.owner),
        "本机成员或运行账户已变化"
    );
    Ok((local, members))
}
pub(super) fn choices(node: &Node) -> Value {
    let Ok((local, members)) = participants(node) else {
        return json!([]);
    };
    let rows = operations::snapshot(node).unwrap_or_default();
    json!(members.iter().filter(|p|p.endpoint!=local.endpoint && p.ssh_access.is_some()).map(|p|{
        let supported=rows.iter().find(|r|r["id"]==p.endpoint && r["reachable"]==true)
            .map(|r|r["capabilities"].as_array().is_some_and(|caps|caps.iter().any(|c|c==sharing::CAP)));
        json!({"key":identity(p),"name":p.name,"device":p.endpoint,"account":p.ssh_access.as_ref().map(|s|&s.user),"sharing":supported})
    }).collect::<Vec<_>>())
}
pub(super) fn candidates(node: &Node, allowed: &[String]) -> Vec<String> {
    if allowed.is_empty() {
        return vec![];
    }
    let mut ranked = Vec::new();
    for row in operations::snapshot(node).unwrap_or_default() {
        if row["local"] == true
            || row["reachable"] != true
            || !row["connection"].is_string()
            || !row["capabilities"]
                .as_array()
                .is_some_and(|a| a.iter().any(|v| v == CAP))
        {
            continue;
        }
        let key = format!(
            "{}{}",
            row["member"].as_str().unwrap_or(""),
            row["incarnation"].as_str().unwrap_or("")
        );
        if !allowed.contains(&key) {
            continue;
        }
        let delay = row["elapsed_ms"].as_u64().unwrap_or(500);
        let cpu = row["resources"]["cpu"]["percent"].as_f64().unwrap_or(50.0);
        ranked.push((delay.saturating_add(cpu as u64), key));
    }
    ranked.sort();
    ranked.into_iter().map(|(_, id)| id).collect()
}

fn signed_bytes(value: &Value) -> Vec<u8> {
    let mut bytes = b"weviar.ai.inference.v1\0".to_vec();
    bytes.extend(value.to_string().as_bytes());
    bytes
}
fn ensure_wire(value: &Value) -> Result<()> {
    ensure!(
        signed_bytes(value).len() <= LIMIT,
        "overflow: 推理请求超出节点通道上限"
    );
    Ok(())
}
pub(super) fn packet(state: &Path, value: Value) -> Result<Value> {
    let bytes = signed_bytes(&value);
    ensure!(bytes.len() <= LIMIT, "推理请求超出节点通道上限");
    Ok(json!({"signature":mesh::sign(state,&bytes)?,"payload":value}))
}
pub(super) fn verify(peer: &mesh::Profile, wire: &Value) -> Result<Value> {
    let bytes = signed_bytes(&wire["payload"]);
    ensure!(bytes.len() <= LIMIT, "推理响应过大");
    mesh::verify(
        &peer.member,
        &bytes,
        wire["signature"].as_str().context("缺少成员签名")?,
    )?;
    Ok(wire["payload"].clone())
}

pub(super) fn submit(
    host: &PanelHost,
    key: &str,
    r: &Inference,
    emit: &mut dyn FnMut(&str),
) -> Result<Value> {
    let node = &host.node;
    let (local, members) = participants(node)?;
    let peer = members
        .iter()
        .find(|p| identity(p) == key && host.workers.iter().any(|id| id == key))
        .context("未授权的推理节点")?;
    if r.config["shared"].is_object() {
        let settings = settings::Settings::load(&node.state.join("ai/settings.json"))?;
        ensure!(
            settings
                .profiles
                .iter()
                .filter_map(|p| p.share.as_ref())
                .any(|s| s.binding() == r.config["shared"] && s.permits(peer) && s.permits(&local)),
            "共享推理设备的授权或账户已变化"
        );
    }
    let (generation, entry) = node.peers.pairing(&peer.endpoint)?;
    ensure!(
        entry["mesh_member"] == peer.member
            && entry["mesh_incarnation"] == peer.incarnation
            && entry["ssh_user"] == endpoint(peer)["account"],
        "推理端身份或账户变化"
    );
    let pairing = json!(generation);
    let payload = |op: &str, token: &str, data: Value| {
        json!({"op":op,"token":token,"from":endpoint(&local),"to":endpoint(peer),
            "stamp":r.stamp,"shared":r.config["shared"],"url":r.config["url"],"model":r.config["model"],"data":data})
    };
    let exchange = |op: &str, token: &str, data: Value| -> Result<Value> {
        host.validate()?;
        ensure!(
            mesh::enrollments_active(&node.state, &local, peer)?,
            "成员身份已失效"
        );
        let wire = payload(op, token, data);
        ensure_wire(&wire)?;
        let reply = manage::invoke(
            node.as_ref(),
            &peer.endpoint,
            "ai-inference",
            &packet(&node.state, wire)?,
            &pairing,
        )?;
        let response = verify(peer, &reply)?;
        ensure!(
            response["op"] == op
                && response["stamp"] == *r.stamp
                && response["from"] == endpoint(peer)
                && response["to"] == endpoint(&local)
                && (op == "offer" || response["token"] == token)
                && node.peers.pairing(&peer.endpoint)?.0 == generation
                && mesh::enrollments_active(&node.state, &local, peer)?,
            "推理响应身份或代次不一致"
        );
        Ok(response)
    };
    ensure!(!r.cancel.load(Ordering::Acquire), "请求已停止");
    let data = json!({"messages":r.messages,"tools":r.tools,"max_tokens":r.config["max_tokens"],"effort":r.config["effort"]});
    let begin = payload("begin", &"0".repeat(32), data);
    ensure_wire(&begin)?;
    let offered = exchange("offer", "", json!({}))?;
    let token = offered["token"].as_str().context("推理接单失败")?;
    if r.cancel.load(Ordering::Acquire) {
        let _ = exchange("cancel", token, json!({}));
        bail!("请求已停止")
    }
    if let Err(error) = exchange("begin", token, begin["data"].clone()) {
        let _ = exchange("cancel", token, json!({}));
        return Err(error);
    }
    let started = Instant::now();
    let mut offset = 0;
    let mut miss = false;
    while started.elapsed() < TTL {
        if r.cancel.load(Ordering::Acquire) {
            let _ = exchange("cancel", token, json!({}));
            bail!("请求已停止")
        }
        thread::sleep(Duration::from_millis(400));
        let response = match exchange("poll", token, json!({"offset":offset})) {
            Ok(v) => {
                miss = false;
                v
            }
            Err(_) if !miss => {
                miss = true;
                continue;
            }
            Err(e) => return Err(e),
        };
        if let Some(part) = response["chunk"].as_str() {
            emit(part);
            offset += part.len()
        }
        if response["error"] == true {
            bail!("推理端未完成模型请求")
        }
        if response["result"].is_object() {
            return Ok(response["result"].clone());
        }
    }
    bail!("推理委托已到期")
}

pub(super) fn receive(node: &Node, wire: &Value) -> Result<Value> {
    ensure!(
        !node.stopping.load(Ordering::Acquire) && !node.exit.load(Ordering::Acquire),
        "节点正在停止"
    );
    let (local, members) = participants(node)?;
    let caller = members
        .iter()
        .find(|p| {
            p.ssh_access.is_some()
                && p.endpoint != local.endpoint
                && endpoint(p) == wire["payload"]["from"]
        })
        .context("非现役发起端")?;
    let payload = verify(caller, wire)?;
    let op = payload["op"].as_str().context("缺少推理步骤")?;
    ensure!(payload["to"] == endpoint(&local), "无效的目标设备");
    if op == "profiles" {
        return sharing::receive(node, &local, caller, &payload);
    }
    let stamp = &payload["stamp"];
    ensure!(
        payload["to"] == endpoint(&local)
            && stamp["epoch"].is_u64()
            && stamp["turn"].is_u64()
            && stamp["session"].is_string(),
        "失效的委托目标或代次"
    );
    let settings = settings::Settings::load(&node.state.join("ai/settings.json"))?;
    let delegated = settings
        .selected()
        .filter(|p| p.share.is_none() && p.callers.contains(&identity(caller)));
    let profile = if let Some(p) = delegated.filter(|p| {
        payload["shared"].is_null()
            || sharing::direct_offer(p, &local, caller)
                .is_some_and(|s| s.binding() == payload["shared"])
    }) {
        p
    } else if payload["shared"].is_object() {
        let p = settings
            .profiles
            .iter()
            .find(|p| {
                p.share
                    .as_ref()
                    .is_some_and(|s| s.binding() == payload["shared"])
            })
            .context("共享版本不一致，请刷新")?;
        let s = p.share.as_ref().unwrap();
        s.check(node)?;
        ensure!(s.role != "use" && s.permits(caller), "此设备不能使用该模型");
        p
    } else {
        bail!("本机没有授权的模型服务")
    };
    ensure!(
        payload["url"] == profile.url && payload["model"] == profile.model,
        "未授权该成员使用当前模型服务"
    );
    let revision = profile
        .share
        .as_ref()
        .map(|s| s.binding().to_string())
        .unwrap_or_else(|| settings.runtime_revision().to_owned());
    let mut jobs = node.ai_worker.jobs.lock().unwrap();
    let token = if op == "offer" {
        jobs.retain(|_, job| job.retain());
        ensure!(
            jobs.len() < 32 && jobs.values().filter(|job| job.replied.is_none()).count() < 16,
            "推理端繁忙"
        );
        let token = settings::nonce()?;
        jobs.insert(
            token.clone(),
            Job {
                created: Instant::now(),
                caller: identity(caller),
                stamp: stamp.clone(),
                revision: revision.clone(),
                output: Default::default(),
                cancel: Default::default(),
                started: false,
                replied: None,
            },
        );
        token
    } else {
        payload["token"]
            .as_str()
            .context("缺少委托编号")?
            .to_owned()
    };
    let job = jobs.get_mut(&token).context("委托已失效")?;
    ensure!(
        job.caller == identity(caller)
            && job.revision == revision
            && job.stamp == *stamp
            && job.retain(),
        "委托身份或期限无效"
    );
    let mut response =
        json!({"from":endpoint(&local),"to":endpoint(caller),"token":token,"stamp":stamp,"op":op});
    let data = &payload["data"];
    match op {
        "offer" => {}
        "begin" => {
            ensure!(!job.started, "委托已使用或已过期");
            // Take only a verified, unused reservation. Any validation failure releases it.
            let mut job = jobs.remove(&token).context("委托已失效")?;
            let mut config = profile.config(true)?;
            let max = data["max_tokens"].as_u64().context("缺少输出预算")?;
            ensure!(
                max > 0
                    && max <= config["max_tokens"].as_u64().unwrap_or(0)
                    && data["effort"] == config["effort"],
                "接单端的模型预算或推理强度不匹配"
            );
            config["max_tokens"] = json!(max);
            let messages = data["messages"].as_array().context("模型输入缺失")?.clone();
            let tools = data["tools"].as_array().context("工具定义缺失")?.clone();
            // Inline images already count against the signed transport limit.
            // Estimate vision input the same way as the origin; base64 is not text.
            let mut size = data.to_string().len();
            for block in messages
                .iter()
                .filter(|m| m["role"] == "user")
                .filter_map(|m| m["content"].as_array())
                .flatten()
                .filter(|b| b["type"] == "image_url")
            {
                let url = block["image_url"]["url"].as_str().context("图片数据无效")?;
                capabilities::validate_delegated_image(url)?;
                size = size.saturating_sub(url.len()).saturating_add(1024);
            }
            ensure!(
                size + max as usize <= config["window"].as_u64().unwrap_or_default() as usize,
                "接单端上下文窗口不足"
            );
            job.started = true;
            job.created = Instant::now();
            let output = job.output.clone();
            let cancel = job.cancel.clone();
            jobs.insert(token.clone(), job);
            thread::spawn(move || {
                // No delegation or tool host is installed on this execution path.
                let result =
                    weviar_agent::generate(&config, &messages, &tools, &cancel, &mut |part| {
                        let mut state = output.lock().unwrap();
                        if state.0.len() + part.len() < LIMIT / 2 {
                            state.0.push_str(part)
                        } else {
                            cancel.store(true, Ordering::Release)
                        }
                    })
                    .ok()
                    .filter(|v| v.to_string().len() < LIMIT / 2)
                    .unwrap_or(Value::Null);
                output.lock().unwrap().1 = Some(result);
            });
        }
        "poll" => {
            let offset = data["offset"].as_u64().context("缺少推理偏移")? as usize;
            job.poll(offset, &mut response)?;
        }
        "cancel" => {
            job.cancel.store(true, Ordering::Release);
        }
        _ => bail!("未知推理委托步骤"),
    }
    if op == "cancel" {
        jobs.remove(&token);
    }
    drop(jobs);
    packet(&node.state, response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_inference_packet_reports_overflow() {
        let big = json!({"op":"begin","token":"t","data":{"messages":[{"role":"user","content":"x".repeat(LIMIT)}]}});
        let error = ensure_wire(&big).unwrap_err().to_string();
        assert!(error.starts_with("overflow:"), "{error}");
        assert!(ensure_wire(&json!({"op":"offer","data":{}})).is_ok());
    }
}

#[test]
fn reservation_lifetime_and_lost_final_poll() -> Result<()> {
    let mut job = Job {
        created: Instant::now() - RESERVATION,
        caller: String::new(),
        stamp: Value::Null,
        revision: String::new(),
        output: Default::default(),
        cancel: Default::default(),
        started: false,
        replied: None,
    };
    assert!(!job.retain());
    job.cancel = Default::default();
    job.started = true;
    assert!(job.retain());
    *job.output.lock().unwrap() = ("ok".into(), Some(json!({"usage":1})));
    let (mut lost, mut retry) = (json!({}), json!({}));
    job.poll(1, &mut lost)?;
    let sent = job.replied;
    job.poll(1, &mut retry)?;
    assert_eq!(lost, retry);
    assert_eq!(sent, job.replied);
    assert_eq!(retry["result"]["usage"], 1);
    assert!(job.started);
    job.replied = Some(Instant::now() - REPLAY);
    assert!(!job.retain());
    Ok(())
}
