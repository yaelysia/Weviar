//! A persisted cursor separates an outstanding tool group from its confirmed prefix.
//! Only contiguous reads can run concurrently. A write crosses a durable fence first.
use super::*;

pub(super) fn pending(s: &Value) -> Option<Vec<Value>> {
    let calls = s["messages"].as_array()?.last()?["tool_calls"].as_array()?;
    (!calls.is_empty()).then(|| calls.clone())
}

pub(super) fn record(s: &mut Value, call: &Value, result: Value) {
    if !s["answers"].is_array() {
        s["answers"] = json!([])
    }
    s["answers"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"tool","tool_call_id":call["id"],"content":progress::normalize(result).to_string()}));
}
pub(super) fn abandon(s: &mut Value) {
    pictures::retire(s, true);
    if let Some(calls) = pending(s) {
        let start = s["answers"].as_array().map_or(0, Vec::len);
        for call in &calls[start..] {
            record(s, call, json!({"error":"已中断，未取得结果"}))
        }
        finish(s);
    }
    for key in ["approval", "once", "wait", "images"] {
        s[key] = Value::Null
    }
}
pub(super) fn finish(s: &mut Value) {
    if let Value::Array(mut answers) = s["answers"].take() {
        if s["hide_pending"] != true {
            progress::complete(s, &mut answers);
        }
        s["messages"].as_array_mut().unwrap().extend(answers);
        if s["hide_pending"].take() == true {
            s["private_before"] = json!(s["messages"].as_array().unwrap().len());
            s["retired_refs"] = json!(event_count(s));
        }
    }
}
fn parse(call: &Value) -> Result<Value> {
    let args: Value = serde_json::from_str(text(&call["function"]["arguments"]))?;
    ensure!(args.is_object(), "工具参数必须为对象");
    Ok(args)
}
fn name(call: &Value) -> &str {
    text(&call["function"]["name"])
}
// Convert a model tool call into the canonical operation ID and business
// parameters. Every caller goes through Host::canonical.
pub(super) fn canonical(host: &dyn Host, call: &Value) -> Result<(String, Value)> {
    let args = parse(call)?;
    host.canonical(name(call), &args)
}
pub(super) fn label(host: &dyn Host, call: &Value) -> String {
    let f = name(call);
    match parse(call).and_then(|args| host.canonical(f, &args)) {
        Ok((id, _)) => id,
        Err(_) if f == "call_capability" => parse(call)
            .ok()
            .and_then(|args| args["id"].as_str().map(String::from))
            .unwrap_or_default(),
        Err(_) => f.into(),
    }
}
fn clip(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}
fn source_label(location: &Value) -> String {
    let path = text(&location["path"]).trim_end_matches(['/', '\\']);
    if let Some(name) = path
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
    {
        return name.to_owned();
    }
    match location["source"].as_str().filter(|source| *source != "local") {
        Some(source) => source.to_owned(),
        None => "文件".into(),
    }
}
fn destination_label(location: &Value) -> String {
    let path = text(&location["path"]);
    if path.is_empty() {
        location["source"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| "所选目录".into())
    } else {
        path.to_owned()
    }
}
fn task_detail_object(host: &dyn Host, op: &str, call: &Value, result: &Value) -> Option<String> {
    let raw = parse(call).ok()?;
    let params = host
        .canonical(name(call), &raw)
        .map(|(_, params)| params)
        .unwrap_or(raw);
    match op {
        "terminal.background.start" => {
            let command = params["command"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| {
                    params["command"].as_array().map(|parts| {
                        parts
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                })?;
            let value = clip(&continuity::sanitize_text(command.trim()), 60);
            (!value.is_empty()).then_some(value)
        }
        "storage.transfer.start" => {
            let what = continuity::sanitize_text(&source_label(&params["source"]));
            let place = continuity::sanitize_text(&destination_label(&params["destination"]));
            Some(clip(&format!("{what} → {place}"), 160))
        }
        "agent.codex.submit" => {
            let title = result["record"]["name"]
                .as_str()
                .or_else(|| result["record"]["title"].as_str())
                .or_else(|| params["task"].as_str())?;
            let value = clip(&continuity::sanitize_text(title.trim()), 60);
            (!value.is_empty()).then_some(value)
        }
        "event.github.watch" => {
            let repo = params["repo"].as_str().unwrap_or("");
            let event = params["event"].as_str().unwrap_or("");
            let value = continuity::sanitize_text(format!("{repo} {event}").trim());
            (!value.is_empty()).then(|| clip(&value, 100))
        }
        "device.component.agent_cli" => {
            let agent = match params["agent"].as_str() {
                Some("claude-code" | "claude") => "Claude Code",
                Some("codex") => "Codex",
                Some(other) => other,
                None => "Agent",
            };
            let mode = match params["mode"].as_str() {
                Some("install") => "安装",
                Some("update") => "更新",
                Some("install-sdk") => "安装 SDK",
                _ => "安装或更新",
            };
            Some(format!("{agent} {mode}"))
        }
        _ => None,
    }
}

// Allocate missing business identifiers once, before approval or execution.
// A response-to-question ID and an existing caller-supplied ID must never be replaced.
pub(super) fn assign_requests(
    host: &dyn Host,
    db: &Connection,
    message: &mut Value,
) -> Result<()> {
    for call in message
        .get_mut("tool_calls")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        let raw = name(call).to_owned();
        let Ok(mut args) = parse(call) else { continue };
        let Ok((id, mut params)) = host.canonical(&raw, &args) else {
            continue;
        };
        let length = match id.as_str() {
            "agent.codex.submit" | "agent.claude.project_open" => 24,
            "project.workspace.create"
            | "project.directory.add"
            | "terminal.background.start"
            | "content.item.send"
            | "content.item.mark_read"
            | "event.github.watch"
            | "android.control.open"
            | "android.control.close"
            | "android.input.execute" => 32,
            _ => continue,
        };
        if params.is_object() && params.get("request_id").is_none() {
            let rid: String =
                db.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?;
            params["request_id"] = json!(&rid[..length]);
            if raw == "call_capability" {
                args["arguments"] = params;
            } else {
                args = params;
            }
            call["function"]["arguments"] = json!(args.to_string());
        }
    }
    Ok(())
}

impl Runtime {
    pub(super) fn tool_round(
        &self,
        id: &str,
        cancel: &AtomicBool,
        config: &Value,
        host: &dyn Host,
        tools: &[Value],
        calls: Vec<Value>,
        budget: usize,
    ) -> Result<bool> {
        ensure!(calls.len() <= 8, "单次工具数量过多");
        let cap = result_cap(budget, calls.len());
        let access = |call: &Value| {
            let f = name(call);
            if !tools.iter().any(|t| t["function"]["name"] == f) {
                return Access::Deny;
            }
            match f {
                "read_result" | "list_capabilities" | "describe_capability" | "recall" => {
                    Access::Read
                }
                "wait_for_event" | "watch_session" | "remember" => Access::Write,
                _ => match parse(call).and_then(|args| host.canonical(f, &args)) {
                    Ok((id, params)) => host.access(&id, &params),
                    // Let the preflight branch record the canonical error instead of
                    // treating a malformed generic call as an unauthorized tool.
                    Err(_) if f == "call_capability" => Access::Read,
                    Err(_) => Access::Deny,
                },
            }
        };
        let preflight = |call: &Value| -> Result<(String, Value)> {
            let (id, params) = host.canonical(name(call), &parse(call)?)?;
            host.preflight(&id, &params)?;
            Ok((id, params))
        };
        let (start, end, mode, token, retired) = {
            let g = self.lock()?;
            check(cancel)?;
            let mut s = g.load(id)?;
            ensure!(s["inflight"].is_null(), "操作结果未知，先核对回执");
            let start = s["answers"].as_array().map_or(0, Vec::len);
            ensure!(start <= calls.len(), "工具游标异常");
            if start == calls.len() {
                finish(&mut s);
                s["state"] = json!("Running");
                g.save(&s)?;
                return Ok(true);
            }
            let call = &calls[start];
            let mode = access(call);
            let ticket = json!(g
                .db
                .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r
                    .get::<_, String>(0))?);
            let mut token = json!({"ticket":ticket,"call":call,"operation":label(host, call),"revision":config["revision"]});
            // Submissions must pass preflight before approval or a durable receipt.
            if matches!(mode, Access::Write | Access::Ask) {
                if let Err(e) = preflight(call) {
                    let result = progress::normalize(json!({"error":e.to_string(),"status":"not_started"}));
                    let status = match text(&result["error_code"]) {
                        "invalid_arguments" | "binding_changed" => "参数未通过校验",
                        _ => "未提交",
                    };
                    record(&mut s, call, result);
                    s["once"] = Value::Null;
                    event(&mut s, "tool", &format!("{} · {status}", label(host, call)));
                    trace::mark(&mut s, start, 0, "执行前检查未通过，操作未提交。".into());
                    g.save(&s)?;
                    return Ok(true);
                }
            }
            if s["hide_pending"] == true && matches!(mode, Access::Write | Access::Ask) {
                record(&mut s, call, json!({"error":"权限已变化，未执行旧请求"}));
                g.save(&s)?;
                return Ok(true);
            }
            if s["pending"].is_array() && matches!(mode, Access::Write | Access::Ask) {
                s["once"] = Value::Null;
                record(
                    &mut s,
                    call,
                    json!({"error":"已收到新要求，本次操作未提交，请先处理新要求"}),
                );
                g.save(&s)?;
                return Ok(true);
            }
            if mode == Access::Ask
                || matches!(
                    name(call),
                    "wait_for_event" | "watch_session" | "refresh_agent"
                )
            {
                token["authority"] = host.authority()?
            }
            if mode == Access::Ask
                && !(s["once"]["call"] == *call
                    && s["once"]["revision"] == config["revision"]
                    && s["once"]["authority"] == token["authority"])
            {
                s["approval"] = token;
                s["state"] = json!("WaitingUser");
                event(&mut s, "status", &format!("等待单次授权 · {}", label(host, call)));
                g.save(&s)?;
                drop_job(g, id);
                return Ok(false);
            }
            if matches!(mode, Access::Write | Access::Ask) {
                if mode == Access::Ask {
                    token = s["once"].clone()
                }
                s["once"] = Value::Null;
                if matches!(name(call), "wait_for_event" | "watch_session") {
                    let result = parse(call).and_then(|args| {
                        ensure!(config["events"] == true, "等待条件未开启");
                        if name(call) == "watch_session" {
                            let condition = continuity::watch_condition(&s, &args, host)?;
                            let detail = continuity::detail(&condition, Some(host), None, None);
                            let wait = continuity::wait_record(
                                text(&token["ticket"]),
                                config["revision"].clone(),
                                token["authority"].clone(),
                                condition,
                                detail,
                            );
                            continuity::add_wait(&mut s, wait.clone())?;
                            event(
                                &mut s,
                                "status",
                                "已开始跟踪指定会话，结束、异常或需要输入时会通知你",
                            );
                            return Ok(continuity::registration_ack(&wait));
                        }
                        let note = continuity::note(&args)?;
                        if args["kind"] == "task" {
                            if let Some(existing) = continuity::update_task_wait_note(
                                &mut s,
                                &args["task"],
                                note.as_deref(),
                            ) {
                                return Ok(continuity::registration_ack(&existing));
                            }
                        }
                        let condition = continuity::condition(&args, host)?;
                        let detail = continuity::detail(&condition, Some(host), None, note.as_deref());
                        let wait = continuity::wait_record(
                            text(&token["ticket"]),
                            config["revision"].clone(),
                            token["authority"].clone(),
                            condition,
                            detail,
                        );
                        continuity::add_wait(&mut s, wait.clone())?;
                        Ok(continuity::registration_ack(&wait))
                    });
                    let result = result.unwrap_or_else(|e| json!({"error":e.to_string()}));
                    let op = label(host, call);
                    let failed = progress::failed(&result);
                    let result = progress::normalize(result);
                    let slot = s["answers"].as_array().map_or(0, Vec::len);
                    event(
                        &mut s,
                        "tool",
                        &format!("{op} · {}", if failed { "未执行或失败" } else { "已返回" }),
                    );
                    trace::mark(&mut s, slot, 0, trace::note(&op, &result));
                    record(&mut s, call, result);
                    g.save(&s)?;
                    return Ok(true);
                }
                if name(call) == "remember" {
                    let result = parse(call)
                        .and_then(|args| continuity::learn(&g.db, host, config, id, &args))
                        .unwrap_or_else(|e| json!({"error":e.to_string()}));
                    if result["saved"] == true {
                        event(&mut s, "status", "已学习一条记忆，可在「记忆」中修改")
                    }
                    record(&mut s, call, result);
                    g.save(&s)?;
                    return Ok(true);
                }
                s["inflight"] = token.clone();
                g.save(&s)?;
            }
            if name(call) == "refresh_agent"
                && mode == Access::Read
                && (calls.len() != 1 || s["pending"].is_array())
            {
                record(
                    &mut s,
                    call,
                    json!({"error":"收到新要求或同批还有其他操作，刷新未提交。请单独调用。"}),
                );
                g.save(&s)?;
                return Ok(true);
            }
            let end = if mode == Access::Read && name(call) != "refresh_agent" {
                start
                    + calls[start..]
                        .iter()
                        .take_while(|c| name(c) != "refresh_agent" && access(c) == Access::Read)
                        .count()
            } else {
                start + 1
            };
            (start, end, mode, token, count(&s, "retired_refs"))
        };
        let invoke = |call: &Value| -> Result<Value> {
            check(cancel)?;
            let f = name(call);
            ensure!(mode != Access::Deny, "未获授权，不能执行此操作或绕过限制");
            host.validate()?;
            // A read batch may mix direct tools, generic calls and local lookups.
            // Check every distinct operation, including the ones after the first.
            let (op, params) = if mode == Access::Read {
                match preflight(call) {
                    Ok(pair) => pair,
                    Err(e) => return Ok(json!({"error":e.to_string(),"status":"not_started"})),
                }
            } else {
                host.canonical(f, &parse(call)?)?
            };
            if f == "read_result" {
                let key = text(&params["ref"]);
                if retired > 0 {
                    ensure!(
                        key.strip_prefix('r')
                            .and_then(|v| v.parse::<u64>().ok())
                            .is_some_and(|n| n > retired),
                        "原结果授权已收紧，请按当前权限重新查询"
                    );
                }
                return self.read_result(id, &params, cap);
            }
            if f == "recall" {
                let g = self.lock()?;
                return continuity::recall(&g.db, config, &params);
            }
            host.call(&op, params.clone()).or_else(|error| {
                if matches!(mode, Access::Write | Access::Ask) {
                    if let Some(receipt) = host.recover(&op, &params) {
                        return Ok(receipt);
                    }
                }
                Err(error)
            })
        };
        // Coalesce only identical pure lookups within this contiguous read batch.
        // Keep one response per model call ID. Never coalesce submissions or approvals.
        let started = std::time::Instant::now();
        let results = thread::scope(|scope| {
            let mut jobs = vec![];
            let mut slots = vec![];
            let mut unique = HashMap::new();
            for c in &calls[start..end] {
                let f = name(c);
                if mode == Access::Read
                    && matches!(
                        f,
                        "list_capabilities"
                            | "describe_capability"
                            | "get_device_status"
                            | "list_devices"
                            | "list_projects"
                            | "read_result"
                            | "inspect_device"
                            | "inspect_agent"
                    )
                {
                    let key = (
                        f,
                        parse(c)
                            .ok()
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| text(&c["function"]["arguments"]).to_owned()),
                    );
                    if let Some(&slot) = unique.get(&key) {
                        slots.push(slot);
                        continue;
                    }
                    unique.insert(key, jobs.len());
                }
                slots.push(jobs.len());
                jobs.push(scope.spawn(move || invoke(c)));
            }
            let results = jobs
                .into_iter()
                .map(|j| {
                    j.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("工具异常")))
                        .map_err(|e| e.to_string())
                })
                .collect::<Vec<_>>();
            slots
                .into_iter()
                .map(|i| results[i].clone())
                .collect::<Vec<_>>()
        });
        let mut g = self.lock()?;
        check(cancel)?;
        let mut s = g.load(id)?;
        let tx = g.db.transaction()?;
        for (call, out) in calls[start..end].iter().zip(results) {
            let op = label(host, call);
            if matches!(mode, Access::Write | Access::Ask) {
                ensure!(s["inflight"] == token, "操作编号已失效");
                if let Err(e) = &out {
                    bail!("{op} 未取得确定回执，禁止重放。请核对原操作。{e}")
                }
                s["inflight"] = Value::Null;
            }
            let mut result = progress::normalize(out.unwrap_or_else(|e| json!({"error":e})));
            if let Some(Value::Array(images)) = result
                .as_object_mut()
                .and_then(|o| o.remove("_weviar_images"))
            {
                let mut sent = 0;
                if config["vision"] == true {
                    if !s["images"].is_array() {
                        s["images"] = json!([])
                    }
                    let pending = s["images"].as_array_mut().unwrap();
                    for image in images {
                        if pending.len() >= 2 {
                            break;
                        }
                        let mime = text(&image["mimeType"]);
                        let encoded = text(&image["data"]);
                        if !matches!(
                            mime,
                            "image/jpeg" | "image/png" | "image/gif" | "image/webp"
                        ) || encoded.len() > 2_800_000
                        {
                            continue;
                        }
                        pending.push(json!({"type":"image_url","image_url":{"url":format!("data:{mime};base64,{encoded}")}}));
                        sent += 1;
                    }
                }
                result["attached_images"] = json!(sent);
            }
            if op == "panel.local.mesh-join-request" && result["code"].is_string() {
                event(
                    &mut s,
                    "status",
                    &format!("本机申请码（只在面板显示）\n{}", text(&result["code"])),
                );
                result = json!({"generated":true,"message":"申请码已显示在用户面板"});
            }
            let status = if !progress::failed(&result) {
                "已返回"
            } else if result["status"] == "not_started" {
                "参数未通过校验"
            } else {
                "未执行或失败"
            };
            let task = result["task"].clone();
            if op == "task.record.get"
                && task.is_object()
                && host.task_observation(&task, &result).is_some()
            {
                continuity::remove_task_wait(&mut s, &task);
            }
            if op == "refresh_agent"
                && mode == Access::Read
                && result["accepted"] == true
                && result["condition"]["kind"] == "agent_ready"
                && config["events"] == true
            {
                if s["stopping"] == true {
                    result["wait_error"] = json!("用户正在停止，未登记等待");
                } else {
                    let mut condition = result["condition"].clone();
                    if condition["until"].is_null() {
                        condition["until"] = json!(continuity::now() + 45);
                    }
                    let detail = continuity::detail(&condition, Some(host), None, None);
                    let wait = continuity::wait_record(
                        text(&token["ticket"]),
                        config["revision"].clone(),
                        token["authority"].clone(),
                        condition,
                        detail,
                    );
                    match continuity::add_wait(&mut s, wait.clone()) {
                        Ok(()) => {
                            result["registered"] = json!(true);
                            result["wait"] = wait["ticket"].clone();
                            result["until"] = wait["condition"]["until"].clone();
                            result["detail"] = wait["detail"].clone();
                            event(&mut s, "status", "已请求刷新，等待服务就绪后验证会话读取");
                        }
                        Err(e) => result["wait_error"] = json!(e.to_string()),
                    }
                }
            }
            if matches!(
                op.as_str(),
                "storage.transfer.start"
                    | "agent.codex.submit"
                    | "terminal.background.start"
                    | "event.github.watch"
                    | "device.component.agent_cli"
                    | "task.record.respond"
            ) && task.is_object()
                && !progress::failed(&result)
                && host.task_observation(&task, &result).is_none()
                && config["events"] == true
                && host.can_follow_task()
            {
                if s["stopping"] == true {
                    result["wait_error"] = json!("用户正在停止，未登记等待");
                } else if let Some(existing) = continuity::find_task_wait(&s, &task) {
                    result["following"] = existing["ticket"].clone();
                } else {
                    let object = task_detail_object(host, &op, call, &result);
                    match continuity::push_task_wait(
                        &mut s,
                        host,
                        &config,
                        &token,
                        &task,
                        object.as_deref(),
                    ) {
                        Ok(wait) => result["following"] = wait["ticket"].clone(),
                        Err(e) => result["wait_error"] = json!(e.to_string()),
                    }
                }
            }
            let seq = event_count(&s) + 1;
            let note = trace::note(&op, &result);
            let reference = format!("r{seq}");
            evidence::observe(&mut s, &op, &mut result, seq);
            if name(call) != "read_result" {
                if let Some(truncated) = truncate_result(&result, cap, &reference) {
                    let body = result.to_string();
                    tx.execute(
                        "INSERT INTO results VALUES(?,?,?)",
                        params![id, reference, body],
                    )?;
                    result = truncated;
                }
            }
            event(&mut s, "tool", &format!("{op} · {status}"));
            let slot = s["answers"].as_array().map_or(0, Vec::len);
            trace::mark(
                &mut s,
                slot,
                started.elapsed().as_millis() as u64,
                note,
            );
            let latest = s["events"].as_array_mut().unwrap().last_mut().unwrap();
            if name(call) == "inspect_agent" {
                latest["finding"] = result["finding"].clone();
                latest["provider"] = result["provider"].clone();
            }
            if result["error_code"].is_string() {
                latest["error_code"] = result["error_code"].clone()
            }
            if result["device"].is_string() {
                latest["device"] = result["device"].clone()
            }
            if matches!(mode, Access::Write | Access::Ask) {
                latest["receipt"] =
                    json!({"ticket":token["ticket"],"task":task,"call_id":call["id"]});
            }
            record(&mut s, call, result);
        }
        if end == calls.len() {
            finish(&mut s);
            s["state"] = json!("Running")
        }
        Inner::persist(&tx, &s)?;
        tx.commit()?;
        Ok(true)
    }
}
pub(super) fn result_cap(budget: usize, calls: usize) -> usize {
    let batch = (budget / 4).min(24_000);
    (batch / calls.max(1)).clamp(500, 10_000)
}

fn truncate_result(result: &Value, cap: usize, reference: &str) -> Option<Value> {
    if context::estimate(result) <= cap {
        return None;
    }
    let body = result.to_string();
    let chars: Vec<char> = body.chars().collect();
    let total = chars.len();
    let preserved: Vec<(&str, Value)> = ["task", "error_code", "next_action", "following", "wait_error"]
        .iter()
        .filter_map(|key| {
            result
                .get(*key)
                .filter(|value| !value.is_null())
                .map(|value| (*key, value.clone()))
        })
        .collect();
    let error = result.get("error").filter(|value| !value.is_null()).map(|value| match value {
        Value::String(text) if text.chars().count() > 1000 => {
            json!(text.chars().take(1000).collect::<String>())
        }
        Value::String(_) => value.clone(),
        other => {
            let rendered = other.to_string();
            if rendered.chars().count() > 1000 {
                json!(rendered.chars().take(1000).collect::<String>())
            } else {
                other.clone()
            }
        }
    });
    let build = |keep: usize| -> Value {
        let head = keep * 7 / 10;
        let tail = keep - head;
        let omitted = total - head - tail;
        let mut preview = String::with_capacity(keep + 32);
        preview.extend(chars[..head].iter());
        preview.push_str(&format!("…已省略 {omitted} 字符…"));
        preview.extend(chars[total - tail..].iter());
        let mut out = json!({"ref":reference,"preview":preview,"chars":total});
        for (key, value) in &preserved {
            out[*key] = value.clone();
        }
        if let Some(error) = &error {
            out["error"] = error.clone();
        }
        out
    };
    let mut lo = 0usize;
    let mut hi = total;
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        if context::estimate(&build(mid)) <= cap {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Some(build(lo))
}

fn find_matches(body: &str, query: &str) -> (Vec<(usize, usize)>, usize) {
    let needle: Vec<char> = query.to_lowercase().chars().collect();
    if needle.is_empty() {
        return (vec![], 0);
    }
    let mut folded = Vec::new();
    for (index, ch) in body.chars().enumerate() {
        for lower in ch.to_lowercase() {
            folded.push((lower, index));
        }
    }
    let mut matches = Vec::new();
    let mut total = 0usize;
    let mut i = 0;
    while i + needle.len() <= folded.len() {
        if (0..needle.len()).all(|j| folded[i + j].0 == needle[j]) {
            if matches.len() < 20 {
                matches.push((folded[i].1, folded[i + needle.len() - 1].1 + 1));
            }
            total += 1;
            i += needle.len();
        } else {
            i += 1;
        }
    }
    (matches, total)
}

impl Runtime {
    fn read_result(&self, id: &str, args: &Value, cap: usize) -> Result<Value> {
        let g = self.lock()?;
        let body: String = g
            .db
            .query_row(
                "SELECT body FROM results WHERE session=? AND ref=?",
                params![id, text(&args["ref"])],
                |row| row.get(0),
            )
            .context("结果引用不存在，请使用本会话返回的 ref")?;
        let all: Vec<char> = body.chars().collect();
        let total = all.len();
        if let Some(query) = args.get("query").and_then(Value::as_str).filter(|q| !q.is_empty()) {
            let (found, total_matches) = find_matches(&body, query);
            let matches = found
                .into_iter()
                .map(|(start, end)| {
                    let from = start.saturating_sub(200);
                    let to = (end + 200).min(total);
                    let snippet: String = all[from..to].iter().collect();
                    json!({"at":start,"text":snippet})
                })
                .collect::<Vec<_>>();
            let response = |keep: usize| {
                json!({"query":query,"chars":total,"total":total_matches,"matches":matches[..keep].to_vec()})
            };
            let mut keep = matches.len();
            while keep > 0 && context::estimate(&response(keep)) > cap {
                keep -= 1;
            }
            return Ok(response(keep));
        }
        let offset = args
            .get("offset")
            .map(|x| x.as_u64().context("offset 必须是非负字符位置"))
            .transpose()?
            .unwrap_or(0);
        ensure!(offset <= i32::MAX as u64, "offset 超出范围");
        let offset = offset as usize;
        ensure!(offset <= total, "offset 超过结果字符数");
        let remaining = &all[offset..];
        let fits = |count: usize| -> bool {
            if count > remaining.len() {
                return false;
            }
            let text: String = remaining[..count].iter().collect();
            context::estimate(&json!({"text":text,"offset":offset,"chars":total})) <= cap
        };
        let mut lo = 0usize;
        let mut hi = remaining.len();
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            if fits(mid) {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let default_limit = lo;
        let limit = match args.get("limit") {
            Some(value) => {
                let requested = value.as_u64().context("limit 必须是非负字符数")? as usize;
                ensure!(requested > 0, "limit 必须为正整数");
                requested.min(default_limit.max(1))
            }
            None => default_limit,
        }
        .min(remaining.len());
        let text: String = remaining[..limit].iter().collect();
        let next = (offset + limit < total).then_some((offset + limit) as u64);
        Ok(json!({"text":text,"offset":offset,"chars":total,"next":next}))
    }
}

fn drop_job(mut g: std::sync::MutexGuard<'_, Inner>, id: &str) {
    g.jobs.remove(id);
}
