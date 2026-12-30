//! The receiving node validates its own identity before dispatch. Requests
//! forwarded through the controller are bound to the current pairing.
use weviar_core::identity::hex_id as valid_id;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, UdpSocket};
use std::path::Path;
use std::process::Command;

mod jobs;
mod samples;
mod external_tools;
pub(crate) use external_tools::CAPABILITY as EXTERNAL_TOOLS_CAPABILITY;
pub(crate) use jobs::output as command_output;
pub use jobs::{job_status, run_job, start_job};
pub use samples::Snapshots;

pub trait Host {
    fn ai_inference(&self,_params:&Value)->Result<Value>{bail!("本机不支持中控推理委托")}
    fn claude_diagnostic(&self) -> Value { Value::Null }
    fn state(&self) -> &Path;
    fn app(&self) -> &Path;
    fn local(&self) -> Result<Value>;
    fn manage_state(&self) -> Value;
    fn management_confirmed(&self, _id: &str, _generation: &str, _timing: Value) {}
    fn project_agent(&self, _action: &str, _params: &Value) -> Result<Value> { bail!("项目 Agent 不可用") }
    fn github_owner(&self, params: &Value) -> Result<Value>;
    fn operate(&self, request: &Value) -> Result<Value>;
    fn owned_storage(&self,request:&Value)->Result<Value>{self.operate(request)}
    fn update_distributions(&self)->Value{json!([])}
    fn terminal(&self, endpoint: &str, action: &str, id: &str) -> Result<Value>;
    fn snapshots(&self) -> &Snapshots;
    fn manage_peers(&self) -> Vec<Value>;
    fn manage_flags(&self) -> Result<(bool, bool)>;
    fn refresh_agents(&self);
    fn after_agent_job(&self) -> Box<dyn FnOnce() + Send> { Box::new(|| {}) }
    fn manage_resources(&self, force: bool) -> Result<Value>;
    fn manage_peer(&self, id: &str) -> Result<Option<(Value, Value)>>;
    fn manage_control(
        &self,
        id: &str,
        account: &str,
        pairing: &Value,
        payload: &Value,
    ) -> Result<(u16, Value, Value)>;
    fn manage_ssh(&self, id: &str, account: &str, pairing: &Value) -> Result<Vec<String>>;
    fn manage_pair(&self, action: &str, params: &Value) -> Result<Value>;
    fn manage_port(&self, port: u16) -> Result<Value>;
    fn manage_power(&self, action: &str) -> Result<Value>;
}

fn text<'a>(v: &'a Value, k: &str) -> Result<&'a str> {
    v[k].as_str()
        .ok_or_else(|| anyhow!("无效的节点管理参数 {k}"))
}
fn fields(v: &Value, keys: &[&str]) -> bool {
    v.as_object()
        .is_some_and(|m| m.len() == keys.len() && keys.iter().all(|k| m.contains_key(*k)))
}
// Both ends enforce the same exact field set. Publication is a separate
// decision from authorization: a read such as a refresh can change the panel.
enum Publication { Quiet, Refresh }

fn contract(action: &str, params: &Value) -> Result<(&'static [&'static str], Publication)> {
    use Publication::*;
    let rule: (&'static [&'static str], Publication) = match action {
        "update-provider-catalog" if params.get("version").is_some() => (&["version"], Quiet),
        "cloud-summary" | "update-check" | "restart" | "resources" | "agent-refresh"
        | "environment-refresh" | "power-info" | "network" | "config" | "terminal-list"
        | "terminal-new" | "legacy-mesh-status" => (&[], Refresh),
        "status" | "update-provider-catalog" | "transfer-list" | "task-management-list" | "agent-info" | "environment"
        | "codex-limits" => (&[], Quiet),
        "external-tools-list" => (&["query", "cursor", "limit"], Quiet),
        "external-tools-put" if params.get("reconfirm").is_some() => (&["revision", "tool", "reconfirm"], Refresh),
        "external-tools-put" => (&["revision", "tool"], Refresh),
        "external-tools-remove" => (&["revision", "id"], Refresh),
        "storage-mkdir" => (&["parent", "name"], Refresh),
        "cloud-catalog" => (&["refresh"], Quiet),
        "cloud-route" => (&["owner", "remote", "revision", "request"], match params["request"]["action"].as_str() {
            Some("storage-browse" | "storage-file-info" | "storage-file-read" | "storage-cloud-capacity") => Quiet,
            _ => Refresh,
        }),
        "wsl-read" => (&["owner", "request"], Quiet),
        "transfer-prepare" | "transfer-submit" => (&["submission"], Refresh),
        "transfer-receipt" => (&["request_id", "origin", "executor"], Refresh),
        "resource-reserve" if params.get("proof_only").is_some() =>
            (&["executor", "owner", "request_id", "scopes", "proof_only"], Refresh),
        "resource-reserve" => (&["executor", "owner", "request_id", "scopes"], Refresh),
        "resource-confirm" => (&["executor", "owner", "grant"], Refresh),
        "resource-release" => (&["executor", "owner", "grant", "cancel"], Refresh),
        "rename" => (&["name"], Refresh),
        "update-install" => (&["version"], Refresh),
        "update-provider-submit" => (&["recipient", "version", "request_id"], Refresh),
        "update-provider-status" => (&["request_id"], Quiet),
        "update-stage-prepare" | "update-stage-install" | "update-stage-discard" => (&["request"], Refresh),
        "update-stage-status" => (&["request"], Quiet),
        "cloud-capacity" => (&["remote", "refresh"], Quiet),
        "cloud-policy" => (&["remote", "policy"], Refresh),
        "logs" => (&["kind"], Quiet),
        // Task identity was added in D5 as an optional extension. Keep the
        // original exact parameter contract for callers with legacy task
        // references (including standalone nodes that have never joined).
        "transfer-log" | "transfer-cancel" | "transfer-get" if params.get("owner").is_some() =>
            (&["job", "owner"], if action == "transfer-cancel" { Refresh } else { Quiet }),
        "transfer-log" | "transfer-cancel" | "transfer-get" =>
            (&["job"], if action == "transfer-cancel" { Refresh } else { Quiet }),
        "transfer-results" if params.get("owner").is_some() => (&["job", "offset", "owner"], Quiet),
        "transfer-results" => (&["job", "offset"], Quiet),
        "task-management-get" | "task-management-log" => (&["category", "job"], Quiet),
        "project-agent-sessions" => (&["project_id", "agent"], Quiet),
        "project-codex-submit" => (&["project", "arguments"], Refresh),
        "project-claude-open" => (&["project", "session", "request_id"], Refresh),
        "project-agent-open" if params["agent"]=="codex" && params.get("write").is_some() =>
            (&["project_id", "agent", "main_directory", "session", "task", "request_id", "working_directory", "write"], Refresh),
        "project-agent-open" if params.get("working_directory").is_some() =>
            (&["project_id", "agent", "main_directory", "session", "task", "request_id", "working_directory"], Refresh),
        "project-agent-open" => (&["project_id", "agent", "main_directory", "session", "task", "request_id"], Refresh),
        "github-owner" => (&["operation", "arguments"], match params["operation"].as_str() {
            Some("receiver_status" | "list" | "get" | "events") => Quiet,
            _ => Refresh,
        }),
        "ai-inference" => (&["payload", "signature"], Refresh),
        "codex-history" | "codex-sessions" | "codex-models" => (&["arguments"], Quiet),
        "codex-submit" => (&["arguments"], Refresh),
        "codex-task-list" => (&["limit", "cursor"], Quiet),
        "codex-task-progress" => (&["id"], Quiet),
        "session-read" => (&["id","arguments","base","refresh"], Quiet),
        "codex-task-input" if params.get("question_id").is_some() =>
            (&["id","thread_id","turn_id","request_id","mode","question_id","answers"], Refresh),
        "codex-task-input" => (&["id","thread_id","turn_id","request_id","mode","message","inline_images"], Refresh),
        "codex-task-input-status" => (&["id","thread_id","request_id"], Quiet),
        "agent-workspace" if params["view"]=="files" && params.get("query").is_some() =>
            (&["workspace", "view", "query", "offset"], Quiet),
        "agent-workspace" => (&["workspace", "view"], Quiet),
        "codex-task-get" => (&["id"], Quiet),
        "codex-task-cancel" => (&["id"], Refresh),
        "codex-task-respond" => (&["id", "request_id", "answers"], Refresh),
        "agent-install" => (&["agent"], Refresh),
        "agent-cli" => (&["agent", "mode"], Refresh),
        "process-list" => (&["query"], Quiet),
        "process-refresh" => (&["query"], Refresh),
        "process-terminate" => (&["pid", "identity"], Refresh),
        "power-action" => (&["action"], Refresh),
        "power-wake" => (&["mac", "broadcast"], Refresh),
        "network-check" => (&["peer"], Refresh),
        "pair-save" => (&["peer", "ssh_user", "name", "connection"], Refresh),
        "pair-forget" => (&["peer", "connection"], Refresh),
        "directory-retirements" => (&["retired"], Refresh),
        "legacy-mesh-offer" => (&["domain", "endpoint", "key"], Refresh),
        "receiver-port" => (&["port"], Refresh),
        "terminal-close" => (&["session_id"], Refresh),
        _ => bail!("未知节点管理操作。"),
    };
    Ok(rule)
}

pub(super) fn refresh_panel(req: &Value) -> bool {
    let action = req["operation"].as_str().unwrap_or_default();
    matches!(contract(action, &req["params"]), Ok((_, Publication::Refresh)))
}

fn arguments(action: &str, params: &Value) -> Result<()> {
    let (keys, _) = contract(action, params)?;
    ensure!(fields(params, keys), "节点管理参数不匹配。");
    if matches!(action,"transfer-log"|"transfer-cancel"|"transfer-get"|"transfer-results"){
        if let Some(owner)=params.get("owner"){
            // A supplied binding is never silently discarded. The owner
            // runtime checks its actual identity and the stored job receipt.
            let _:crate::storage::reservation::MemberRef=serde_json::from_value(owner.clone())
                .context("复制任务所属成员参数无效。")?;
        }
    }
    Ok(())
}

pub fn account_name() -> Result<String> {
    whoami::fallible::username_os()?
        .into_string()
        .map_err(|_| anyhow!("无法读取节点运行账户。"))
}
fn tail(path: &Path) -> Result<Value> {
    const LIMIT: u64 = 32768;
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(json!({"text":"","truncated":false}))
        }
        Err(e) => return Err(e.into()),
    };
    let size = f.metadata()?.len();
    f.seek(SeekFrom::Start(size.saturating_sub(LIMIT)))?;
    let mut buf = Vec::new();
    f.take(LIMIT).read_to_end(&mut buf)?;
    Ok(json!({"text":String::from_utf8_lossy(&buf),"truncated":size>LIMIT}))
}
pub fn target_request(h: &impl Host, req: &Value) -> Result<Value> {
    ensure!(
        fields(req, &["recipient", "account", "operation", "params"]),
        "节点管理请求无效。"
    );
    let local = h.local()?;
    let id = text(&local, "endpoint")?;
    ensure!(
        !id.is_empty() && req["recipient"] == id,
        "目标节点身份不匹配。"
    );
    let supplied = text(req, "account")?;
    let owner = account_name()?;
    #[cfg(windows)]
    let matches =
        caseless::default_case_fold_str(supplied) == caseless::default_case_fold_str(&owner);
    #[cfg(not(windows))]
    let matches = supplied == owner;
    ensure!(matches, "SSH 账户与目标节点运行账户不匹配。");
    Ok(json!({"endpoint":id,"result":execute(h,text(req,"operation")?,&req["params"])?}))
}
fn response(endpoint: &str, v: Value) -> Result<Value> {
    ensure!(v.is_object(), "目标节点未返回有效管理响应。");
    if let Some(e) = v["error"].as_str() {
        bail!("{e}");
    }
    ensure!(
        v["endpoint"] == endpoint && v.get("result").is_some(),
        "管理响应的节点身份不匹配。"
    );
    ensure!(v["result"].is_object(), "目标节点管理结果格式无效。");
    Ok(v["result"].clone())
}
pub fn invoke(
    h: &impl Host,
    id: &str,
    action: &str,
    params: &Value,
    pairing: &Value,
) -> Result<Value> {
    if id == "local" {
        return execute(h, action, params);
    }
    arguments(action, params)?;
    let (peer, current) = h
        .manage_peer(id)?
        .context("目标设备尚未授权访问或未公布远程管理能力，请探测或升级。")?;
    let info = peer["result"]
        .get("node")
        .filter(|v| v.is_object())
        .unwrap_or(&peer["last_node"]);
    let terminal = action.starts_with("terminal-");
    if action.starts_with("external-tools-") {
        ensure!(info["capabilities"].as_array().is_some_and(|items|items.iter().any(|v|v == EXTERNAL_TOOLS_CAPABILITY)),
            "目标节点尚不支持外部工具登记，请更新并重新探测。");
    }
    if action=="transfer-get" || (matches!(action,"transfer-log"|"transfer-cancel"|"transfer-results") && params.get("owner").is_some()) {
        ensure!(info["capabilities"].as_array().is_some_and(|items|items.iter().any(|v|v=="storage.task-ref.v1")),
            "目标节点尚不支持新版复制任务引用，请更新并重新探测。");
    }
    if matches!(action,"transfer-results"|"transfer-cancel"|"task-management-list"|"task-management-get"|"task-management-log") {
        ensure!(info["capabilities"].as_array().is_some_and(|items|items.iter().any(|v|v=="node.task-access.v1")),
            "目标节点尚不支持 M2 任务访问，请更新并重新探测");
    }
    ensure!(
        info["capabilities"].as_array().is_some_and(|items| items
            .iter()
            .any(|v| v == "node.management.v1" || (terminal && v == "terminal.sessions"))),
        "目标设备尚未授权访问或未公布远程管理能力，请探测或升级。"
    );
    ensure!(
        !current.is_null() && &current == pairing,
        "设备连接已变化，请重新选择目标。"
    );
    let account = text(&peer, "ssh_user")?;
    let req = json!({"recipient":id,"account":account,"operation":action,"params":params});
    if info["control_version"] == 1 {
        let started = std::time::Instant::now();
        let (code, reply, mut timing) = h
            .manage_control(id, account, pairing, &req)
            .context("未收到节点管理结果，请先读取实际状态。")?;
        if code != 403 {
            let value = response(id, reply)?;
            if let Some(generation) = current.as_str() {
                timing["total_us"] = json!(started.elapsed().as_micros());
                h.management_confirmed(id, generation, timing);
            }
            return Ok(value);
        }
    }
    let ssh = h.manage_ssh(id, account, pairing)?;
    ensure!(ssh.len() >= 3, "无效的 SSH 连接。");
    // A 403 precedes execution. Legacy terminal RPCs use the standalone
    // terminal binary over the same verified account and host key.
    if terminal {
        ensure!(
            matches!(
                info["platform"].as_str(),
                Some("windows" | "linux" | "darwin")
            ),
            "未识别对端终端平台。"
        );
        let sid = params["session_id"].as_str().unwrap_or("");
        ensure!(
            action != "terminal-close" || valid_id(sid, 16),
            "终端会话编号无效。"
        );
        let mut command = Command::new(&ssh[0]);
        command
            .args(&ssh[1..ssh.len() - 2])
            .args(["-n", "-T", "peer"]);
        let op = &action["terminal-".len()..];
        let arg = if sid.is_empty() {
            String::new()
        } else {
            format!(" {sid}")
        };
        let remote = if info["platform"] == "windows" {
            format!(
                r#"powershell.exe -NoLogo -NoProfile -NonInteractive -Command "& (Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'ClaudeWorkbench\terminal\workbench-terminal.exe') {op}{arg}""#
            )
        } else {
            format!(
                r#"exec "$HOME/.local/share/claude-workbench/terminal/workbench-terminal" {op}{arg}"#
            )
        };
        command.arg(remote);
        let bytes = jobs::output(&mut command, 30, None, 1024 * 1024)?;
        return Ok(match op {
            "list" => json!({"sessions":serde_json::from_slice::<Value>(&bytes)?}),
            "new" => json!({"session":serde_json::from_slice::<Value>(&bytes)?}),
            _ => json!({"accepted":true}),
        });
    }
    bail!("目标节点缺少账户验证管理中继，请升级后重新探测。")
}
fn wake(params: &Value) -> Result<Value> {
    let mac = text(params, "mac")?;
    let bytes: Vec<_> = match mac.len() {
        12 => mac.as_bytes().chunks_exact(2).collect(),
        17 if mac
            .as_bytes()
            .iter()
            .enumerate()
            .all(|(i, b)| i % 3 != 2 || matches!(b, b':' | b'-')) =>
        {
            mac.as_bytes().chunks(3).map(|b| &b[..2]).collect()
        }
        _ => bail!("MAC 地址无效。"),
    };
    let mac = bytes
        .into_iter()
        .map(|v| -> Result<u8> { Ok(u8::from_str_radix(std::str::from_utf8(v)?, 16)?) })
        .collect::<Result<Vec<_>>>()?;
    let dest = text(params, "broadcast")?.parse::<Ipv4Addr>()?;
    ensure!(
        !dest.is_unspecified() && !dest.is_multicast(),
        "请选择有效 IPv4 广播地址。"
    );
    let mut msg = vec![255; 6];
    for _ in 0..16 {
        msg.extend(&mac);
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    socket.send_to(&msg, (dest, 9))?;
    Ok(json!({"accepted":true,"message":"唤醒包已发送；是否唤醒取决于目标设备及网络配置。"}))
}

pub fn execute(h: &impl Host, action: &str, p: &Value) -> Result<Value> {
    arguments(action, p)?;
    match action {
        "ai-inference" => h.ai_inference(p),
        "external-tools-list" | "external-tools-put" | "external-tools-remove" => external_tools::execute(h.state(), action, p),
        "terminal-list" | "terminal-new" | "terminal-close" => {
            ensure!(
                h.local()?["capabilities"]
                    .as_array()
                    .is_some_and(|v| v.contains(&json!("terminal.sessions"))),
                "此节点未公布终端会话服务。"
            );
            h.terminal("local", action, p["session_id"].as_str().unwrap_or(""))
        }
        "cloud-catalog" | "cloud-route" | "wsl-read" | "transfer-prepare" | "transfer-submit" | "transfer-receipt" |
        "resource-reserve" | "resource-confirm" | "resource-release" =>
            h.operate(&json!({"action":format!("storage-{action}"),"params":p})),
        "update-provider-catalog" => h.operate(&json!({"action":"update-catalog","version":p["version"]})),
        "update-provider-submit" | "update-provider-status" |
        "update-stage-prepare" | "update-stage-install" | "update-stage-status" | "update-stage-discard" =>
            h.operate(&json!({"action":action,"params":p})),
        "storage-mkdir" => h.operate(&json!({"action":"storage-mkdir",
            "location":{"source":"local","path":p["parent"],"native_path":true}, "name":p["name"]})),
        "status" => {
            let state = h.manage_state();
            let local = h.local()?;
            let (updating, copying) = h.manage_flags()?;
            Ok(
                json!({"name":local["name"],"custom_name":state["custom_name"],"version":local["version"],"platform":local["platform"],"arch":super::arch(),
                "owner":account_name()?,"running":local["running"],"ssh_enabled":local["ssh_enabled"],"ssh_port":local["ssh_port"],"capabilities":local["capabilities"],
                "update":super::update::status(h.state()),"distributions":h.update_distributions(),"updating":updating,"copying":copying,
                "busy":state["busy"],"resources":h.manage_resources(false)?}),
            )
        }
        "project-agent-open" | "project-agent-sessions" | "project-codex-submit" | "project-claude-open" => h.project_agent(action, p),
        "github-owner" => h.github_owner(p),
        "resources" => Ok(json!({"accepted":true,"resources":h.manage_resources(true)?})),
        "logs" => {
            let path = match text(p, "kind")? {
                "node" => "nodes.log",
                "update" => "updates/update.log",
                "receiver" => "roost.out",
                "connections" => "component-tunnels.log",
                "agent-claude" => "management-jobs/claude-code/job.log",
                "agent-codex" => "management-jobs/codex/job.log",
                "power" => "management-jobs/power/job.log",
                _ => bail!("未知日志类型。"),
            };
            tail(&h.state().join(path))
        }
        "transfer-list" => {
            Ok(json!({"jobs":h.owned_storage(&json!({"action":"storage-status"}))?["jobs"]}))
        }
        "transfer-get" => h.owned_storage(&json!({"action":"storage-transfer-record","job":p["job"],"owner":p["owner"]})),
        "transfer-results" => h.owned_storage(&json!({"action":"storage-results","job":p["job"],"offset":p["offset"],"owner":p["owner"]})),
        "transfer-cancel" => h.owned_storage(&json!({"action":"storage-cancel","job":p["job"],"owner":p["owner"]})),
        "task-management-list" => {
            let mut rows=Vec::new();
            for category in ["codex","claude-code","power"] {
                let mut row=job_status(h.state(),category)?;
                if row["id"].as_str().is_some_and(|id|valid_id(id,32)) {
                    row["category"]=json!(category);
                    rows.push(row);
                }
            }
            Ok(json!({"jobs":rows}))
        }
        "task-management-get" | "task-management-log" => {
            let category=text(p,"category")?;
            ensure!(matches!(category,"codex"|"claude-code"|"power"),"未知管理任务类别");
            let job=text(p,"job")?;
            ensure!(valid_id(job,32),"管理任务 ID 无效");
            let mut row=job_status(h.state(),category)?;
            ensure!(row["id"]==job,"该管理任务已被替换或不存在");
            row["category"]=json!(category);
            if action=="task-management-get" {return Ok(row);}
            let result=tail(&h.state().join("management-jobs").join(category).join("job.log"))?;
            ensure!(job_status(h.state(),category)?["id"]==job,"管理任务已变更，请重新查询");
            Ok(result)
        }
        "transfer-log" => {
            let id = text(p, "job")?;
            ensure!(valid_id(id, 32), "复制任务编号无效。");
            if !p["owner"].is_null(){h.owned_storage(&json!({"action":"storage-transfer-record","job":id,"owner":p["owner"]}))?;}
            let dir = h.state().join("storage-transfers").join(id);
            ensure!(dir.join("job.json").is_file(), "找不到复制任务。");
            tail(&dir.join("transfer.log"))
        }
        "codex-history" | "codex-sessions" | "codex-models" | "codex-submit" => {
            let mut args=p["arguments"].clone();
            let map=args.as_object_mut().context("缺少 Codex 参数")?;
            ensure!(map.remove("op").as_ref().and_then(Value::as_str)==Some(action),"Codex 操作不匹配");
            ensure!(["device","connection","owner_account","weviar_project"].iter().all(|k| !map.contains_key(*k)),
                "不得转发到其他设备、账户或项目");
            // Re-enter the local typed catalog. Never accept a remote executable,
            // generic terminal command or a second target on this channel.
            args["device"]="local".into();
            if action=="codex-history" {args["owner_account"]=account_name()?.into();}
            let id=format!("agent.codex.{}", &action["codex-".len()..]);
            let mut result=h.operate(&json!({"action":"agent-codex","id":id,"arguments":args}))?;
            if action=="codex-submit" {
                ensure!(result["record"].is_object(),"未收到派单记录，请核对原任务");
                return Ok(result["record"].take());
            }
            Ok(result)
        }
        "session-read" => {
            let mut args = p["arguments"].clone();
            let fields = args.as_object_mut().context("缺少会话参数")?;
            ensure!(["device","connection","owner_account"].iter().all(|k| !fields.contains_key(*k)), "会话只能从所属账户读取。");
            args["device"] = "local".into();
            args["owner_account"] = account_name()?.into();
            h.operate(&json!({"action":"session-read","id":p["id"],"arguments":args,"base":p["base"],"refresh":p["refresh"]}))
        }
        "codex-limits" => crate::agent::node_read(&json!({"op":"codex-limits"}), false),
        "codex-task-list" => crate::agent::owned::execute(&json!({"op":"codex-list","limit":p["limit"],"cursor":p["cursor"]}),None),
        "codex-task-get" => crate::agent::owned::execute(&json!({"op":"codex-get","id":p["id"]}),None),
        "codex-task-progress" => crate::agent::owned::panel_task(text(p,"id")?),
        "codex-task-input" | "codex-task-input-status" => crate::agent::owned::panel_input(p),
        "agent-workspace" => crate::agent::panel::workspace(p),
        "codex-task-respond" => crate::agent::owned::execute(&json!({"op":"codex-respond","id":p["id"],
            "request_id":p["request_id"],"answers":p["answers"]}),None),
        "codex-task-cancel" => crate::agent::owned::execute(&json!({"op":"codex-cancel","id":p["id"]}),None),
        "agent-info" => h.snapshots().agents(h),
        "agent-cli" => {
            let kind = text(p, "agent")?;
            ensure!(
                matches!(kind, "codex" | "claude-code"),
                "请选择支持的 Agent。"
            );
            start_job(h.app(), h.state(), kind, text(p, "mode")?, h.after_agent_job())
        }
        "agent-refresh" => {
            h.snapshots().invalidate_agents();
            h.refresh_agents();
            Ok(json!({"accepted":true}))
        }
        "environment" | "environment-refresh" => {
            h.snapshots()
                .environment(h.app(), h.state(), action == "environment-refresh")
        }
        "process-list" | "process-refresh" => h
            .snapshots()
            .processes(text(p, "query")?, action == "process-refresh"),
        "process-terminate" => {
            let v = samples::terminate(p)?;
            let _ = h.snapshots().processes("", true);
            Ok(v)
        }
        "power-info" => {
            Ok(json!({"supported":jobs::supported_power(),"job":job_status(h.state(),"power")?}))
        }
        "power-action" => h.manage_power(text(p, "action")?),
        "power-wake" => wake(p),
        "network" => {
            let status = h.operate(&json!({"action":"storage-status"}))?;
            let transfers: Vec<_> = status["jobs"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|v| v["phase"] == "running")
                .map(|v| {
                    let mut row = json!({});
                    for k in ["id", "name", "bytes", "total", "speed", "stage"] {
                        row[k] = v[k].clone();
                    }
                    row
                })
                .collect();
            Ok(
                json!({"hostname":samples::hostname(),"interfaces":jobs::network_interfaces(),"peers":h.manage_peers(),"transfers":transfers}),
            )
        }
        "network-check" => h.operate(&json!({"action":"check","endpoint":p["peer"]})),
        "config" => {
            let state = h.manage_state();
            Ok(
                json!({"peers":h.manage_peers(),"port":state["port"],"running":state["running"],"ssh_enabled":state["ssh_enabled"],"message":state["message"],"busy":state["busy"]}),
            )
        }
        "pair-save" | "pair-forget" => h.manage_pair(action, p),
        "legacy-mesh-status" | "legacy-mesh-offer" => {
            let mut req = p.clone(); req["action"] = action.replace("legacy-mesh-", "mesh-migrate-").into(); h.operate(&req)
        }
        "directory-retirements" => h.operate(&json!({"action":action,"retired":p["retired"]})),
        "receiver-port" => h.manage_port(
            u16::try_from(p["port"].as_u64().context("SSH 端口无效。")?)
                .ok()
                .filter(|v| *v != 0)
                .context("SSH 端口无效。")?,
        ),
        _ => {
            let mapped = match action {
                "rename" => "rename-node",
                "restart" => "node-restart",
                "cloud-summary" => "storage-cloud-summary",
                "cloud-capacity" => "storage-cloud-capacity",
                "cloud-policy" => "storage-cloud-policy",
                a => a,
            };
            let mut req = p.clone();
            req["action"] = mapped.into();
            if matches!(action,"cloud-summary"|"cloud-capacity"|"cloud-policy"){h.owned_storage(&req)}else{h.operate(&req)}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    struct TestHost {
        root: tempfile::TempDir,
        samples: Snapshots,
        control: Cell<usize>,
        lose: Cell<bool>,
        ssh: Cell<Option<bool>>,
    }
    impl TestHost {
        fn new() -> Self {
            Self {
                root: tempfile::tempdir().unwrap(),
                samples: Snapshots::default(),
                control: Cell::new(0),
                lose: Cell::new(false),
                ssh: Cell::new(None),
            }
        }
    }
    impl Host for TestHost {
        fn state(&self) -> &Path {
            self.root.path()
        }
        fn app(&self) -> &Path {
            self.root.path()
        }
        fn snapshots(&self) -> &Snapshots {
            &self.samples
        }
        fn local(&self) -> Result<Value> {
            Ok(json!({"endpoint":"synthetic","capabilities":["terminal.sessions"],"running":true,"ssh_enabled":self.ssh.get()}))
        }
        fn github_owner(&self, _: &Value) -> Result<Value> { bail!("unused") }
        fn manage_state(&self) -> Value {
            json!({"custom_name":"node","port":2222,"running":true,"ssh_enabled":self.ssh.get(),"busy":false,"message":"ready"})
        }
        fn operate(&self, req: &Value) -> Result<Value> {
            Ok(req.clone())
        }
        fn terminal(&self, _: &str, action: &str, _: &str) -> Result<Value> {
            Ok(json!({"action":action}))
        }
        fn manage_peers(&self) -> Vec<Value> {
            vec![]
        }
        fn manage_flags(&self) -> Result<(bool, bool)> {
            Ok((false, false))
        }
        fn refresh_agents(&self) {}
        fn manage_resources(&self, _: bool) -> Result<Value> {
            Ok(json!({"sampler":"rust"}))
        }
        fn manage_peer(&self, id: &str) -> Result<Option<(Value, Value)>> {
            Ok(matches!(id,"paired"|"paired-tools").then(||{
                let mut caps=vec!["node.management.v1"];
                if id=="paired-tools" { caps.push(EXTERNAL_TOOLS_CAPABILITY); }
                (json!({"last_node":{"capabilities":caps,"control_version":1},"ssh_user":"fixture"}),json!("live"))
            }))
        }
        fn manage_control(
            &self,
            id: &str,
            account: &str,
            _: &Value,
            req: &Value,
        ) -> Result<(u16, Value, Value)> {
            self.control.set(self.control.get() + 1);
            ensure!(
                req["recipient"] == id && req["account"] == account && !self.lose.get(),
                "connection lost"
            );
            Ok((200, json!({"endpoint":id,"result":{"accepted":true}}), json!({})))
        }
        fn manage_ssh(&self, _: &str, _: &str, _: &Value) -> Result<Vec<String>> {
            panic!("must not replay over SSH")
        }
        fn manage_pair(&self, _: &str, _: &Value) -> Result<Value> {
            bail!("unused")
        }
        fn manage_port(&self, _: u16) -> Result<Value> {
            bail!("unused")
        }
        fn manage_power(&self, _: &str) -> Result<Value> {
            bail!("unused")
        }
    }

    #[test]
    fn status_distinguishes_gateway_liveness_from_paused_or_unknown_ssh() {
        let h = TestHost::new();
        for op in ["status", "config"] {
            let unknown = execute(&h, op, &json!({})).unwrap();
            assert_eq!(unknown["running"], true);
            assert!(unknown["ssh_enabled"].is_null());
        }
        h.ssh.set(Some(false));
        for op in ["status", "config"] {
            let paused = execute(&h, op, &json!({})).unwrap();
            assert_eq!(paused["running"], true);
            assert_eq!(paused["ssh_enabled"], false);
        }
    }

    #[test]
    fn external_tools_registry_uses_existing_management_identity() {
        let host = TestHost::new();
        let args = json!({"query":"","cursor":0,"limit":20});
        assert!(invoke(&host,"paired","external-tools-list",&args,&json!("live")).is_err());
        assert!(invoke(&host,"paired-tools","external-tools-list",&args,&json!("stale")).is_err());
        assert_eq!(host.control.get(),0);
        assert_eq!(invoke(&host,"paired-tools","external-tools-list",&args,&json!("live")).unwrap()["accepted"],true);
        assert_eq!(host.control.get(),1);
        let mut req = json!({"recipient":"synthetic","account":account_name().unwrap(),"operation":"external-tools-put",
            "params":{"revision":0,"tool":{"id":"fixture","name":"Fixture","description":"CLI","invocation":"fixture --help"}}});
        let account = req["account"].clone();
        req["recipient"] = json!("other");
        assert!(target_request(&host,&req).is_err());
        req["recipient"] = json!("synthetic");
        req["account"] = json!("not-the-owner-1");
        assert!(target_request(&host,&req).is_err());
        assert_eq!(execute(&host,"external-tools-list",&args).unwrap()["total"],0);
        req["account"] = account;
        assert_eq!(target_request(&host,&req).unwrap()["result"]["revision"],1);
        assert_eq!(execute(&host,"external-tools-list",&args).unwrap()["tools"][0]["tool"]["id"],"fixture");
    }

    #[test]
    fn codex_history_uses_bound_control_and_cannot_dispatch_a_write() {
        let host = TestHost::new();
        let args = json!({"arguments":{"op":"codex-history","thread_id":"sample"}});
        assert!(invoke(&host,"paired","codex-history",&args,&json!("stale")).is_err());
        assert_eq!(host.control.get(),0);
        assert_eq!(invoke(&host,"paired","codex-history",&args,&json!("live")).unwrap()["accepted"],true);
        assert_eq!(host.control.get(),1);
        assert!(execute(&host,"codex-history",&json!({"arguments":{"op":"codex-submit"}}))
            .unwrap_err().to_string().contains("操作不匹配"));
        assert!(execute(&host,"codex-submit",&json!({"arguments":{"op":"codex-submit","device":"other"}})).is_err());
        let result=execute(&host,"codex-history",&args).unwrap();
        assert_eq!(result["arguments"]["device"],"local");
        assert_eq!(result["arguments"]["owner_account"],account_name().unwrap());
        assert_eq!(result["id"],"agent.codex.history");
        let mut page=json!({"id":"agent.codex.history","arguments":{"thread_id":"sample"},"refresh":false,"base":null});
        let local=execute(&host,"session-read",&page).unwrap();
        assert_eq!(local["arguments"]["device"],"local");
        assert_eq!(local["arguments"]["owner_account"],account_name().unwrap());
        page["arguments"]["device"]="third-party".into();
        assert!(execute(&host,"session-read",&page).is_err());
    }

    #[test]
    fn only_bound_accounts_recipients_and_typed_operations_reach_dispatch() {
        let host = TestHost::new();
        let mut req = json!({"recipient":"synthetic","account":account_name().unwrap(),"operation":"rename","params":{"name":"fixture"}});
        assert_eq!(
            target_request(&host, &req).unwrap()["result"],
            json!({"action":"rename-node","name":"fixture"})
        );
        req["extra"] = true.into();
        assert!(target_request(&host, &req).is_err());
        req.as_object_mut().unwrap().remove("extra");
        req["params"]["extra"] = true.into();
        assert!(target_request(&host, &req).is_err());
        req["params"] = json!({});
        req["operation"] = "node-manage".into();
        assert!(target_request(&host, &req).is_err());
        req["operation"] = "resources".into();
        req["recipient"] = "other".into();
        assert!(target_request(&host, &req).is_err());
        req["recipient"] = "synthetic".into();
        req["account"] = "".into();
        assert!(target_request(&host, &req).is_err());
    }
    #[test]
    fn only_refresh_changing_operations_after_success() {
        let changes = |op, params| refresh_panel(&json!({"operation":op,"params":params}));
        for (get, change) in [("transfer-get","transfer-cancel"), ("process-list","process-refresh"),
                              ("codex-history","codex-submit"), ("update-stage-status","update-stage-install")] {
            assert!(!changes(get, json!({})));
            assert!(changes(change, json!({})));
        }
        assert!(!changes("cloud-route", json!({"request":{"action":"storage-file-read"}})));
        assert!(changes("cloud-route", json!({"request":{"action":"storage-cloud-policy"}})));
        assert!(!changes("github-owner", json!({"operation":"events"})));
        assert!(changes("github-owner", json!({"operation":"watch"})));
    }

    #[test]
    fn transfer_arguments_accept_legacy_and_bound_shapes_only() {
        let id="a".repeat(32);
        let owner=json!({"device":"b".repeat(64),"account":"fixture","member":"c".repeat(64),"incarnation":"d".repeat(32)});
        for op in ["transfer-log","transfer-cancel","transfer-get","transfer-results"]{
            let mut legacy=json!({"job":id});
            if op=="transfer-results"{legacy["offset"]=json!(0);}
            arguments(op,&legacy).unwrap();
            let mut bound=legacy.clone();
            bound["owner"]=owner.clone();
            arguments(op,&bound).unwrap();
            let mut extra=bound.clone();
            extra["extra"]=json!(true);
            assert!(arguments(op,&extra).is_err(),"{op} accepted extra fields");
            let mut missing=bound.clone();
            missing.as_object_mut().unwrap().remove("job");
            assert!(arguments(op,&missing).is_err(),"{op} accepted missing job");
            for bad in [Value::Null,json!("fixture"),json!({"device":"fixture"}),json!({
                "device":"fixture","account":"fixture","member":"fixture","incarnation":"fixture","extra":true
            })]{
                let mut malformed=legacy.clone();
                malformed["owner"]=bad;
                assert!(arguments(op,&malformed).is_err(),"{op} accepted malformed owner");
            }
        }
        assert!(arguments("transfer-results",&json!({"job":id})).is_err());
    }
    #[test]
    fn stale_pairing_and_uncertain_remote_writes_never_replay() {
        let h = TestHost::new();
        let params = json!({"name":"new"});
        assert!(invoke(&h, "paired", "rename", &params, &json!("old")).is_err());
        assert_eq!(h.control.get(), 0);
        assert_eq!(
            invoke(&h, "paired", "rename", &params, &json!("live")).unwrap(),
            json!({"accepted":true})
        );
        h.lose.set(true);
        assert!(invoke(&h, "paired", "rename", &params, &json!("live")).is_err());
        assert_eq!(h.control.get(), 2);
    }
    #[test]
    fn logs_and_process_handles_keep_their_boundaries() {
        let h = TestHost::new();
        std::fs::write(h.state().join("nodes.log"), vec![b'x'; 33000]).unwrap();
        let log = execute(&h, "logs", &json!({"kind":"node"})).unwrap();
        assert_eq!(log["text"].as_str().unwrap().len(), 32768);
        assert_eq!(log["truncated"], true);
        assert!(execute(&h, "logs", &json!({"kind":"other"})).is_err());
        assert!(execute(&h, "transfer-log", &json!({"job":"invalid"})).is_err());
        assert!(execute(
            &h,
            "process-terminate",
            &json!({"pid":std::process::id(),"identity":"none"})
        )
        .is_err());
        assert!(execute(
            &h,
            "process-terminate",
            &json!({"pid":123,"identity":"native-v1:234:0"})
        )
        .is_err());
    }
    #[test]
    fn detached_job_status_checks_the_operation_lock_after_restarts() {
        let h = TestHost::new();
        let dir = h.state().join("management-jobs/codex");
        std::fs::create_dir_all(&dir).unwrap();
        super::super::write_json(
            &dir.join("status.json"),
            &json!({"id":"fixture","phase":"running"}),
        )
        .unwrap();
        let file = File::create(dir.join("operation.lock")).unwrap();
        file.lock().unwrap();
        assert_eq!(job_status(h.state(), "codex").unwrap()["phase"], "running");
        drop(file);
        assert_eq!(job_status(h.state(), "codex").unwrap()["phase"], "error");
        assert!(job_status(h.state(), "unknown").is_err());
    }
}
