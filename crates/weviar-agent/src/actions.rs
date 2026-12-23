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
        .push(json!({"role":"tool","tool_call_id":call["id"],"content":result.to_string()}));
}
pub(super) fn abandon(s: &mut Value) {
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
fn finish(s: &mut Value) {
    if let Value::Array(answers) = s["answers"].take() {
        s["messages"].as_array_mut().unwrap().extend(answers)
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
fn label(call: &Value) -> String {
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
                "wait_for_event" | "remember" => Access::Write,
                f => parse(call).map_or(Access::Deny, |args| host.access(f, &args)),
            }
        };
        let (start, end, mode, token) = {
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
                if let Err(e) = parse(call).and_then(|args| host.preflight(name(call), &args)) {
                    record(
                        &mut s,
                        call,
                        json!({"error":e.to_string(),"status":"not_started"}),
                    );
                    s["once"] = Value::Null;
                    event(&mut s, "tool", &format!("{} · 参数未通过校验", label(call)));
                    g.save(&s)?;
                    return Ok(true);
                }
            }
            if mode == Access::Ask || name(call) == "wait_for_event" {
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
                if s["pending"].is_array() {
                    record(
                        &mut s,
                        call,
                        json!({"error":"已收到新要求，本次操作未提交，请先处理新要求"}),
                    );
                    g.save(&s)?;
                    return Ok(true);
                }
                if name(call) == "wait_for_event" {
                    if start + 1 != calls.len() {
                        record(
                            &mut s,
                            call,
                            json!({"error":"等待必须是本次响应的最后一个操作，请单独调用"}),
                        );
                        g.save(&s)?;
                        return Ok(true);
                    }
                    match parse(call).and_then(|args| continuity::wait(&args, host, token.clone()))
                    {
                        Ok(wait) => {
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
            let end = if mode == Access::Read {
                start
                    + calls[start..]
                        .iter()
                        .take_while(|c| access(c) == Access::Read)
                        .count()
            } else {
                start + 1
            };
            (start, end, mode, token)
        };
        let invoke = |call: &Value| -> Result<Value> {
            check(cancel)?;
            let f = name(call);
            let args = parse(call)?;
            ensure!(mode != Access::Deny, "未获授权，不能执行此操作或绕过限制");
            if f == "read_result" {
                let g = self.lock()?;
                let offset = count(&args, "offset").min(i32::MAX as u64);
                let row: String = g.db.query_row(
                    "SELECT substr(body,?,?) FROM results WHERE session=? AND ref=?",
                    params![offset + 1, page, id, text(&args["ref"])],
                    |r| r.get(0),
                )?;
                let next = (row.chars().count() == page).then_some(offset + page as u64);
                return Ok(json!({"text":row,"next":next}));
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
        let results = thread::scope(|scope| {
            let jobs = calls[start..end]
                .iter()
                .map(|c| scope.spawn(move || invoke(c)))
                .collect::<Vec<_>>();
            jobs.into_iter()
                .map(|j| {
                    j.join()
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("工具异常")))
                })
                .collect::<Vec<_>>()
        });
        let mut g = self.lock()?;
        check(cancel)?;
        let mut s = g.load(id)?;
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
            let mut result = out.unwrap_or_else(|e| json!({"error":e.to_string()}));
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
            let status = if result.get("error").is_none() {
                "已返回"
            } else {
                "未执行或失败"
            };
            let task = result["task"].clone();
            let seq = s["events"].as_array().unwrap().len() + 1;
            let reference = format!("r{seq}");
            let body = result.to_string();
            if body.len() > page * 4 && name(call) != "read_result" {
                tx.execute(
                    "INSERT INTO results VALUES(?,?,?)",
                    params![id, reference, body],
                )?;
                result = json!({"ref":reference,"preview":body.chars().take(page).collect::<String>(),"bytes":body.len(),"task":task});
            }
            event(&mut s, "tool", &format!("{op} · {status}"));
            if matches!(mode, Access::Write | Access::Ask) {
                s["events"][seq - 1]["receipt"] =
                    json!({"ticket":token["ticket"],"task":task,"call_id":call["id"]});
            }
            record(&mut s, call, result);
        }
        if end == calls.len() {
            finish(&mut s);
            s["state"] = json!("Running")
        }
        tx.execute(
            "UPDATE sessions SET body=? WHERE id=?",
            params![s.to_string(), id],
        )?;
        tx.commit()?;
        Ok(true)
    }
}
fn drop_job(mut g: std::sync::MutexGuard<'_, Inner>, id: &str) {
    g.jobs.remove(id);
}
