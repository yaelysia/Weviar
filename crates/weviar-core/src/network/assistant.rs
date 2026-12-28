//! Register the assistant provider on the one service-owned native core.
use super::*;
use crate::assistant::{
    AssistantContext, AssistantDispatcher, AssistantFuture, AssistantOperation, AssistantProvider,
};
use std::sync::Weak;

impl NativeNode {
    pub fn set_assistant_provider(&self, provider: Arc<dyn AssistantProvider>) -> Result<()> {
        let dispatcher = Arc::new(AssistantDispatcher::new(provider));
        self.inner.dispatcher.set_assistant(dispatcher)?;
        self.inner.handler.register_capabilities(crate::assistant::capability_entries())?;
        Ok(())
    }

    /// A phone only receives notifications. Desktop control operations and
    /// notices from retired, revoked, or non-desktop members stay refused.
    pub fn set_phone_assistant_provider(&self, provider: Arc<dyn AssistantProvider>) -> Result<()> {
        let guarded = Arc::new(PhoneAssistant { inner: Arc::downgrade(&self.inner), provider });
        let dispatcher = Arc::new(AssistantDispatcher::new(guarded));
        self.inner.dispatcher.set_assistant(dispatcher)?;
        self.inner.handler.register_capabilities(crate::assistant::phone_capability_entries())?;
        Ok(())
    }
}

struct PhoneAssistant {
    inner: Weak<Inner>,
    provider: Arc<dyn AssistantProvider>,
}

impl AssistantProvider for PhoneAssistant {
    fn call(&self, context: AssistantContext, operation: AssistantOperation) -> AssistantFuture {
        if !matches!(
            &operation,
            AssistantOperation::Notify { .. } | AssistantOperation::Withdraw { .. }
        ) {
            return Box::pin(async {
                Err(RpcError::before(
                    ErrorCode::UnsupportedCapability,
                    "该中控能力仅由电脑提供。",
                ))
            });
        }
        let permitted = match self.inner.upgrade() {
            Some(inner) => inner.roster.lock().ok().is_some_and(|roster| {
                roster.view.active_member(&context.member).is_some_and(|profile| {
                    profile.native_access.is_some() && profile.ssh_access.is_some()
                })
            }),
            None => {
                return Box::pin(async {
                    Err(RpcError::before(ErrorCode::ConnectionClosed, "节点已关闭。"))
                });
            }
        };
        if !permitted {
            return Box::pin(async {
                Err(RpcError::before(
                    ErrorCode::PermissionDenied,
                    "通知只接受名册内的桌面成员。",
                ))
            });
        }
        self.provider.call(context, operation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assistant::{AssistantContext, AssistantFuture, AssistantOperation};
    use serde_json::json;

    struct Provider;
    impl AssistantProvider for Provider {
        fn call(&self, _: AssistantContext, _: AssistantOperation) -> AssistantFuture {
            Box::pin(async { Ok(json!({"available": true})) })
        }
    }

    #[test]
    fn registered_assistant_provider_is_advertised_in_device_capabilities() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().to_str().unwrap();
        let node = NativeNode::open(state, "fixture").unwrap();
        node.set_assistant_provider(Arc::new(Provider)).unwrap();
        let status: Value = serde_json::from_str(&node.status().unwrap()).unwrap();
        let ids = status["device_status"]["capabilities"].as_array().unwrap();
        assert!(ids.iter().any(|value| value == "assistant.status"));
        assert!(ids.iter().any(|value| value == "assistant.send"));
        assert!(!ids.iter().any(|value| value == crate::assistant::NOTIFY_CAPABILITY));
    }

    #[test]
    fn phone_assistant_provider_advertises_only_notify_and_withdraw() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().to_str().unwrap();
        let node = NativeNode::open(state, "fixture").unwrap();
        node.set_phone_assistant_provider(Arc::new(Provider)).unwrap();
        let status: Value = serde_json::from_str(&node.status().unwrap()).unwrap();
        let ids = status["device_status"]["capabilities"].as_array().unwrap();
        assert!(ids.iter().any(|value| value == crate::assistant::NOTIFY_CAPABILITY));
        assert!(ids.iter().any(|value| value == crate::assistant::WITHDRAW_CAPABILITY));
        for desktop in ["assistant.status", "assistant.list", "assistant.send", "assistant.decide"] {
            assert!(!ids.iter().any(|value| value == desktop), "{desktop}");
        }
    }

    #[test]
    fn phone_assistant_rejects_control_operations_and_members_outside_the_roster() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().to_str().unwrap();
        let node = NativeNode::open(state, "fixture").unwrap();
        node.set_phone_assistant_provider(Arc::new(Provider)).unwrap();
        let dispatcher = node.inner.dispatcher.assistant().unwrap();
        let context = AssistantContext {
            member: crate::identity::MemberRef {
                endpoint: "a".repeat(64),
                member: "b".repeat(64),
                incarnation: "c".repeat(32),
            },
            owner_account: "fixture".into(),
            request_id: "req".into(),
            deadline_unix_ms: 1,
        };
        let status = node
            .runtime
            .block_on(dispatcher.call(context.clone(), AssistantOperation::Status {}))
            .unwrap_err();
        assert_eq!(status.code, ErrorCode::UnsupportedCapability);
        let notify = AssistantOperation::Notify {
            id: "n1".into(),
            kind: crate::assistant::AssistantNoticeKind::Message,
            session: "s".repeat(32),
            title: "标题".into(),
            summary: "摘要".into(),
        };
        let denied = node.runtime.block_on(dispatcher.call(context, notify)).unwrap_err();
        assert_eq!(denied.code, ErrorCode::PermissionDenied);
    }

    #[test]
    fn dropping_node_releases_phone_assistant_provider() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().to_str().unwrap();
        let node = NativeNode::open(state, "fixture").unwrap();
        node.set_phone_assistant_provider(Arc::new(Provider)).unwrap();
        let weak = Arc::downgrade(&node.inner);
        drop(node);
        assert!(weak.upgrade().is_none(), "phone assistant provider kept its node alive");
    }
}
