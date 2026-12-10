//! Coarse business calls shared by the Android UI and its debug harness.

use std::sync::Arc;

use crate::network::NativeNode;

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum CoreError {
    #[error("{message}")]
    Operation { message: String },
}

impl From<anyhow::Error> for CoreError {
    fn from(error: anyhow::Error) -> Self {
        Self::Operation {
            message: format!("{error:#}"),
        }
    }
}

#[derive(uniffi::Object)]
pub struct NativeCore {
    node: Arc<NativeNode>,
}

#[uniffi::export]
impl NativeCore {
    #[uniffi::constructor]
    pub fn new(state_dir: String, name: String) -> Result<Arc<Self>, CoreError> {
        Ok(Arc::new(Self {
            node: NativeNode::open(&state_dir, &name)?,
        }))
    }

    pub fn start(&self, options_json: String) -> Result<String, CoreError> {
        self.node.start(&options_json).map_err(Into::into)
    }

    pub fn status(&self) -> Result<String, CoreError> {
        self.node.status().map_err(Into::into)
    }

    pub fn install_roster(&self, proof_json: String) -> Result<String, CoreError> {
        self.node.install_roster(&proof_json).map_err(Into::into)
    }

    pub fn call(&self, target_json: String, request_json: String) -> Result<String, CoreError> {
        self.node.call(&target_json, &request_json).map_err(Into::into)
    }

    pub fn stop(&self) -> Result<(), CoreError> {
        self.node.stop().map_err(Into::into)
    }
}
