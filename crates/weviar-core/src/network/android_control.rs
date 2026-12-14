//! Register Android business callbacks on the one service-owned native core.
use super::*;
use crate::android_control::{AndroidControlDispatcher, AndroidControlProvider};

impl NativeNode {
    pub fn set_android_control_provider(&self, provider: Arc<dyn AndroidControlProvider>) -> Result<()> {
        let control = Arc::new(AndroidControlDispatcher::new(&self.inner.directory, provider)?);
        {
            let roster = self.inner.roster.lock().map_err(|_|anyhow!("名册不可用。"))?;
            control.retain_members(&roster.active, roster.active.contains(&MemberRef::from(&self.inner.profile)));
        }
        self.inner.dispatcher.set_android_control(control)?;
        self.inner.handler.register_capabilities(crate::android_control::capability_entries())?;
        Ok(())
    }
    pub fn android_control_changed(&self) {
        if let Some(control) = self.inner.dispatcher.android_control() { control.changed(); }
    }
    pub fn android_control_status(&self) -> Result<String> {
        let value = self.inner.dispatcher.android_control().map(|control|control.local_status())
            .unwrap_or_else(||json!({"active":false,"busy":false,"available":false}));
        Ok(serde_json::to_string(&value)?)
    }
}
