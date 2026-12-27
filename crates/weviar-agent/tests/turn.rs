pub mod support;

use anyhow::Result;
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};
use support::{answer, server, tool_call, Reply, Reply::*, Request};
use weviar_agent::{Host, Runtime};

struct Fake(AtomicUsize);

impl Host for Fake {
    fn tools(&self) -> Vec<Value> {
        vec![
            json!({"type":"function","function":{"name":"list_devices","parameters":{"type":"object"}}}),
        ]
    }
    fn call(&self, name: &str, _: Value) -> Result<Value> {
        assert_eq!(name, "list_devices");
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"count":7}))
    }
}

fn run<const N: usize>(replies: [Reply; N]) -> (Value, [Request; N]) {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let host = Arc::new(Fake(AtomicUsize::new(0)));
    let (url, handle) = server("/chat/completions", replies);
    let cfg = json!({"url":url,"model":"fixture","key":"fixture","max_tokens":512,"timeout":5});
    let start = rt
        .request(&json!({"op":"start","text":"设备数量"}), host.clone(), cfg)
        .unwrap();
    let query = json!({"op":"get","session":start["id"]});
    for _ in 0..400 {
        let result = rt.request(&query, host.clone(), Value::Null).unwrap();
        if !matches!(
            result["state"].as_str(),
            Some("Running" | "WaitingModel" | "WaitingTool")
        ) {
            assert_eq!(result["state"], "Completed", "{result}");
            assert_eq!(result["budget"]["attempts"], N);
            assert_eq!(result["events"][2]["text"], "七台设备");
            assert_eq!(host.0.load(Ordering::SeqCst), 1);
            return (result, handle.join().unwrap());
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("timeout")
}

#[test]
fn tool_result_returns_once_and_next_request_sees_it() {
    let (_, [_, next]) = run([tool_call("list_devices", None), Stream(answer("七台设备"))]);
    let messages = next.body["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    assert_eq!(last["tool_call_id"], "t1");
    assert!(last["content"].as_str().unwrap().contains('7'));
    assert_eq!(
        messages
            .iter()
            .filter(|m| m["tool_call_id"] == "t1")
            .count(),
        1
    );
}

#[test]
fn reasoning_content_round_trips_and_retries_once_without_it() {
    let (result, [_, original, retry]) = run([
        tool_call("list_devices", Some("private-thinking")),
        Reject("reasoning_content is not allowed"),
        Stream(answer("七台设备")),
    ]);
    assert_eq!(
        original.tool_message()["reasoning_content"],
        "private-thinking"
    );
    assert!(retry.tool_message().get("reasoning_content").is_none());
    assert!(!result.to_string().contains("private-thinking"));
}
