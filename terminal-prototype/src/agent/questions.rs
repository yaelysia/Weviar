use super::store;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::{collections::HashSet, fs, io};

pub struct Questions {
    target: PathBuf,
    pending: Vec<Value>,
    unsent: HashSet<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_is_bound_to_writable_thread_and_failed_delivery_keeps_answer() {
        let dir=tempfile::tempdir().unwrap();
        let mut q=Questions::new(dir.path());
        let request=json!({"id":11,"method":"item/fileChange/requestApproval",
            "params":{"threadId":"ours","itemId":"file"},"item":{"diff":"+example"}});
        for (thread,write) in [("other",true),("ours",false)] {
            let reply=q.request(&request,Some(thread),write).unwrap().unwrap();
            assert_eq!(reply["result"]["decision"],"decline");
            assert!(q.pending.is_empty());
        }
        assert!(q.request(&request,Some("ours"),true).unwrap().is_none());
        assert_eq!(q.pending[0]["details"]["item"]["diff"],"+example");
        let path=q.response(&q.pending[0]);
        store::save(&path,&json!({"decision":"accept"})).unwrap();
        q.answers(|v|{
            assert_eq!(v,json!({"id":11,"result":{"decision":"accept"}}));
            Err(io::ErrorKind::BrokenPipe.into())
        }).unwrap_err();
        q.close().unwrap();
        assert!(path.exists());
        assert_eq!(store::read(&dir.path().join("questions.json")).unwrap()[0]["native_id"],11);
    }
}

fn choices(method: &str, params: &Value) -> (Vec<(&'static str, Value)>, Value, &'static str) {
    if method == "item/permissions/requestApproval" {
        let denied = json!({"permissions":{}, "scope":"turn"});
        let Some(fields) = params["permissions"].as_object() else {
            return (vec![], denied, "授予权限");
        };
        let granted: serde_json::Map<_, _> = fields
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        return (
            vec![
                (
                    "允许本轮使用所列权限",
                    json!({"permissions":granted,"scope":"turn"}),
                ),
                ("拒绝", denied.clone()),
            ],
            denied,
            "授予权限",
        );
    }
    let defaults = json!(["accept", "decline"]);
    let options = params
        .get("availableDecisions")
        .filter(|v| !v.is_null())
        .unwrap_or(&defaults);
    let mut rows = vec![];
    for option in options.as_array().into_iter().flatten() {
        let label = match option.as_str() {
            Some("accept") => "允许本次",
            Some("decline") => "拒绝",
            Some("cancel") => "取消本轮",
            _ => continue,
        };
        rows.push((label, json!({"decision":option})));
    }
    let skip = if rows.iter().any(|(k, _)| *k == "取消本轮")
        && !rows.iter().any(|(k, _)| *k == "拒绝")
    {
        json!({"decision":"cancel"})
    } else {
        json!({"decision":"decline"})
    };
    let title = if method == "item/commandExecution/requestApproval" {
        "执行命令"
    } else {
        "更改文件"
    };
    (rows, skip, title)
}

impl Questions {
    pub fn new(target: &Path) -> Self {
        Self {
            target: target.to_owned(),
            pending: Vec::new(),
            unsent: HashSet::new(),
        }
    }

    fn publish(&self) -> io::Result<()> {
        let path = self.target.join("questions.json");
        if self.pending.is_empty() {
            store::remove(&path)
        } else {
            store::save(&path, &json!(self.pending))
        }
    }

    fn response(&self, question: &Value) -> PathBuf {
        self.target
            .join(format!("answer-{}.json", question["id"].as_str().unwrap()))
    }

    pub fn request(
        &mut self,
        event: &Value,
        thread: Option<&str>,
        writable: bool,
    ) -> io::Result<Option<Value>> {
        let id = &event["id"];
        let params = &event["params"];
        let method = event["method"].as_str().unwrap_or("");
        let matches = thread.is_some() && params["threadId"].as_str() == thread;
        let mut record = match method {
            "item/tool/requestUserInput"
                if matches
                    && params["questions"]
                        .as_array()
                        .is_some_and(|v| !v.is_empty()) =>
            {
                json!({"questions":params["questions"],"blocking":params.get("isBlocking").cloned().unwrap_or(Value::Bool(true))})
            }
            "item/commandExecution/requestApproval"
            | "item/fileChange/requestApproval"
            | "item/permissions/requestApproval" => {
                let (choices, skip, title) = choices(method, params);
                if !writable || !matches || choices.is_empty() {
                    return Ok(Some(json!({"id":id, "result":skip})));
                }
                let mut details = params.clone();
                if !event["item"].is_null() {
                    details["item"] = event["item"].clone();
                }
                let options: Vec<_> = choices
                    .iter()
                    .map(|(key, _)| json!({"label":key}))
                    .collect();
                let responses: serde_json::Map<_, _> = choices
                    .into_iter()
                    .map(|(k, v)| (k.to_owned(), v))
                    .collect();
                json!({"blocking":true, "details":details, "approval":{"responses":responses, "skip":skip},
                    "questions":[{"id":"decision","question":format!("Codex 请求{title}"),"options":options}]})
            }
            "mcpServer/elicitation/request" => {
                return Ok(Some(
                    json!({"id":id,"result":{"action":"cancel","content":null}}),
                ))
            }
            _ => {
                return Ok(Some(
                    json!({"id":id,"error":{"code":-32601,"message":"Unsupported app-server request"}}),
                ))
            }
        };
        let _lock = store::lock(&self.target.join("answers.lock"), true)?;
        if self.pending.iter().any(|q| &q["native_id"] == id) {
            return Ok(None);
        }
        let mut bytes = [0; 16];
        getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
        record["id"] = Value::String(bytes.iter().map(|b| format!("{b:02x}")).collect());
        record["native_id"] = id.clone();
        self.pending.push(record);
        self.publish()?;
        Ok(None)
    }

    pub fn resolved(&mut self, native_id: &Value) -> io::Result<()> {
        let Some(index) = self
            .pending
            .iter()
            .position(|q| &q["native_id"] == native_id)
        else {
            return Ok(());
        };
        let _lock = store::lock(&self.target.join("answers.lock"), true)?;
        let question = self.pending.remove(index);
        self.publish()?;
        store::remove(&self.response(&question))
    }

    pub fn answers(&mut self, mut send: impl FnMut(Value) -> io::Result<()>) -> io::Result<()> {
        for q in self.pending.clone() {
            let path = self.response(&q);
            let answer = match store::read(&path) {
                Ok(v) => v,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if let Err(e) = send(json!({"id":q["native_id"],"result":answer})) {
                self.unsent.insert(q["id"].as_str().unwrap().to_owned());
                return Err(e);
            }
            self.resolved(&q["native_id"])?;
        }
        Ok(())
    }

    pub fn close(&mut self) -> io::Result<()> {
        let _lock = store::lock(&self.target.join("answers.lock"), true)?;
        self.pending
            .retain(|q| self.unsent.contains(q["id"].as_str().unwrap()));
        self.publish()?;
        for e in fs::read_dir(&self.target)? {
            let path = e?.path();
            if let Some(id) = path
                .file_name()
                .and_then(|v| v.to_str())
                .and_then(|v| v.strip_prefix("answer-"))
                .and_then(|v| v.strip_suffix(".json"))
            {
                if !self.unsent.contains(id) {
                    store::remove(&path)?;
                }
            }
        }
        Ok(())
    }
}
