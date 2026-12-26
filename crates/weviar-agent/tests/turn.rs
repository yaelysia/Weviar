use anyhow::Result;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    sync::Arc,
    thread,
    time::Duration,
};
use weviar_agent::{Host, Runtime};
struct Fake;
impl Host for Fake {
    fn tools(&self) -> Vec<Value> {
        vec![
            json!({"type":"function","function":{"name":"list_devices","parameters":{"type":"object"}}}),
        ]
    }
    fn call(&self, name: &str, _: Value) -> Result<Value> {
        assert_eq!(name, "list_devices");
        Ok(json!({"count":7}))
    }
}
fn wait(rt: &Arc<Runtime>, id: &Value) -> Value {
    for _ in 0..400 {
        let r = rt
            .request(
                &json!({"op":"get","session":id}),
                Arc::new(Fake),
                Value::Null,
            )
            .unwrap();
        if !matches!(
            r["state"].as_str(),
            Some("Running" | "WaitingModel" | "WaitingTool")
        ) {
            return r;
        }
        thread::sleep(Duration::from_millis(20))
    }
    panic!("timeout")
}
#[test]
fn tool_result_returns_once_and_next_request_sees_it() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = json!({"url":format!("http://{}/chat/completions",listener.local_addr().unwrap()),"model":"fixture","key":"fixture","max_tokens":512,"timeout":5});
    let server = thread::spawn(move || {
        for round in 0..2 {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut sock);
            let mut len = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse::<usize>().unwrap()
                }
            }
            let mut bytes = vec![0; len];
            reader.read_exact(&mut bytes).unwrap();
            let req: Value = serde_json::from_slice(&bytes).unwrap();
            let (delta, finish) = if round == 0 {
                (
                    json!({"role":"assistant","tool_calls":[{"index":0,"type":"function","id":"t1","function":{"name":"list_devices","arguments":"{}"}}]}),
                    "tool_calls",
                )
            } else {
                let last = req["messages"].as_array().unwrap().last().unwrap();
                assert_eq!(last["tool_call_id"], "t1");
                assert!(last["content"].as_str().unwrap().contains('7'));
                (json!({"role":"assistant","content":"七台设备"}), "stop")
            };
            let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            write!(sock,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {data}\n\ndata: [DONE]\n\n").unwrap();
        }
    });
    let start = rt
        .request(
            &json!({"op":"start","text":"设备数量"}),
            Arc::new(Fake),
            cfg,
        )
        .unwrap();
    let result = wait(&rt, &start["id"]);
    assert_eq!(result["state"], "Completed", "{result}");
    server.join().unwrap();
    assert_eq!(result["events"][2]["text"], "七台设备");
}

#[test]
fn reasoning_content_round_trips_and_retries_once_without_it() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let cfg = json!({"url":format!("http://{}/chat/completions",listener.local_addr().unwrap()),"model":"fixture","key":"fixture","max_tokens":512,"timeout":5});
    let server = thread::spawn(move || {
        for round in 0..3 {
            let (mut sock, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut sock);
            let mut len = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse::<usize>().unwrap()
                }
            }
            let mut bytes = vec![0; len];
            reader.read_exact(&mut bytes).unwrap();
            let req: Value = serde_json::from_slice(&bytes).unwrap();
            let assistant = |req: &Value| {
                req["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["role"] == "assistant" && m["tool_calls"].is_array())
                    .cloned()
                    .unwrap()
            };
            match round {
                0 => {
                    let delta = json!({"role":"assistant","reasoning_content":"private-thinking",
                        "tool_calls":[{"index":0,"type":"function","id":"t1","function":{"name":"list_devices","arguments":"{}"}}]});
                    let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"tool_calls"}]});
                    write!(sock,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {data}\n\ndata: [DONE]\n\n").unwrap();
                }
                1 => {
                    assert_eq!(assistant(&req)["reasoning_content"], "private-thinking");
                    let body = r#"{"error":{"message":"reasoning_content is not allowed"}}"#;
                    write!(sock,"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
                }
                _ => {
                    assert!(assistant(&req).get("reasoning_content").is_none());
                    let data = json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"七台设备"},"finish_reason":"stop"}]});
                    write!(sock,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {data}\n\ndata: [DONE]\n\n").unwrap();
                }
            }
        }
    });
    let start = rt
        .request(
            &json!({"op":"start","text":"设备数量"}),
            Arc::new(Fake),
            cfg,
        )
        .unwrap();
    let result = wait(&rt, &start["id"]);
    server.join().unwrap();
    assert_eq!(result["state"], "Completed", "{result}");
    assert_eq!(result["budget"]["attempts"], 3);
    assert!(!result.to_string().contains("private-thinking"));
    assert_eq!(result["events"][2]["text"], "七台设备");
}
