//! Android operations share the account-owned native client and connection binding.
//! UI and MCP use this allowlist; neither can select a shell, URL or OS account.
use super::Node;
use crate::storage::runtime::Host;
use anyhow::{Context, Result, ensure};
use serde_json::{json, Value};
use weviar_core::{android_control::AndroidOperation, rpc::RpcError};

const OPERATIONS: &[&str] = &[
    "android.control.open", "android.control.status", "android.control.close",
    "android.screen.inspect", "android.input.execute", "android.input.receipt",
];

fn prepare(id: &str, args: &Value) -> Result<(String, String, String, AndroidOperation)> {
    ensure!(OPERATIONS.contains(&id), "Android 操作未登记。");
    let mut fields = args.as_object().context("Android 参数应为对象。")?.clone();
    let mut take_string = |key: &str| -> Result<String> {
        fields.remove(key).and_then(|v| v.as_str().map(str::to_owned))
            .filter(|s| !s.is_empty()).with_context(|| format!("缺少 {key}。"))
    };
    let device = take_string("device")?;
    let connection = take_string("connection")?;
    ensure!(device != "local", "请选择远端 Android 成员。");
    let write = matches!(id, "android.control.open" | "android.control.close" | "android.input.execute");
    let request_id = match fields.remove("request_id") {
        Some(Value::String(id)) => id,
        None if !write => crate::storage::rclone::token()?,
        _ => anyhow::bail!("副作用操作必须携带原 request_id。"),
    };
    ensure!(!request_id.is_empty() && request_id.len() <= 128
        && request_id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')),
        "request_id 无效。");
    fields.insert("method".into(), id.into());
    let operation: AndroidOperation = serde_json::from_value(Value::Object(fields))
        .context("Android 操作参数无效。")?;
    operation.validate()?;
    Ok((device, connection, request_id, operation))
}

impl Node {
    pub(super) fn android_control(&self, id: &str, args: &Value) -> Result<Value> {
        let (device, connection, request_id, operation) = prepare(id, args)?;
        control_result(&request_id, Host::native_control(self, &device, &connection, &request_id,
            json!({"method":"android","operation":operation})))
    }
}

fn control_result(request_id:&str, result:Result<Value>)->Result<Value> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            let typed = error.chain().find_map(|cause| cause.downcast_ref::<RpcError>());
            let (state, failure) = if let Some(typed) = typed {
                let failure = serde_json::to_value(typed)?;
                (failure["execution"].clone(), failure)
            } else {
                (json!("unknown"), json!({"code":"connection_closed","execution":"unknown","message":error.to_string()}))
            };
            // Preserve the query key and execution state across UI/MCP errors.
            Ok(json!({"status":"error","request_id":request_id,"state":state,"error":failure}))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn android_adapter_keeps_original_request_and_rejects_unregistered_inputs() {
        let args = json!({"device":"a".repeat(64),"connection":"generation","request_id":"original",
            "session_id":"session","observation_id":"observation","actions":[{"kind":"navigate","action":"back"}]});
        let (_, _, id, operation) = prepare("android.input.execute", &args).unwrap();
        assert_eq!(id, "original");
        assert_eq!(serde_json::to_value(operation).unwrap()["actions"][0]["action"], "back");
        let mut missing = args.clone();
        missing.as_object_mut().unwrap().remove("request_id");
        assert!(prepare("android.input.execute", &missing).is_err());
        let mut arbitrary = args.clone();
        arbitrary["owner_account"] = "another-user".into();
        assert!(prepare("android.input.execute", &arbitrary).is_err());
        assert!(prepare("android.future.exec", &args).is_err());
        assert!(prepare("android.control.status", &json!({"device":"local","connection":"x"})).is_err());
        assert!(prepare("android.control.status", &json!({"device":"a".repeat(64)})).is_err());
    }

    #[test]
    fn android_errors_keep_request_identity_and_the_submission_boundary() {
        use weviar_core::rpc::ErrorCode;
        let before=crate::storage::native_client::before_submit(ErrorCode::ConnectionClosed,
            anyhow::anyhow!("synthetic dial failure"));
        let result=control_result("original-request",Err(before)).unwrap();
        assert_eq!(result["request_id"],"original-request");
        assert_eq!(result["state"],"not_started");
        assert_eq!(result["error"]["code"],"connection_closed");

        let unknown=RpcError::unknown(ErrorCode::DeadlineExceeded,"synthetic response timeout");
        let result=control_result("original-request",Err(anyhow::Error::from(unknown).context("relay closed"))).unwrap();
        assert_eq!(result["request_id"],"original-request");
        assert_eq!(result["state"],"unknown");
        assert_eq!(result["error"]["code"],"deadline_exceeded");
        let untyped=control_result("original-request",Err(anyhow::anyhow!("unclassified outcome"))).unwrap();
        assert_eq!(untyped["state"],"unknown");
    }
}
