//! Account-local profiles. Only public() serializes a profile for the panel.
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{env, fs, io::Read, path::Path, time::Duration};

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Settings {
    pub(super) active: String,
    // With no local choice the only use-only service can accept the first request.
    // Never silently move subsequent requests after a removal or endpoint change.
    #[serde(default)]
    require_choice: bool,
    pub(super) revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    runtime_revision: Option<String>,
    pub(super) profiles: Vec<Profile>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Profile {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) url: String,
    pub(super) model: String,
    pub(super) window: u64,
    pub(super) max_tokens: u64,
    // Only the origin pays from its turn budget. Never copy it from a shared profile.
    #[serde(default = "weviar_agent::default_turn_budget")]
    turn_budget: Value,
    pub(super) effort: String,
    pub(super) devices: bool,
    pub(super) projects: bool,
    #[serde(default)]
    pub(super) grants: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub(super) memory: bool,
    #[serde(default)]
    pub(super) vision: bool,
    #[serde(default)]
    pub(super) events: bool,
    #[serde(default)]
    pub(super) workers: Vec<String>,
    #[serde(default)]
    pub(super) callers: Vec<String>,
    #[serde(default)]
    pub(super) prefer_remote: bool,
    #[serde(default, skip_serializing)]
    key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) sealed: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) share: Option<super::sharing::Share>,
    pub(super) use_env_file: bool,
}

pub(super) fn nonce() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).map_err(|_| anyhow!("无法生成配置编号"))?;
    Ok(format!("{:032x}", u128::from_le_bytes(bytes)))
}

fn endpoint(value: &str) -> Result<String> {
    let url = value.trim().trim_end_matches('/');
    ensure!(
        url.len() <= 2048
            && !url.contains(['@', '?', '#', '\\'])
            && !url.chars().any(char::is_whitespace),
        "请输入不含凭据、查询参数或片段的 API 地址。"
    );
    let uri = url.parse::<hyper::Uri>().context("API 地址格式无效。")?;
    let host = uri
        .host()
        .filter(|s| !s.is_empty())
        .context("API 地址缺少主机名。")?;
    ensure!(
        uri.scheme_str() == Some("https")
            || (uri.scheme_str() == Some("http") && matches!(host, "localhost" | "127.0.0.1")),
        "请使用 HTTPS，只有 localhost 或 127.0.0.1 可使用 HTTP。"
    );
    let base = if uri.path() == "/" || uri.path().is_empty() {
        format!("{url}/v1")
    } else {
        url.to_string()
    };
    let base = base.strip_suffix("/chat/completions").unwrap_or(&base);
    Ok(format!("{base}/chat/completions"))
}

fn valid_key(key: &str) -> Result<()> {
    ensure!(
        key.len() <= 4096 && key.bytes().all(|b| b.is_ascii_graphic()),
        "API Key 包含空格、换行或无效字符，或长度超限。"
    );
    Ok(())
}

impl Profile {
    fn environment() -> Self {
        let get = |key| env::var(key).unwrap_or_default();
        let window = get("WEVIA_AI_WINDOW")
            .parse::<u64>()
            .unwrap_or(32768)
            .clamp(4096, 2_000_000);
        let reads = get("WEVIA_AI_READS") == "1";
        let url = get("WEVIA_AI_URL");
        Self {
            id: "env".into(),
            name: "节点环境".into(),
            url: endpoint(&url).unwrap_or_default(),
            model: get("WEVIA_AI_MODEL"),
            window,
            max_tokens: 4096.min(window / 4),
            devices: reads,
            projects: reads,
            use_env_file: !get("WEVIA_AI_KEY_FILE").is_empty() && !url.is_empty(),
            ..Self::default()
        }
    }
    fn aad(&self) -> Vec<u8> {
        json!(["weviar.ai.credential.v1", self.id, self.url])
            .to_string()
            .into_bytes()
    }
    pub(super) fn replace_key(&mut self, key: &str) -> Result<()> {
        valid_key(key)?;
        self.sealed = if key.is_empty() {
            String::new()
        } else {
            super::vault::seal(&self.aad(), key)?
        };
        self.key.clear();
        self.use_env_file = false;
        Ok(())
    }
    pub(super) fn secret(&self) -> Result<String> {
        if !self.use_env_file {
            if !self.sealed.is_empty() {
                return super::vault::open(&self.aad(), &self.sealed);
            }
            return Ok(self.key.clone());
        }
        ensure!(
            self.url == Self::environment().url,
            "环境地址已变，请重新填写密钥。"
        );
        let path = env::var_os("WEVIA_AI_KEY_FILE").context("节点账户未配置密钥文件。")?;
        let mut key = String::new();
        fs::File::open(path)
            .context("无法打开节点账户的密钥文件。")?
            .take(4098)
            .read_to_string(&mut key)
            .context("无法读取密钥文件。")?;
        valid_key(key.trim())?;
        Ok(key.trim().to_owned())
    }
    pub(super) fn config(&self, with_key: bool) -> Result<Value> {
        let reads = if self.devices == self.projects {
            json!(self.devices)
        } else {
            json!([self.devices, self.projects])
        };
        Ok(
            json!({"profile":self.id,"url":self.url,"model":self.model,"key":if with_key{self.secret()?}else{String::new()},
            "window":self.window,"max_tokens":self.max_tokens,"turn_budget":weviar_agent::turn_budget(&self.turn_budget)?,"timeout":90,"shared":self.share.as_ref().map(|s|s.binding()),"remote_only":self.share.as_ref().is_some_and(|s|s.role=="use"),"reads":reads,"grants":self.grants,"effort":self.effort,
            "memory":self.memory,"vision":self.vision,"events":self.events,"workers":self.workers,"prefer_remote":self.prefer_remote}),
        )
    }
    fn public(&self) -> Value {
        json!({"id":self.id,"name":self.name,"url":self.url,"model":self.model,"window":self.window,
            "max_tokens":self.max_tokens,"turn_budget":if self.turn_budget.is_null(){weviar_agent::default_turn_budget()}else{self.turn_budget.clone()},"devices":self.devices,"projects":self.projects,"effort":self.effort,
            "grants":self.grants,"memory":self.memory,"vision":self.vision,"events":self.events,"workers":self.workers,
            "callers":self.callers,"prefer_remote":self.prefer_remote,
            "has_key":!self.sealed.is_empty()||!self.key.is_empty()||self.use_env_file,"env_key":self.use_env_file,
            "protection":self.sealed.split_once(':').map(|p|p.0),"share":self.share})
    }

    fn models(&self) -> Result<Value> {
        let base = self
            .url
            .strip_suffix("/chat/completions")
            .context("请检查 API 地址。")?;
        let key = self.secret()?;
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout(Duration::from_secs(15))
            .build();
        let mut request = agent.get(&format!("{base}/models"));
        if !key.is_empty() {
            request = request.set("Authorization", &format!("Bearer {key}"))
        }
        let response = match request.call() {
            Ok(response) if response.status() == 200 => response,
            Err(ureq::Error::Status(401 | 403, _)) => bail!("鉴权失败，请检查 API Key。"),
            _ => bail!("无法获取模型列表，请检查地址或手动输入模型 ID。"),
        };
        let body: Value = serde_json::from_reader(response.into_reader().take(2 * 1024 * 1024))
            .map_err(|_| anyhow!("列表格式无效，请手动输入模型 ID。"))?;
        let mut models: Vec<_> = body["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| m["id"].as_str())
            .filter(|id| {
                !id.is_empty() && id.len() <= 256 && (key.is_empty() || !id.contains(&key))
            })
            .take(2000)
            .collect();
        models.sort_unstable();
        models.dedup();
        ensure!(!models.is_empty(), "未找到模型，请手动输入模型 ID。");
        Ok(json!({"models":models}))
    }
}

impl Settings {
    pub(super) fn load(path: &Path) -> Result<Self> {
        if path.try_exists()? {
            return serde_json::from_value(
                crate::console::read_private(path)
                    .context("无法读取本机的中控 AI 设置，请检查文件权限。")?,
            )
            .context("本机 API 配置格式无效。");
        }
        let env = Profile::environment();
        if env.url.is_empty() {
            return Ok(Self::default());
        }
        Ok(Self {
            active: env.id.clone(),
            profiles: vec![env],
            ..Self::default()
        })
    }
    pub(super) fn selected(&self) -> Option<&Profile> {
        if !self.active.is_empty() {
            return self.profiles.iter().find(|p| p.id == self.active);
        }
        match self.profiles.as_slice() {
            [p] if !self.require_choice && p.share.as_ref().is_some_and(|s| s.role == "use") => {
                Some(p)
            }
            _ => None,
        }
    }
    pub(super) fn runtime_revision(&self) -> &str {
        self.runtime_revision.as_deref().unwrap_or(&self.revision)
    }
    pub(super) fn check(&self, v: &Value) -> Result<()> {
        ensure!(
            v["revision"].as_str() == Some(&self.revision),
            "其他窗口已更新 API 配置，请重新打开设置。"
        );
        Ok(())
    }
    pub(super) fn public(&self) -> Value {
        json!({"active":self.active,"effective":self.selected().map(|p|p.id.as_str()),"revision":self.revision,"runtime_revision":self.runtime_revision(),"profiles":self.profiles.iter().map(Profile::public).collect::<Vec<_>>()})
    }
    pub(super) fn draft(&self, v: &Value, models_only: bool) -> Result<Profile> {
        let form = &v["profile"];
        let string = |key: &str| form[key].as_str().unwrap_or("").trim().to_string();
        let id = string("id");
        let old = self.profiles.iter().find(|p| p.id == id);
        ensure!(
            id.is_empty() || old.is_some(),
            "配置不存在，请重新打开设置。"
        );
        let url = endpoint(&string("url"))?;
        let key = string("key");
        let mut sealed = String::new();
        let mut use_env_file = false;
        if key.is_empty() && form["clear_key"] != true {
            if let Some(old) = old.filter(|p| !p.sealed.is_empty() || p.use_env_file) {
                ensure!(
                    old.url == url,
                    "地址已变更，请重新输入 API Key，或选择清除密钥。"
                );
                sealed = old.sealed.clone();
                use_env_file = old.use_env_file;
            }
        }
        valid_key(&key)?;
        let model = string("model");
        let name = string("name");
        let window = form["window"].as_u64().unwrap_or_default();
        let max_tokens = form["max_tokens"].as_u64().unwrap_or_default();
        let effort = string("effort");
        if !models_only {
            ensure!(
                !model.is_empty() && model.len() <= 256 && !model.chars().any(char::is_control),
                "请填写正确的模型 ID。"
            );
            ensure!(name.len() <= 256, "配置名称过长。");
            ensure!(
                (4096..=2_000_000).contains(&window),
                "上下文窗口应在 4096 到 2000000 之间。"
            );
            ensure!(max_tokens > 0, "最大输出必须为正整数。");
            ensure!(
                matches!(
                    effort.as_str(),
                    "" | "minimal" | "low" | "medium" | "high" | "xhigh"
                ),
                "无效的推理强度。"
            );
        }
        let grants: std::collections::BTreeMap<String, String> =
            serde_json::from_value(form.get("grants").cloned().unwrap_or_else(|| json!({})))?;
        ensure!(
            grants
                .iter()
                .all(|(id, mode)| matches!(mode.as_str(), "allow" | "ask")
                    && super::lookup(id).is_some()),
            "未知能力或权限类型"
        );
        let members = |k: &str| -> Result<Vec<String>> {
            let ids: Vec<String> =
                serde_json::from_value(form.get(k).cloned().unwrap_or_else(|| json!([])))?;
            ensure!(
                ids.len() <= 32
                    && ids
                        .iter()
                        .all(|id| id.len() == 96 && id.bytes().all(|b| b.is_ascii_hexdigit())),
                "成员授权标识无效"
            );
            Ok(ids)
        };
        let profile = Profile {
            id: if id.is_empty() { nonce()? } else { id },
            name: if name.is_empty() { model.clone() } else { name },
            url,
            model,
            window,
            max_tokens,
            turn_budget: weviar_agent::turn_budget(
                form.get("turn_budget")
                    .or_else(|| old.map(|p| &p.turn_budget))
                    .unwrap_or(&Value::Null),
            )?,
            effort,
            devices: form["devices"] == true,
            projects: form["projects"] == true,
            grants,
            memory: form["memory"] == true,
            vision: form["vision"] == true,
            events: form["events"] == true,
            workers: members("workers")?,
            callers: members("callers")?,
            prefer_remote: form["prefer_remote"] == true,
            key,
            sealed,
            share: old.and_then(|p| p.share.clone()),
            use_env_file,
        };
        if !models_only {
            let tools = super::Policy::from_profile(&profile).tools();
            let required = weviar_agent::minimum_input(&profile.config(false)?, tools);
            ensure!(
                window > required,
                "当前工具与系统说明至少需要 {required} 的输入空间，请增大窗口或减少工具。"
            );
            let limit = window - required;
            ensure!(
                max_tokens <= limit,
                "当前窗口与工具设置下，最大输出不能超过 {limit}，也可以增大窗口。"
            );
        }
        Ok(profile)
    }
    pub(super) fn edit(mut self, node: &super::Node, path: &Path, v: &Value) -> Result<Value> {
        self.check(v)?;
        match v["op"].as_str() {
            Some("save") => {
                let mut p = self.draft(v, false)?;
                let old = self.profiles.iter().find(|old| old.id == p.id);
                super::sharing::prepare(node, old, &mut p, &v["profile"])?;
                // A turn snapshots the budget when it starts. Changing only that
                // preference must not cancel an active request or invalidate a receipt.
                if let Some(prev) = old.filter(|old| {
                    old.id == self.active && old.turn_budget != p.turn_budget && p.key.is_empty()
                }) {
                    let mut comparison = prev.clone();
                    comparison.turn_budget = p.turn_budget.clone();
                    if serde_json::to_value(&comparison)? == serde_json::to_value(&p)? {
                        self.runtime_revision = Some(self.runtime_revision().to_owned());
                        self.profiles
                            .iter_mut()
                            .find(|q| q.id == p.id)
                            .unwrap()
                            .turn_budget = p.turn_budget;
                        self.write(path)?;
                        return Ok(self.public());
                    }
                }
                self.require_choice = false;
                self.active = p.id.clone();
                if let Some(previous) = self.profiles.iter_mut().find(|old| old.id == p.id) {
                    *previous = p;
                } else {
                    self.profiles.push(p)
                }
            }
            Some("use-profile") => {
                let id = v["id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .context("请指定要使用的模型")?;
                let p = self
                    .profiles
                    .iter()
                    .find(|p| p.id == id)
                    .context("模型已变更，请刷新")?;
                if let Some(share) = &p.share {
                    share.check(node)?;
                }
                self.require_choice = false;
                self.active = id.to_owned();
            }
            Some("delete") => {
                let id = v["id"].as_str().context("缺少配置编号")?;
                let index = self
                    .profiles
                    .iter()
                    .position(|p| p.id == id)
                    .context("配置不存在")?;
                ensure!(
                    !self.profiles[index]
                        .share
                        .as_ref()
                        .is_some_and(|s| s.role != "owner"),
                    "共享配置只能由创建者删除"
                );
                self.profiles.remove(index);
                if self.active == id {
                    self.require_choice = true;
                    self.active.clear()
                }
            }
            _ => bail!("未知设置操作"),
        }
        self.persist(path)?;
        Ok(self.public())
    }
    pub(super) fn migrate(&mut self, path: &Path) -> Result<()> {
        if self.profiles.iter().any(|p| !p.key.is_empty()) {
            self.persist(path)?
        }
        Ok(())
    }
    pub(super) fn persist(&mut self, path: &Path) -> Result<()> {
        self.runtime_revision = None;
        self.write(path)
    }
    // Discovering an unrelated service must not invalidate an in-flight tool
    // approval or a durable wait belonging to the active profile.
    pub(super) fn sync_write(&mut self, path: &Path, before: &Settings) -> Result<()> {
        if let Some(previous) = before.selected() {
            if !self
                .profiles
                .iter()
                .any(|p| p.id == previous.id && p.url == previous.url)
            {
                self.active.clear();
                self.require_choice = true;
            }
        }
        self.runtime_revision =
            if serde_json::to_value(self.selected())? == serde_json::to_value(before.selected())? {
                Some(before.runtime_revision().to_owned())
            } else {
                None
            };
        self.write(path)
    }
    fn write(&mut self, path: &Path) -> Result<()> {
        for p in &mut self.profiles {
            if !p.key.is_empty() {
                let key = std::mem::take(&mut p.key);
                p.replace_key(&key)?;
            }
        }
        self.revision = nonce()?;
        let data = serde_json::to_value(&self)?;
        ensure!(
            serde_json::to_vec(&data)?.len() <= 64 * 1024,
            "配置总大小超过 64 KiB，请清理不用的配置。"
        );
        crate::console::write_private_record(path, &data)
            .context("无法保存本机的中控 AI 设置。")?;
        Ok(())
    }
    pub(super) fn preview(&self, node: &std::sync::Arc<super::Node>, v: &Value) -> Result<Value> {
        self.check(v)?;
        let models = v["op"] == "models";
        let profile = self.draft(v, models)?;
        if let Some(s) = &profile.share {
            s.check(node)?;
            if s.role == "use" || s.role == "hold" {
                let original = self
                    .profiles
                    .iter()
                    .find(|p| p.id == profile.id)
                    .context("配置已移除")?;
                ensure!(
                    !models && !super::sharing::changed(original, &profile, &v["profile"])?,
                    "只能测试已保存的共享配置"
                );
                if s.role == "use" {
                    return super::sharing::probe(node, self, &profile);
                }
            }
        }
        if models {
            profile.models()
        } else {
            weviar_agent::probe(&profile.config(true)?)
        }
    }
}
