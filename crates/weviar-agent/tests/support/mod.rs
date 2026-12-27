//! Exercise the real HTTP client. Scripts cover both length-delimited and EOF-terminated SSE.
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread::{self, JoinHandle},
    time::Duration,
};

pub struct Request {
    pub auth: String,
    pub body: Value,
}

impl Request {
    pub fn tool_message(&self) -> &Value {
        self.body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant" && m["tool_calls"].is_array())
            .expect("missing assistant tool call")
    }
}

pub enum Reply {
    Stream(String),
    Framed(String),
    Reject(&'static str),
}

fn event(delta: Value, finish: &str) -> String {
    let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    format!("data: {data}\n\ndata: [DONE]\n\n")
}

pub fn answer(text: &str) -> String {
    event(json!({"role":"assistant","content":text}), "stop")
}

pub fn tool_call(name: &str, reasoning: Option<&str>) -> Reply {
    let mut delta = json!({"role":"assistant","tool_calls":[
        {"index":0,"type":"function","id":"t1","function":{"name":name,"arguments":"{}"}}
    ]});
    if let Some(text) = reasoning {
        delta["reasoning_content"] = json!(text);
    }
    Reply::Stream(event(delta, "tool_calls"))
}

pub fn server<const N: usize>(
    path: &str,
    replies: [Reply; N],
) -> (String, JoinHandle<[Request; N]>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}{path}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        replies.map(|reply| {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut auth = String::new();
            let mut len = None;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("Content-Length") {
                        len = Some(value.trim().parse().unwrap());
                    } else if key.eq_ignore_ascii_case("Authorization") {
                        auth = value.trim().to_owned();
                    }
                }
            }
            let mut bytes = vec![0; len.expect("missing Content-Length")];
            reader.read_exact(&mut bytes).unwrap();
            let body = serde_json::from_slice(&bytes).unwrap();

            let framed = !matches!(reply, Reply::Stream(_));
            let (status, mime, data) = match reply {
                Reply::Reject(message) => (
                    "400 Bad Request",
                    "application/json",
                    json!({"error":{"message":message}}).to_string(),
                ),
                Reply::Stream(data) | Reply::Framed(data) => ("200 OK", "text/event-stream", data),
            };
            let mut head =
                format!("HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nConnection: close\r\n");
            if framed {
                head.push_str(&format!("Content-Length: {}\r\n", data.len()));
            }
            // The cancellation test closes the reader as soon as the first token arrives.
            let _ = write!(socket, "{head}\r\n{data}");
            Request { auth, body }
        })
    });
    (url, handle)
}
