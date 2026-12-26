//! Native endpoint adapter for the existing signed WVM1 admission and sync.
//! This runs before native mTLS is available; it never serves business RPC.
use super::{persist, read_limited, unix_ms, Inner, RosterState};
use crate::{identity::{self, MemberRef, Profile}, iroh_transport::{self, DialHint},
    ledger::{Instance, Proof, View}, membership::{self as wire, *}, tls::NativeTrust, tunnel};
use anyhow::{anyhow, ensure, Context, Result};
use crate::iroh_transport::Dialer;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::{BTreeMap, BTreeSet}, fs, path::{Path, PathBuf}, sync::{Arc, Mutex}, time::Duration};
use std::sync::atomic::{AtomicBool, Ordering};
use subtle::ConstantTimeEq;
use tokio::{io::{AsyncRead, AsyncWrite, AsyncWriteExt}, sync::{Mutex as AsyncMutex, Notify, Semaphore}, time::timeout};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Application { ticket: Ticket, expires_at_ms: u64 }

#[derive(Default)]
struct Attempt { due_ms: u64, failures: u32 }

const SYNC_INTERVAL_MS: u64 = 120_000;
// Match the desktop sync cadence in standby. An inbound signed, matching
// roster already defers our return exchange. Do not defer a changed roster.
const STANDBY_INTERVAL_MS: u64 = 180_000;

fn sync_interval(inner: &Inner) -> u64 {
    if inner.membership.standby.load(Ordering::Relaxed) { STANDBY_INTERVAL_MS }
    else { SYNC_INTERVAL_MS }
}

fn retry_interval(failures: u32, standby: bool) -> u64 {
    let backoff = 2u64.pow(failures.min(7));
    if standby { (4_000 * backoff).min(240_000) } else { 1_000 * backoff }
}

pub(super) fn platform_changed(inner: &Inner, status: &Value) {
    let network = &status["network"];
    // Missing telemetry and unvalidated LANs are not evidence of disconnection.
    let unavailable = network["supported"] == true &&
        (network["available"] == false || network["blocked"] == true || network["suspended"] == true);
    let standby = status["screen"]["interactive"] == false;
    let m = &inner.membership;
    let changed = m.unavailable.swap(unavailable, Ordering::Relaxed) != unavailable;
    // Swap under the same lock as sync completion, so a new timer cannot
    // inherit both the new interval and the adjustment for an older timer.
    let Ok(mut schedule) = m.schedule.lock() else { return; };
    let screen_changed = m.standby.swap(standby, Ordering::Relaxed) != standby;
    if screen_changed {
        // Keep the original successful sync as the anchor across screen changes.
        // Never defer forced updates, overdue calls, or retries.
        let extra = STANDBY_INTERVAL_MS - SYNC_INTERVAL_MS;
        let now = unix_ms();
        for attempt in schedule.values_mut().filter(|a| a.due_ms > now && a.failures == 0) {
            attempt.due_ms = if standby { attempt.due_ms.saturating_add(extra) }
                else { attempt.due_ms.saturating_sub(extra) };
        }
    }
    drop(schedule);
    if changed || screen_changed { m.notify.notify_one(); }
}

pub(super) struct Membership {
    path: PathBuf,
    pending: Mutex<Option<Application>>,
    syncing: AsyncMutex<()>,
    schedule: Mutex<BTreeMap<MemberRef, Attempt>>,
    last_sync: Mutex<Value>,
    notify: Notify,
    standby: AtomicBool,
    unavailable: AtomicBool,
    verifying: Semaphore,
}

impl Membership {
    pub(super) fn open(directory: &Path) -> Result<Self> {
        let path = directory.join("join-request.json");
        let pending = if path.try_exists()? {
            Some(serde_json::from_slice(&read_limited(&path, HEADER_LIMIT)?)?)
        } else { None };
        Ok(Self { path, pending: Mutex::new(pending), syncing: AsyncMutex::new(()),
            schedule: Mutex::new(BTreeMap::new()), last_sync: Mutex::new(Value::Null), notify: Notify::new(),
            standby: AtomicBool::new(false), unavailable: AtomicBool::new(false),
            verifying: Semaphore::new(8) })
    }
}

fn current_state<'a>(inner: &Inner, roster: &'a RosterState) -> (&'static str, Vec<&'a Profile>) {
    let local = Instance::from(&inner.profile);
    let state = if roster.active.contains(&MemberRef::from(&inner.profile)) { "active" }
        else if roster.view.removed.contains(&local) { "retired" }
        else if roster.view.members.contains_key(&local) { "conflicted" }
        else { "never_joined" };
    let members = roster.view.members.iter().filter(|(key, _)|roster.view.permits(key)).map(|(_, p)|p).collect();
    (state, members)
}

pub(super) fn status(inner: &Inner) -> Result<Value> {
    // Ticket then roster is also the order used by compare-and-adopt.
    let pending = inner.membership.pending.lock().map_err(|_|anyhow!("入域申请不可用。"))?;
    let roster = inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?;
    let (state, members) = current_state(inner, &roster);
    let mut admission = json!({"state":state});
    if state == "never_joined" {
        if let Some(application) = pending.as_ref().filter(|p|p.ticket.profile == inner.profile) {
            let valid = application.expires_at_ms > unix_ms();
            admission["request_state"] = if valid {"pending"} else {"expired"}.into();
            admission["expires_at_ms"] = application.expires_at_ms.into();
            if valid {
                admission["state"] = "pending".into();
                admission["code"] = application.ticket.encode()?.into();
            }
        }
    }
    Ok(json!({"admission":admission,"members":members,
        "sync":inner.membership.last_sync.lock().map_err(|_|anyhow!("同步状态不可用。"))?.clone()}))
}

pub(super) fn request_join(inner: &Inner) -> Result<()> {
    let mut pending = inner.membership.pending.lock().map_err(|_|anyhow!("入域申请不可用。"))?;
    let roster = inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?;
    let (state, _) = current_state(inner, &roster);
    ensure!(state != "active", "本机已经加入织域。");
    ensure!(state != "conflicted", "本机入域身份冲突，请先在其他成员上解决冲突，再刷新名册。");
    ensure!(state != "retired", "本机入域身份已退役，不能重新使用；当前版本尚不提供重新入域。");
    let application = Application { ticket: Ticket { profile:inner.profile.clone(), challenge:nonce()? },
        expires_at_ms:unix_ms() + JOIN_LIFETIME_SECS * 1000 };
    application.ticket.encode()?;
    persist(&inner.membership.path, &application, false)?;
    *pending = Some(application);
    Ok(())
}

fn erase_application(membership: &Membership) -> Result<()> {
    match fs::remove_file(&membership.path) {
        Ok(()) => {
            #[cfg(unix)] fs::File::open(membership.path.parent().context("申请目录无效。")?)?.sync_all()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(super) fn cancel_join_request(inner: &Inner) -> Result<()> {
    let mut pending = inner.membership.pending.lock().map_err(|_|anyhow!("入域申请不可用。"))?;
    erase_application(&inner.membership)?;
    *pending = None;
    Ok(())
}

fn pending(inner: &Inner, hello: &Hello) -> Result<()> {
    let pending = inner.membership.pending.lock().map_err(|_|anyhow!("入域申请不可用。"))?;
    validate_application(inner, pending.as_ref(), hello)
}

fn validate_application(inner: &Inner, application: Option<&Application>, hello: &Hello) -> Result<()> {
    let token = hello.ticket.as_deref().context("缺少入域申请。")?;
    let application = application.context("申请码已失效。")?;
    ensure!(hex(token,64) && application.expires_at_ms > unix_ms()
        && application.ticket.challenge.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() == 1,
        "申请码已失效。");
    ensure!(application.ticket.profile == inner.profile, "本机入域资料已变化。");
    let roster = inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?;
    ensure!(!roster.view.members.contains_key(&Instance::from(&inner.profile)), "本次入域申请已经使用。");
    Ok(())
}

fn wire_digest(roster: &RosterState) -> Result<&str> {
    if let Some(value) = roster.wire_digest.get() { return Ok(value); }
    let proof = roster.proof.as_ref().context("本机尚未加入织域。")?;
    let value = digest(&serde_json::to_value(proof)?)?;
    Ok(roster.wire_digest.get_or_init(||value))
}

fn can_sync(view: &View, local: &Profile) -> bool {
    // A conflicted enrollment may fetch a resolving signed update. This
    // does not enable business traffic, admission or retired identities.
    let key = Instance::from(local);
    !view.removed.contains(&key) && view.members.get(&key).is_some_and(|p|p.same_enrollment(local))
}

fn snapshot(inner: &Inner) -> Result<(Proof, View)> {
    let roster = inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?;
    Ok((roster.proof.clone().context("本机尚未加入织域。")?, roster.view.clone()))
}

fn combined(local: &Proof, local_view: &View, remote: &Proof) -> Result<(Proof, View)> {
    ensure!(remote.canonical()? == remote.domain, "远端织域标识无效。");
    let mut next = local.clone();
    next.union(remote)?;
    let mut view = next.verify()?;
    // Match desktop mesh::combined: an offline legacy-domain union can add
    // roots only after a prior member witnessed it. Independent removals still
    // converge, and no merge is allowed to undo a known withdrawal.
    let mut allowed = local.roots();
    let roots = next.roots();
    while allowed.len() < roots.len() {
        let before = allowed.len();
        for (left, right) in &view.witnessed_unions {
            if allowed.contains(left) || allowed.contains(right) {
                allowed.insert(left.clone());
                allowed.insert(right.clone());
            }
        }
        if allowed.len() == before { break; }
    }
    if allowed.len() != roots.len() {
        next.retain_roots(&allowed)?;
        view = next.verify()?;
    }
    ensure!(local_view.removed.is_subset(&view.removed), "名册更新试图恢复已退役身份。");
    Ok((next, view))
}

/// Called under the same roster lock for adoption and ordinary anchored sync.
fn commit(inner: &Inner, incoming: Proof, first_adoption: bool, sender: Option<&MemberRef>) -> Result<()> {
    let mut current = inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?;
    let (next, view) = if let Some(prior) = &current.proof { combined(prior, &current.view, &incoming)? }
        else {
            ensure!(first_adoption, "普通同步不能建立新的织域信任。");
            let view = incoming.verify()?;
            ensure!(view.active().iter().any(|p|p.same_enrollment(&inner.profile)
                && p.native_access == inner.profile.native_access), "接纳名册没有包含本机实际原生身份。");
            (incoming, view)
        };
    if let Some(sender) = sender {
        ensure!(view.active().iter().any(|p|MemberRef::from(p) == *sender), "发送此名册的成员授权已经失效。");
    }
    let bytes = serde_json::to_vec(&next)?.len();
    ensure!(bytes <= 7 << 20, "合并后的名册超过大小限制。");
    if bytes > 4 << 20 || next.entries.len() > crate::ledger::CHANGE_LIMIT {
        // Keep the desktop writer's reserved capacity for every enrolled
        // identity's removal, including the causal frontier of the first one.
        let remaining = view.members.keys().filter(|key|!view.removed.contains(*key)).count();
        let reserve = if remaining == 0 {0} else {768 * remaining + 67 * next.heads().len()};
        ensure!(next.entries.len() + remaining <= crate::ledger::LIMIT && bytes + reserve <= 7 << 20,
            "织域没有足够空间保存所有现有身份的撤权记录。");
    }
    NativeTrust::from_verified_view(&view)?;
    persist(&inner.directory.join("roster.json"), &next, false)?;
    inner.trust.update_verified_view(&view)?;
    current.active = view.active().iter().map(MemberRef::from).collect();
    current.proof = Some(next);
    current.wire_digest = Default::default();
    current.view = view;
    Ok(())
}

async fn applied(inner: &Inner) -> Result<()> {
    let active = inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?.active.clone();
    let local_active = active.contains(&MemberRef::from(&inner.profile));
    if let Some(control) = inner.dispatcher.android_control() { control.retain_members(&active, local_active); }
    if local_active { inner.links.retain(&active); } else { inner.links.retain(&BTreeSet::new()); }
    inner.connections.lock().await.retain(|_, entry| {
        let keep = local_active && active.contains(&entry.member)
            && entry.via_member.as_ref().is_none_or(|relay|active.contains(relay));
        if !keep { entry.connection.close(0u32.into(), b"member revoked"); }
        keep
    });
    inner.membership.notify.notify_one();
    Ok(())
}

/// The local fixture/platform import keeps A1's exact first-adoption boundary.
pub(super) async fn install(inner: Arc<Inner>, incoming: Proof) -> Result<()> {
    commit(&inner, incoming, true, None)?;
    applied(&inner).await
}

fn as_proof(value: &Value) -> Result<Proof> { Ok(serde_json::from_value(value.clone())?) }

async fn respond<S: AsyncWrite + Unpin>(inner: &Inner, stream: &mut S, hello: &Hello,
    challenge: &str, reply: Reply) -> Result<()>
{
    let signature = inner.identity.sign(&receipt(hello, challenge, &reply)?);
    tunnel::write_frame(stream, &SignedReply { reply, signature, account_locked:None }, PROOF_LIMIT).await
}

/// WVM1's four-byte prefix has already been consumed by the endpoint router.
pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(inner: Arc<Inner>, stream: &mut S) -> Result<()> {
    let _verification = inner.membership.verifying.try_acquire().context("织域正在核验其他请求。")?;
    let hello: Hello = tunnel::read_frame(stream, HEADER_LIMIT).await?;
    ensure!(hello.action != Action::Ssh, "Android 不提供 SSH 接入。");
    ensure!(hex(&hello.nonce,64) && hex(&hello.from,64) && hex(&hello.member,64)
        && hex(&hello.incarnation,32) && hex(&hello.domain,64) && hex(&hello.digest,64)
        && hello.from != hello.to, "成员握手无效。");
    ensure!(hello.to == inner.profile.endpoint && hello.target_incarnation == inner.profile.incarnation
        && hello.target_member.as_ref().is_none_or(|m|m == &inner.profile.member), "目标成员身份已变化。");
    let local_hash = if hello.action == Action::Admit {
        pending(&inner, &hello)?;
        String::new()
    } else {
        ensure!(hello.ticket.is_none(), "无效的织域请求。");
        if hello.action == Action::Depart {
            ensure!(hello.target_member.as_deref() == Some(inner.profile.member.as_str()), "缺少退出通知接收身份。");
            snapshot(&inner)?;
            String::new()
        } else { wire_digest(&*inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?)?.to_owned() }
    };
    let challenge = nonce()?;
    let signature = inner.identity.sign(&transcript("server", &hello, &challenge, &local_hash, "")?);
    tunnel::write_frame(stream, &Challenge { nonce:challenge.clone(), digest:local_hash.clone(), signature, ended:None }, HEADER_LIMIT).await?;
    let request: Request = tunnel::read_frame(stream, PROOF_LIMIT).await?;
    if let Some(proof) = &request.proof {
        ensure!(proof["domain"] == hello.domain, "织域证明与握手不匹配。");
    } else {
        ensure!(inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?.proof.as_ref().is_some_and(|p|p.domain == hello.domain), "缺少织域变更证明。");
    }
    let supplied = request.proof.as_ref().map(digest).transpose()?.unwrap_or_else(||local_hash.clone());
    ensure!(supplied == hello.digest, "织域名册摘要不匹配。");
    if hello.action != Action::Depart {
        ensure!(request.departing.is_none(), "无效的织域请求。");
        identity::verify(&hello.member, &transcript("client", &hello, &challenge, &local_hash, &supplied)?, &request.signature)?;
    }
    let sender = MemberRef { endpoint:hello.from.clone(), member:hello.member.clone(), incarnation:hello.incarnation.clone() };
    if hello.action == Action::Admit {
        let incoming = as_proof(request.proof.as_ref().context("缺少织域名册。")?)?;
        let view = incoming.verify()?;
        ensure!(view.active().iter().any(|p|MemberRef::from(p) == sender)
            && view.active().iter().any(|p|p == &inner.profile), "接纳操作的织域身份无效。");
        {
            let mut pending = inner.membership.pending.lock().map_err(|_|anyhow!("入域申请不可用。"))?;
            validate_application(&inner, pending.as_ref(), &hello)?;
            commit(&inner, incoming, true, Some(&sender))?;
            *pending = None;
            erase_application(&inner.membership)?;
        }
        applied(&inner).await?;
        return respond(&inner, stream, &hello, &challenge, Reply { projects:None, proof:None, applied:true }).await;
    }
    if hello.action == Action::Depart {
        ensure!(request.signature.is_empty(), "无效的退域通知。");
        let old = request.departing.as_ref().context("缺少退出身份。")?;
        let proof = as_proof(request.proof.as_ref().context("缺少退出记录。")?)?;
        if old.same_enrollment(&inner.profile) {
            ensure!(wire::verify_removal(&proof, &inner.profile, false)?, "缺少本机原入域身份的退役记录。");
        } else {
            ensure!(MemberRef::from(old) == sender && wire::verify_removal(&proof, old, true)?,
                "本次请求只能送达该身份已签署的退出记录。");
        }
        commit(&inner, proof, false, None)?;
        applied(&inner).await?;
        return respond(&inner, stream, &hello, &challenge, Reply { projects:None, proof:None, applied:true }).await;
    }
    // Recheck under the same lock after the signed challenge. A commit
    // during the handshake invalidates the cached digest.
    let matched = hello.action == Action::Sync && request.proof.is_none() && {
        let roster = inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?;
        roster.active.contains(&sender) && roster.active.contains(&MemberRef::from(&inner.profile))
            && wire_digest(&roster)? == supplied
    };
    let proof = if matched { None } else {
        let (local, before) = snapshot(&inner)?;
        let incoming = request.proof.as_ref().map(as_proof).transpose()?;
        let projected = if let Some(proof) = &incoming { combined(&local, &before, proof)?.1 } else { before.clone() };
        let matches = |p: &Profile|MemberRef::from(p) == sender;
        let present = projected.active().iter().any(matches);
        let known = before.active().into_iter().find(matches);
        if !present {
            if let Some(proof) = incoming.as_ref().filter(|p|wire::verify_removal(p, &inner.profile, false).unwrap_or(false)) {
                commit(&inner, proof.clone(), false, None)?;
                applied(&inner).await?;
                return respond(&inner, stream, &hello, &challenge, Reply { projects:None, proof:None, applied:true }).await;
            }
            if known.is_none() {
                let old = before.members.values().find(|p|matches(p)).context("未知成员。")?;
                let proof = wire::removal_proof(&local, old, false)?.context("未知成员。")?;
                return respond(&inner, stream, &hello, &challenge,
                    Reply { projects:None, proof:Some(serde_json::to_value(proof)?), applied:true }).await;
            }
            ensure!(known.as_ref().is_some_and(|old|incoming.as_ref()
                .is_some_and(|proof|wire::verify_removal(proof, old, false).unwrap_or(false))),
                "已退役的身份只能送达其退出记录。");
        }
        if let Some(proof) = incoming { commit(&inner, proof, false, present.then_some(&sender))?; applied(&inner).await?; }
        let (current, view) = snapshot(&inner)?;
        let removed = if !view.active().iter().any(matches) {
            Some(view.members.values().find(|p|matches(p)).context("未知成员。")?)
        } else if !view.permits(&Instance::from(&inner.profile)) { Some(&inner.profile) } else { None };
        let proof = if let Some(old) = removed { wire::removal_proof(&current, old, false)?.map(serde_json::to_value).transpose()? }
            else {
                let value = serde_json::to_value(current)?;
                (digest(&value)? != supplied).then_some(value)
            };
        proof
    };
    respond(&inner, stream, &hello, &challenge, Reply { projects:None, proof, applied:true }).await?;
    // The authenticated peer just confirmed the same roster. Avoid a second,
    // outgoing handshake for this generation. Preserve initial and forced probes.
    if matched {
        let mut schedule = inner.membership.schedule.lock().map_err(|_|anyhow!("同步计划不可用。"))?;
        if let Some(attempt) = schedule.get_mut(&sender).filter(|a| a.due_ms != 0 && a.failures == 0) {
            attempt.due_ms = unix_ms() + sync_interval(&inner);
            inner.membership.notify.notify_one();
        }
    }
    Ok(())
}

async fn exchange_on(inner: &Arc<Inner>, endpoint: &Dialer, target: &Profile,
    proof: &Proof, action: Action, ticket: Option<String>, hint: &DialHint) -> Result<Reply>
{
    let mut trace = inner.diagnostics.begin(inner.run_epoch.load(std::sync::atomic::Ordering::Acquire),
        "outbound", None);
    trace.phase(if action == Action::Admit {"membership_admit"} else {"membership_sync"});
    let result: Result<Reply> = async {
        ensure!(hint.endpoint == target.endpoint, "连接提示与申请设备不匹配。");
        let value = serde_json::to_value(proof)?;
        let hash = digest(&value)?;
        let hello = Hello { action, domain:proof.domain.clone(), from:inner.profile.endpoint.clone(),
            member:inner.profile.member.clone(), incarnation:inner.profile.incarnation.clone(), to:target.endpoint.clone(),
            target_incarnation:target.incarnation.clone(), target_member:None, nonce:nonce()?, digest:hash.clone(), ticket };
        let connection = iroh_transport::dial_observed(endpoint, hint, |observation|trace.dial(observation)).await?;
        trace.connection(&connection);
        // This one-shot exchange must also close its Iroh connection when cancelled
        // during setup or while waiting for the signed receipt.
        let _owned = super::PendingConnection { connection, established:false };
        trace.phase("stream_open");
        let mut stream = iroh_transport::open_stream(&_owned.connection).await?;
        trace.phase("wvm1_hello");
        stream.write_all(MAGIC).await?;
        tunnel::write_frame(&mut stream, &hello, HEADER_LIMIT).await?;
        trace.phase("wvm1_challenge");
        let challenge: Challenge = tunnel::read_frame(&mut stream, HEADER_LIMIT).await?;
        ensure!(challenge.ended.is_none() && hex(&challenge.nonce,64)
            && (challenge.digest.is_empty() || hex(&challenge.digest,64)), "对端挑战无效。");
        identity::verify(&target.member, &transcript("server", &hello, &challenge.nonce, &challenge.digest, "")?, &challenge.signature)?;
        let (_, current) = snapshot(inner)?;
        ensure!((current.permits(&Instance::from(&inner.profile)) || (action == Action::Sync && can_sync(&current,&inner.profile)))
            && (action == Action::Admit || current.permits(&Instance::from(target))), "同步成员已失效。");
        let signature = inner.identity.sign(&transcript("client", &hello, &challenge.nonce, &challenge.digest, &hash)?);
        let request = Request { projects:None, proof:(hash != challenge.digest).then_some(value), signature, departing:None };
        trace.phase("wvm1_request");
        tunnel::write_frame(&mut stream, &request, PROOF_LIMIT).await?;
        trace.phase("wvm1_receipt");
        let signed: SignedReply = tunnel::read_frame(&mut stream, PROOF_LIMIT).await?;
        trace.phase("wvm1_verify");
        identity::verify(&target.member, &receipt(&hello, &challenge.nonce, &signed.reply)?, &signed.signature)?;
        Ok(signed.reply)
    }.await;
    match &result {
        Ok(_) => trace.finish("ok", None),
        Err(error) => trace.finish("failed", Some(&format!("{error:#}"))),
    }
    result
}

async fn sync_to(inner: &Arc<Inner>, endpoint: &Dialer, target: &Profile) -> Result<()> {
    let (proof, view) = snapshot(inner)?;
    ensure!(can_sync(&view, &inner.profile) && view.permits(&Instance::from(target)), "同步成员已失效。");
    let hint = DialHint { endpoint:target.endpoint.clone(), direct_addresses:Vec::new(), relay_url:None };
    let reply = exchange_on(inner, endpoint, target, &proof, Action::Sync, None, &hint).await?;
    if let Some(incoming) = &reply.proof {
        let incoming = as_proof(incoming)?;
        let removal = wire::verify_removal(&incoming, target, false)?
            || wire::verify_removal(&incoming, &inner.profile, false)?;
        commit(inner, incoming, false, (!removal).then_some(&MemberRef::from(target)))?;
        applied(inner).await?;
    }
    ensure!(reply.applied, "名册已同步，对端成员授权仍待应用。");
    Ok(())
}

/// A local Rust host can accept an application using the same exchange as
/// ordinary sync. Android FFI and MCP deliberately do not expose this method.
/// The native_lab host uses it instead of importing a roster into the phone.
pub(super) async fn admit(inner: Arc<Inner>, code: &str, hint_json: &str) -> Result<Value> {
    ensure!(code.len() <= HEADER_LIMIT + JOIN_PREFIX.len() && hint_json.len() <= HEADER_LIMIT, "接纳参数过长。");
    let ticket = Ticket::decode(code)?;
    if let Some(access) = &ticket.profile.native_access { crate::tls::validate_native_access(access)?; }
    let hint = if hint_json.trim().is_empty() || hint_json.trim() == "{}" {
        DialHint { endpoint:ticket.profile.endpoint.clone(), direct_addresses:Vec::new(), relay_url:None }
    } else { serde_json::from_str::<DialHint>(hint_json)? };
    ensure!(hint.endpoint == ticket.profile.endpoint, "连接提示与申请设备不匹配。");
    let (current, view) = snapshot(&inner)?;
    ensure!(view.permits(&Instance::from(&inner.profile)), "本机成员身份已失效。");
    ensure!(ticket.profile.endpoint != inner.profile.endpoint && ticket.profile.member != inner.profile.member, "不能接纳本机。");
    if let Some(enrolled) = view.active().into_iter().find(|p|p.same_enrollment(&ticket.profile)) {
        return Ok(json!({"accepted":true,"already_member":true,"profile":enrolled,"authorization_error":null}));
    }
    ensure!(current.entries.len() < crate::ledger::CHANGE_LIMIT, "织域普通成员变更历史已满。");
    let offer = current.changed(&MemberRef::from(&inner.profile),
        crate::ledger::Change::Include(ticket.profile.clone()), &inner.identity)?;
    ensure!(serde_json::to_vec(&offer)?.len() <= 4 << 20, "接纳名册超过普通变更的大小限制。");
    let endpoint = inner.running.lock().map_err(|_|anyhow!("核心状态不可用。"))?
        .as_ref().map(|r|r.endpoint.clone()).context("原生节点尚未启动。")?;
    let reply = timeout(Duration::from_secs(30), exchange_on(&inner, &endpoint, &ticket.profile,
        &offer, Action::Admit, Some(ticket.challenge), &hint)).await
        .context("未确认接纳结果，请先查询成员状态。")??;
    // The applicant has durably installed this exact offer and signed its
    // receipt. A lost receipt instead converges through ordinary WVM1 sync.
    commit(&inner, offer, false, None)?;
    applied(&inner).await?;
    Ok(json!({"accepted":true,"profile":ticket.profile,"authorization_error":
        (!reply.applied).then_some("对端已加入，成员授权尚待应用。")}))
}

pub(super) fn network_changed(inner: &Inner) -> Result<()> {
    for attempt in inner.membership.schedule.lock().map_err(|_|anyhow!("同步计划不可用。"))?.values_mut() {
        attempt.due_ms = 0;
    }
    inner.membership.notify.notify_one();
    Ok(())
}

async fn refresh_on(inner: Arc<Inner>, endpoint: &Dialer, forced: bool) -> Result<()> {
    let _syncing = inner.membership.syncing.lock().await;
    if !forced && inner.membership.unavailable.load(Ordering::Relaxed) { return Ok(()); }
    let targets = {
        let roster = inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?;
        if !can_sync(&roster.view,&inner.profile) { return Ok(()); }
        roster.view.active().into_iter().filter(|p|!p.same_enrollment(&inner.profile)).collect::<Vec<_>>()
    };
    let now = unix_ms();
    let target = {
        let mut schedule = inner.membership.schedule.lock().map_err(|_|anyhow!("同步计划不可用。"))?;
        let active: BTreeSet<_> = targets.iter().map(MemberRef::from).collect();
        schedule.retain(|member, _|active.contains(member));
        targets.into_iter().filter(|p|forced || schedule.get(&MemberRef::from(p)).is_none_or(|a|a.due_ms <= now))
            .min_by_key(|p|schedule.get(&MemberRef::from(p)).map_or(0, |a|a.due_ms))
    };
    let Some(target) = target else { return Ok(()); };
    let result = match timeout(Duration::from_secs(30), sync_to(&inner, endpoint, &target)).await {
        Ok(result) => result,
        Err(_) => Err(anyhow!("成员同步超时。")),
    };
    let member = MemberRef::from(&target);
    let mut schedule = inner.membership.schedule.lock().map_err(|_|anyhow!("同步计划不可用。"))?;
    let attempt = schedule.entry(member.clone()).or_default();
    if result.is_ok() {
        attempt.failures = 0;
        attempt.due_ms = unix_ms() + sync_interval(&inner);
    } else {
        attempt.failures = attempt.failures.saturating_add(1);
        let standby = inner.membership.standby.load(Ordering::Relaxed);
        attempt.due_ms = unix_ms() + retry_interval(attempt.failures, standby);
    }
    *inner.membership.last_sync.lock().map_err(|_|anyhow!("同步状态不可用。"))? = json!({
        "member":member,"sampled_at_ms":unix_ms(),"ok":result.is_ok(),"error":result.as_ref().err().map(|e|format!("{e:#}"))});
    result
}

pub(super) async fn refresh(inner: Arc<Inner>) -> Result<()> {
    let endpoint = inner.running.lock().map_err(|_|anyhow!("核心状态不可用。"))?
        .as_ref().map(|r|r.endpoint.clone()).context("原生节点尚未启动。")?;
    refresh_on(inner, &endpoint, true).await
}

fn next_sync_delay(inner: &Inner) -> Result<Option<Duration>> {
    if inner.membership.unavailable.load(Ordering::Relaxed) { return Ok(None); }
    let roster = inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?;
    let local = MemberRef::from(&inner.profile);
    if !can_sync(&roster.view,&inner.profile) { return Ok(None); }
    let schedule = inner.membership.schedule.lock().map_err(|_|anyhow!("同步计划不可用。"))?;
    let now = unix_ms();
    Ok(roster.active.iter().filter(|member| *member != &local)
        .map(|member| Duration::from_millis(schedule.get(member).map_or(0, |attempt|
            attempt.due_ms.saturating_sub(now))))
        .min())
}

pub(super) async fn run(inner: Arc<Inner>, endpoint: Dialer) {
    loop {
        // Sleep until useful work is due. Admission, roster and OS network
        // changes keep their immediate Notify wakeup even while idle.
        let Some(delay) = next_sync_delay(&inner).unwrap_or(Some(Duration::from_secs(2))) else {
            inner.membership.notify.notified().await;
            continue;
        };
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = inner.membership.notify.notified() => continue,
        }
        // The owning endpoint lifecycle aborts this worker before closing Iroh.
        let _ = refresh_on(inner.clone(), &endpoint, false).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::NativeNode;
    use crate::ledger::Change;
    use tokio::io::DuplexStream;

    fn state(node: &NativeNode) -> Value { serde_json::from_str(&node.status().unwrap()).unwrap() }

    fn code(node: &NativeNode) -> Ticket {
        request_join(&node.inner).unwrap();
        Ticket::decode(state(node)["admission"]["code"].as_str().unwrap()).unwrap()
    }

    async fn client(stream: &mut DuplexStream, source: &Inner, target: &Profile, proof: &Proof,
        action: Action, ticket: Option<String>, departing: Option<Profile>) -> Result<Reply>
    {
        let value = serde_json::to_value(proof)?;
        let hash = digest(&value)?;
        let hello = Hello { action, domain:proof.domain.clone(), from:source.profile.endpoint.clone(),
            member:source.profile.member.clone(), incarnation:source.profile.incarnation.clone(),
            to:target.endpoint.clone(), target_incarnation:target.incarnation.clone(),
            target_member:(action == Action::Depart).then(||target.member.clone()), nonce:nonce()?, digest:hash.clone(), ticket };
        // serve() receives the already-consumed WVM1 prefix, exactly as the
        // production endpoint router hands it off.
        tunnel::write_frame(stream, &hello, HEADER_LIMIT).await?;
        let challenge: Challenge = tunnel::read_frame(stream, HEADER_LIMIT).await?;
        identity::verify(&target.member, &transcript("server", &hello, &challenge.nonce, &challenge.digest, "")?, &challenge.signature)?;
        let signature = if action == Action::Depart { String::new() } else {
            source.identity.sign(&transcript("client", &hello, &challenge.nonce, &challenge.digest, &hash)?)
        };
        tunnel::write_frame(stream, &Request { projects:None, proof:(hash != challenge.digest).then_some(value),
            signature, departing }, PROOF_LIMIT).await?;
        let signed: SignedReply = tunnel::read_frame(stream, PROOF_LIMIT).await?;
        identity::verify(&target.member, &receipt(&hello, &challenge.nonce, &signed.reply)?, &signed.signature)?;
        Ok(signed.reply)
    }

    fn exchange(server: &NativeNode, source: &NativeNode, proof: &Proof, action: Action,
        ticket: Option<String>, departing: Option<Profile>) -> (Result<()>, Result<Reply>)
    {
        let (mut receiver, mut sender) = tokio::io::duplex(PROOF_LIMIT);
        let inner = server.inner.clone();
        let target = inner.profile.clone();
        server.runtime.block_on(async {
            timeout(Duration::from_secs(3), async {
                tokio::join!(async move { serve(inner, &mut receiver).await },
                    client(&mut sender, &source.inner, &target, proof, action, ticket, departing))
            }).await.expect("bounded in-memory membership exchange")
        })
    }

    fn create(node: &NativeNode) -> Proof {
        let proof = Proof::create(node.inner.profile.clone(), &node.inner.identity).unwrap();
        node.install_roster(&serde_json::to_string(&proof).unwrap()).unwrap();
        proof
    }

    #[test]
    fn membership_worker_waits_for_due_peers_and_network_change_wakes_it() {
        let temporary = tempfile::tempdir().unwrap();
        let host = NativeNode::open(temporary.path().join("host").to_str().unwrap(), "idle host").unwrap();
        let peer = NativeNode::open(temporary.path().join("peer").to_str().unwrap(), "idle peer").unwrap();
        assert_eq!(next_sync_delay(&host.inner).unwrap(),None);
        let proof = create(&host).changed(&MemberRef::from(&host.inner.profile),
            Change::Include(peer.inner.profile.clone()),&host.inner.identity).unwrap();
        host.install_roster(&serde_json::to_string(&proof).unwrap()).unwrap();
        assert_eq!(next_sync_delay(&host.inner).unwrap(),Some(Duration::ZERO));
        host.inner.membership.schedule.lock().unwrap().insert(MemberRef::from(&peer.inner.profile),
            Attempt {due_ms:unix_ms()+120_000,failures:0});
        assert!(next_sync_delay(&host.inner).unwrap().unwrap() > Duration::from_secs(60));
        for _ in 0..2 {
            host.update_platform_status(r#"{"screen":{"interactive":false}}"#).unwrap();
            let delay = next_sync_delay(&host.inner).unwrap().unwrap().as_secs();
            assert!((170..=180).contains(&delay));
            host.update_platform_status(r#"{"screen":{"interactive":true}}"#).unwrap();
            let delay = next_sync_delay(&host.inner).unwrap().unwrap().as_secs();
            assert!((110..=120).contains(&delay));
        }
        for reason in [json!({"blocked":true}),json!({"suspended":true}),json!({"available":false})] {
            let mut network = reason;
            network["supported"] = json!(true);
            host.update_platform_status(&json!({"screen":{"interactive":false},"network":network}).to_string()).unwrap();
            assert_eq!(next_sync_delay(&host.inner).unwrap(), None);
        }
        assert_eq!(retry_interval(1,false),2_000);
        assert_eq!(sync_interval(&host.inner), 180_000);
        assert_eq!(retry_interval(1,true),8_000);
        assert_eq!(retry_interval(99,true),240_000);
        network_changed(&host.inner).unwrap();
        assert_eq!(next_sync_delay(&host.inner).unwrap(),None);
        host.update_platform_status(r#"{"screen":{"interactive":true},"network":{"supported":true,"available":true,"validated":false}}"#).unwrap();
        assert_eq!(sync_interval(&host.inner),120_000);
        assert_eq!(next_sync_delay(&host.inner).unwrap(),Some(Duration::ZERO));
    }

    #[test]
    fn matching_inbound_sync_defers_only_a_healthy_scheduled_return_call() {
        let temporary = tempfile::tempdir().unwrap();
        let host = NativeNode::open(temporary.path().join("host").to_str().unwrap(), "host").unwrap();
        let peer = NativeNode::open(temporary.path().join("peer").to_str().unwrap(), "peer").unwrap();
        let initial = create(&host);
        assert_eq!(next_sync_delay(&host.inner).unwrap(), None);
        let proof = initial.changed(&MemberRef::from(&host.inner.profile),
            Change::Include(peer.inner.profile.clone()), &host.inner.identity).unwrap();
        host.install_roster(&serde_json::to_string(&proof).unwrap()).unwrap();
        let member = MemberRef::from(&peer.inner.profile);
        for (due_ms, failures) in [(1, 0), (0, 0), (1, 1)] {
            host.inner.membership.schedule.lock().unwrap().insert(member.clone(), Attempt {due_ms, failures});
            let (result, reply) = exchange(&host, &peer, &proof, Action::Sync, None, None);
            result.unwrap();
            assert!(reply.unwrap().proof.is_none());
            let delay = next_sync_delay(&host.inner).unwrap().unwrap();
            if due_ms == 0 || failures > 0 { assert!(delay.is_zero()); }
            else { assert!(delay > Duration::from_secs(110) && delay <= Duration::from_secs(120)); }
        }
    }

    #[test]
    fn local_client_accepts_a_real_application_over_direct_wvm1() {
        let temporary = tempfile::tempdir().unwrap();
        let host = NativeNode::open(temporary.path().join("host").to_str().unwrap(), "synthetic host").unwrap();
        let applicant = NativeNode::open(temporary.path().join("applicant").to_str().unwrap(), "synthetic applicant").unwrap();
        create(&host);
        host.start(r#"{"direct_only":true}"#).unwrap();
        applicant.start(r#"{"direct_only":true}"#).unwrap();
        let ticket = code(&applicant);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let addresses = loop {
            let current = state(&applicant);
            let addresses: Vec<_> = current["endpoint"]["direct_addrs"].as_array().into_iter().flatten()
                .filter_map(Value::as_str).take(8).map(str::to_owned).collect();
            if !addresses.is_empty() { break addresses; }
            assert!(std::time::Instant::now() < deadline, "direct-only endpoint published no address");
            std::thread::sleep(Duration::from_millis(20));
        };
        let hint = DialHint { endpoint:ticket.profile.endpoint.clone(), direct_addresses:addresses, relay_url:None };
        let result: Value = serde_json::from_str(&host.accept_join(&ticket.encode().unwrap(),
            &serde_json::to_string(&hint).unwrap()).unwrap()).unwrap();
        assert_eq!(result["accepted"], true);
        assert_eq!(state(&applicant)["admission"]["state"], "active");
        assert_eq!(state(&host)["members"].as_array().unwrap().len(), 2);
        let observed = state(&host);
        let diagnostics = &observed["connection_diagnostics"];
        let admission = diagnostics.as_array().unwrap().iter().find(|entry|
            entry["steps"].as_array().unwrap().iter().any(|step|step["phase"] == "membership_admit")).unwrap();
        assert_eq!(admission["status"], "ok");
        assert_eq!(admission["peer_endpoint"], ticket.profile.endpoint);
        let phases: Vec<_> = admission["steps"].as_array().unwrap().iter()
            .filter_map(|step|step["phase"].as_str()).collect();
        assert!(phases.contains(&"address_resolve") && phases.contains(&"iroh_handshake")
            && phases.contains(&"wvm1_receipt") && phases.contains(&"wvm1_verify"));
        assert!(!admission["paths"].as_array().unwrap().is_empty());
        assert_eq!(admission["dial_hint"]["endpoint"], ticket.profile.endpoint);
        let candidates = admission["known_addresses"].as_array().unwrap();
        assert!(!candidates.is_empty() && candidates.len() <= 2);
        assert!(candidates.iter().all(|sample|sample["addresses"].as_array().unwrap().len() <= 16));
        assert!(!diagnostics.to_string().contains(&ticket.challenge), "diagnostics must not retain admission tickets");
        let retried: Value = serde_json::from_str(&host.accept_join(&ticket.encode().unwrap(), "{}").unwrap()).unwrap();
        assert_eq!(retried["already_member"], true);
        applicant.stop().unwrap();
        host.stop().unwrap();
    }

    #[test]
    fn application_survives_reload_and_cancellation_invalidates_old_challenge() {
        let temporary = tempfile::tempdir().unwrap();
        let directory = temporary.path().join("applicant");
        let applicant = NativeNode::open(directory.to_str().unwrap(), "synthetic applicant").unwrap();
        assert_eq!(state(&applicant)["admission"]["state"], "never_joined");
        let original = code(&applicant);
        drop(applicant);
        let applicant = NativeNode::open(directory.to_str().unwrap(), "synthetic applicant").unwrap();
        let recovered = Ticket::decode(state(&applicant)["admission"]["code"].as_str().unwrap()).unwrap();
        assert_eq!(recovered.challenge, original.challenge);
        assert_eq!(recovered.profile, original.profile);
        cancel_join_request(&applicant.inner).unwrap();
        assert_eq!(state(&applicant)["admission"]["state"], "never_joined");
        let replacement = code(&applicant);
        assert_ne!(replacement.challenge, original.challenge);
        let host_dir = temporary.path().join("host");
        let host = NativeNode::open(host_dir.to_str().unwrap(), "synthetic host").unwrap();
        let proof = create(&host).changed(&MemberRef::from(&host.inner.profile),
            Change::Include(applicant.inner.profile.clone()), &host.inner.identity).unwrap();
        let (server, client) = exchange(&applicant, &host, &proof, Action::Admit, Some(original.challenge), None);
        assert!(server.is_err() && client.is_err());
        {
            let mut pending = applicant.inner.membership.pending.lock().unwrap();
            pending.as_mut().unwrap().expires_at_ms = unix_ms() - 1;
        }
        assert_eq!(state(&applicant)["admission"]["request_state"], "expired");
        assert!(state(&applicant)["admission"]["code"].is_null());
        let (server, client) = exchange(&applicant, &host, &proof, Action::Admit, Some(replacement.challenge), None);
        assert!(server.is_err() && client.is_err());
    }

    #[test]
    fn admission_is_durable_and_sync_recovers_an_unrecorded_acceptance() {
        let temporary = tempfile::tempdir().unwrap();
        let host = NativeNode::open(temporary.path().join("host").to_str().unwrap(), "synthetic host").unwrap();
        let directory = temporary.path().join("applicant");
        let applicant = NativeNode::open(directory.to_str().unwrap(), "synthetic applicant").unwrap();
        let ticket = code(&applicant);
        let proof = create(&host).changed(&MemberRef::from(&host.inner.profile),
            Change::Include(applicant.inner.profile.clone()), &host.inner.identity).unwrap();
        let (server, client) = exchange(&applicant, &host, &proof, Action::Admit, Some(ticket.challenge), None);
        server.unwrap();
        assert!(client.unwrap().applied);
        assert_eq!(state(&applicant)["admission"]["state"], "active");
        assert!(request_join(&applicant.inner).is_err());
        // Simulate a lost desktop receipt: its durable root still lacks Include.
        assert_eq!(state(&host)["members"].as_array().unwrap().len(), 1);
        drop(applicant);
        let applicant = NativeNode::open(directory.to_str().unwrap(), "synthetic applicant").unwrap();
        assert_eq!(state(&applicant)["admission"]["state"], "active");
        assert!(!directory.join("join-request.json").exists());
        let (server, client) = exchange(&host, &applicant, &proof, Action::Sync, None, None);
        server.unwrap();
        assert!(client.unwrap().applied);
        assert_eq!(state(&host)["members"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn conflicting_phone_can_fetch_a_resolving_roster_without_rejoining() {
        let temporary = tempfile::tempdir().unwrap();
        let open = |name:&str| NativeNode::open(temporary.path().join(name).to_str().unwrap(), name).unwrap();
        let host = open("host");
        let phone = open("phone");
        let mut other = open("other").inner.profile.clone();
        other.endpoint = phone.inner.profile.endpoint.clone();
        let root = create(&host);
        let actor = MemberRef::from(&host.inner.profile);
        let mut roster = root.changed(&actor, Change::Include(phone.inner.profile.clone()), &host.inner.identity).unwrap();
        phone.install_roster(&serde_json::to_string(&roster).unwrap()).unwrap();
        let branch = root.changed(&actor, Change::Include(other.clone()), &host.inner.identity).unwrap();
        roster.union(&branch).unwrap();
        phone.install_roster(&serde_json::to_string(&roster).unwrap()).unwrap();
        assert_eq!(state(&phone)["admission"]["state"], "conflicted");
        assert!(request_join(&phone.inner).is_err());
        assert_eq!(next_sync_delay(&phone.inner).unwrap(), Some(Duration::ZERO));
        let old_digest = wire_digest(&phone.inner.roster.lock().unwrap()).unwrap().to_owned();
        let resolved = roster.changed(&actor, Change::Remove(Instance::from(&other)), &host.inner.identity).unwrap();
        host.install_roster(&serde_json::to_string(&resolved).unwrap()).unwrap();
        let (server, response) = exchange(&host, &phone, &roster, Action::Sync, None, None);
        server.unwrap();
        phone.install_roster(&response.unwrap().proof.unwrap().to_string()).unwrap();
        assert_eq!(state(&phone)["admission"]["state"], "active");
        assert_ne!(wire_digest(&phone.inner.roster.lock().unwrap()).unwrap(),old_digest);
        let (server, response) = exchange(&phone, &host, &resolved, Action::Sync, None, None);
        server.unwrap();
        assert!(response.unwrap().proof.is_none());
    }

    #[test]
    fn retirement_sync_only_returns_its_causal_proof_and_prevents_identity_reuse() {
        let temporary = tempfile::tempdir().unwrap();
        let host = NativeNode::open(temporary.path().join("host").to_str().unwrap(), "synthetic host").unwrap();
        let applicant = NativeNode::open(temporary.path().join("applicant").to_str().unwrap(), "synthetic applicant").unwrap();
        let newcomer = NativeNode::open(temporary.path().join("later").to_str().unwrap(), "later synthetic member").unwrap();
        let actor = MemberRef::from(&host.inner.profile);
        let old = create(&host).changed(&actor, Change::Include(applicant.inner.profile.clone()), &host.inner.identity).unwrap();
        for node in [&host, &applicant] { node.install_roster(&serde_json::to_string(&old).unwrap()).unwrap(); }
        let removed = old.changed(&actor, Change::Remove(Instance::from(&applicant.inner.profile)), &host.inner.identity).unwrap();
        let later = removed.changed(&actor, Change::Include(newcomer.inner.profile.clone()), &host.inner.identity).unwrap();
        host.install_roster(&serde_json::to_string(&later).unwrap()).unwrap();
        let (server, client) = exchange(&host, &applicant, &old, Action::Sync, None, None);
        server.unwrap();
        let proof = as_proof(client.unwrap().proof.as_ref().unwrap()).unwrap();
        assert!(wire::verify_removal(&proof, &applicant.inner.profile, false).unwrap());
        assert!(!proof.verify().unwrap().members.contains_key(&Instance::from(&newcomer.inner.profile)));
        // A later whole roster is not a narrow removal notification.
        let (server, client) = exchange(&applicant, &host, &later, Action::Depart, None, Some(applicant.inner.profile.clone()));
        assert!(server.is_err() && client.is_err());
        let (server, client) = exchange(&applicant, &host, &proof, Action::Depart, None, Some(applicant.inner.profile.clone()));
        server.unwrap();
        assert!(client.unwrap().applied);
        assert_eq!(state(&applicant)["admission"]["state"], "retired");
        assert!(request_join(&applicant.inner).is_err());
    }
}
