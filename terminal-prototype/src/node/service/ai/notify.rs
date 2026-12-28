//! Phone notification delivery driven by the node tick. Session writes record
//! notices durably; this module only selects due deliveries and hands each
//! phone's send to its own task, with at most one in flight per phone.
use super::*;
use weviar_core::assistant::AssistantNoticeResult;
use weviar_core::identity::MemberRef;
use weviar_core::rpc::{ErrorCode, RpcError};

#[derive(Clone)]
struct Target {
    key: String,
    member: MemberRef,
    connection: String,
    success_ms: u64,
}

fn parse_ms(value: &str) -> u64 {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .and_then(|time| u64::try_from(time.timestamp_millis()).ok())
        .unwrap_or(0)
}

pub(super) fn success_ms(row: &Value) -> u64 {
    let mut newest = 0u64;
    for key in ["last_seen", "confirmed_at"] {
        if let Some(value) = row[key].as_str() {
            newest = newest.max(parse_ms(value));
        }
    }
    if let Some(channels) = row["channels"].as_object() {
        for channel in channels.values() {
            if let Some(value) = channel["last_success"].as_str() {
                newest = newest.max(parse_ms(value));
            }
        }
    }
    newest
}

fn build_target(profile: &mesh::Profile, key: &str, rows: &[Value]) -> Option<Target> {
    if profile.native_access.is_none() || profile.ssh_access.is_some() {
        return None;
    }
    let row = rows.iter().find(|row| {
        row["id"] == profile.endpoint
            && row["member"] == profile.member
            && row["incarnation"] == profile.incarnation
    })?;
    if super::remote::notify_support(Some(row)) != Some(true) {
        return None;
    }
    Some(Target {
        key: key.to_owned(),
        member: MemberRef::from(profile),
        connection: String::new(),
        success_ms: success_ms(row),
    })
}

fn target_for(node: &Node, key: &str) -> Option<Target> {
    let members = mesh::active(&node.state).ok()?;
    let profile = members.iter().find(|profile| {
        delegate::identity(profile) == key
            && profile.native_access.is_some()
            && profile.ssh_access.is_none()
    })?;
    let settings = settings::Settings::load(&node.state.join("ai/settings.json")).ok()?;
    if !settings.phones.iter().any(|allowed| allowed == key) {
        return None;
    }
    let rows = operations::snapshot(node).ok()?;
    let mut target = build_target(profile, key, &rows)?;
    let (connection, entry) = node.peers.pairing(&profile.endpoint).ok()?;
    if entry["mesh_member"].as_str() != Some(profile.member.as_str())
        || entry["mesh_incarnation"].as_str() != Some(profile.incarnation.as_str())
    {
        return None;
    }
    target.connection = connection;
    Some(target)
}

fn rejected(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<RpcError>().map(|error| error.code),
        Some(
            ErrorCode::InvalidRequest
                | ErrorCode::UnsupportedProtocol
                | ErrorCode::UnsupportedCapability
                | ErrorCode::PermissionDenied
        )
    )
}

fn send_notify(node: &Arc<Node>, rt: &Arc<Assistant>, key: &str, notice_id: &str) {
    let Some(fresh) = target_for(node, key) else {
        // A temporarily unavailable phone keeps its pending delivery until it
        // can receive; revocation is handled by the plan pass.
        return;
    };
    let claimed = match rt.notice_claim(notice_id, key, weviar_core::clock::unix_ms()) {
        Ok(Some(value)) => value,
        _ => return,
    };
    let operation = json!({
        "method": "assistant.notify",
        "id": notice_id,
        "kind": claimed["kind"],
        "session": claimed["session"],
        "title": claimed["title"],
        "summary": claimed["summary"],
    });
    let request = json!({"method":"assistant","operation":operation});
    let result = node.peers.native_request(
        &fresh.member,
        &fresh.connection,
        &format!("notify-{notice_id}"),
        request,
    );
    let (shown, reason) = match result {
        Ok(value) => match serde_json::from_value::<AssistantNoticeResult>(value) {
            Ok(parsed) => (Some(parsed.shown), parsed.reason),
            Err(_) => (None, Some("手机返回的通知结果无效".to_owned())),
        },
        Err(error) => {
            if rejected(&error) {
                let _ = rt.notice_reject(notice_id, key, Some(&error.to_string()));
                return;
            }
            (None, Some(error.to_string()))
        }
    };
    let _ = rt.notice_finish(
        notice_id,
        key,
        shown,
        reason.as_deref(),
        weviar_core::clock::unix_ms(),
    );
}

fn send_withdraw(node: &Arc<Node>, rt: &Arc<Assistant>, key: &str, notice_id: &str) {
    if let Some(fresh) = target_for(node, key) {
        let request = json!({
            "method": "assistant",
            "operation": {"method":"assistant.withdraw","id":notice_id},
        });
        let result = node.peers.native_request(
            &fresh.member,
            &fresh.connection,
            &format!("withdraw-{notice_id}"),
            request,
        );
        if result.is_ok() || result.as_ref().is_err_and(rejected) {
            let _ = rt.notice_withdraw_finish(notice_id, key);
            return;
        }
    }
    let _ = rt.notice_withdraw_retry(notice_id, key, weviar_core::clock::unix_ms());
}

impl Node {
    pub(super) fn dispatch_notices(self: &Arc<Self>) -> Result<()> {
        let rt = self.assistant()?;
        if !rt.notices_pending(weviar_core::clock::unix_ms())? {
            return Ok(());
        }
        // Reading any of these fails the whole tick without touching records:
        // a transient failure must not look like a revoked phone.
        let Ok(members) = mesh::active(&self.state) else {
            return Ok(());
        };
        let Ok(settings) = settings::Settings::load(&self.state.join("ai/settings.json")) else {
            return Ok(());
        };
        let Ok(rows) = operations::snapshot(self) else {
            return Ok(());
        };
        let authorized: Vec<(&mesh::Profile, String)> = members
            .iter()
            .filter_map(|profile| {
                let key = delegate::identity(profile);
                (settings.phones.iter().any(|allowed| allowed == &key)
                    && profile.native_access.is_some()
                    && profile.ssh_access.is_none())
                .then_some((profile, key))
            })
            .collect();
        let recipients: Vec<String> = authorized.iter().map(|(_, key)| key.clone()).collect();
        let targets: Vec<Target> = authorized
            .iter()
            .filter_map(|(profile, key)| {
                let mut target = build_target(profile, key, &rows)?;
                let (connection, entry) = self.peers.pairing(&profile.endpoint).ok()?;
                if entry["mesh_member"].as_str() != Some(profile.member.as_str())
                    || entry["mesh_incarnation"].as_str() != Some(profile.incarnation.as_str())
                {
                    return None;
                }
                target.connection = connection;
                Some(target)
            })
            .collect();
        let available: Vec<(String, u64)> = targets
            .iter()
            .map(|target| (target.key.clone(), target.success_ms))
            .collect();
        let plan = rt.notices_plan(weviar_core::clock::unix_ms(), &recipients, &available)?;
        if let Some(withdraws) = plan["withdraw"].as_array() {
            for item in withdraws {
                let key = item["phone"].as_str().unwrap_or_default().to_owned();
                let notice_id = item["notice_id"].as_str().unwrap_or_default().to_owned();
                if key.is_empty() || notice_id.is_empty() {
                    continue;
                }
                let Some(guard) = self.ai_worker.claim_send(&key) else {
                    continue;
                };
                let node = self.clone();
                let rt = rt.clone();
                thread::spawn(move || {
                    let _guard = guard;
                    send_withdraw(&node, &rt, &key, &notice_id);
                });
            }
        }
        if let Some(sends) = plan["send"].as_array() {
            for item in sends {
                let key = item["phone"].as_str().unwrap_or_default().to_owned();
                let notice_id = item["notice_id"].as_str().unwrap_or_default().to_owned();
                if key.is_empty() || notice_id.is_empty() {
                    continue;
                }
                let Some(guard) = self.ai_worker.claim_send(&key) else {
                    continue;
                };
                let node = self.clone();
                let rt = rt.clone();
                thread::spawn(move || {
                    let _guard = guard;
                    send_notify(&node, &rt, &key, &notice_id);
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_successful_connection_record_is_used_for_retry() {
        let row = json!({
            "last_seen": "2026-01-01T00:00:05Z",
            "confirmed_at": "2026-01-01T00:00:03Z",
            "channels": {
                "management": {"last_success": "2026-01-01T00:00:04Z"},
                "assistant": {"last_success": "2026-01-01T00:00:07.250Z"}
            }
        });
        let newest = success_ms(&row);
        assert_eq!(newest, parse_ms("2026-01-01T00:00:07.250Z"));
        assert!(newest > parse_ms("2026-01-01T00:00:05Z"));
        assert_eq!(success_ms(&json!({"last_seen": null})), 0);
        assert_eq!(success_ms(&json!({"last_seen": "invalid"})), 0);
    }

    #[test]
    fn explicit_phone_refusals_are_not_retried_but_transient_errors_are() {
        for code in [
            ErrorCode::InvalidRequest,
            ErrorCode::UnsupportedProtocol,
            ErrorCode::UnsupportedCapability,
            ErrorCode::PermissionDenied,
        ] {
            let error = anyhow::Error::new(RpcError::before(code, "拒绝"));
            assert!(rejected(&error), "{code:?}");
        }
        for code in [
            ErrorCode::DeadlineExceeded,
            ErrorCode::ConnectionClosed,
            ErrorCode::CapabilityUnavailable,
            ErrorCode::MemberRevoked,
        ] {
            let error = anyhow::Error::new(RpcError::before(code, "暂时失败"));
            assert!(!rejected(&error), "{code:?}");
        }
    }
}
