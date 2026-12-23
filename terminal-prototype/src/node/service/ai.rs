//! Panel-only entry. The model never receives a generic MCP dispatcher.
use super::*;
use weviar_agent::{Host, Runtime as Assistant};

const READS: &[&str] = &["list_devices", "get_device_status", "list_projects"];
mod settings;
struct PanelHost {
    node: Arc<Node>,
    devices: bool,
    projects: bool,
}
impl PanelHost {
    fn allows(&self, name: &str) -> bool {
        match name {
            "list_devices" | "get_device_status" => self.devices,
            "list_projects" => self.projects,
            _ => false,
        }
    }
    fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        ensure!(!self.node.exit.load(Ordering::Acquire), "节点正在停止");
        let reply = capabilities::rpc(
            &mut self.node.as_ref(),
            &json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
            &self.node.version,
        )
        .context("未收到能力响应")?;
        ensure!(
            reply["error"].is_null() && reply["result"]["isError"] != true,
            "能力调用失败"
        );
        Ok(reply["result"].clone())
    }
}
impl Host for PanelHost {
    fn tools(&self) -> Vec<Value> {
        if !self.devices && !self.projects {
            return vec![];
        }
        let Ok(list) = self.rpc("tools/list", json!({})) else {
            return vec![];
        };
        READS.iter().filter(|name|self.allows(name)).filter_map(|name|{
            let t=list["tools"].as_array()?.iter().find(|t|t["name"]==*name)?;
            Some(json!({"type":"function","function":{"name":name,"description":t["description"],"parameters":t["inputSchema"]}}))
        }).collect()
    }
    fn call(&self, name: &str, args: Value) -> Result<Value> {
        ensure!(self.allows(name), "未授权的工具");
        let result = self.rpc(
            "tools/call",
            json!({"name":name,"arguments":args,"_meta":{"wevia/resultMode":"structured"}}),
        )?;
        Ok(result
            .get("structuredContent")
            .unwrap_or(&result["content"])
            .clone())
    }
}
impl Node {
    pub(crate) fn ai_request(self: &Arc<Self>, v: &Value) -> Result<Value> {
        let op = v["op"].as_str().context("缺少中控操作。")?;
        let dir = self.state.join("ai");
        crate::node::private_directory(&dir)?;
        let path = dir.join("settings.json");
        let mut slot = self.ai.lock().map_err(|_| anyhow::anyhow!("中控不可用"))?;
        let mut config = Value::Null;
        let mut host = PanelHost {
            node: self.clone(),
            devices: false,
            projects: false,
        };
        if !matches!(op, "get" | "list" | "stop") {
            let settings = settings::Settings::load(&path)?;
            match op {
                "settings" => return Ok(settings.public()),
                "save" | "delete" => return settings.edit(&path, v),
                "models" | "probe" => {
                    drop(slot);
                    return settings.preview(v);
                }
                _ => {
                    if v.get("revision").is_some() {
                        settings.check(v)?
                    }
                    let profile = settings
                        .selected()
                        .context("请打开「API 设置」并保存一个模型配置。")?;
                    host.devices = profile.devices;
                    host.projects = profile.projects;
                    config = profile.config(op != "append")?;
                }
            }
        }
        if slot.is_none() {
            *slot = Some(Assistant::open(&dir.join("sessions.sqlite3"))?)
        }
        slot.as_ref().unwrap().request(v, Arc::new(host), config)
    }
}
