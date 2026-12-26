use super::*;

impl Runtime {
    pub(super) fn infer(
        &self,
        id: &str,
        config: &Value,
        messages: &[Value],
        tools: &[Value],
        cancel: &AtomicBool,
        host: &dyn Host,
        mut checkpoint: Option<(i64, Value, Value)>,
        emit: &mut dyn FnMut(&str),
    ) -> Result<Option<Value>> {
        let mut candidates = host.candidates();
        if config["remote_only"] == true {
            ensure!(
                !candidates.is_empty(),
                "没有可用的持钥设备，请检查设备是否在线并刷新共享配置"
            );
        } else if config["prefer_remote"] == true {
            candidates.push(String::new())
        } else {
            candidates.insert(0, String::new())
        }
        let mut error = None;
        for worker in candidates {
            host.validate()?;
            let (stamp, closing, repair, reasoning, version) = {
                let mut inner = self.lock()?;
                check(cancel)?;
                // Only the same snapshot may publish a prepared prompt. A
                // concurrent append or a new summary requires rebuilding it.
                let mut s = if let Some((version, mut s, prepared)) = checkpoint.take() {
                    if inner.version(id)? != version {
                        return Ok(None);
                    }
                    s["state"] = json!("WaitingModel");
                    if prepared["compacted"] == true && s["compact_at"] != json!(messages.len()) {
                        event(&mut s, "status", "上下文已精简，原始记录保留");
                        s["compact_at"] = json!(messages.len());
                    }
                    s["checkpoint"] = json!({"through":s["messages"].as_array().unwrap().len(),
                        "estimate":prepared["estimate"],"compacted":prepared["compacted"],"model":config["model"]});
                    inner.jobs.get_mut(id).unwrap().draft.clear();
                    s
                } else {
                    inner.load(id)?
                };
                budget::check_turn(&s)?;
                let summary = tools.is_empty();
                if summary {
                    ensure!(budget::can_summarize(&s, config), "保留最后的回答机会");
                    s["summaries"] = json!(1);
                }
                let reason = if summary {
                    None
                } else if s["progress"]["close"] == true {
                    Some("no_progress")
                } else {
                    budget::closing(&s, config, messages, tools)
                };
                if reason.is_some()
                    && s["closing"].is_null()
                    && s["answer_only"] != true
                    && s["repair_answer"] != true
                {
                    let note = if reason == Some("no_progress") {
                        "连续调查没有取得进展，正在根据已有证据回答"
                    } else {
                        "接近本轮预算上限，正在根据已有结果回答"
                    };
                    event(&mut s, "status", note);
                }
                if !summary {
                    s["closing"] = json!(reason);
                }
                if error.is_some() {
                    ensure!(
                        !s["pending"].is_array(),
                        "已收到新要求，请恢复后按新要求继续"
                    );
                    event(&mut s, "status", "推理连接中断，从已确认进度切换推理设备");
                    inner.jobs.get_mut(id).unwrap().draft.clear();
                }
                s["attempts"] = json!(count(&s, "attempts") + 1);
                let epoch = count(&s, "epoch") + 1;
                s["epoch"] = json!(epoch);
                let stamp = json!({"session":id,"turn":s["turn"],"generation":s["generation"],"epoch":epoch,"attempt":s["attempts"],"input":s["checkpoint"]["through"]});
                s["route"] = json!({"worker":worker,"epoch":epoch});
                let reasoning = text(&s["reasoning"]).to_owned();
                inner.save(&s)?;
                (stamp, reason.is_some(), s["repair_answer"] == true, reasoning, inner.version(id)?)
            };
            let prompt = closing.then(|| {
                let mut p = budget::answer_prompt(host, messages);
                if repair {
                    p[0]["content"] = json!(format!("{}\n上次没有得到有效答复。仅用自然语言写下已确认的发现及未解决的问题，不要生成任何操作语法。", text(&p[0]["content"])));
                }
                p
            });
            let raw: &[Value] = match &prompt {
                Some(p) => p,
                None => messages,
            };
            let tools = if closing { &[][..] } else { tools };
            let mut limited;
            let config = if repair {
                limited = config.clone();
                limited["max_tokens"] = json!(count(config, "max_tokens").min(2048));
                &limited
            } else {
                config
            };
            let mode = if closing { "omit" } else { reasoning.as_str() };
            let model = context::model_messages(raw, &worker, mode);
            let request = Inference {
                config,
                messages: &model,
                tools,
                stamp: &stamp,
                cancel,
            };
            let result = if worker.is_empty() {
                provider::generate(config, &model, tools, cancel, emit)
            } else {
                host.remote(&worker, &request, emit)
            };
            check(cancel)?;
            match result {
                Ok(mut response) => {
                    let adjusted = response
                        .as_object_mut()
                        .and_then(|o| o.remove("reasoning_adjusted"))
                        .and_then(|v| v.as_str().map(String::from));
                    let g = self.lock()?;
                    check(cancel)?;
                    if adjusted.is_some() || g.version(id)? != version {
                        let mut s = g.load(id)?;
                        ensure!(
                            s["epoch"] == stamp["epoch"] && s["generation"] == stamp["generation"],
                            "旧代次结果已丢弃"
                        );
                        if let Some(mode) = adjusted {
                            s["reasoning"] = json!(mode);
                            s["attempts"] = json!(count(&s, "attempts") + 1);
                            g.save(&s)?;
                        }
                    }
                    drop(g);
                    if let Some(message) = response["message"].as_object_mut() {
                        message.insert("_worker".into(), json!(worker));
                    }
                    return Ok(Some(response));
                }
                Err(e) if e.to_string().starts_with("overflow:") => return Err(e),
                Err(e) if !worker.is_empty() || e.to_string().starts_with("retry:") => {
                    error = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(error.context("没有可用的推理设备")?)
    }
}
