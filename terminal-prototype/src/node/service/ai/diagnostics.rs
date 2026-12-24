//! Private orchestration over the same account-bound operations as MCP.
//! The model cannot use a combined read to satisfy an "ask" grant.
use super::*;

fn normalize(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
pub(super) fn focus(rows: &[Value], input: &str) -> Option<String> {
    let clean = normalize(input);
    let mut targets = rows.iter().filter_map(|r| {
        let name = normalize(r["name"].as_str()?);
        let id = r["id"].as_str()?;
        if id != "local" && !(id.len() == 64 && id.bytes().all(|v| v.is_ascii_hexdigit())) {
            return None;
        }
        (input.contains(id) || (name.chars().count() >= 3 && clean.contains(&name))).then_some(id)
    });
    let first = targets.next()?;
    targets.next().is_none().then(|| first.to_owned())
}
pub(super) fn target(rows: &[Value], name: &str, allow_names: bool) -> Result<Value> {
    if let Some(row) = rows
        .iter()
        .find(|r| r["id"] == name || (name == "local" && r["local"] == true))
    {
        return Ok(row.clone());
    }
    let key = normalize(name);
    ensure!(allow_names && !key.is_empty(), "请指定完整设备 ID 或 local");
    let mut hits = rows
        .iter()
        .filter(|r| r["name"].as_str().is_some_and(|n| normalize(n) == key));
    let first = hits.next().context("没有找到指定设备，请核对设备名")?;
    ensure!(hits.next().is_none(), "设备名称不唯一，请使用完整设备 ID");
    Ok(first.clone())
}
fn supports(row: &Value, cap: &str) -> bool {
    row["capabilities"]
        .as_array()
        .is_some_and(|v| v.iter().any(|x| x == cap))
}
fn cap(provider: &str) -> Result<&'static str> {
    match provider {
        "claude" => Ok(capabilities::CLAUDE),
        "codex" => Ok("agent.codex.history.v1"),
        _ => bail!("请选择 claude 或 codex"),
    }
}
fn summary(row: &Value) -> Value {
    json!({"device":row["id"],"name":row["name"],"version":row["version"],"platform":row["platform"],
        "connection_state":row["connection_state"],"reachable":row["reachable"],"connection":row["connection"],
        "source":row["capability_source"],"checked_at":row["checked_at"]})
}
fn same_target(a: &Value, b: &Value) -> bool {
    ["id", "member", "incarnation", "ssh_account", "connection"]
        .iter()
        .all(|k| a[*k] == b[*k])
}
fn selected_project(list: &Value, wanted: Option<&str>) -> Result<Option<String>> {
    let rows = list["projects"].as_array().context("项目响应无效")?;
    let id = wanted.or_else(|| list["selected"].as_str());
    if let Some(id) = id {
        ensure!(
            rows.iter().any(|r| r["id"] == id),
            "该项目已不在当前设备的目录中"
        );
        return Ok(Some(id.to_owned()));
    }
    Ok(if rows.len() == 1 {
        rows[0]["id"].as_str().map(String::from)
    } else {
        None
    })
}
impl Policy {
    pub(super) fn allowed_read(&self, id: &str) -> bool {
        lookup(id).is_some_and(|r| self.mode(r) == Access::Read)
    }
    pub(super) fn can_inspect(&self, name: &str) -> bool {
        matches!(name, "inspect_device" | "inspect_agent" | "refresh_agent")
            && self.allowed_read("device.directory.get")
            && (name == "inspect_device" || self.allowed_read("agent.provider.list"))
            && (name != "refresh_agent" || self.allowed_read("agent.provider.refresh"))
    }
    pub(super) fn add_inspections(&self, tools: &mut Vec<Value>) {
        for (name,desc) in [
            ("inspect_device","汇总指定设备的连接、资源、Agent 和所选类型的近期任务，只查询已授权项目。"),
            ("inspect_agent","排查某台设备看不到 Claude 或 Codex 会话时首选。检查连接、安装、服务和历史能力，按权限实际读取选中项目的会话目录。"),
            ("refresh_agent","重新探测并等待指定 Agent 的历史能力就绪，再自动验证读取，默认最多等 45 秒。单独调用一次，不能用来安装软件。")
        ]{
            if !self.can_inspect(name){continue}
            let mut props=json!({"device":{"type":"string","description":"完整 ID、local 或唯一设备名，忽略大小写和连接符。"}});
            let mut required=vec!["device"];
            if name=="inspect_device"{
                if self.allowed_read("task.record.list"){
                    props["tasks"]=json!({"type":"string","enum":["codex","command","management","transfer","github"]})
                }
            }else{
                required.push("provider");
                props["provider"]=json!({"type":"string","enum":["claude","codex"]});
                props["project"]=json!({"type":"string","description":"可选的 Claude 原生项目 id，取 session_ref.id，不是织域项目或目录 ID。省略使用已选项目"});
            }
            tools.push(json!({"type":"function","function":{"name":name,"description":desc,"parameters":{"type":"object","properties":props,"required":required,"additionalProperties":false}}}))
        }
    }
    // Pin every constituent call to the same execution account and connection.
}
impl PanelHost {
    pub(super) fn inspect_read(&self, row: &Value, id: &str, mut args: Value) -> Result<Value> {
        ensure!(self.allowed_read(id), "需要单独授权 {id}");
        self.validate()?;
        let device = row["id"].as_str().context("无效设备")?;
        ensure!(
            same_target(row, &self.device(device)?),
            "设备连接或账户已变化"
        );
        if id == "task.record.list" {
            args["owner_device"] = json!(device)
        } else {
            args["device"] = json!(device)
        }
        if row["local"] != true {
            ensure!(row["connection"].is_string(), "目标没有已核验的连接");
            args["connection"] = row["connection"].clone();
        }
        let result = self.execute(id, &args)?;
        self.validate()?;
        ensure!(
            same_target(row, &self.device(device)?),
            "设备连接或账户已变化，已丢弃旧结果"
        );
        Ok(result)
    }
    pub(super) fn inspect(&self, name: &str, args: &Value) -> Result<Value> {
        let device = args["device"].as_str().context("缺少目标设备")?;
        let row = target(
            &mcp::snapshot(&self.node)?,
            device,
            self.allowed_read("device.directory.list"),
        )?;
        let mut result = summary(&row);
        if row["reachable"] != true {
            result["finding"] = json!("device_unreachable");
            result["next"] = json!("连接未确认，不能据此判断会话已删除。可等待设备上线。");
            return Ok(result);
        }
        if name == "inspect_device" {
            result["resources"] = row["resources"].clone();
            if self.allowed_read("agent.provider.list") {
                result["agents"] = match self.inspect_read(&row, "agent.provider.list", json!({})) {
                    Ok(v) => v["agents"].clone(),
                    Err(e) => json!({"error":e.to_string()}),
                };
            }
            if let Some(kind) = args["tasks"].as_str() {
                let page =
                    self.inspect_read(&row, "task.record.list", json!({"kind":kind,"limit":8}))?;
                let tasks: Vec<_> = page["tasks"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|r| json!({"task":r["task"],"phase":r["phase"]}))
                    .collect();
                result["tasks"] =
                    json!({"items":tasks,"total":page["total"],"next_cursor":page["next_cursor"]})
            }
            return Ok(result);
        }
        let provider = args["provider"].as_str().context("缺少 Agent 类型")?;
        let capability = cap(provider)?;
        let project = args["project"].as_str();
        if name == "refresh_agent" {
            let mut condition=self.bind_agent(&json!({"kind":"agent_ready","provider":provider,"device":row["id"],"project":project}))?;
            if row["local"] != true {
                condition["previous_check"] = row["checked_at"].clone()
            }
            ensure!(
                self.inspect_read(&row, "agent.provider.refresh", json!({}))?["accepted"] == true,
                "设备尚未确认受理刷新"
            );
            return Ok(json!({"accepted":true,"condition":condition}));
        }
        let reported = supports(&row, capability);
        result["provider"] = json!(provider);
        result["reported"] = json!(reported);
        let providers = self.inspect_read(&row, "agent.provider.list", json!({}))?;
        let key = if provider == "claude" {
            "claude-code"
        } else {
            "codex"
        };
        let agent = providers["agents"]
            .as_array()
            .and_then(|a| a.iter().find(|p| p["id"] == key))
            .context("目标未返回该 Agent 状态")?;
        result["agent"] = json!({"installed":agent["installed"],"version":agent["version"],"ready":agent["ready"],
            "diagnostic":agent["diagnostic"],"sdk":agent["sdk"]});
        if !reported {
            result["finding"] = json!("capability_not_reported");
            result["required_capability"] = json!(capability);
            result["next"]=json!("先说明此设备未公布会话能力，不能推断会话丢失。若需要恢复，使用已授权的刷新并验证，避免直接重复读取。");
            return Ok(result);
        }
        let query = if provider == "claude" {
            if !self.allowed_read("agent.claude.projects") {
                result["finding"] = json!("project_read_not_granted");
                return Ok(result);
            }
            let list = self.inspect_read(&row, "agent.claude.projects", json!({}))?;
            result["project_count"] = json!(list["projects"].as_array().map(Vec::len));
            let Some(id) = selected_project(&list, project)? else {
                result["finding"] = json!("no_project_selected");
                return Ok(result);
            };
            result["project"] = json!(id);
            ("agent.claude.sessions", json!({"id":id,"refresh":false}))
        } else {
            ("agent.codex.sessions", json!({"limit":10}))
        };
        if !self.allowed_read(query.0) {
            result["finding"] = json!("session_read_not_granted");
            return Ok(result);
        }
        match self.inspect_read(&row, query.0, query.1) {
            Ok(page) => {
                let sessions = page["sessions"].as_array().context("设备未返回会话目录")?;
                result["sessions_on_page"] = json!(sessions.len());
                result["more"] = json!(!page["next_cursor"].is_null());
                result["warning"] = page["warning"].clone();
                result["finding"] = json!("session_list_read");
            }
            Err(e) => {
                let now = self.device(row["id"].as_str().unwrap())?;
                ensure!(same_target(&row, &now), "设备已变化，请重新核对原目标");
                result["reported_after"] = json!(supports(&now, capability));
                result["finding"] = json!("session_read_failed");
                result["error"] = json!(e.to_string());
            }
        }
        Ok(result)
    }

    pub(super) fn bind_agent(&self, args: &Value) -> Result<Value> {
        ensure!(
            self.can_inspect("inspect_agent"),
            "等待 Agent 需要持续的设备与 Agent 状态查询权限"
        );
        let device = args["device"].as_str().context("缺少设备 ID")?;
        cap(args["provider"].as_str().context("缺少 Agent 类型")?)?;
        let mut c = args.clone();
        c["identity"] = self.bound(device)?;
        Ok(c)
    }

    pub(super) fn agent_ready(&self, c: &Value) -> Result<Option<Value>> {
        let row = self.device(c["device"].as_str().context("缺少目标设备")?)?;
        let fresh = if row["local"] == true {
            !self.node.agents.manual_refresh_in_progress()
                && (c["provider"] != "claude" || !self.node.claude.manual_refresh_in_progress())
        } else {
            row["capability_source"] == "verified_probe"
                && (c.get("previous_check").is_none() || row["checked_at"] != c["previous_check"])
        };
        let ready = fresh
            && row["reachable"] == true
            && supports(
                &row,
                cap(c["provider"].as_str().context("缺少 Agent 类型")?)?,
            );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        if !ready && c["until"].as_u64().is_some_and(|t| t > now) {
            return Ok(None);
        }
        if !ready {
            return Ok(Some(
                json!({"finding":"agent_wait_timeout","device":c["device"],"provider":c["provider"],"reported":false,"next":"等待超时，报告最后可验证的事实，不要重复刷新。"}),
            ));
        }
        let mut result = self
            .inspect("inspect_agent", c)
            .unwrap_or_else(|e| json!({"error":e.to_string()}));
        result["verified_after_wait"] = json!(result["finding"] == "session_list_read");
        Ok(Some(result))
    }
}
