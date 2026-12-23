//! Account-local profiles. Only public() serializes a profile for the panel.
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{env, fs, io::Read, path::Path, time::Duration};

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Settings {
    active: String,
    pub(super) revision: String,
    profiles: Vec<Profile>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Profile {
    id: String,
    name: String,
    pub(super) url: String,
    pub(super) model: String,
    window: u64,
    max_tokens: u64,
    effort: String,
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
    key: String,
    use_env_file: bool,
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
    fn secret(&self) -> Result<String> {
        if !self.use_env_file {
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
            "window":self.window,"max_tokens":self.max_tokens,"timeout":90,"reads":reads,"effort":self.effort,
            "memory":self.memory,"vision":self.vision,"events":self.events,"workers":self.workers,"prefer_remote":self.prefer_remote}),
        )
    }
    fn public(&self) -> Value {
        json!({"id":self.id,"name":self.name,"url":self.url,"model":self.model,"window":self.window,
            "max_tokens":self.max_tokens,"devices":self.devices,"projects":self.projects,"effort":self.effort,
            "grants":self.grants,"memory":self.memory,"vision":self.vision,"events":self.events,"workers":self.workers,
            "callers":self.callers,"prefer_remote":self.prefer_remote,
            "has_key":!self.key.is_empty()||self.use_env_file,"env_key":self.use_env_file})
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
        self.profiles.iter().find(|p| p.id == self.active)
    }
    pub(super) fn check(&self, v: &Value) -> Result<()> {
        ensure!(
            v["revision"].as_str() == Some(&self.revision),
            "其他窗口已更新 API 配置，请重新打开设置。"
        );
        Ok(())
    }
    pub(super) fn public(&self) -> Value {
        json!({"active":self.active,"revision":self.revision,"profiles":self.profiles.iter().map(Profile::public).collect::<Vec<_>>()})
    }
    fn draft(&self, v: &Value, models_only: bool) -> Result<Profile> {
        let form = &v["profile"];
        let string = |key: &str| form[key].as_str().unwrap_or("").trim().to_string();
        let id = string("id");
        let old = self.profiles.iter().find(|p| p.id == id);
        ensure!(
            id.is_empty() || old.is_some(),
            "配置不存在，请重新打开设置。"
        );
        let url = endpoint(&string("url"))?;
        let mut key = string("key");
        let mut use_env_file = false;
        if key.is_empty() && form["clear_key"] != true {
            if let Some(old) = old.filter(|p| !p.key.is_empty() || p.use_env_file) {
                ensure!(
                    old.url == url,
                    "地址已变更，请重新输入 API Key，或选择清除密钥。"
                );
                key = old.key.clone();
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
            ensure!(
                max_tokens > 0 && max_tokens <= window - 2048,
                "最大输出必须为正整数，并至少保留 2048 的输入空间。"
            );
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
        Ok(Profile {
            id: if id.is_empty() { nonce()? } else { id },
            name: if name.is_empty() { model.clone() } else { name },
            url,
            model,
            window,
            max_tokens,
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
            use_env_file,
        })
    }
    pub(super) fn edit(mut self, path: &Path, v: &Value) -> Result<Value> {
        self.check(v)?;
        match v["op"].as_str() {
            Some("save") => {
                let p = self.draft(v, false)?;
                self.active = p.id.clone();
                if let Some(previous) = self.profiles.iter_mut().find(|old| old.id == p.id) {
                    *previous = p;
                } else {
                    self.profiles.push(p)
                }
            }
            Some("delete") => {
                let id = v["id"].as_str().context("缺少配置编号")?;
                let index = self
                    .profiles
                    .iter()
                    .position(|p| p.id == id)
                    .context("配置不存在")?;
                self.profiles.remove(index);
                if self.active == id {
                    self.active.clear()
                }
            }
            _ => bail!("未知设置操作"),
        }
        self.revision = nonce()?;
        let data = serde_json::to_value(&self)?;
        ensure!(
            serde_json::to_vec(&data)?.len() <= 64 * 1024,
            "配置总大小超过 64 KiB，请清理不用的配置。"
        );
        crate::console::write_private_record(path, &data).context("无法保存本机的中控 AI 设置。")?;
        Ok(self.public())
    }
    pub(super) fn preview(&self, v: &Value) -> Result<Value> {
        self.check(v)?;
        let models = v["op"] == "models";
        let profile = self.draft(v, models)?;
        if models {
            profile.models()
        } else {
            weviar_agent::probe(&profile.config(true)?)
        }
    }
}
