//! Register the desktop assistant provider on the one service-owned native core.
use super::*;
use crate::assistant::{AssistantDispatcher, AssistantProvider};

impl NativeNode {
    pub fn set_assistant_provider(&self, provider: Arc<dyn AssistantProvider>) -> Result<()> {
        let dispatcher = Arc::new(AssistantDispatcher::new(provider));
        self.inner.dispatcher.set_assistant(dispatcher)?;
        self.inner.handler.register_capabilities(crate::assistant::capability_entries())?;
        Ok(())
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
}
