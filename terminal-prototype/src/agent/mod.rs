//! Per-task Codex App Server protocol state. The transport owns the child and
//! durable questions. Ordinary notifications never need to leave this module.
use serde_json::{json, Map, Value};
use std::collections::HashMap;

pub mod catalog;
pub mod journal;
mod live;
mod native;
pub(crate) use native::{node_read,close_reader};
pub mod probe;
mod questions;
mod store;
pub mod tasks;
pub mod owned;
pub(crate) mod panel;
mod tasks_ffi;
pub(crate) mod transport;
pub mod worker;
pub use transport::relay;

pub enum Event {
    Ignore,
    Activity,
    ItemCompleted,
    Response(Value),
    Request(Value),
    Resolved(Value),
    Completed(Value),
}

#[derive(Default)]
pub struct Session {
    thread: Option<String>,
    items: HashMap<String, Value>,
    messages: HashMap<String, String>,
    async_prompts: Vec<(String, Value)>,
    queued_turns: HashMap<String, Option<String>>,
    total: Map<String, Value>,
    baseline: Option<Map<String, Value>>,
    usage: Option<Map<String, Value>>,
}

fn counts(value: &Value) -> Result<Map<String, Value>, String> {
    let fields = value.as_object().ok_or("invalid token usage")?;
    if fields.values().any(|v| v.as_i64().is_none()) {
        return Err("invalid token count".into());
    }
    Ok(fields.clone())
}

fn difference(
    total: &Map<String, Value>,
    base: &Map<String, Value>,
    intersection: bool,
) -> Result<Map<String, Value>, String> {
    let mut result = Map::new();
    for (key, value) in total {
        if intersection && !base.contains_key(key) {
            continue;
        }
        let value = value.as_i64().ok_or("invalid total token count")?;
        let base = base.get(key).and_then(Value::as_i64).unwrap_or(0);
        result.insert(
            key.clone(),
            value.checked_sub(base).ok_or("invalid token delta")?.into(),
        );
    }
    Ok(result)
}

#[test]
fn resumed_usage_excludes_prior_turns() {
    let mut session=Session::default();
    session.bind("thread",false);
    for (total,last) in [(108,8),(113,5)] {
        let event=json!({"method":"thread/tokenUsage/updated","params":{
            "threadId":"thread","tokenUsage":{"total":{"inputTokens":total},"last":{"inputTokens":last}}}});
        session.ingest(&serde_json::to_vec(&event).unwrap()).unwrap();
    }
    assert_eq!(session.summary("turn")["usage"]["inputTokens"],13);
    assert_eq!(session.summary("turn")["thread_usage"]["inputTokens"],113);
}

impl Session {
    pub fn bind(&mut self, thread: &str, fresh: bool) {
        *self = Self {
            thread: Some(thread.to_owned()),
            baseline: fresh.then(Map::new),
            ..Self::default()
        };
    }

    pub fn summary(&self, turn: &str) -> Value {
        json!({"message": self.messages.get(turn), "usage": self.usage, "thread_usage": self.total})
    }

    pub fn ingest(&mut self, line: &[u8]) -> Result<Event, String> {
        let message: Value = serde_json::from_slice(line).map_err(|e| e.to_string())?;
        let fields = message.as_object().ok_or("invalid JSON-RPC envelope")?;
        let Some(method) = fields.get("method").and_then(Value::as_str) else {
            return Ok(Event::Response(message));
        };
        let params = &message["params"];
        let matches =
            self.thread.is_some() && params["threadId"].as_str() == self.thread.as_deref();
        if fields.contains_key("id") {
            // Approval details may carry an earlier patch. Only attach an item
            // belonging to this task's selected thread.
            let item = matches
                .then(|| params["itemId"].as_str().and_then(|id| self.items.get(id)))
                .flatten();
            return Ok(Event::Request(
                json!({"id": fields["id"], "method": method, "params": params, "item": item}),
            ));
        }
        if !matches {
            return Ok(Event::Ignore);
        }
        let turn = params["turnId"].as_str();
        if matches!(method, "item/started" | "item/completed") {
            if let (Some(turn), Some(prompt)) = (turn, live::prompt(&params["item"])) {
                self.async_prompts.push((turn.to_owned(), prompt));
            }
        }
        if matches!(method, "item/started" | "item/completed") && params["item"]["type"] == "userMessage" {
            if let (Some(turn), Some(id)) = (turn, params["item"]["clientId"].as_str()) {
                if let Some(slot) = self.queued_turns.get_mut(id) {
                    *slot = Some(turn.to_owned());
                }
            }
        }
        match method {
            "serverRequest/resolved" => return Ok(Event::Resolved(params["requestId"].clone())),
            "item/started" => {
                let item = &params["item"];
                if matches!(
                    item["type"].as_str(),
                    Some("fileChange" | "commandExecution")
                ) {
                    self.items.insert(
                        item["id"].as_str().ok_or("missing item id")?.into(),
                        item.clone(),
                    );
                }
            }
            "item/fileChange/patchUpdated" => {
                if let Some(item) = params["itemId"]
                    .as_str()
                    .and_then(|id| self.items.get_mut(id))
                {
                    item["changes"] = params.get("changes").ok_or("missing file changes")?.clone();
                }
            }
            "item/completed" => {
                let item = &params["item"];
                if let Some(id) = item["id"].as_str() {
                    self.items.remove(id);
                }
                let reply = match item["type"].as_str() {
                    Some("agentMessage") => item["text"].as_str(),
                    Some("exitedReviewMode") => item["review"].as_str(),
                    _ => None,
                };
                if let (Some(turn), Some(text)) = (turn, reply.filter(|s| !s.is_empty())) {
                    self.messages.insert(turn.into(), text.into());
                }
                return Ok(Event::ItemCompleted);
            }
            "thread/tokenUsage/updated" => {
                let stats = &params["tokenUsage"];
                self.total = counts(&stats["total"])?;
                if self.baseline.is_none() && !stats["last"].is_null() {
                    self.baseline = Some(difference(&self.total, &counts(&stats["last"])?, true)?);
                }
                if let Some(base) = &self.baseline {
                    self.usage = Some(difference(&self.total, base, false)?);
                }
            }
            "turn/completed" => {
                let result = &params["turn"];
                result["id"].as_str().ok_or("missing completed turn id")?;
                return Ok(Event::Completed(result.clone()));
            }
            _ => {}
        }
        Ok(Event::Activity)
    }
}

#[test]
fn progress_only_tracks_completed_items_on_the_bound_thread() {
    let mut session = Session::default();
    session.bind("mine", true);
    let mut read = |method: &str, thread: &str| {
        let packet = json!({"method":method,"params":{"threadId":thread,"item":{"id":"tool"}}});
        session.ingest(packet.to_string().as_bytes()).unwrap()
    };
    assert!(matches!(read("heartbeat", "mine"), Event::Activity));
    assert!(matches!(read("item/completed", "other"), Event::Ignore));
    assert!(matches!(read("item/completed", "mine"), Event::ItemCompleted));
}
