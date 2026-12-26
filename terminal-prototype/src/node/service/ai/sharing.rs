//! A shared profile has one revision authority. Replicas can infer without
//! that authority, but a manager must compare-and-swap edits at the source.
//! Only the service description travels. Session data and tool grants stay local.
use super::{
    delegate::{endpoint, identity, participants},
    settings::{Profile, Settings},
    *,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::{agreement, hkdf};
use serde::{Deserialize, Serialize};

pub(super) const CAP: &str = "weviar.ai.profiles.v1";

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Share {
    pub(super) id: String,
    pub(super) owner: String,
    local: String,
    pub(super) role: String,
    version: u64,
    key_version: u64,
    roles: BTreeMap<String, String>,
    accounts: BTreeMap<String, String>,
}
fn member<'a>(list: &'a [mesh::Profile], key: &str) -> Result<&'a mesh::Profile> {
    list.iter()
        .find(|m| m.ssh_access.is_some() && identity(m) == key)
        .context("授权设备已离开织域或重新加入，请刷新")
}
impl Share {
    pub(super) fn binding(&self) -> Value {
        json!({"id":self.id,"owner":self.owner,"version":self.version,"key_version":self.key_version})
    }
    pub(super) fn permits(&self, m: &mesh::Profile) -> bool {
        let k = identity(m);
        (self.owner == k || self.roles.contains_key(&k))
            && self
                .accounts
                .get(&k)
                .is_some_and(|a| endpoint(m)["account"] == *a)
    }
    pub(super) fn check(&self, node: &Node) -> Result<()> {
        let (local, members) = participants(node)?;
        ensure!(
            self.local == identity(&local)
                && self.permits(&local)
                && self.permits(member(&members, &self.owner)?),
            "共享模型的设备身份已变化，请重新授权"
        );
        Ok(())
    }
    pub(super) fn hosts(&self) -> Vec<String> {
        self.roles
            .iter()
            .filter(|(_, r)| r.as_str() != "use")
            .map(|(k, _)| k)
            .chain(std::iter::once(&self.owner))
            .filter(|k| **k != self.local)
            .cloned()
            .collect()
    }
}

fn description(p: &Profile) -> Value {
    json!({"name":p.name,"url":p.url,"model":p.model,"effort":p.effort,"window":p.window,"max_tokens":p.max_tokens})
}
// A5 authorizes callers of the provider's *current* local profile. Advertise
// only to those callers over the same authenticated exchange as A7. Always
// derive the binding again at offer/begin/poll, never trust a cached grant.
pub(super) fn direct_offer(
    p: &Profile,
    local: &mesh::Profile,
    caller: &mesh::Profile,
) -> Option<Share> {
    let client = identity(caller);
    if p.share.is_some() || !p.callers.contains(&client) || p.id.is_empty() {
        return None;
    }
    let owner = identity(local);
    let accounts = BTreeMap::from([
        (owner.clone(), local.ssh_access.as_ref()?.user.clone()),
        (client.clone(), caller.ssh_access.as_ref()?.user.clone()),
    ]);
    let descriptor = json!(["weviar.ai.direct.v1", p.id, description(p), accounts]);
    let id = weviar_core::identity::hash(descriptor.to_string().as_bytes())[..32].to_owned();
    Some(Share {
        id,
        owner,
        local: client.clone(),
        role: "use".into(),
        version: 1,
        key_version: 1,
        roles: BTreeMap::from([(client, "use".into())]),
        accounts,
    })
}

fn roles(form: &Value) -> Result<BTreeMap<String, String>> {
    let map: BTreeMap<String, String> =
        serde_json::from_value(form["roles"].clone()).context("缺少设备授权")?;
    ensure!(
        map.len() <= 32
            && map
                .values()
                .all(|v| matches!(v.as_str(), "use" | "hold" | "manage")),
        "无效的共享权限"
    );
    Ok(map)
}
fn rotating(form: &Value) -> bool {
    form["key"].as_str().is_some_and(|k| !k.trim().is_empty()) || form["clear_key"] == true
}
pub(super) fn changed(p: &Profile, next: &Profile, form: &Value) -> Result<bool> {
    let s = p.share.as_ref().context("不是共享配置")?;
    Ok(description(p) != description(next)
        || rotating(form)
        || (form.get("roles").is_some() && roles(form)? != s.roles))
}
pub(super) fn prepare(
    node: &Node,
    old: Option<&Profile>,
    p: &mut Profile,
    form: &Value,
) -> Result<()> {
    let prior = old.and_then(|o| o.share.as_ref());
    if let Some(s) = prior.filter(|s| s.role != "owner") {
        s.check(node)?;
        ensure!(
            form["shared"] != false && !changed(old.unwrap(), p, form)?,
            "此设备不能直接修改共享配置"
        );
        p.callers.clear();
        p.workers.clear();
        return Ok(());
    }
    if form["shared"] == false || (prior.is_none() && form["shared"] != true) {
        if prior.is_some() {
            p.workers.clear();
            p.callers.clear();
        }
        p.share = None;
        return Ok(());
    }
    let (local, members) = participants(node)?;
    let owner = identity(&local);
    ensure!(
        !p.use_env_file,
        "密钥文件只供本机使用，请重新填写要分享的密钥"
    );
    let roles = roles(form)?;
    ensure!(!roles.contains_key(&owner), "创建者不能修改自己的权限");
    let mut accounts = BTreeMap::new();
    for k in roles.keys().chain(std::iter::once(&owner)) {
        let m = member(&members, k)?;
        accounts.insert(k.clone(), m.ssh_access.as_ref().unwrap().user.clone());
    }
    let (id, version, key_version) = if let Some(s) = prior {
        s.check(node)?;
        (
            s.id.clone(),
            s.version + u64::from(changed(old.unwrap(), p, form)?),
            s.key_version + u64::from(rotating(form)),
        )
    } else {
        (settings::nonce()?, 1, 1)
    };
    p.share = Some(Share {
        id,
        owner: owner.clone(),
        local: owner,
        role: "owner".into(),
        version,
        key_version,
        roles,
        accounts,
    });
    p.callers.clear();
    p.workers.clear();
    Ok(())
}

// The management connection already authenticates and encrypts the SSH account.
// Seal replies to the requesting process as well: replaying a captured signed
// request through another account session must not reveal its response.
fn ephemeral() -> Result<(agreement::EphemeralPrivateKey, String)> {
    let k = agreement::EphemeralPrivateKey::generate(
        &agreement::X25519,
        &ring::rand::SystemRandom::new(),
    )
    .map_err(|_| anyhow::anyhow!("无法生成同步凭据"))?;
    let public = k
        .compute_public_key()
        .map_err(|_| anyhow::anyhow!("无法生成同步凭据"))?;
    Ok((k, STANDARD.encode(public.as_ref())))
}
fn envelope(
    key: agreement::EphemeralPrivateKey,
    remote: &Value,
    context: &Value,
    data: &[u8],
    seal: bool,
) -> Result<Vec<u8>> {
    let bytes = STANDARD.decode(remote.as_str().context("缺少接收凭据")?)?;
    let peer = agreement::UnparsedPublicKey::new(&agreement::X25519, bytes);
    let aad = context.to_string();
    agreement::agree_ephemeral(key, &peer, |material| -> Result<Vec<u8>> {
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, b"weviar.ai.profiles.v1").extract(material);
        let mut key = [0; 32];
        prk.expand(&[aad.as_bytes()], hkdf::HKDF_SHA256)
            .and_then(|k| k.fill(&mut key))
            .map_err(|_| anyhow::anyhow!("无法建立同步通道"))?;
        super::vault::crypt(&key, aad.as_bytes(), data, seal)
    })
    .map_err(|_| anyhow::anyhow!("无效的同步凭据"))?
}

// Called only after verifying the caller's signed, account-bound request.
pub(super) fn receive(
    node: &Node,
    local: &mesh::Profile,
    caller: &mesh::Profile,
    req: &Value,
) -> Result<Value> {
    let path = node.state.join("ai/settings.json");
    let _guard = node.ai.lock().map_err(|_| anyhow::anyhow!("中控不可用"))?;
    let mut settings = Settings::load(&path)?;
    let client = identity(caller);
    let owner = identity(local);
    let update = &req["edit"];
    if !update.is_null() {
        let pos = settings
            .profiles
            .iter()
            .position(|p| {
                p.share.as_ref().is_some_and(|s| {
                    s.owner == owner && s.role == "owner" && s.id == update["binding"]["id"]
                })
            })
            .context("共享配置不存在")?;
        let p = &settings.profiles[pos];
        let s = p.share.as_ref().unwrap();
        ensure!(
            s.permits(caller) && s.roles[&client] == "manage",
            "此设备没有管理权限"
        );
        ensure!(
            update["binding"] == s.binding(),
            "共享配置已被修改，请刷新后核对"
        );
        let mut form = description(p);
        for k in [
            "name",
            "url",
            "model",
            "effort",
            "window",
            "max_tokens",
            "key",
            "clear_key",
            "roles",
        ] {
            form[k] = update[k].clone()
        }
        form["id"] = json!(p.id);
        form["shared"] = json!(true);
        ensure!(
            form["roles"][&client] == "manage",
            "管理设备不能改自己的权限"
        );
        let next = settings.draft(&json!({"profile":form}), false)?;
        // Preserve the owner's local tool policy, including capabilities added later.
        let mut merged = p.clone();
        copy_service(&mut merged, &next);
        if rotating(&form) {
            merged.replace_key(form["key"].as_str().unwrap_or("").trim())?
        }
        prepare(node, Some(p), &mut merged, &form)?;
        let before = settings.clone();
        settings.profiles[pos] = merged;
        settings.sync_write(&path, &before)?;
    }
    let mut rows = Vec::new();
    if req["direct"] == true {
        if let Some(p) = settings.selected() {
            if let Some(share) = direct_offer(p, local, caller) {
                rows.push(if req["known"][&share.id] == share.version {
                    json!({"id":share.id,"unchanged":true})
                } else {
                    json!({"id":share.id,"share":share,"service":description(p)})
                });
            }
        }
    }
    for p in &settings.profiles {
        let Some(s) = &p.share else { continue };
        if s.role != "owner" || s.owner != owner || !s.permits(local) || !s.permits(caller) {
            continue;
        }
        if req["known"][&s.id] == s.version && update.is_null() {
            rows.push(json!({"id":s.id,"unchanged":true}));
            continue;
        }
        let mut grant = s.clone();
        grant.role = s.roles[&client].clone();
        grant.local = client.clone();
        let mut row = json!({"id":s.id,"share":grant,"service":description(p)});
        if grant.role != "use" {
            row["key"] = json!(p.secret()?)
        }
        rows.push(row);
    }
    let (key, public) = ephemeral()?;
    let context = json!({"from":endpoint(local),"to":endpoint(caller),"request":req["reply_key"],"response":public});
    let sealed = envelope(
        key,
        &req["reply_key"],
        &context,
        &serde_json::to_vec(&rows)?,
        true,
    )?;
    delegate::packet(
        &node.state,
        json!({"op":"profiles","context":context,"box":STANDARD.encode(sealed)}),
    )
}

fn copy_service(p: &mut Profile, service: &Profile) {
    p.url = service.url.clone();
    p.model = service.model.clone();
    p.name = service.name.clone();
    p.window = service.window;
    p.max_tokens = service.max_tokens;
    p.effort = service.effort.clone();
}

fn merge(
    node: &Node,
    settings: &mut Settings,
    owner: &str,
    local: &str,
    rows: Vec<Value>,
) -> Result<bool> {
    let mut keep = std::collections::BTreeSet::new();
    let mut updated = false;
    for row in rows {
        let sid = row["id"].as_str().context("缺少共享编号")?;
        ensure!(
            sid.len() == 32
                && sid.bytes().all(|b| b.is_ascii_hexdigit())
                && keep.insert(sid.to_owned()),
            "无效或重复的共享编号"
        );
        let id = format!("{owner}/{sid}");
        let old = settings.profiles.iter().find(|p| p.id == id);
        if row["unchanged"] == true {
            ensure!(old.is_some(), "共享配置发生变化，请刷新");
            continue;
        }
        let share: Share = serde_json::from_value(row["share"].clone())?;
        ensure!(
            share.owner == owner
                && share.id == sid
                && share.local == local
                && share.roles.get(local) == Some(&share.role)
                && matches!(share.role.as_str(), "use" | "hold" | "manage")
                && share.version > 0
                && share.key_version > 0,
            "共享授权无效"
        );
        share.check(node)?;
        if let Some(s) = old.and_then(|p| p.share.as_ref()) {
            ensure!(
                share.version >= s.version && share.key_version >= s.key_version,
                "共享配置过期"
            );
            if s.version == share.version {
                continue;
            }
        }
        let next = Settings::default().draft(&json!({"profile":row["service"]}), false)?;
        let mut p = old.cloned().unwrap_or_default();
        if p.url != next.url {
            // A destination change never inherits local data permissions.
            p = Profile::default();
            if settings.active == id {
                settings.active.clear()
            }
        }
        copy_service(&mut p, &next);
        p.id = id;
        let key = if share.role == "use" {
            ""
        } else {
            row["key"].as_str().context("未收到持钥授权")?
        };
        p.replace_key(key)?;
        p.share = Some(share);
        if let Some(existing) = settings.profiles.iter_mut().find(|r| r.id == p.id) {
            *existing = p
        } else {
            settings.profiles.push(p)
        }
        updated = true;
    }
    // Only a complete, authenticated response from this owner can retract its
    // replicas. A timeout, a partial reply or another member cannot erase them.
    settings.profiles.retain(|p| {
        let remove = p
            .share
            .as_ref()
            .is_some_and(|s| s.owner == owner && s.role != "owner" && !keep.contains(&s.id));
        if remove {
            if settings.active == p.id {
                settings.active.clear()
            }
            updated = true;
        }
        !remove
    });
    Ok(updated)
}

fn exchange(
    node: &Node,
    local: &mesh::Profile,
    peer: &mesh::Profile,
    request: Value,
) -> Result<Value> {
    let (generation, entry) = node.peers.pairing(&peer.endpoint)?;
    ensure!(
        entry["mesh_member"] == peer.member
            && entry["mesh_incarnation"] == peer.incarnation
            && entry["ssh_user"] == endpoint(peer)["account"]
            && mesh::enrollments_active(&node.state, local, peer)?,
        "同步设备身份或账户变化"
    );
    let packet = delegate::packet(&node.state, request)?;
    let reply = manage::invoke(
        node,
        &peer.endpoint,
        "ai-inference",
        &packet,
        &json!(generation),
    )?;
    ensure!(
        node.peers.pairing(&peer.endpoint)?.0 == generation
            && mesh::enrollments_active(&node.state, local, peer)?,
        "同步连接已变更"
    );
    delegate::verify(peer, &reply)
}

fn pull(node: &Node, peer_key: &str, edit: Option<(&Value, &str)>) -> Result<Value> {
    let (local, members) = participants(node)?;
    let peer = member(&members, peer_key)?;
    let path = node.state.join("ai/settings.json");
    let before = Settings::load(&path)?;
    let mut known = json!({});
    for s in before
        .profiles
        .iter()
        .filter_map(|p| p.share.as_ref())
        .filter(|s| s.owner == peer_key)
    {
        known[&s.id] = json!(s.version);
    }
    let (key, public) = ephemeral()?;
    let mut req = json!({"op":"profiles","direct":true,"from":endpoint(&local),"to":endpoint(peer),"known":known,"reply_key":public});
    if let Some((v, _)) = edit {
        before.check(v)?;
        let draft = before.draft(v, false)?;
        let s = draft.share.as_ref().context("未找到共享配置")?;
        ensure!(s.role == "manage" && s.owner == peer_key, "缺少管理权限");
        let mut update = description(&draft);
        update["binding"] = s.binding();
        for k in ["key", "clear_key", "roles"] {
            update[k] = v["profile"][k].clone()
        }
        req["edit"] = update;
    }
    let reply = exchange(node, &local, peer, req)?;
    let context = &reply["context"];
    ensure!(
        reply["op"] == "profiles"
            && context["from"] == endpoint(peer)
            && context["to"] == endpoint(&local)
            && context["request"] == public,
        "同步响应身份不一致"
    );
    let data = STANDARD.decode(reply["box"].as_str().context("同步结果不完整")?)?;
    let rows =
        serde_json::from_slice(&envelope(key, &context["response"], context, &data, false)?)?;
    let _guard = node.ai.lock().map_err(|_| anyhow::anyhow!("中控不可用"))?;
    let mut current = Settings::load(&path)?;
    ensure!(
        before.revision == current.revision,
        "本机配置已变化，请刷新核对结果"
    );
    let updated = merge(node, &mut current, peer_key, &identity(&local), rows)?;
    if let Some((v, id)) = edit {
        let mut local_edit = v.clone();
        let p = current
            .profiles
            .iter()
            .find(|p| p.id == id)
            .context("授权发生变化，请刷新")?;
        let desc = description(p);
        for (k, v) in desc.as_object().unwrap() {
            local_edit["profile"][k] = v.clone()
        }
        local_edit["profile"]["key"] = json!("");
        local_edit["profile"]["clear_key"] = json!(false);
        return current.edit(node, &path, &local_edit);
    }
    if updated {
        crate::node::private_directory(path.parent().unwrap())?;
        current.sync_write(&path, &before)?
    }
    Ok(Value::Null)
}

pub(super) fn save(node: &Node, v: &Value) -> Result<Value> {
    let path = node.state.join("ai/settings.json");
    let guard = node.ai.lock().map_err(|_| anyhow::anyhow!("中控不可用"))?;
    let mut settings = Settings::load(&path)?;
    settings.check(v)?;
    if v["op"] == "save" {
        if let Some(old) = settings
            .profiles
            .iter()
            .find(|p| p.id == v["profile"]["id"])
        {
            if let Some(s) = old.share.as_ref().filter(|s| s.role == "manage") {
                if changed(old, &settings.draft(v, false)?, &v["profile"])? {
                    drop(guard);
                    let _sync = node
                        .ai_worker
                        .sync
                        .lock()
                        .map_err(|_| anyhow::anyhow!("同步不可用"))?;
                    return pull(node, &s.owner, Some((v, &old.id)))
                        .map_err(|e| anyhow::anyhow!("请刷新核对创建端的配置，勿重复提交。{e}"));
                }
            }
        }
    }
    settings.migrate(&path)?;
    let mut request = v.clone();
    request["revision"] = json!(settings.revision);
    settings.edit(node, &path, &request)
}

pub(super) fn probe(node: &Arc<Node>, settings: &Settings, profile: &Profile) -> Result<Value> {
    let mut preview = settings.clone();
    preview.active = profile.id.clone();
    let host = PanelHost::create(node, &preview)?;
    let candidates = host.candidates();
    ensure!(
        !candidates.is_empty(),
        "没有可用的持钥设备，请检查连接并刷新配置"
    );
    weviar_agent::probe_with(&profile.config(false)?, |config, messages, tools| {
        for worker in &candidates {
            let stamp = json!({"session":settings::nonce()?,"turn":0,"epoch":1});
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let request = weviar_agent::Inference {
                config,
                messages,
                tools,
                stamp: &stamp,
                cancel: &cancel,
            };
            if let Ok(result) = host.remote(worker, &request, &mut |_| {}) {
                return Ok(result);
            }
        }
        bail!("持钥设备未完成测试")
    })
}

// Offline members remain in the roster. Only retirements or a change in
// enrollment invalidate a replica. A conflicted view is not proof of removal.
pub(super) fn reconcile(
    node: &Node,
    settings: &mut Settings,
    path: &std::path::Path,
) -> Result<()> {
    if !settings.profiles.iter().any(|p| p.share.is_some()) {
        return Ok(());
    }
    let Some((_, members, _, conflicts)) = mesh::roster(&node.state)? else {
        return Ok(());
    };
    if !conflicts.is_empty() {
        return Ok(());
    }
    let local = mesh::current_profile(&node.state)?.as_ref().map(identity);
    let before = settings.clone();
    let mut changed = false;
    settings.profiles.retain_mut(|p| {
        let Some(s) = &mut p.share else { return true };
        let valid = |key: &str| member(&members, key).is_ok_and(|m| s.permits(m));
        if local.as_ref() != Some(&s.local) || !valid(&s.local) || !valid(&s.owner) {
            changed = true;
            if s.role == "owner" {
                p.share = None;
                return true;
            }
            return false;
        }
        if s.role == "owner" {
            let gone = s
                .roles
                .keys()
                .filter(|k| !valid(k))
                .cloned()
                .collect::<Vec<_>>();
            if !gone.is_empty() {
                for k in gone {
                    s.accounts.remove(&k);
                    s.roles.remove(&k);
                }
                s.version += 1;
                changed = true;
            }
        }
        true
    });
    if changed {
        if settings.selected().is_none() {
            settings.active.clear()
        }
        settings.sync_write(path, &before)?;
    }
    Ok(())
}

pub(super) fn sync(node: &Node) -> Result<usize> {
    let _guard = node
        .ai_worker
        .sync
        .lock()
        .map_err(|_| anyhow::anyhow!("同步不可用"))?;
    let path = node.state.join("ai/settings.json");
    if path.exists() {
        let _guard = node.ai.lock().map_err(|_| anyhow::anyhow!("中控不可用"))?;
        reconcile(node, &mut Settings::load(&path)?, &path)?;
    }
    let Ok((_, members)) = participants(node) else {
        return Ok(0);
    };
    if members.len() < 2 {
        return Ok(0);
    }
    let mut failed = 0;
    for row in operations::snapshot(node)? {
        if row["local"] == true
            || row["reachable"] != true
            || !row["capabilities"]
                .as_array()
                .is_some_and(|list| list.iter().any(|v| v == CAP))
        {
            continue;
        }
        let key = format!(
            "{}{}",
            row["member"].as_str().unwrap_or(""),
            row["incarnation"].as_str().unwrap_or("")
        );
        if pull(node, &key, None).is_err() {
            failed += 1
        }
    }
    Ok(failed)
}
