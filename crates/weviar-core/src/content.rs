//! Persisted content receipts share storage's authenticated request journal.
use crate::{rpc::RpcError, storage::{identifier, invalid, ObjectRef}};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ContentItem {
    Text { text: String },
    Link { url: String, #[serde(default)] title: Option<String> },
    /// Images are file references with their real provider MIME metadata.
    Files { files: Vec<ObjectRef>, #[serde(default)] text: Option<String> },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", deny_unknown_fields)]
pub enum ContentOperation {
    #[serde(rename = "content.receive")]
    Receive { item: ContentItem },
    #[serde(rename = "content.inbox")]
    Inbox { #[serde(default)] limit: Option<u32> },
    #[serde(rename = "content.receipt")]
    Receipt { item_id: String },
    #[serde(rename = "content.mark_read")]
    MarkRead { item_id: String },
}
impl ContentOperation {
    pub fn is_mutation(&self) -> bool { !matches!(self, Self::Inbox { .. } | Self::Receipt { .. }) }
    pub fn validate(&self) -> Result<(), RpcError> {
        match self {
            Self::Receive { item } => match item {
                ContentItem::Text { text } if text.len() > 48 * 1024 => return Err(invalid("文本内容超过限制。")),
                ContentItem::Link { url, title } if url.is_empty() || url.len() > 8192
                    || url.chars().any(char::is_control)
                    || title.as_ref().is_some_and(|s| s.len() > 4096) =>
                        return Err(invalid("链接内容无效。")),
                ContentItem::Files { files, text } => {
                    if files.is_empty() || files.len() > 128 || text.as_ref().is_some_and(|s| s.len() > 8192) {
                        return Err(invalid("文件内容引用无效。"));
                    }
                    for file in files { file.validate()?; }
                }
                _ => {}
            },
            Self::Inbox { limit: Some(0) } => return Err(invalid("收件分页参数无效。")),
            Self::MarkRead { item_id } | Self::Receipt { item_id } if !identifier(item_id) => return Err(invalid("内容标识无效。")),
            _ => {}
        }
        Ok(())
    }
}
