//! Panel-only entry. The model never receives a generic MCP dispatcher.
use super::*;
use weviar_agent::{Host, Runtime as Assistant};

const READS: &[&str] = &["list_devices", "get_device_status", "list_projects"];
struct PanelHost(Arc<Node>);
impl PanelHost {
    fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        ensure!(!self.0.exit.load(Ordering::Acquire), "节点正在停止");
        let reply = capabilities::rpc(
            &mut self.0.as_ref(),
            &json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
            &self.0.version,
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
        if std::env::var("WEVIA_AI_READS").as_deref() != Ok("1") {
            return vec![];
        }
        let Ok(list) = self.rpc("tools/list", json!({})) else {
            return vec![];
        };
        READS.iter().filter_map(|name|{
            let t=list["tools"].as_array()?.iter().find(|t|t["name"]==*name)?;
            Some(json!({"type":"function","function":{"name":name,"description":t["description"],"parameters":t["inputSchema"]}}))
        }).collect()
    }
    fn call(&self, name: &str, args: Value) -> Result<Value> {
        ensure!(
            READS.contains(&name) && std::env::var("WEVIA_AI_READS").as_deref() == Ok("1"),
            "未授权的工具"
        );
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
        let rt = {
            let mut slot = self.ai.lock().map_err(|_| anyhow::anyhow!("中控不可用"))?;
            if slot.is_none() {
                let dir = self.state.join("ai");
                crate::node::private_directory(&dir)?;
                *slot = Some(Assistant::open(&dir.join("sessions.sqlite3"))?);
            }
            slot.clone().unwrap()
        };
        let setting = |key: &str| std::env::var(key).unwrap_or_default();
        let key_path = setting("WEVIA_AI_KEY_FILE");
        let key = if matches!(v["op"].as_str(), Some("start" | "correct" | "resume"))
            && !key_path.is_empty()
        {
            fs::read_to_string(&key_path)
                .context("无法读取节点账户的模型密钥文件")?
                .trim()
                .to_owned()
        } else {
            String::new()
        };
        let window = setting("WEVIA_AI_WINDOW")
            .parse::<usize>()
            .unwrap_or(32768)
            .clamp(4096, 2_000_000);
        rt.request(v,Arc::new(PanelHost(self.clone())),json!({
            "url":setting("WEVIA_AI_URL"),"model":setting("WEVIA_AI_MODEL"),"key":key,
            "window":window,"max_tokens":4096.min(window/4),"timeout":90,"reads":setting("WEVIA_AI_READS")=="1"
        }))
    }
}
