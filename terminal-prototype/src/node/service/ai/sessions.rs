//! Private read-only views. Public project history deliberately excludes live Codex jobs.
use super::*;

pub(super) fn tools(watch: bool) -> Vec<Value> {
    let mut v = vec![json!({"type":"function","function":{"name":"find_sessions",
        "description":"优先使用此操作定位正在运行或等输入的项目会话。一次查绑定的 Claude 会话与活跃 Codex 任务。传项目名即可，已知设备填设备名或 ID。未指定设备时先返回项目所在设备。查看 coverage 中的查询范围，不能排除未查询的对象。仅在会话不可见或服务异常时再用 inspect_agent。",
        "parameters":{"type":"object","properties":{"device":{"type":"string"},"project":{"type":"string","description":"织域项目名或项目 ID，不是目录或原生 ID"}},"required":["project"],"additionalProperties":false}}})];
    if watch {
        v.push(json!({"type":"function","function":{"name":"watch_session",
            "description":"跟踪 find_sessions 返回的唯一指定 target。登记一次持久等待后立即返回，可与其他调用同批，无需模型轮询。消息正文先向用户说明对象和当前状态。默认等到结束、异常或需要输入，可额外选择进展或断连。idle 只表示不再运行，缺少结果时不能声称成功；唤醒后按实际事件报告，不自行重复登记。",
            "parameters":{"type":"object","properties":{"target":{"type":"string"},"trigger":{"enum":["attention","progress","disconnect"],"type":"string"},"seconds":{"type":"integer","minimum":1,"maximum":2592000,"description":"最长等待时间，默认一天"}},"required":["target"],"additionalProperties":false}}}));
    }
    v
}

fn codex_cursor(record: &Value) -> Value {
    match record["progress_offset"].as_u64() {
        Some(offset) => json!([record["updated_at"], offset]),
        None => record["updated_at"].clone(),
    }
}

fn active(phase: &str) -> bool {
    matches!(
        phase,
        "queued"
            | "running"
            | "working"
            | "starting"
            | "stopping"
            | "active"
            | "inProgress"
            | "waiting_input"
            | "waiting"
            | "attention"
            | "question"
    )
}

fn project<'a>(list: &'a Value, key: &str) -> Result<&'a Value> {
    ensure!(!key.trim().is_empty(), "请指定织域项目名");
    let rows = list["projects"].as_array().context("无法读取项目目录")?;
    let mut hits = rows.iter().filter(|p| {
        p["id"] == key
            || p["name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case(key))
    });
    let p = hits.next().context("未找到织域项目，请核对项目名")?;
    ensure!(hits.next().is_none(), "同名项目不唯一，请指定织域项目 ID");
    ensure!(p["id"].is_string(), "缺少织域项目 ID");
    Ok(p)
}

fn collect(
    page: &Value,
    provider: &str,
    project: &Value,
    identity: &Value,
    rows: &mut Vec<Value>,
) -> Result<Value> {
    let claude = provider == "claude";
    let raw = page[if claude { "sessions" } else { "tasks" }]
        .as_array()
        .context("会话列表格式异常")?;
    let mut unknown = 0;
    let mut inactive = 0;
    let mut idle = 0;
    let mut omitted = 0;
    for row in raw {
        if !claude && row["record"]["project_binding"]["id"] != project["id"] {
            continue;
        }
        let phase = row["phase"].as_str().unwrap_or_default();
        if phase == "unknown" || phase.is_empty() {
            unknown += 1;
            continue;
        }
        if !active(phase) {
            if matches!(
                phase,
                "idle"
                    | "completed"
                    | "complete"
                    | "cancelled"
                    | "error"
                    | "failed"
                    | "stopped"
                    | "exited"
                    | "not_started"
            ) {
                inactive += 1;
                if phase == "idle" {
                    idle += 1
                }
            } else {
                unknown += 1
            }
            continue;
        }
        if rows.len() >= 6 {
            omitted += 1;
            continue;
        }
        let mut item = json!({"provider":provider,"phase":phase,"device":identity[0],"identity":identity,
            "project":project["name"],"project_id":project["id"]});
        if claude {
            let r = &row["session_ref"];
            ensure!(
                r["device"] == identity[0]
                    && r["owner_account"] == identity[3]
                    && r["id"].is_string()
                    && r["session"].is_string(),
                "会话所属账户或设备不匹配"
            );
            item["session_ref"] = r.clone();
            item["label"] = json!(row["label"]
                .as_str()
                .unwrap_or_default()
                .chars()
                .take(100)
                .collect::<String>());
            item["updated_at"] = row["updated_at"].clone();
        } else {
            let task = &row["task"];
            ensure!(
                task["kind"] == "codex"
                    && task["owner_device"] == identity[0]
                    && task["owner_account"] == identity[3]
                    && task["id"].is_string(),
                "任务所属账户或设备不匹配"
            );
            item["task"] = task.clone();
            item["cursor"] = codex_cursor(&row["record"]);
        }
        rows.push(item)
    }
    Ok(
        json!({"checked":raw.len(),"inactive":inactive,"idle":idle,"unknown":unknown,"omitted":omitted,"next_cursor":page["next_cursor"],
        "complete":unknown==0 && omitted==0 && page["next_cursor"].is_null()}),
    )
}

fn live_summary(live: &Value, target: &Value) -> Result<Value> {
    ensure!(
        live["session_id"] == target["session_ref"]["session"] && live["session_id"].is_string(),
        "会话身份已变化"
    );
    let pending = live["pending"].as_array().map_or(0, Vec::len);
    let phase = if pending > 0 {
        "waiting_input"
    } else {
        live["phase"].as_str().context("未返回会话阶段")?
    };
    let tools = live["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .take(3)
        .map(|tool| json!({"name":tool["name"],"status":tool["status"]}))
        .collect::<Vec<_>>();
    Ok(
        json!({"phase":phase,"pending":pending,"cursor":live["revision"],"recent_actions":tools,"queued":live["queued"]}),
    )
}

fn triggered(c: &Value, mut summary: Value) -> Result<Option<Value>> {
    let phase = summary["phase"].as_str().context("会话状态未知")?;
    ensure!(!matches!(phase, "unknown" | ""), "会话状态未知");
    let event = match phase {
        "waiting_input" | "waiting" | "attention" | "question" => "waiting_input",
        "failed" | "error" | "cancelled" | "canceled" | "stopped" | "interrupted" => "failed",
        "completed" | "complete" | "done" | "idle" | "exited" | "success" => "ended",
        "disconnected" | "offline" => "disconnected",
        _ if c["trigger"] == "progress"
            && (summary["phase"] != c["target"]["phase"]
                || (!summary["cursor"].is_null()
                    && summary["cursor"] != c["target"]["cursor"])) =>
        {
            "progress_changed"
        }
        _ => return Ok(None),
    };
    summary["finding"] = json!(event);
    summary["provider"] = c["target"]["provider"].clone();
    summary["device"] = c["device"].clone();
    summary["target"] = c["target"]["target"].clone();
    Ok(Some(summary))
}

impl Policy {
    pub(super) fn can_find(&self) -> bool {
        self.allowed_read("device.directory.list")
            && self.allowed_read("project.workspace.list")
            && (self.allowed_read("project.agent.sessions")
                || self.allowed_read("task.record.list"))
    }
    pub(super) fn can_watch(&self, provider: &str) -> bool {
        self.events
            && self.can_find()
            && match provider {
                "claude" => {
                    self.allowed_read("project.agent.sessions")
                        && self.allowed_read("agent.claude.state")
                }
                "codex" => {
                    self.allowed_read("task.record.list") && self.allowed_read("task.record.get")
                }
                _ => false,
            }
    }
    pub(super) fn session_tools(&self) -> Vec<Value> {
        if self.can_find() {
            tools(self.can_watch("claude") || self.can_watch("codex"))
        } else {
            vec![]
        }
    }
}

impl PanelHost {
    pub(super) fn find_sessions(&self, args: &Value) -> Result<Value> {
        ensure!(self.can_find(), "未获得持续查询项目和会话的授权");
        let list = self.execute("project.workspace.list", &json!({}))?;
        let p = project(&list, args["project"].as_str().context("请指定织域项目名")?)?;
        let Some(device) = args["device"].as_str().filter(|s| !s.is_empty()) else {
            let choices=p["directories"].as_array().into_iter().flatten().take(24).map(|d|
                json!({"name":d["device_name"],"device":d["device_id"],"online":d["device_online"]})).collect::<Vec<_>>();
            return Ok(
                json!({"project_id":p["id"],"devices":choices,"next_action":"选择设备名再调用 find_sessions"}),
            );
        };
        let row = diagnostics::target(&mcp::snapshot(&self.node)?, device, true)?;
        ensure!(
            row["reachable"] == true,
            "目标暂不可达，不能据此排除活动会话"
        );
        let identity = self.bound(row["id"].as_str().context("设备缺少 ID")?)?;
        let mut rows = Vec::new();
        let mut coverage = json!({});
        for (provider, op, params) in [
            (
                "claude",
                "project.agent.sessions",
                json!({"project_id":p["id"],"agent":"claude"}),
            ),
            (
                "codex",
                "task.record.list",
                json!({"kind":"codex","limit":100}),
            ),
        ] {
            let start = rows.len();
            let result = self
                .inspect_read(&row, op, params)
                .and_then(|v| collect(&v, provider, p, &identity, &mut rows));
            coverage[provider] = result.unwrap_or_else(|e| {
                rows.truncate(start);
                json!({"complete":false,"error":e.to_string()})
            });
            for item in &mut rows[start..] {
                item["watchable"] = json!(self.can_watch(provider))
            }
        }
        self.validate()?;
        ensure!(
            self.bound(row["id"].as_str().context("缺少设备 ID")?)? == identity,
            "设备身份已变化"
        );
        let mut became_idle = false;
        if let [item] = rows.as_mut_slice() {
            if item["provider"] == "claude" && self.allowed_read("agent.claude.state") {
                match self.session_snapshot(item) {
                    Ok(snapshot) => {
                        item["cursor"] = snapshot["cursor"].clone();
                        item["phase"] = snapshot["phase"].clone();
                        became_idle = snapshot["phase"] == "idle";
                        item["summary"] = snapshot;
                    }
                    Err(e) => item["observation_error"] = json!(e.to_string()),
                }
            }
        }
        if became_idle {
            rows.clear();
            coverage["claude"]["changed_to_idle"] = json!(true);
        }
        Ok(view(&row, p, rows, coverage))
    }
    pub(super) fn bind_session(&self, args: &Value) -> Result<Value> {
        let t = &args["target"];
        ensure!(
            self.can_watch(t["provider"].as_str().unwrap_or_default()),
            "跟踪需要事件等待与对应会话、任务的持续查询授权"
        );
        let mut c = args.clone();
        c["identity"] = self.bound(device_id(t)?)?;
        ensure!(
            c["identity"] == t["identity"],
            "会话所属成员或账户身份已变化"
        );
        Ok(c)
    }
    fn session_snapshot(&self, t: &Value) -> Result<Value> {
        self.validate()?;
        let device = device_id(t)?;
        ensure!(self.bound(device)? == t["identity"], "跟踪对象身份已变化");
        let row = self.device(device)?;
        ensure!(row["reachable"] == true, "目标暂不可达");
        let result = if t["provider"] == "claude" {
            ensure!(self.allowed_read("agent.claude.state"), "未授权查询会话");
            let mut params = t["session_ref"].clone();
            ensure!(
                params["device"] == device && params["owner_account"] == t["identity"][3],
                "会话账户已变化"
            );
            if row["local"] != true {
                params["connection"] = row["connection"].clone()
            }
            let live = mcp::panel_claude(&self.node, "agent.claude.live", &params)?;
            live_summary(&live, t)?
        } else {
            ensure!(self.allowed_read("task.record.get"), "未授权查询任务");
            let v = self.execute("task.record.get", &json!({"task":t["task"]}))?;
            ensure!(
                v["task"] == t["task"] && v["record"]["project_binding"]["id"] == t["project_id"],
                "任务身份已变化"
            );
            json!({"phase":v["phase"],"cursor":codex_cursor(&v["record"]),"stage":v["record"]["stage"]})
        };
        self.validate()?;
        ensure!(self.bound(device)? == t["identity"], "跟踪对象身份已变化");
        Ok(result)
    }
    pub(super) fn session_condition(&self, c: &Value) -> Result<Option<Value>> {
        if std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs()
            >= c["until"].as_u64().context("缺少跟踪期限")?
        {
            return Ok(Some(
                json!({"finding":"timeout","target":c["target"]["target"],"message":"已到跟踪期限，未确认结束"}),
            ));
        }
        triggered(c, self.session_snapshot(&c["target"])?)
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;

fn view(row: &Value, p: &Value, rows: Vec<Value>, coverage: Value) -> Value {
    let mut result = json!({"device":row["id"],"name":row["name"],"project_id":p["id"],"scope":"本设备绑定此织域项目的会话和任务","active":rows,"coverage":coverage});
    if rows.is_empty() {
        result["next_action"] = if result["coverage"]["claude"]["complete"] == true
            && result["coverage"]["codex"]["complete"] == true
        {
            json!("当前未发现活跃对象。直接报告已核对的范围与空闲状态，无需翻历史或登记跟踪。空闲不能证明业务成功。")
        } else {
            json!("查询范围不完整。说明尚未核实的部分，不能断言不存在。")
        };
    }
    result
}
fn device_id(v: &Value) -> Result<&str> {
    v["device"].as_str().context("缺少会话所属设备")
}
