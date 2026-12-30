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
    // Phone identities allowed to drive this computer's assistant. Membership
    // and incarnation are checked again on every remote request.
    #[serde(default)]
    pub(super) phones: Vec<String>,
    // Phone identities allowed to run catalogue operations directly.
    #[serde(default)]
    pub(super) console_phones: Vec<String>,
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
        json!({"active":self.active,"effective":self.selected().map(|p|p.id.as_str()),"revision":self.revision,"runtime_revision":self.runtime_revision(),"profiles":self.profiles.iter().map(Profile::public).collect::<Vec<_>>(),"phones":self.phones,"console_phones":self.console_phones})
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
    // Phone authorization belongs to this panel only and never invalidates an
    // existing approval or durable wait in another session.
    pub(super) fn set_phone(&mut self, state: &Path, path: &Path, v: &Value) -> Result<()> {
        let member = v["member"].as_str().context("缺少手机成员标识。")?;
        let allow = v["allow"].as_bool().context("请指定是否允许这台手机。")?;
        ensure!(weviar_core::identity::hex_id(member, 96), "手机成员标识无效。");
        let members = crate::node::mesh::active(state)?;
        let eligible = |key: &str| {
            members.iter().any(|p| {
                super::delegate::identity(p) == key
                    && p.native_access.is_some()
                    && p.ssh_access.is_none()
            })
        };
        let before = self.phones.len() + self.console_phones.len();
        self.phones.retain(|key| eligible(key));
        self.console_phones.retain(|key| eligible(key));
        let mut changed = self.phones.len() + self.console_phones.len() != before;
        let list = match v["access"].as_str() {
            None if v["access"].is_null() => &mut self.phones,
            Some("assistant") => &mut self.phones,
            Some("console") => &mut self.console_phones,
            _ => bail!("手机权限类型无效。"),
        };
        if allow {
            ensure!(eligible(member), "只能授权仍在织域内、启用原生接入且没有 SSH 账户的手机。");
            if !list.iter().any(|key| key == member) {
                ensure!(list.len() < 64, "授权手机数量已达上限。");
                list.push(member.to_owned());
                changed = true;
            }
        } else if let Some(index) = list.iter().position(|key| key == member) {
            list.remove(index);
            changed = true;
        }
        if changed {
            let runtime = self.runtime_revision().to_owned();
            self.runtime_revision = Some(runtime);
            self.write(path)?;
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use weviar_agent::{Access, Host, Inference};
    use weviar_core::identity::{MemberRef, Profile as Member, SshAccess};
    use weviar_core::tls::NativeCredentials;

    fn save_settings(state: &Path, settings: &Settings) {
        crate::node::private_directory(&state.join("ai")).unwrap();
        crate::console::write_private_record(
            &state.join("ai/settings.json"),
            &serde_json::to_value(settings).unwrap(),
        )
        .unwrap();
    }

    fn mesh_with_phone() -> (tempfile::TempDir, Member, Member, Member) {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        crate::node::private_directory(&state.join("mesh")).unwrap();
        let member = crate::node::mesh::local_member(state).unwrap();
        let key = crate::node::mesh::fixture::key(1);
        let local = Member {
            endpoint: "11".repeat(32),
            member,
            incarnation: "22".repeat(16),
            name: "Desk".into(),
            ssh_access: Some(SshAccess {
                user: "fixture".into(),
                control_port: 18769,
                public_key: key.clone(),
                host_keys: vec![key.clone()],
            }),
            native_access: None,
        };
        crate::node::write_json(
            &state.join("mesh/profile.json"),
            &serde_json::to_value(&local).unwrap(),
        )
        .unwrap();
        crate::node::mesh::create(state, &local).unwrap();
        let phone = Member::native(
            MemberRef {
                endpoint: "33".repeat(32),
                member: "44".repeat(32),
                incarnation: "55".repeat(16),
            },
            "Phone".into(),
            NativeCredentials::generate().unwrap().native_access().unwrap(),
        )
        .unwrap();
        crate::node::mesh::admit(state, &phone).unwrap();
        let mut both = Member::native(
            MemberRef {
                endpoint: "66".repeat(32),
                member: "77".repeat(32),
                incarnation: "88".repeat(16),
            },
            "Desktop with phone access".into(),
            NativeCredentials::generate().unwrap().native_access().unwrap(),
        )
        .unwrap();
        let own_key = crate::node::mesh::fixture::key(2);
        both.ssh_access = Some(SshAccess {
            user: "fixture2".into(),
            control_port: 18770,
            public_key: own_key.clone(),
            host_keys: vec![own_key],
        });
        crate::node::mesh::admit(state, &both).unwrap();
        (temp, local, phone, both)
    }

    #[test]
    fn old_settings_default_phones_to_empty() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path();
        crate::node::private_directory(&state.join("ai")).unwrap();
        crate::console::write_private_record(
            &state.join("ai/settings.json"),
            &json!({"active":"","revision":"old","profiles":[]}),
        )
        .unwrap();
        let settings = Settings::load(&state.join("ai/settings.json")).unwrap();
        assert!(settings.phones.is_empty());
        assert_eq!(settings.public()["phones"], json!([]));
    }

    #[test]
    fn phone_switch_accepts_only_native_members_without_ssh_and_keeps_runtime_revision() {
        let (temp, local, phone, both) = mesh_with_phone();
        let state = temp.path();
        let path = state.join("ai/settings.json");
        let mut settings = Settings {
            active: "p".into(),
            revision: "r1".into(),
            profiles: Vec::new(),
            ..Settings::default()
        };
        save_settings(state, &settings);
        let runtime = settings.runtime_revision().to_owned();
        let key = super::super::delegate::identity(&phone);
        settings
            .set_phone(state, &path, &json!({"member":key,"allow":true}))
            .unwrap();
        assert_eq!(settings.phones, vec![key.clone()]);
        assert_eq!(settings.runtime_revision(), runtime);
        assert_ne!(settings.revision, "r1");
        let saved = Settings::load(&path).unwrap();
        assert_eq!(saved.phones, vec![key.clone()]);
        assert_eq!(saved.runtime_revision(), runtime);

        for rejected in [super::super::delegate::identity(&local), super::super::delegate::identity(&both)] {
            let before = settings.clone();
            assert!(settings
                .set_phone(state, &path, &json!({"member":rejected,"allow":true}))
                .is_err());
            assert_eq!(settings.phones, before.phones);
            assert_eq!(settings.revision, before.revision);
        }
        assert!(settings
            .set_phone(state, &path, &json!({"member":"00","allow":true}))
            .is_err());
        assert!(settings
            .set_phone(state, &path, &json!({"member":key,"allow":"yes"}))
            .is_err());

        // Removing an allowed phone keeps the same runtime identity as well.
        settings
            .set_phone(state, &path, &json!({"member":key,"allow":false}))
            .unwrap();
        assert!(settings.phones.is_empty());
        assert_eq!(settings.runtime_revision(), runtime);
        // Re-enabling an already allowed phone does not rewrite the settings.
        settings
            .set_phone(state, &path, &json!({"member":key,"allow":true}))
            .unwrap();
        let revision = settings.revision.clone();
        settings
            .set_phone(state, &path, &json!({"member":key,"allow":true}))
            .unwrap();
        assert_eq!(settings.revision, revision);
    }

    #[test]
    fn direct_operation_is_a_separate_phone_grant() {
        let (temp, _, phone, _) = mesh_with_phone();
        let state = temp.path();
        let path = state.join("ai/settings.json");
        let key = super::super::delegate::identity(&phone);
        let mut settings = Settings { revision: "r1".into(), phones: vec![key.clone()], ..Settings::default() };
        save_settings(state, &settings);
        let switch = |settings: &mut Settings, access: Value, allow: bool|
            settings.set_phone(state, &path, &json!({"member":key,"access":access,"allow":allow}));
        assert!(settings.console_phones.is_empty(), "an assistant grant must not widen on upgrade");
        switch(&mut settings, json!("console"), true).unwrap();
        switch(&mut settings, json!("assistant"), false).unwrap();
        let saved = Settings::load(&path).unwrap();
        assert_eq!((saved.phones.len(), saved.console_phones.clone()), (0, vec![key.clone()]));
        assert_eq!(saved.public()["console_phones"], json!([key]));
        assert!(switch(&mut settings, json!("all"), true).is_err());
        assert!(switch(&mut settings, json!(1), true).is_err());
        switch(&mut settings, json!("console"), false).unwrap();
        assert!(Settings::load(&path).unwrap().console_phones.is_empty());
    }

    #[test]
    fn phone_switch_prunes_entries_no_longer_in_roster() {
        let (temp, _, phone, _) = mesh_with_phone();
        let state = temp.path();
        let path = state.join("ai/settings.json");
        let key = super::super::delegate::identity(&phone);
        let stale = "ab".repeat(48);
        let mut settings = Settings {
            revision: "r1".into(),
            phones: vec![stale.clone(), key.clone()],
            ..Settings::default()
        };
        save_settings(state, &settings);
        let runtime = settings.runtime_revision().to_owned();
        settings
            .set_phone(state, &path, &json!({"member":key,"allow":true}))
            .unwrap();
        assert_eq!(settings.phones, vec![key.clone()]);
        assert_eq!(settings.runtime_revision(), runtime);
        assert_ne!(settings.revision, "r1");
        let saved = Settings::load(&path).unwrap();
        assert_eq!(saved.phones, vec![key]);
        assert_eq!(saved.runtime_revision(), runtime);
    }

    struct ApprovalHost {
        calls: AtomicUsize,
        replies: AtomicUsize,
    }
    impl Host for ApprovalHost {
        fn tools(&self) -> Vec<Value> {
            vec![json!({"type":"function","function":{"name":"effect","description":"effect","parameters":{"type":"object"}}})]
        }
        fn access(&self, name: &str, _: &Value) -> Access {
            if name == "effect" { Access::Ask } else { Access::Deny }
        }
        fn authority(&self) -> Result<Value> {
            Ok(json!("auth"))
        }
        fn candidates(&self) -> Vec<String> {
            vec!["worker".into()]
        }
        fn call(&self, name: &str, _: Value) -> Result<Value> {
            assert_eq!(name, "effect");
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({}))
        }
        fn remote(&self, _: &str, _: &Inference<'_>, _: &mut dyn FnMut(&str)) -> Result<Value> {
            if self.replies.fetch_add(1, Ordering::SeqCst) == 0 {
                Ok(json!({
                    "finish_reason":"tool_calls",
                    "usage":{"total_tokens":5},
                    "message":{"role":"assistant","content":null,"tool_calls":[
                        {"id":"c1","type":"function","function":{"name":"effect","arguments":"{}"}}
                    ]}
                }))
            } else {
                Ok(json!({
                    "finish_reason":"stop",
                    "usage":{"total_tokens":5},
                    "message":{"role":"assistant","content":"完成"}
                }))
            }
        }
    }

    #[test]
    fn toggling_phone_authorization_keeps_another_sessions_approval_confirmable() {
        let (temp, _, phone, _) = mesh_with_phone();
        let state = temp.path();
        let path = state.join("ai/settings.json");
        let mut settings = Settings {
            active: "p".into(),
            revision: "r1".into(),
            profiles: Vec::new(),
            ..Settings::default()
        };
        save_settings(state, &settings);
        let cfg = json!({
            "model":"mock","url":"http://localhost","remote_only":true,"max_tokens":128,
            "window":8192,"revision":settings.runtime_revision(),
            "turn_budget":{"calls":8,"extra":2,"tokens":10000}
        });
        let rt = weviar_agent::Runtime::open(Path::new(":memory:")).unwrap();
        let host = Arc::new(ApprovalHost { calls: AtomicUsize::new(0), replies: AtomicUsize::new(0) });
        let started = rt.request(&json!({"op":"start","text":"开始"}), host.clone(), cfg.clone()).unwrap();
        let id = started["id"].as_str().unwrap().to_owned();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let waiting = loop {
            let view = rt.request(&json!({"op":"get","session":id}), host.clone(), cfg.clone()).unwrap();
            if view["state"] == "WaitingUser" {
                break view;
            }
            assert!(std::time::Instant::now() < deadline, "state={view}");
            std::thread::sleep(Duration::from_millis(5));
        };
        let ticket = waiting["approval"]["ticket"].as_str().unwrap().to_owned();

        let key = super::super::delegate::identity(&phone);
        settings
            .set_phone(state, &path, &json!({"member":key,"allow":true}))
            .unwrap();
        let after = Settings::load(&path).unwrap();
        assert_eq!(after.runtime_revision(), settings.runtime_revision());
        let mut approved = cfg;
        approved["revision"] = json!(after.runtime_revision());
        rt.request(
            &json!({"op":"approve","session":id,"ticket":ticket,"phone":phone.name}),
            host.clone(),
            approved.clone(),
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let view = rt.request(&json!({"op":"get","session":id}), host.clone(), approved.clone()).unwrap();
            if view["state"] == "Completed" {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "state={view}");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(host.calls.load(Ordering::SeqCst), 1);
    }
}
