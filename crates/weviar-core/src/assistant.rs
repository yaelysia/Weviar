//! Phone-to-desktop assistant control. Parameters are typed and bounded here;
//! the serving node re-checks membership, enrollment and phone authorization on
//! every call. No session, model or settings mutation logic lives in core.
use crate::{
    identity::MemberRef,
    rpc::{ErrorCode, RpcError},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{future::Future, pin::Pin, sync::Arc};

/// Capability announced by a phone that can receive assistant notifications.
pub const NOTIFY_CAPABILITY: &str = "assistant.notify";
pub const WITHDRAW_CAPABILITY: &str = "assistant.withdraw";

fn id(value: &str) -> bool {
    crate::storage::identifier(value)
}
fn invalid(message: &str) -> RpcError {
    RpcError::before(ErrorCode::InvalidRequest, message)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantNoticeKind {
    Approval,
    Completed,
    Paused,
    Message,
}

/// Response to `assistant.notify`. `shown: false` still counts as delivered;
/// the reason lets the phone settings page explain why it was not visible.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantNoticeResult {
    pub shown: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method", deny_unknown_fields)]
pub enum AssistantOperation {
    #[serde(rename = "assistant.status")]
    Status {},
    #[serde(rename = "assistant.list")]
    List {
        #[serde(default)]
        before: Option<i64>,
        #[serde(default)]
        open: bool,
    },
    #[serde(rename = "assistant.get")]
    Get {
        session: String,
        #[serde(default)]
        after: Option<u64>,
        #[serde(default)]
        known_version: Option<i64>,
    },
    #[serde(rename = "assistant.send")]
    Send {
        #[serde(default)]
        session: Option<String>,
        text: String,
    },
    #[serde(rename = "assistant.decide")]
    Decide {
        session: String,
        ticket: String,
        allow: bool,
    },
    #[serde(rename = "assistant.stop")]
    Stop { session: String },
    #[serde(rename = "assistant.resume")]
    Resume { session: String },
    #[serde(rename = "assistant.answer")]
    Answer { session: String },
    #[serde(rename = "assistant.unwait")]
    Unwait { session: String, ticket: String },
    #[serde(rename = "assistant.notify")]
    Notify {
        id: String,
        kind: AssistantNoticeKind,
        session: String,
        title: String,
        summary: String,
    },
    #[serde(rename = "assistant.withdraw")]
    Withdraw { id: String },
}

impl AssistantOperation {
    pub fn validate(&self) -> std::result::Result<(), RpcError> {
        match self {
            Self::Status {} => {}
            Self::List { before, .. } => {
                if before.is_some_and(|value| value < 0) {
                    return Err(invalid("会话分页位置无效。"));
                }
            }
            Self::Get {
                session,
                after,
                known_version,
            } => {
                if !id(session) {
                    return Err(invalid("会话标识无效。"));
                }
                if after.is_some_and(|value| value > i64::MAX as u64)
                    || known_version.is_some_and(|value| value < 0)
                {
                    return Err(invalid("会话读取位置无效。"));
                }
            }
            Self::Send { session, text } => {
                if session.as_ref().is_some_and(|value| !id(value)) {
                    return Err(invalid("会话标识无效。"));
                }
                if text.trim().is_empty() || text.len() > 32_000 {
                    return Err(invalid("请输入有效消息（最多 32000 字节）。"));
                }
            }
            Self::Decide {
                session, ticket, ..
            } => {
                if !id(session) || !id(ticket) {
                    return Err(invalid("会话或确认票据无效。"));
                }
            }
            Self::Stop { session }
            | Self::Resume { session }
            | Self::Answer { session } => {
                if !id(session) {
                    return Err(invalid("会话标识无效。"));
                }
            }
            Self::Unwait { session, ticket } => {
                if !id(session) || !id(ticket) {
                    return Err(invalid("会话或等待票据无效。"));
                }
            }
            Self::Notify {
                id: notice,
                kind,
                session,
                title,
                summary,
            } => {
                if !id(notice) || !id(session) {
                    return Err(invalid("通知或会话标识无效。"));
                }
                if title.trim().is_empty()
                    || title.chars().count() > 200
                    || title.chars().any(char::is_control)
                {
                    return Err(invalid("通知标题无效。"));
                }
                let limit = if matches!(kind, AssistantNoticeKind::Message) {
                    300
                } else {
                    120
                };
                if summary.trim().is_empty()
                    || summary.chars().count() > limit
                    || summary.chars().any(char::is_control)
                {
                    return Err(invalid("通知摘要过长且不能含控制字符。"));
                }
            }
            Self::Withdraw { id: notice } => {
                if !id(notice) {
                    return Err(invalid("通知编号无效。"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct AssistantContext {
    pub member: MemberRef,
    pub owner_account: String,
    pub request_id: String,
    pub deadline_unix_ms: u64,
}

pub type AssistantFuture =
    Pin<Box<dyn Future<Output = std::result::Result<Value, RpcError>> + Send + 'static>>;

pub trait AssistantProvider: Send + Sync + 'static {
    fn call(&self, context: AssistantContext, operation: AssistantOperation) -> AssistantFuture;
}

pub struct AssistantDispatcher {
    provider: Arc<dyn AssistantProvider>,
}

impl AssistantDispatcher {
    pub fn new(provider: Arc<dyn AssistantProvider>) -> Self {
        Self { provider }
    }

    pub async fn call(
        &self,
        context: AssistantContext,
        operation: AssistantOperation,
    ) -> std::result::Result<Value, RpcError> {
        operation.validate()?;
        self.provider.call(context, operation).await
    }
}

pub fn capability_entries() -> Vec<Value> {
    [
        ("assistant.status", true, "读取本机中控是否可用和当前模型"),
        ("assistant.list", true, "分页读取中控会话"),
        ("assistant.get", true, "增量读取中控会话内容"),
        ("assistant.send", false, "向中控发送消息"),
        ("assistant.decide", false, "确认或拒绝中控单次操作"),
        ("assistant.stop", false, "停止中控当前轮次"),
        ("assistant.resume", false, "恢复中控会话"),
        ("assistant.answer", false, "根据已有结果回答"),
        ("assistant.unwait", false, "取消中控等待"),
    ]
    .into_iter()
    .map(|(id, read_only, description)| {
        json!({"id": id, "read_only": read_only, "description": description})
    })
    .collect()
}

/// Capabilities registered only when a phone installs its notification receiver.
pub fn phone_capability_entries() -> Vec<Value> {
    [
        (NOTIFY_CAPABILITY, false, "接收电脑中控通知"),
        (WITHDRAW_CAPABILITY, false, "撤下电脑中控通知"),
    ]
    .into_iter()
    .map(|(id, read_only, description)| {
        json!({"id": id, "read_only": read_only, "description": description})
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assistant_contract_rejects_unknown_fields_and_invalid_bounds() {
        let status: AssistantOperation =
            serde_json::from_value(json!({"method": "assistant.status"})).unwrap();
        status.validate().unwrap();
        let list: AssistantOperation =
            serde_json::from_value(json!({"method": "assistant.list", "before": 12, "open": true}))
                .unwrap();
        list.validate().unwrap();
        for bad in [
            json!({"method":"assistant.status","extra":1}),
            json!({"method":"assistant.send","text":"hello","extra":1}),
            json!({"method":"assistant.list","before":-1}),
            json!({"method":"assistant.get","session":"s","after":-1}),
            json!({"method":"assistant.get","after":0}),
            json!({"method":"assistant.send","session":"s","text":"  "}),
            json!({"method":"assistant.send","text":"x".repeat(32_001)}),
            json!({"method":"assistant.decide","session":"s","ticket":"","allow":true}),
            json!({"method":"assistant.unwait","session":"s"}),
            json!({"method":"assistant.unknown"}),
            json!({"method":"assistant.notify","id":"bad id","kind":"message","session":"s","title":"标题","summary":"摘要"}),
            json!({"method":"assistant.notify","id":"n1","kind":"message","session":"s","title":"","summary":"摘要"}),
            json!({"method":"assistant.notify","id":"n1","kind":"message","session":"s","title":"标\n题","summary":"摘要"}),
            json!({"method":"assistant.notify","id":"n1","kind":"message","session":"s","title":"题".repeat(201),"summary":"摘要"}),
            json!({"method":"assistant.notify","id":"n1","kind":"approval","session":"s","title":"标题","summary":"要".repeat(121)}),
            json!({"method":"assistant.notify","id":"n1","kind":"message","session":"s","title":"标题","summary":"要".repeat(301)}),
            json!({"method":"assistant.notify","id":"n1","kind":"message","session":"s","title":"标题","summary":"摘\n要"}),
            json!({"method":"assistant.notify","id":"n1","kind":"other","session":"s","title":"标题","summary":"摘要"}),
            json!({"method":"assistant.notify","id":"n1","kind":"message","session":"s","title":"标题","summary":"摘要","extra":1}),
            json!({"method":"assistant.withdraw","id":"bad id"}),
            json!({"method":"assistant.withdraw"}),
        ] {
            match serde_json::from_value::<AssistantOperation>(bad.clone()) {
                Ok(operation) => assert!(operation.validate().is_err(), "{bad}"),
                Err(_) => {}
            }
        }
        let notice: AssistantOperation = serde_json::from_value(json!({
            "method":"assistant.notify","id":"notice-1","kind":"approval",
            "session":"0123456789abcdef0123456789abcdef","title":"会话标题","summary":"等待确认：运行命令"
        }))
        .unwrap();
        notice.validate().unwrap();
        assert!(matches!(notice, AssistantOperation::Notify { kind: AssistantNoticeKind::Approval, .. }));
        let message: AssistantOperation = serde_json::from_value(json!({
            "method":"assistant.notify","id":"notice-2","kind":"message",
            "session":"0123456789abcdef0123456789abcdef","title":"会话标题","summary":"要".repeat(300)
        }))
        .unwrap();
        message.validate().unwrap();
        assert_eq!(
            serde_json::to_value(&notice).unwrap()["method"],
            "assistant.notify"
        );
        let withdraw: AssistantOperation =
            serde_json::from_value(json!({"method":"assistant.withdraw","id":"notice-1"})).unwrap();
        withdraw.validate().unwrap();
        let result: AssistantNoticeResult =
            serde_json::from_value(json!({"shown":false,"reason":"系统通知已关闭"})).unwrap();
        assert!(!result.shown);
        assert_eq!(result.reason.as_deref(), Some("系统通知已关闭"));
        assert!(serde_json::from_value::<AssistantNoticeResult>(
            json!({"shown":true,"extra":1})
        )
        .is_err());
        let send: AssistantOperation = serde_json::from_value(
            json!({"method":"assistant.send","text":"你好"}),
        )
        .unwrap();
        send.validate().unwrap();
        assert!(matches!(send, AssistantOperation::Send { session: None, .. }));
        let get: AssistantOperation = serde_json::from_value(json!({
            "method":"assistant.get","session":"0123456789abcdef0123456789abcdef",
            "after":0,"known_version":3
        }))
        .unwrap();
        get.validate().unwrap();
    }

    #[test]
    fn capability_entries_match_the_phone_operations_only() {
        let ids: Vec<String> = capability_entries()
            .into_iter()
            .map(|entry| entry["id"].as_str().unwrap().to_owned())
            .collect();
        for id in [
            "assistant.status",
            "assistant.list",
            "assistant.get",
            "assistant.send",
            "assistant.decide",
            "assistant.stop",
            "assistant.resume",
            "assistant.answer",
            "assistant.unwait",
        ] {
            assert!(ids.iter().any(|entry| entry == id), "{id}");
        }
        assert!(!ids.iter().any(|entry| entry == NOTIFY_CAPABILITY));

        let phone: Vec<String> = phone_capability_entries()
            .iter()
            .filter_map(|entry| entry["id"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(phone, vec![NOTIFY_CAPABILITY, WITHDRAW_CAPABILITY]);
        assert!(!phone.iter().any(|id| id == "assistant.send" || id == "assistant.status"));
        assert!(!ids.iter().any(|entry| entry.contains("phones")));
    }
}
