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
        emit: &mut dyn FnMut(&str),
    ) -> Result<Value> {
        let mut candidates = host.candidates();
        if config["prefer_remote"] == true {
            candidates.push(String::new())
        } else {
            candidates.insert(0, String::new())
        }
        let mut error = None;
        for worker in candidates {
            host.validate()?;
            let stamp = {
                let mut inner = self.lock()?;
                check(cancel)?;
                let mut s = inner.load(id)?;
                if error.is_some() {
                    ensure!(count(&s, "attempts") < 32, "已达到请求次数上限");
                    ensure!(
                        !s["pending"].is_array(),
                        "已收到新要求，请恢复后按新要求继续"
                    );
                    s["attempts"] = json!(count(&s, "attempts") + 1);
                    event(&mut s, "status", "推理连接中断，从已确认进度切换推理设备");
                    inner.jobs.get_mut(id).unwrap().draft.clear();
                }
                let epoch = count(&s, "epoch") + 1;
                s["epoch"] = json!(epoch);
                let stamp = json!({"session":id,"turn":s["turn"],"generation":s["generation"],"epoch":epoch,"attempt":s["attempts"],"input":s["checkpoint"]["through"]});
                s["route"] = json!({"worker":worker,"epoch":epoch});
                inner.save(&s)?;
                stamp
            };
            let request = Inference {
                config,
                messages,
                tools,
                stamp: &stamp,
                cancel,
            };
            let result = if worker.is_empty() {
                provider::generate(config, messages, tools, cancel, emit)
            } else {
                host.remote(&worker, &request, emit)
            };
            check(cancel)?;
            match result {
                Ok(response) => {
                    let s = self.lock()?.load(id)?;
                    ensure!(
                        s["epoch"] == stamp["epoch"] && s["generation"] == stamp["generation"],
                        "旧代次结果已丢弃"
                    );
                    return Ok(response);
                }
                Err(e) if !worker.is_empty() || e.to_string().starts_with("retry:") => {
                    error = Some(e)
                }
                Err(e) => return Err(e),
            }
        }
        Err(error.context("没有可用的推理设备")?)
    }
}
