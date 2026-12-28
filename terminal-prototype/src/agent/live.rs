//! A single handoff to the worker that owns App Server stdio. Codex stores
//! the queue and starts its turns. We keep only request receipts and IDs.
use super::{
    store,
    transport::{error, Transport},
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    io,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

const LIVE: &str = "live-input.json";
const SLOT: &str = "input-request.json";
const LOCK: &str = "input.lock";

pub(super) fn state(dir: &Path, thread: &str) -> Result<Value> {
    let state = store::read(&dir.join(LIVE))?;
    ensure!(state["thread_id"] == thread, "原生会话已变化");
    Ok(state)
}

fn answer(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("input-receipt-{id}.json"))
}

pub(super) fn receipt(dir: &Path, id: &str, digest: Option<&str>) -> Result<Value> {
    match store::read(&answer(dir, id)) {
        Ok(mut result) => {
            if let Some(hash) = digest {
                ensure!(result["digest"] == hash, "同一编号已用于其他消息");
            }
            result
                .as_object_mut()
                .context("输入回执格式无效")?
                .remove("digest");
            Ok(result)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Ok(json!({"state":"unknown","request_id":id}))
        }
        Err(e) => Err(e.into()),
    }
}

pub(super) fn submit(dir: &Path, params: &Value, digest: &str) -> Result<Value> {
    let id = params["request_id"].as_str().unwrap();
    {
        let _lock = store::lock(&dir.join(LOCK), true)?;
        if answer(dir, id).try_exists()? {
            return receipt(dir, id, Some(digest));
        }
        let slot = dir.join(SLOT);
        if slot.try_exists()? {
            ensure!(
                store::read(&slot)?["digest"] == digest,
                "上一条消息正在提交，请稍后再试"
            );
        } else {
            let live = state(dir, params["thread_id"].as_str().unwrap())?;
            ensure!(
                live["turn_id"] == params["turn_id"] && !dir.join("cancel").exists(),
                "这一轮已经结束，请核对后再发送"
            );
            ensure!(
                params["mode"] != "steer" || !dir.join("questions.json").exists(),
                "请先回答当前问题"
            );
            store::save(&slot, &json!({"params":params,"digest":digest}))?;
        }
    }
    let until = Instant::now() + Duration::from_secs(5);
    while !answer(dir, id).try_exists()? && Instant::now() < until {
        thread::sleep(Duration::from_millis(40));
    }
    receipt(dir, id, Some(digest))
}

pub(super) struct Channel {
    dir: PathBuf,
    thread: String,
    turn: String,
    // Only correlate acknowledged native queue entries with item/started.
    queued: Vec<String>,
}

impl Channel {
    pub fn new(dir: &Path, thread: &str) -> Self {
        Self {
            dir: dir.into(),
            thread: thread.into(),
            turn: String::new(),
            queued: vec![],
        }
    }

    pub fn open(&mut self, turn: &str) -> io::Result<()> {
        self.turn = turn.into();
        self.publish()
    }

    fn publish(&self) -> io::Result<()> {
        store::save(
            &self.dir.join(LIVE),
            &json!({
                "thread_id":self.thread,"turn_id":self.turn,"queued":self.queued
            }),
        )
    }

    fn finish(&self, request: &Value, state: &str, reason: &str) -> io::Result<()> {
        let id = request["params"]["request_id"]
            .as_str()
            .ok_or_else(|| error("缺少输入编号"))?;
        store::save(
            &answer(&self.dir, id),
            &json!({
                "request_id":id,"state":state,"error":reason,"digest":request["digest"]
            }),
        )?;
        store::remove(&self.dir.join(SLOT))
    }

    pub fn close(&self, completed: bool) -> io::Result<()> {
        let _lock = store::lock(&self.dir.join(LOCK), true)?;
        store::remove(&self.dir.join(LIVE))?;
        if let Ok(request) = store::read(&self.dir.join(SLOT)) {
            if completed {
                self.finish(&request, "rejected", "这一轮已经结束，消息未发送")?;
            } else {
                // A failed RPC or receipt write is not proof of rejection.
                store::remove(&self.dir.join(SLOT))?;
            }
        }
        Ok(())
    }

    pub fn poll(&mut self, client: &mut Transport) -> io::Result<()> {
        let slot = self.dir.join(SLOT);
        if !slot.try_exists()? {
            return Ok(());
        }
        let request = store::read(&slot)?;
        let p = &request["params"];
        let steer = p["mode"] == "steer";
        if p["thread_id"] != self.thread
            || p["turn_id"] != self.turn
            || self.dir.join("cancel").exists()
        {
            return self.finish(&request, "rejected", "当前轮次已变化，消息未发送");
        }
        if steer && self.dir.join("questions.json").exists() {
            return self.finish(&request, "rejected", "请先回答当前问题");
        }
        let id = p["request_id"]
            .as_str()
            .ok_or_else(|| error("缺少输入编号"))?;
        let mut input = vec![json!({"type":"text","text":p["message"]})];
        for image in p["inline_images"].as_array().into_iter().flatten() {
            input.push(json!({"type":"image","url":image}));
        }
        let mut args = json!({"threadId":self.thread, "clientUserMessageId":id, "input":input});
        let method = if steer {
            args["expectedTurnId"] = json!(self.turn);
            "turn/steer"
        } else {
            // The native turn can start before the RPC reply arrives.
            client.session.queued_turns.insert(id.into(), None);
            "thread/queue/add"
        };
        let reply = client.rpc(method, args);
        let accepted = !steer
            && reply.as_ref().is_ok_and(|v| {
                v.get("error").is_none()
                    && v["result"]["queuedSubmission"]["clientUserMessageId"] == id
                    && v["result"]["queuedSubmission"]["id"].is_string()
            });
        if !steer && !accepted {
            client.session.queued_turns.remove(id);
        }
        let _lock = store::lock(&self.dir.join(LOCK), true)?;
        match reply {
            Ok(v) if v.get("error").is_some() => self.finish(
                &request,
                "rejected",
                if v["error"]["code"] == -32601 {
                    "执行设备的 Codex 不支持此操作，请更新 Codex CLI。"
                } else {
                    v["error"]["message"]
                        .as_str()
                        .unwrap_or("当前 Codex 不支持此操作")
                },
            ),
            Ok(v) if steer && v["result"]["turnId"] == self.turn => {
                self.finish(&request, "steered", "")
            }
            Ok(_) if accepted => {
                self.queued.push(id.into());
                self.finish(&request, "queued", "")?;
                self.publish()
            }
            _ => self.finish(&request, "unknown", "未收到 Codex 确认，请核对原会话"),
        }
    }

    pub fn has_queued(&self) -> bool {
        !self.queued.is_empty()
    }

    pub fn next_turn(&mut self, session: &mut super::Session) -> Option<String> {
        let index = self.queued.iter().position(|id| {
            matches!(session.queued_turns.get(id), Some(Some(turn)) if !turn.is_empty() && turn != &self.turn)
        })?;
        let id = self.queued.remove(index);
        session.queued_turns.remove(&id)?
    }
}

#[test]
fn only_a_new_turn_for_a_pending_native_submission_advances_the_queue() {
    let mut session = super::Session::default();
    session.bind("thread", true);
    let mut channel = Channel::new(Path::new("."), "thread");
    channel.turn = "first".into();
    channel.queued.push("queued".into());
    session.queued_turns.insert("queued".into(), None);
    for (thread, turn, id) in [
        ("thread", "first", "steer"),
        ("thread", "first", "queued"),
        ("elsewhere", "second", "queued"),
        ("thread", "second", "queued"),
    ] {
        let event = json!({"method":"item/started","params":{"threadId":thread,"turnId":turn,
            "item":{"type":"userMessage","clientId":id}}});
        session
            .ingest(&serde_json::to_vec(&event).unwrap())
            .unwrap();
        assert_eq!(
            channel.next_turn(&mut session).as_deref(),
            (thread == "thread" && turn == "second").then_some("second")
        );
    }
    assert!(session.queued_turns.is_empty());
}
