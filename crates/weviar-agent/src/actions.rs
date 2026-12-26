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
pub(super) fn settle_wait(s: &mut Value, wait: &Value, observation: Value) -> Result<()> {
    if wait["follow_task"] == true {
        // The submission is already durably answered. Append the observation
        // to that same result so a restart cannot dispatch the task again.
        let prior = s["answers"]
            .as_array_mut()
            .and_then(|a| a.last_mut())
            .context("缺少原任务的受理记录")?;
        ensure!(
            prior["tool_call_id"] == wait["call"]["id"],
            "等待对象与原调用不匹配"
        );
        let mut result: Value = serde_json::from_str(text(&prior["content"]))?;
        result["observation"] = observation;
        prior["content"] = json!(result.to_string());
    } else {
        record(s, &wait["call"], observation);
    }
    Ok(())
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
    if s["tracking"] == "watching" {
        s["tracking"] = json!("interrupted")
    }
    for key in ["approval", "once", "wait", "images"] {
        s[key] = Value::Null
    }
}
fn finish(s: &mut Value) {
    if let Value::Array(answers) = s["answers"].take() {
        if s["hide_pending"] != true {
            progress::complete(s, &answers);
        }
        s["messages"].as_array_mut().unwrap().extend(answers);
        if s["hide_pending"].take() == true {
            s["private_before"] = json!(s["messages"].as_array().unwrap().len());
            s["retired_refs"] = json!(s["events"].as_array().unwrap().len());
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
pub(super) fn label(call: &Value) -> String {
    let f = name(call);
    if f == "call_capability" {
        return parse(call)
            .ok()
            .and_then(|args| args["id"].as_str().map(String::from))
            .unwrap_or_default();
    }
    f.into()
}

// Allocate missing business identifiers once, before approval or execution.
// A response-to-question ID and an existing caller-supplied ID must never be replaced.
pub(super) fn assign_requests(db: &Connection, message: &mut Value) -> Result<()> {
    for call in message
        .get_mut("tool_calls")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if name(call) != "call_capability" {
            continue;
        }
        let Ok(mut args) = parse(call) else { continue };
        let length = match text(&args["id"]) {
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
        if args["arguments"].is_object() && args["arguments"].get("request_id").is_none() {
            let rid: String =
                db.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))?;
            args["arguments"]["request_id"] = json!(&rid[..length]);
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
        let page = (budget / (calls.len() * 12)).clamp(80, 2000);
        let access = |call: &Value| {
            if !tools.iter().any(|t| t["function"]["name"] == name(call)) {
                return Access::Deny;
            }
            match name(call) {
                "read_result" | "list_capabilities" | "describe_capability" => Access::Read,
                "wait_for_event" | "watch_session" | "remember" => Access::Write,
                f => parse(call).map_or(Access::Deny, |args| host.access(f, &args)),
            }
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
            let mut token = json!({"ticket":ticket,"call":call,"operation":label(call),"revision":config["revision"]});
            if mode != Access::Deny && name(call) == "call_capability" {
                if let Err(e) = parse(call).and_then(|args| {
                    if args["follow_task"] == true {
                        ensure!(
                            config["events"] == true && calls.len() == 1,
                            "需单独提交要等待的任务，并启用事件等待"
                        );
                        token["authority"] = host.authority()?;
                    }
                    host.preflight(name(call), &args)
                }) {
                    record(
                        &mut s,
                        call,
                        json!({"error":e.to_string(),"status":"not_started"}),
                    );
                    s["once"] = Value::Null;
                    event(&mut s, "tool", &format!("{} · 参数未通过校验", label(call)));
                    let seq = s["events"].as_array().unwrap().len();
                    trace::mark(&mut s, seq, start, 0, "参数未通过校验，操作未提交".into());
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
                event(&mut s, "status", &format!("等待单次授权 · {}", label(call)));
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
                    if calls.len() != 1 {
                        record(
                            &mut s,
                            call,
                            json!({"error":"等待必须是本次响应的最后一个操作，请单独调用"}),
                        );
                        g.save(&s)?;
                        return Ok(true);
                    }
                    match parse(call).and_then(|args| {
                        if name(call) == "watch_session" {
                            continuity::watch(&s, &args, host, token.clone())
                        } else {
                            continuity::wait(&args, host, token.clone())
                        }
                    }) {
                        Ok(wait) => {
                            if name(call) == "watch_session" {
                                s["tracking"] = json!("watching");
                                event(
                                    &mut s,
                                    "status",
                                    "已开始跟踪指定会话，结束、异常或需要输入时会通知你",
                                );
                            }
                            s["wait"] = wait;
                            s["state"] = json!("WaitingEvent");
                            event(&mut s, "status", "已登记等待条件，期间不调用模型");
                            g.save(&s)?;
                            drop_job(g, id);
                            return Ok(false);
                        }
                        Err(e) => {
                            record(&mut s, call, json!({"error":e.to_string()}));
                            g.save(&s)?;
                            return Ok(true);
                        }
                    }
                }
                if name(call) == "remember" {
                    let result = parse(call)
                        .and_then(|args| continuity::learn(&g.db, config, id, &args))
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
            let args = parse(call)?;
            ensure!(mode != Access::Deny, "未获授权，不能执行此操作或绕过限制");
            if f == "read_result" {
                let key = text(&args["ref"]);
                if retired > 0 {
                    ensure!(
                        key.strip_prefix('r')
                            .and_then(|v| v.parse::<u64>().ok())
                            .is_some_and(|n| n > retired),
                        "原结果授权已收紧，请按当前权限重新查询"
                    );
                }
                let g = self.lock()?;
                let offset = args
                    .get("offset")
                    .map(|x| x.as_u64().context("offset 必须是非负字符位置"))
                    .transpose()?
                    .unwrap_or(0);
                ensure!(offset <= i32::MAX as u64, "offset 超出范围");
                let (row,total):(String,u64)=g.db.query_row(
                    "SELECT substr(body,?,?),length(body) FROM results WHERE session=? AND ref=?",
                    params![offset + 1, page, id, text(&args["ref"])],
                    |r| Ok((r.get(0)?,r.get(1)?)),
                ).context("结果引用不存在，请使用本会话返回的 ref")?;
                ensure!(offset <= total, "offset 超过结果字符数");
                let next = (offset + (page as u64) < total).then_some(offset + page as u64);
                return Ok(json!({"text":row,"offset":offset,"chars":total,"next":next}));
            }
            host.validate()?;
            host.call(f, args.clone()).or_else(|error| {
                if matches!(mode, Access::Write | Access::Ask) {
                    if let Some(receipt) = host.recover(f, &args) {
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
        if name(&calls[start]) == "refresh_agent" && mode == Access::Read {
            if let Ok(response) = &results[0] {
                if response["accepted"] == true
                    && response["condition"]["kind"] == "agent_ready"
                    && !s["pending"].is_array()
                {
                    let mut wait = token;
                    wait["condition"] = response["condition"].clone();
                    wait["condition"]["until"] = json!(continuity::now() + 45);
                    s["wait"] = wait;
                    s["state"] = json!("WaitingEvent");
                    event(&mut s, "status", "已请求刷新，等待服务就绪后验证会话读取");
                    g.save(&s)?;
                    drop_job(g, id);
                    return Ok(false);
                }
            }
        }
        let tx = g.db.transaction()?;
        for (call, out) in calls[start..end].iter().zip(results) {
            let op = label(call);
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
            } else {
                "未执行或失败"
            };
            let task = result["task"].clone();
            let seq = s["events"].as_array().unwrap().len() + 1;
            let note = trace::note(&op, &result);
            let reference = format!("r{seq}");
            let brief = evidence::observe(&mut s, &op, &mut result, seq);
            let body = result.to_string();
            let archive = matches!(
                op.as_str(),
                "get_device_status"
                    | "device.directory.get"
                    | "list_devices"
                    | "device.directory.list"
                    | "inspect_device"
                    | "describe_capability"
                    | "device.logs.read"
            );
            if body.len() > page * 4 && name(call) != "read_result" {
                tx.execute(
                    "INSERT INTO results VALUES(?,?,?)",
                    params![id, reference, body],
                )?;
                let chars = body.chars().count();
                let error_code = result["error_code"].clone();
                let next_action = result["next_action"].clone();
                result = json!({"ref":reference,"preview":body.chars().take(page).collect::<String>(),"bytes":body.len(),"chars":chars,
                    "next":(chars>page).then_some(page),"task":task});
                if let Some(view) = brief.filter(|v| v.to_string().len() <= page * 4) {
                    result.as_object_mut().unwrap().remove("preview");
                    result["summary"] = view;
                    result["next"] = json!(0);
                } else {
                    evidence::cover(&mut s, &reference, 0, chars.min(page) as u64);
                }
                if error_code.is_string() {
                    result["error"] = json!("操作未成功，详细信息见预览");
                    result["error_code"] = error_code;
                    result["next_action"] = next_action;
                }
            } else if archive
                && body.len() > 1200
                && result.is_object()
                && !progress::failed(&result)
            {
                tx.execute(
                    "INSERT INTO results VALUES(?,?,?)",
                    params![id, reference, body],
                )?;
                evidence::cover(&mut s, &reference, 0, body.chars().count() as u64);
                result["result_ref"] = json!(reference);
            }
            if op == "read_result" && result["text"].is_string() {
                let args = parse(call)?;
                let offset = count(&result, "offset");
                let fresh = evidence::cover(
                    &mut s,
                    text(&args["ref"]),
                    offset,
                    offset + text(&result["text"]).chars().count() as u64,
                );
                if !fresh {
                    result["already_read"] = json!(true);
                    result["next_action"] =
                        json!("此范围已读过。请用已有事实，必要时查询最新状态。");
                }
            }
            event(&mut s, "tool", &format!("{op} · {status}"));
            let slot = s["answers"].as_array().map_or(0, Vec::len);
            trace::mark(
                &mut s,
                seq,
                slot,
                started.elapsed().as_millis() as u64,
                note,
            );
            if name(call) == "inspect_agent" {
                s["events"][seq - 1]["finding"] = result["finding"].clone();
                s["events"][seq - 1]["provider"] = result["provider"].clone();
            }
            if result["error_code"].is_string() {
                s["events"][seq - 1]["error_code"] = result["error_code"].clone()
            }
            if result["device"].is_string() {
                s["events"][seq - 1]["device"] = result["device"].clone()
            }
            if matches!(mode, Access::Write | Access::Ask) {
                s["events"][seq - 1]["receipt"] =
                    json!({"ticket":token["ticket"],"task":task,"call_id":call["id"]});
            }
            if mode != Access::Deny
                && name(call) == "call_capability"
                && task.is_object()
                && !progress::failed(&result)
                && !s["pending"].is_array()
                && s["stopping"] != true
                && parse(call).is_ok_and(|args| args["follow_task"] == true)
            {
                match continuity::wait(&json!({"kind":"task","task":task}), host, token.clone()) {
                    Ok(mut wait) => {
                        wait["follow_task"] = json!(true);
                        s["wait"] = wait;
                        s["state"] = json!("WaitingEvent");
                        event(&mut s, "status", "任务已受理，正在按原任务等待结果");
                    }
                    Err(e) => result["wait_error"] = json!(e.to_string()),
                }
            }
            record(&mut s, call, result);
        }
        let waiting = s["state"] == "WaitingEvent";
        if end == calls.len() && !waiting {
            finish(&mut s);
            s["state"] = json!("Running")
        }
        tx.execute(
            "UPDATE sessions SET body=? WHERE id=?",
            params![s.to_string(), id],
        )?;
        tx.commit()?;
        if waiting {
            drop_job(g, id)
        }
        Ok(!waiting)
    }
}
fn drop_job(mut g: std::sync::MutexGuard<'_, Inner>, id: &str) {
    g.jobs.remove(id);
}
