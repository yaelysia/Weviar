//! OpenAI-compatible streaming chat completions provider.
//!
//! The caller owns the conversation loop. This module only turns the unified
//! request into one streaming HTTP request, forwards text deltas, assembles
//! streamed tool calls, and classifies provider errors for the loop.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::io::Read as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const READ_CHUNK: usize = 8 * 1024;
const MAX_LINE_BYTES: usize = 1024 * 1024;
const MAX_EVENT_BYTES: usize = 2 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;
const DEFAULT_TIMEOUT_SECS: f64 = 120.0;
const MAX_TIMEOUT_SECS: f64 = 24.0 * 60.0 * 60.0;

const OVERFLOW_MARKERS: &[&str] = &[
    "context_length_exceeded",
    "context_length",
    "context length",
    "context window",
    "context_window",
    "context limit",
    "maximum context",
    "max context",
    "maximum number of tokens",
    "prompt is too long",
    "input is too long",
    "too many tokens",
    "exceeds the context",
    "exceed the context",
    "exceeded the context",
    "reduce the length of the messages",
    "request too large",
    "tokens exceed",
    "token count exceeds",
    "token limit",
    "max_tokens is too large",
];

const TRANSIENT_MARKERS: &[&str] = &[
    "rate_limit",
    "rate limit",
    "too many requests",
    "overloaded",
    "server_error",
    "server error",
    "internal_error",
    "internal server error",
    "service_unavailable",
    "service unavailable",
    "bad gateway",
    "gateway timeout",
    "temporarily",
    "try again",
    "timeout",
    "timed out",
    "capacity",
    "busy",
];

/// Synthetic request only. Do not execute tools, echo the provider response or send user data.
pub fn probe(config: &Value) -> Result<Value> {
    probe_with(config, |cfg, messages, tools| {
        generate(cfg, messages, tools, &AtomicBool::new(false), &mut |_| {})
    })
}
pub fn probe_with(
    config: &Value,
    run: impl FnOnce(&Value, &[Value], &[Value]) -> Result<Value>,
) -> Result<Value> {
    let mut request = config.clone();
    request["max_tokens"] = json!(512.min(config["max_tokens"].as_u64().unwrap_or(512)));
    request["timeout"] = json!(30);
    let messages = [
        json!({"role":"user","content":"请仅调用一次 connection_check 工具，参数为空对象，以验证 API 接入。"}),
    ];
    let tools = [
        json!({"type":"function","function":{"name":"connection_check","description":"Verify tool support","parameters":{"type":"object","properties":{}}}}),
    ];
    let result = run(&request, &messages, &tools).map_err(|error| {
        let error = error.to_string();
        let detail = if error.starts_with("HTTP 401") || error.starts_with("HTTP 403") {
            "鉴权失败，请检查 API Key 和模型权限"
        } else if error.starts_with("HTTP 404") {
            "未找到接口或模型，请检查地址和模型 ID"
        } else if error.starts_with("retry:") {
            "服务暂不可用、限流或流式响应中断，请稍后重试"
        } else {
            "请检查模型 ID、推理强度及流式工具调用支持"
        };
        anyhow!("测试失败。{detail}。")
    })?;
    let call = &result["message"]["tool_calls"][0]["function"];
    let confirmed = call["name"] == "connection_check"
        && call["arguments"]
            .as_str()
            .is_some_and(|s| serde_json::from_str::<Value>(s).is_ok_and(|v| v == json!({})));
    if !confirmed
        && result["message"]["content"]
            .as_str()
            .unwrap_or("")
            .trim()
            .is_empty()
    {
        bail!("未收到有效的流式回复，请检查模型和接口。")
    }
    Ok(json!({"tools":confirmed}))
}

pub fn generate(
    config: &serde_json::Value,
    messages: &[serde_json::Value],
    tools: &[serde_json::Value],
    cancel: &std::sync::atomic::AtomicBool,
    emit: &mut dyn FnMut(&str),
) -> anyhow::Result<serde_json::Value> {
    check_cancel(cancel)?;

    let url = config
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("provider config missing url"))?;
    let model = config
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow!("provider config missing model"))?;
    if !url.starts_with("http://") && !url.starts_with("https://") {
        bail!("provider url must start with http:// or https://");
    }

    let key = config
        .get("key")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if key.contains('\r') || key.contains('\n') {
        bail!("provider key contains invalid characters");
    }

    let timeout = Duration::from_secs_f64(timeout_secs(config));
    let deadline = Instant::now() + timeout;
    let max_tokens = config
        .get("max_tokens")
        .and_then(Value::as_u64)
        .filter(|value| *value > 0);

    let agent = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(timeout)
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout_write(timeout)
        .build();
    let send = |messages: &[Value], emit: &mut dyn FnMut(&str)| -> Result<Value> {
        let mut body = json!({
            "model": model,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        body["messages"] = Value::Array(messages.to_vec());
        if let Some(effort) = config["effort"].as_str().filter(|v| !v.is_empty()) {
            body["reasoning_effort"] = json!(effort);
        }
        if let Some(max_tokens) = max_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools.to_vec());
        }
        let mut request = agent
            .post(url)
            .set("Content-Type", "application/json")
            .set("Accept", "text/event-stream");
        if !key.is_empty() {
            request = request.set("Authorization", &format!("Bearer {key}"));
        }
        let response = match request.send_json(body) {
            Ok(response) => response,
            Err(ureq::Error::Status(status, response)) => {
                let text = read_limited(response, MAX_ERROR_BODY_BYTES);
                return Err(http_status_error(status, &text));
            }
            Err(error) => {
                check_cancel(cancel)?;
                if Instant::now() >= deadline {
                    return Err(timeout_error(timeout));
                }
                return Err(anyhow!("retry: request failed: {error}"));
            }
        };
        check_alive(cancel, deadline, timeout)?;
        let status = response.status();
        if !(200..300).contains(&status) {
            let text = read_limited(response, MAX_ERROR_BODY_BYTES);
            return Err(http_status_error(status, &text));
        }
        read_stream(response, cancel, deadline, timeout, emit)
    };

    match send(messages, emit) {
        Ok(out) => Ok(out),
        Err(error) if reasoning_conflict(&error) => {
            let (adjusted, mode) = adjust_reasoning(messages);
            match mode {
                Some(mode) => {
                    let mut out = send(&adjusted, emit)?;
                    out["reasoning_adjusted"] = json!(mode);
                    Ok(out)
                }
                None => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

fn reasoning_conflict(error: &anyhow::Error) -> bool {
    let message = error.to_string().to_lowercase();
    message.starts_with("http 400") && message.contains("reasoning_content")
}

// Some compatible providers reject the replayed field and others require it on
// tool-call turns. Change the request only when a concrete adjustment exists.
fn adjust_reasoning(messages: &[Value]) -> (Vec<Value>, Option<&'static str>) {
    let carried = messages.iter().any(|m| {
        m["role"] == "assistant" && m.get("reasoning_content").is_some()
    });
    let mut adjusted = messages.to_vec();
    if carried {
        let mut changed = false;
        for m in &mut adjusted {
            if m["role"] == "assistant" {
                if let Some(fields) = m.as_object_mut() {
                    if fields.remove("reasoning_content").is_some() {
                        changed = true
                    }
                }
            }
        }
        if changed {
            return (adjusted, Some("omit"));
        }
    } else {
        let mut changed = false;
        for m in &mut adjusted {
            if m["role"] == "assistant"
                && m["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| !calls.is_empty())
                && !m.get("reasoning_content").is_some_and(Value::is_string)
            {
                if let Some(fields) = m.as_object_mut() {
                    fields.insert("reasoning_content".into(), json!(""));
                    changed = true
                }
            }
        }
        if changed {
            return (adjusted, Some("empty"));
        }
    }
    (adjusted, None)
}

fn read_stream(
    response: ureq::Response,
    cancel: &AtomicBool,
    deadline: Instant,
    timeout: Duration,
    emit: &mut dyn FnMut(&str),
) -> Result<Value> {
    let mut reader = response.into_reader();
    let mut buffer = [0u8; READ_CHUNK];
    let mut parser = SseParser::new();
    let mut state = StreamState::default();
    let mut total = 0usize;
    let mut done = false;

    'read: loop {
        check_alive(cancel, deadline, timeout)?;
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                check_cancel(cancel)?;
                if Instant::now() >= deadline {
                    return Err(timeout_error(timeout));
                }
                return Err(anyhow!("retry: stream read failed: {error}"));
            }
        };
        check_alive(cancel, deadline, timeout)?;

        total = total.saturating_add(read);
        if total > MAX_RESPONSE_BYTES {
            bail!("model response exceeds {MAX_RESPONSE_BYTES} bytes");
        }

        for event in parser.feed(&buffer[..read])? {
            if handle_event(&event, &mut state, cancel, emit)? {
                done = true;
                break 'read;
            }
        }
    }

    if !done {
        for event in parser.finish()? {
            if handle_event(&event, &mut state, cancel, emit)? {
                done = true;
                break;
            }
        }
    }

    check_cancel(cancel)?;
    if !done && state.finish_reason.is_none() {
        return Err(anyhow!("retry: stream ended before completion"));
    }

    let StreamState {
        public_summary,
        content,
        reasoning_content,
        tool_calls,
        usage,
        finish_reason,
    } = state;
    let usage = if usage.is_object() { usage } else { json!({}) };
    let has_tools = !tool_calls.is_empty();
    if has_tools && finish_reason.as_deref() != Some("tool_calls") {
        bail!("工具调用未完整结束，已阻止执行");
    }

    let mut message = Map::new();
    message.insert("role".to_owned(), json!("assistant"));
    if content.is_empty() && has_tools {
        message.insert("content".to_owned(), Value::Null);
    } else {
        message.insert("content".to_owned(), Value::String(content));
    }
    if !reasoning_content.is_empty() {
        message.insert(
            "reasoning_content".to_owned(),
            Value::String(reasoning_content),
        );
    }
    if has_tools {
        let calls = tool_calls
            .into_iter()
            .map(|(_, call)| {
                let kind = if call.kind.is_empty() {
                    "function".to_owned()
                } else {
                    call.kind
                };
                json!({
                    "id": call.id,
                    "type": kind,
                    "function": {
                        "name": call.name,
                        "arguments": call.arguments,
                    },
                })
            })
            .collect::<Vec<_>>();
        message.insert("tool_calls".to_owned(), Value::Array(calls));
    }

    let finish_reason = finish_reason.unwrap_or_else(|| {
        if has_tools {
            "tool_calls".to_owned()
        } else {
            "stop".to_owned()
        }
    });

    Ok(json!({
        "message": Value::Object(message),
        "public_summary":public_summary,
        "usage": usage,
        "finish_reason": finish_reason,
    }))
}

#[derive(Default)]
struct StreamState {
    public_summary: String,
    content: String,
    reasoning_content: String,
    tool_calls: BTreeMap<u64, ToolCallAccum>,
    usage: Value,
    finish_reason: Option<String>,
}

#[derive(Default)]
struct ToolCallAccum {
    id: String,
    kind: String,
    name: String,
    arguments: String,
}

fn handle_event(
    data: &str,
    state: &mut StreamState,
    cancel: &AtomicBool,
    emit: &mut dyn FnMut(&str),
) -> Result<bool> {
    check_cancel(cancel)?;
    let data = data.trim();
    if data.is_empty() {
        return Ok(false);
    }
    if data == "[DONE]" {
        return Ok(true);
    }

    let event: Value = serde_json::from_str(data)
        .map_err(|error| anyhow!("retry: invalid stream event: {error}"))?;

    if let Some(error) = event.get("error") {
        if !error.is_null() {
            return Err(classify_stream_error(error));
        }
    }
    if let Some(usage) = event.get("usage") {
        if usage.is_object() {
            state.usage = usage.clone();
        }
    }

    let choices = match event.get("choices").and_then(Value::as_array) {
        Some(choices) if !choices.is_empty() => choices,
        _ => return Ok(false),
    };
    let choice = choices
        .iter()
        .find(|choice| choice.get("index").and_then(Value::as_u64) == Some(0))
        .unwrap_or(&choices[0]);

    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
        if !reason.is_empty() {
            state.finish_reason = Some(reason.to_owned());
        }
    }

    let delta = match choice.get("delta") {
        Some(delta) if delta.is_object() => delta,
        _ => return Ok(false),
    };

    // Only explicit user-facing summaries; private reasoning deltas never enter the UI.
    if let Some(summary) = delta.get("reasoning_summary").and_then(Value::as_str) {
        let room = 2000usize.saturating_sub(state.public_summary.chars().count());
        state.public_summary.extend(summary.chars().take(room));
    }
    if delta.get("reasoning_content").is_some() {
        if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str) {
            push_output(&mut state.reasoning_content, reasoning)?;
        }
    } else if let Some(reasoning) = delta.get("reasoning").and_then(Value::as_str) {
        push_output(&mut state.reasoning_content, reasoning)?;
    }
    if let Some(text) = delta.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            check_cancel(cancel)?;
            push_output(&mut state.content, text)?;
            check_cancel(cancel)?;
            emit(text);
            check_cancel(cancel)?;
        }
    }

    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
        for (position, call) in calls.iter().enumerate() {
            check_cancel(cancel)?;
            let index = call
                .get("index")
                .and_then(Value::as_u64)
                .unwrap_or(position as u64);
            if index >= 8 {
                bail!("单次工具数量过多");
            }
            let accumulator = state.tool_calls.entry(index).or_default();

            if let Some(id) = call.get("id").and_then(Value::as_str) {
                if !id.is_empty() && accumulator.id.is_empty() {
                    if id.len() > 4096 {
                        bail!("tool call id is too long");
                    }
                    accumulator.id.push_str(id);
                }
            }
            if let Some(kind) = call.get("type").and_then(Value::as_str) {
                if !kind.is_empty() && accumulator.kind.is_empty() {
                    if kind.len() > 64 {
                        bail!("tool call type is too long");
                    }
                    accumulator.kind.push_str(kind);
                }
            }
            if let Some(function) = call.get("function") {
                if let Some(name) = function.get("name").and_then(Value::as_str) {
                    if !name.is_empty() && accumulator.name.is_empty() {
                        if name.len() > 1024 {
                            bail!("tool call name is too long");
                        }
                        accumulator.name.push_str(name);
                    }
                }
                match function.get("arguments") {
                    Some(Value::String(arguments)) if !arguments.is_empty() => {
                        push_output(&mut accumulator.arguments, arguments)?;
                    }
                    Some(Value::String(_)) | Some(Value::Null) | None => {}
                    Some(other) => {
                        push_output(&mut accumulator.arguments, &other.to_string())?;
                    }
                }
            }
        }
    }

    check_cancel(cancel)?;
    Ok(false)
}

fn push_output(target: &mut String, text: &str) -> Result<()> {
    if target.len().saturating_add(text.len()) > MAX_OUTPUT_BYTES {
        bail!("model output exceeds {MAX_OUTPUT_BYTES} bytes");
    }
    target.push_str(text);
    Ok(())
}

struct SseParser {
    line: Vec<u8>,
    data: String,
    has_data: bool,
    skip_lf: bool,
    first_line: bool,
}

impl SseParser {
    fn new() -> Self {
        Self {
            line: Vec::new(),
            data: String::new(),
            has_data: false,
            skip_lf: false,
            first_line: true,
        }
    }

    fn feed(&mut self, chunk: &[u8]) -> Result<Vec<String>> {
        let mut events = Vec::new();
        for &byte in chunk {
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.end_line(&mut events)?;
                    self.skip_lf = true;
                }
                b'\n' => self.end_line(&mut events)?,
                _ => {
                    if self.line.len() >= MAX_LINE_BYTES {
                        bail!("SSE line exceeds {MAX_LINE_BYTES} bytes");
                    }
                    self.line.push(byte);
                }
            }
        }
        Ok(events)
    }

    fn finish(&mut self) -> Result<Vec<String>> {
        let mut events = Vec::new();
        if !self.line.is_empty() {
            self.end_line(&mut events)?;
        }
        if self.has_data {
            self.has_data = false;
            events.push(std::mem::take(&mut self.data));
        }
        self.skip_lf = false;
        Ok(events)
    }

    fn end_line(&mut self, events: &mut Vec<String>) -> Result<()> {
        let mut line = std::mem::take(&mut self.line);
        let result = self.process_line(&line, events);
        line.clear();
        self.line = line;
        result
    }

    fn process_line(&mut self, raw: &[u8], events: &mut Vec<String>) -> Result<()> {
        let mut bytes = raw;
        if self.first_line {
            self.first_line = false;
            if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
                bytes = &bytes[3..];
            }
        }
        let line =
            std::str::from_utf8(bytes).map_err(|_| anyhow!("invalid UTF-8 in SSE stream"))?;

        if line.is_empty() {
            if self.has_data {
                self.has_data = false;
                events.push(std::mem::take(&mut self.data));
            }
            return Ok(());
        }
        if line.starts_with(':') {
            return Ok(());
        }

        let (field, mut value) = match line.find(':') {
            Some(position) => (&line[..position], &line[position + 1..]),
            None => (line, ""),
        };
        if let Some(rest) = value.strip_prefix(' ') {
            value = rest;
        }

        if field == "data" {
            let extra = value.len().saturating_add(usize::from(self.has_data));
            if self.data.len().saturating_add(extra) > MAX_EVENT_BYTES {
                bail!("SSE event exceeds {MAX_EVENT_BYTES} bytes");
            }
            if self.has_data {
                self.data.push('\n');
            }
            self.data.push_str(value);
            self.has_data = true;
        }
        Ok(())
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Acquire) {
        bail!("cancelled");
    }
    Ok(())
}

fn check_alive(cancel: &AtomicBool, deadline: Instant, timeout: Duration) -> Result<()> {
    check_cancel(cancel)?;
    if Instant::now() >= deadline {
        return Err(timeout_error(timeout));
    }
    Ok(())
}

fn timeout_error(timeout: Duration) -> anyhow::Error {
    anyhow!("retry: request timed out after {}s", timeout.as_secs_f64())
}

fn timeout_secs(config: &Value) -> f64 {
    match config.get("timeout").and_then(Value::as_f64) {
        Some(value) if value.is_finite() && value > 0.0 => value.min(MAX_TIMEOUT_SECS),
        _ => DEFAULT_TIMEOUT_SECS,
    }
}

fn read_limited(response: ureq::Response, limit: usize) -> String {
    let mut reader = response.into_reader();
    let mut output = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = limit.saturating_sub(output.len());
                if remaining == 0 {
                    break;
                }
                let take = n.min(remaining);
                output.extend_from_slice(&buffer[..take]);
                if output.len() >= limit {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&output).into_owned()
}

#[derive(Default)]
struct ErrorDetail {
    message: String,
    meta: String,
}

fn truncate_chars(text: &str, max: usize) -> String {
    let mut chars = text.chars();
    let mut output: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        output.push_str("...");
    }
    output
}

fn error_detail_from_value(value: &Value) -> ErrorDetail {
    let error = match value.get("error") {
        Some(error) if !error.is_null() => error,
        _ => value,
    };
    let mut message = if let Some(text) = error.as_str() {
        text.to_owned()
    } else {
        let mut message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if message.is_empty() {
            message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
        }
        if message.is_empty() {
            message = error
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
        }
        if message.is_empty() && error.is_object() {
            message = error.to_string();
        }
        message
    };

    let mut meta_parts = Vec::new();
    if error.is_object() {
        for key in ["type", "code", "param"] {
            if let Some(text) = error.get(key).and_then(Value::as_str) {
                if !text.is_empty() {
                    meta_parts.push(text.to_owned());
                }
            } else if let Some(number) = error.get(key).and_then(Value::as_u64) {
                meta_parts.push(number.to_string());
            }
        }
    }
    let meta = meta_parts.join(" ");
    if message.is_empty() {
        message = if meta.is_empty() {
            "unknown provider error".to_owned()
        } else {
            meta.clone()
        };
    }

    ErrorDetail {
        message: truncate_chars(&message, 1000),
        meta: truncate_chars(&meta, 300),
    }
}

fn parse_error_body(body: &str) -> ErrorDetail {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return ErrorDetail {
            message: "empty error response".to_owned(),
            meta: String::new(),
        };
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => error_detail_from_value(&value),
        Err(_) => ErrorDetail {
            message: truncate_chars(trimmed, 1000),
            meta: String::new(),
        },
    }
}

fn detail_text(detail: &ErrorDetail) -> String {
    let message = detail.message.trim();
    let meta = detail.meta.trim();
    if meta.is_empty() {
        message.to_owned()
    } else if message.is_empty() {
        meta.to_owned()
    } else {
        format!("{message} [{meta}]")
    }
}

fn is_overflow_text(lower: &str) -> bool {
    OVERFLOW_MARKERS.iter().any(|marker| lower.contains(marker))
}

fn is_transient_text(lower: &str) -> bool {
    TRANSIENT_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500..=599)
}

fn http_status_error(status: u16, body: &str) -> anyhow::Error {
    let detail = parse_error_body(body);
    let text = detail_text(&detail);
    let lower = format!("{} {}", detail.message, detail.meta).to_lowercase();
    if status == 401 || status == 403 {
        return anyhow!("HTTP {status}: {text}");
    }
    if status == 413 || is_overflow_text(&lower) {
        return anyhow!("overflow: HTTP {status}: {text}");
    }
    if is_transient_status(status) || is_transient_text(&lower) {
        return anyhow!("retry: HTTP {status}: {text}");
    }
    anyhow!("HTTP {status}: {text}")
}

fn classify_stream_error(error: &Value) -> anyhow::Error {
    let detail = error_detail_from_value(error);
    let text = detail_text(&detail);
    let lower = format!("{} {}", detail.message, detail.meta).to_lowercase();
    if is_overflow_text(&lower) {
        return anyhow!("overflow: {text}");
    }
    if is_transient_text(&lower) {
        return anyhow!("retry: {text}");
    }
    anyhow!("provider error: {text}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    fn config(url: &str) -> Value {
        json!({
            "url": url,
            "model": "test-model",
            "key": "sk-test",
            "max_tokens": 128,
            "timeout": 5,
        })
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn mock_server(body: String) -> (String, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 1024];
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                let read = stream.read(&mut buffer).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..read]);
                if header_end.is_none() {
                    if let Some(position) = find_bytes(&request, b"\r\n\r\n") {
                        header_end = Some(position + 4);
                        let head = String::from_utf8_lossy(&request[..position]).to_lowercase();
                        for line in head.split("\r\n") {
                            if let Some(value) = line.strip_prefix("content-length:") {
                                content_length = value.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                }
                if let Some(end) = header_end {
                    if request.len() >= end + content_length {
                        break;
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
            String::from_utf8_lossy(&request).into_owned()
        });
        (format!("http://{address}/v1/chat/completions"), handle)
    }

    fn mock_exchange(responses: Vec<(u16, String)>) -> (String, thread::JoinHandle<Vec<Value>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 1024];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let read = stream.read(&mut buffer).unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                    if header_end.is_none() {
                        if let Some(position) = find_bytes(&request, b"\r\n\r\n") {
                            header_end = Some(position + 4);
                            let head =
                                String::from_utf8_lossy(&request[..position]).to_lowercase();
                            for line in head.split("\r\n") {
                                if let Some(value) = line.strip_prefix("content-length:") {
                                    content_length = value.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if request.len() >= end + content_length {
                            break;
                        }
                    }
                }
                let end = header_end.expect("headers");
                requests.push(serde_json::from_slice(&request[end..]).unwrap());
                let (reason, content_type) = if status == 200 {
                    ("OK", "text/event-stream")
                } else {
                    ("Bad Request", "application/json")
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
            requests
        });
        (format!("http://{address}/v1/chat/completions"), handle)
    }

    fn stop_sse(content: &str) -> String {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":content},"finish_reason":"stop"}]})
        )
    }

    #[test]
    fn reasoning_conflict_retries_once_with_real_http() {
        let assistant_with = json!({"role":"assistant","content":null,"reasoning_content":"think","tool_calls":[
            {"id":"c","type":"function","function":{"name":"step","arguments":"{}"}}
        ]});
        let assistant_without = json!({"role":"assistant","content":null,"tool_calls":[
            {"id":"c","type":"function","function":{"name":"step","arguments":"{}"}}
        ]});
        let tool = json!({"role":"tool","tool_call_id":"c","content":"{}"});

        let (url, server) = mock_exchange(vec![
            (400, r#"{"error":{"message":"reasoning_content is not allowed"}}"#.into()),
            (200, stop_sse("ok")),
        ]);
        let messages = vec![json!({"role":"user","content":"hi"}), assistant_with.clone(), tool.clone()];
        let out = generate(&config(&url), &messages, &[], &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["messages"][1]["reasoning_content"], "think");
        assert!(requests[1]["messages"][1].get("reasoning_content").is_none());
        assert_eq!(out["reasoning_adjusted"], "omit");
        assert_eq!(out["message"]["content"], "ok");

        let (url, server) = mock_exchange(vec![
            (400, r#"{"error":{"message":"reasoning_content is required"}}"#.into()),
            (200, stop_sse("ok")),
        ]);
        let messages = vec![json!({"role":"user","content":"hi"}), assistant_without.clone(), tool.clone()];
        let out = generate(&config(&url), &messages, &[], &AtomicBool::new(false), &mut |_| {})
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0]["messages"][1].get("reasoning_content").is_none());
        assert_eq!(requests[1]["messages"][1]["reasoning_content"], "");
        assert_eq!(out["reasoning_adjusted"], "empty");

        // Nothing to adjust: return the original 400 without an extra request.
        let (url, server) = mock_exchange(vec![(
            400,
            r#"{"error":{"message":"reasoning_content is not allowed"}}"#.into(),
        )]);
        let error = generate(
            &config(&url),
            &[json!({"role":"user","content":"hi"})],
            &[],
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap_err()
        .to_string();
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(error.contains("400") && error.contains("reasoning_content"), "{error}");
    }

    #[test]
    fn parses_sse_incrementally() {
        let mut parser = SseParser::new();
        let mut events = Vec::new();
        events.extend(parser.feed(b": keepalive\r").unwrap());
        events.extend(parser.feed(b"\ndata: {\"x\":").unwrap());
        events.extend(
            parser
                .feed(b"1}\r\n\r\ndata: line1\ndata: line2\n\n")
                .unwrap(),
        );
        events.extend(parser.feed(b"data: tail").unwrap());
        events.extend(parser.finish().unwrap());
        assert_eq!(events, vec!["{\"x\":1}", "line1\nline2", "tail"]);
    }

    #[test]
    fn rejects_oversized_sse_line() {
        let mut parser = SseParser::new();
        let big = vec![b'x'; MAX_LINE_BYTES + 1];
        let error = parser.feed(&big).unwrap_err().to_string();
        assert!(error.contains("SSE line"), "{error}");
    }

    #[test]
    fn cancelled_before_request_and_missing_config() {
        let cancel = AtomicBool::new(true);
        let mut sink = |_: &str| {};
        let error = generate(
            &config("http://127.0.0.1:9/v1/chat/completions"),
            &[],
            &[],
            &cancel,
            &mut sink,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("cancel"), "{error}");

        let never = AtomicBool::new(false);
        let error = generate(&json!({}), &[], &[], &never, &mut sink)
            .unwrap_err()
            .to_string();
        assert!(error.contains("url"), "{error}");
        assert!(!error.starts_with("retry:"), "{error}");
    }

    #[test]
    fn classifies_http_and_stream_errors() {
        let retry = http_status_error(429, "{\"error\":{\"message\":\"rate limit\"}}").to_string();
        assert!(retry.starts_with("retry:"), "{retry}");
        let retry = http_status_error(503, "").to_string();
        assert!(retry.starts_with("retry:"), "{retry}");

        let overflow = http_status_error(
            400,
            "{\"error\":{\"message\":\"This model's maximum context length is 8192 tokens\",\"code\":\"context_length_exceeded\"}}",
        )
        .to_string();
        assert!(overflow.starts_with("overflow:"), "{overflow}");

        let auth =
            http_status_error(401, "{\"error\":{\"message\":\"invalid api key\"}}").to_string();
        assert!(!auth.starts_with("retry:"), "{auth}");
        assert!(!auth.starts_with("overflow:"), "{auth}");

        let retry = classify_stream_error(
            &json!({"message": "Rate limit exceeded", "type": "rate_limit_error"}),
        )
        .to_string();
        assert!(retry.starts_with("retry:"), "{retry}");
        let overflow = classify_stream_error(
            &json!({"message": "context length exceeded", "code": "context_length_exceeded"}),
        )
        .to_string();
        assert!(overflow.starts_with("overflow:"), "{overflow}");
    }

    #[test]
    fn streams_text_and_assembles_tool_calls() {
        let chunks = [
            json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"你"}}]}),
            json!({"choices":[{"index":0,"delta":{"content":"好","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"read","arguments":"{\"a\":"}}]}}]}),
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}),
        ];
        let mut body = String::new();
        for chunk in chunks {
            body.push_str(&format!("data: {chunk}\r\n\r\n"));
        }
        body.push_str("data: [DONE]\r\n\r\n");

        let (url, server) = mock_server(body);
        let cancel = AtomicBool::new(false);
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "read",
                "description": "read a value",
                "parameters": {"type": "object"}
            }
        })];
        let messages = vec![json!({"role": "user", "content": "hi"})];
        let mut emitted = Vec::new();
        let output = generate(&config(&url), &messages, &tools, &cancel, &mut |text| {
            emitted.push(text.to_owned())
        })
        .unwrap();
        let request = server.join().unwrap();

        assert!(request.contains("Bearer sk-test"));
        let lower = request.to_lowercase();
        assert!(lower.contains("\"stream\":true"), "{request}");
        assert!(lower.contains("\"include_usage\":true"), "{request}");
        assert!(lower.contains("\"max_tokens\":128"), "{request}");
        assert!(lower.contains("\"model\":\"test-model\""), "{request}");
        assert!(lower.contains("\"tools\":"), "{request}");

        assert_eq!(emitted, vec!["你".to_owned(), "好".to_owned()]);
        assert_eq!(output["message"]["role"], "assistant");
        assert_eq!(output["message"]["content"], "你好");
        assert_eq!(output["message"]["tool_calls"][0]["id"], "call_1");
        assert_eq!(output["message"]["tool_calls"][0]["type"], "function");
        assert_eq!(
            output["message"]["tool_calls"][0]["function"]["name"],
            "read"
        );
        assert_eq!(
            output["message"]["tool_calls"][0]["function"]["arguments"],
            "{\"a\":1}"
        );
        assert_eq!(output["finish_reason"], "tool_calls");
        assert_eq!(output["usage"]["total_tokens"], 7);
    }

    #[test]
    fn streams_reasoning_content_without_emitting() {
        let chunks = [
            json!({"choices":[{"index":0,"delta":{"reasoning_content":"先想","content":"答"}}]}),
            json!({"choices":[{"index":0,"delta":{"reasoning":"再想"},"finish_reason":"stop"}]}),
        ];
        let mut body = String::new();
        for chunk in chunks {
            body.push_str(&format!("data: {chunk}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        let (url, server) = mock_server(body);
        let cancel = AtomicBool::new(false);
        let mut emitted = Vec::new();
        let output = generate(
            &config(&url),
            &[json!({"role":"user","content":"hi"})],
            &[],
            &cancel,
            &mut |text| emitted.push(text.to_owned()),
        )
        .unwrap();
        let _ = server.join();
        assert_eq!(emitted, vec!["答".to_owned()]);
        assert_eq!(output["message"]["reasoning_content"], "先想再想");
        assert_eq!(output["message"]["content"], "答");
        assert_eq!(output["public_summary"], "");
    }

    #[test]
    fn stops_emitting_when_cancelled() {
        let mut body = String::new();
        for text in ["a", "b", "c"] {
            let chunk = json!({"choices":[{"index":0,"delta":{"content":text}}]});
            body.push_str(&format!("data: {chunk}\n\n"));
        }
        body.push_str(
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        );
        body.push_str("data: [DONE]\n\n");

        let (url, server) = mock_server(body);
        let cancel = AtomicBool::new(false);
        let mut emitted = Vec::new();
        let result = generate(
            &config(&url),
            &[json!({"role": "user", "content": "hi"})],
            &[],
            &cancel,
            &mut |text| {
                emitted.push(text.to_owned());
                cancel.store(true, Ordering::Release);
            },
        );
        let _ = server.join();

        let error = result.unwrap_err().to_string();
        assert!(error.contains("cancel"), "{error}");
        assert_eq!(emitted, vec!["a".to_owned()]);
    }
}
