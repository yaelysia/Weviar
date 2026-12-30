//! Read the executing account's Codex store through the CLI. Never resume a
//! thread, attach to another client, or expose rollout files / raw tool output.
use super::{transport::ChildGroup, worker::uuid};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{ChildStdin,ChildStdout,Command,Stdio},
    sync::{mpsc,Mutex},
    time::{Duration,Instant},
};

struct Reader<R, W> {
    input: W,
    output: R,
    seq: u32,
}

// A CLI line includes tool output which may dwarf the visible conversation.
// Drain the rest without allocating it before reusing this single-flight pipe.
const LINE_LIMIT: u64 = 16 << 20;
#[derive(Debug)]
struct LargePage;
impl std::fmt::Display for LargePage {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("原生历史响应过大，请在 Codex 中查看完整记录。")
    }
}
impl std::error::Error for LargePage {}

impl<R: BufRead, W: Write> Reader<R, W> {
    fn send(&mut self, request: Value) -> Result<()> {
        serde_json::to_writer(&mut self.input, &request)?;
        self.input.write_all(b"\n")?;
        Ok(self.input.flush()?)
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.seq += 1;
        self.send(json!({"id":self.seq,"method":method,"params":params}))?;
        loop {
            let mut line = Vec::new();
            self.output.by_ref().take(LINE_LIMIT).read_until(b'\n', &mut line)?;
            ensure!(!line.is_empty(), "Codex 服务已退出，请检查执行账户的 CLI 版本及配置");
            if !line.ends_with(b"\n") {
                let mut rest = self.output.by_ref().take(64 << 20);
                let drained = rest.skip_until(b'\n')?;
                ensure!(drained > 0 && rest.limit() > 0, "原生响应异常或过大，请在 Codex 中查看。");
                return Err(LargePage.into());
            }
            let mut reply: Value = serde_json::from_slice(&line)?;
            if reply.get("method").is_some() || reply["id"] != self.seq { continue; }
            if let Some(error) = reply.get("error") {
                if error["code"] == -32601 {
                    bail!("当前 Codex 不支持 {method}，请更新执行端 CLI");
                }
                bail!("Codex {method}：{}", clip(&error["message"], 300));
            }
            ensure!(reply["result"].is_object(), "Codex {method} 未返回有效结果");
            return Ok(reply["result"].take());
        }
    }

    fn page(&mut self, args: &Value, history: bool) -> Result<Value> {
        if self.seq==0 {
            self.call("initialize", json!({"clientInfo":{"name":"weviar-history","version":"1"},
                "capabilities":{"experimentalApi":true}}))?;
            self.send(json!({"method":"initialized"}))?;
        }
        if args["op"] == "codex-limits" {
            return limits(&self.call("account/rateLimits/read", json!({}))?);
        }
        let limit = args["limit"].as_u64().unwrap_or(if history { 6 } else { 25 });
        ensure!(limit > 0 && limit <= if history { 20 } else { 50 }, "无效的分页大小");
        let mut p = json!({"limit":limit, "sortDirection":"desc"});
        if let Some(cursor) = args.get("cursor") {
            ensure!(cursor.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 8192), "分页游标无效");
            p["cursor"] = cursor.clone();
        }
        if history {
            let id = uuid(args["thread_id"].as_str().context("缺少原生线程编号")?)?;
            let meta = self.call("thread/read", json!({"threadId":id,"includeTurns":false}))?;
            ensure!(meta["thread"]["id"] == id, "Codex 会话标识变化");
            // A reduced page is only a hint for the same thread version. A new turn
            // should get the normal window again, so it can overlap older messages.
            let hint = &args["window_hint"];
            if args.get("cursor").is_none() && !hint["updated_at"].is_null()
                && hint["updated_at"] == meta["thread"]["updatedAt"] {
                if let Some(size) = hint["limit"].as_u64().filter(|size| (1..limit).contains(size)) {
                    p["limit"] = json!(size);
                }
            }
            p["threadId"] = json!(id);
            p["itemsView"] = json!("full");
            p["deferImages"] = json!(true);
            // Ask Codex for a smaller page so its cursor still points to
            // the first unseen turn, even when the last turn is very long.
            loop {
                match self.call("thread/turns/list", p.clone()) {
                    Ok(page) => if let Some(rows) = messages(&page)? {
                        let mut result = json!({"thread":summary(&meta["thread"])?,"turns":rows,"next_cursor":page["nextCursor"]});
                        if p["itemsView"] == "summary" {
                            result["warning"] = "这轮记录过长，仅显示摘要。完整过程请在 Codex 中查看。".into();
                            result["partial_history"] = true.into();
                        }
                        return Ok(result);
                    },
                    Err(e) if e.is::<LargePage>() => (),
                    Err(e) => return Err(e),
                }
                let n = p["limit"].as_u64().unwrap_or(1);
                if n > 1 {
                    p["limit"] = json!(n / 2);
                } else if p["itemsView"] == "full" {
                    p["itemsView"] = "summary".into();
                } else {
                    bail!("单轮消息超过显示上限，请在 Codex 中查看。");
                }
            }
        }
        p["sourceKinds"] = json!(["cli","vscode","exec","appServer","unknown"]);
        p["archived"] = json!(args["archived"] == true);
        p["currentAccountOnly"] = json!(true);
        p["sortKey"] = json!("updated_at");
        let q = args["query"].as_str().unwrap_or("").trim();
        let page = if q.is_empty() {
            p["modelProviders"] = json!([]);
            if args["index_only"] == true && !args["cursor"].is_string() {
                let mut fast = p.clone();
                fast["useStateDbOnly"] = true.into();
                match self.call("thread/list",fast) {
                    Ok(page) if page["data"].as_array().is_some_and(|rows| !rows.is_empty()) => page,
                    Ok(_) => self.call("thread/list",p)?,
                    Err(e) if e.to_string().to_ascii_lowercase().contains("usestatedbonly") ||
                        e.to_string().to_ascii_lowercase().contains("invalid params") => self.call("thread/list",p)?,
                    Err(e) => return Err(e),
                }
            } else { self.call("thread/list", p)? }
        } else {
            ensure!(q.len() <= 512, "检索词过长");
            p["searchTerm"] = json!(q);
            self.call("thread/search", p)?
        };
        let mut sessions = Vec::new();
        for row in page["data"].as_array().context("Codex 列表格式不兼容")? {
            sessions.push(summary(row.get("thread").unwrap_or(row))?);
        }
        Ok(json!({"sessions":sessions,"next_cursor":page["nextCursor"]}))
    }
}

fn messages(page: &Value) -> Result<Option<Vec<Value>>> {
    let turns = page["data"].as_array().context("Codex 历史格式不兼容")?;
    let mut budget: usize = 256 * 1024;
    let mut rows = Vec::new();
    for turn in turns.iter().rev() {
        let mut messages = Vec::new();
        for item in turn["items"].as_array().into_iter().flatten() {
            let (role, text) = match item["type"].as_str() {
                Some("userMessage") => ("user", item["content"].as_array().into_iter().flatten()
                    .filter_map(|part| match part["type"].as_str()? {
                        "text" => part["text"].as_str(),
                        "image" | "localImage" => Some("[图片]"),
                        _ => None,
                    }).collect::<Vec<_>>().join("\n")),
                Some("agentMessage") => ("assistant", super::live::display_text(item)),
                _ => continue,
            };
            if text.is_empty() { continue; }
            let Some(left) = budget.checked_sub(text.len() + 64) else { return Ok(None); };
            budget = left;
            let mut message = json!({"role":role,"text":text});
            // Correlate the public message with its stream or the acknowledged steer.
            // Do not forward the original item, which may include attachments.
            let (key, field) = if role == "user" { ("clientId","input_id") } else { ("id","item_id") };
            if let Some(id) = item[key].as_str().filter(|s| !s.is_empty() && s.len() <= 128) {
                let Some(left) = budget.checked_sub(id.len()) else { return Ok(None); };
                budget = left;
                message[field] = json!(id);
            }
            if let Some(group) = super::live::prompt(item) {
                let Some(left) = budget.checked_sub(serde_json::to_vec(&group)?.len()) else { return Ok(None); };
                budget = left;
                message["questions"] = group["questions"].clone();
            }
            messages.push(message);
        }
        rows.push(json!({"id":turn["id"],"status":turn["status"],"messages":messages}));
    }
    Ok(Some(rows))
}

// Only carry displayable windows across the device boundary. Account IDs,
// billing details and promotional fields stay in the originating process.
fn limits(data: &Value) -> Result<Value> {
    let mut windows = Vec::new();
    let mut add = |name: &str, bucket: &Value| {
        for slot in ["primary", "secondary"] {
            let window = &bucket[slot];
            let Some(used) = window["usedPercent"].as_f64() else { continue };
            if !(0.0..=100.0).contains(&used) { continue; }
            windows.push(json!({"name":name.chars().take(80).collect::<String>(), "slot":slot,
                "used_percent":used, "minutes":window["windowDurationMins"].as_u64(),
                "resets_at":window["resetsAt"].as_u64()}));
        }
    };
    let buckets = data["rateLimitsByLimitId"].as_object();
    if !buckets.is_some_and(|b| b.contains_key("codex")) {
        add("codex", &data["rateLimits"]);
    }
    if let Some(buckets) = buckets {
        for (id, bucket) in buckets {
            add(bucket["limitName"].as_str().unwrap_or(id), bucket);
        }
    }
    ensure!(!windows.is_empty(), "当前 Codex 账户没有提供限额窗口");
    Ok(json!({"windows":windows,"allowed":data["ordinaryUsageAllowed"].as_bool()}))
}

fn clip(value: &Value, max: usize) -> String {
    value.as_str().unwrap_or("").chars().take(max).collect()
}

fn summary(row: &Value) -> Result<Value> {
    let id = uuid(row["id"].as_str().context("缺少 Codex 会话标识")?)?;
    let title = if row["name"].as_str().is_some_and(|s| !s.trim().is_empty()) {
        &row["name"]
    } else { &row["preview"] };
    Ok(json!({"thread_id":id,"title":clip(title,160),"workspace":row["cwd"],
        "updated_at":row["updatedAt"],"status":row["status"]["type"],"model":row["model"]}))
}

type Session = (ChildGroup,Reader<BufReader<ChildStdout>,ChildStdin>);
fn start(mut cmd: Command) -> Result<Session> {
    cmd.args(["app-server","--stdio"]).current_dir(crate::node::components::home()?)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = ChildGroup::spawn(&mut cmd)?;
    let input = child.inner().stdin.take().context("缺少 Codex 输入")?;
    let output = BufReader::new(child.inner().stdout.take().context("缺少 Codex 输出")?);
    Ok((child,Reader { input, output, seq: 0 }))
}

fn query((child,mut reader):Session,args:&Value,history:bool) -> Result<(Value,Session)> {
    let latest = history && args.get("cursor").is_none();
    let args=args.clone();
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let _ = tx.send((reader.page(&args,history),reader));
    });
    let (result,reader)=rx.recv_timeout(Duration::from_secs(20)).context("读取 Codex 会话超时")?;
    let mut page=result?;
    if let Some(rows)=page.get_mut("sessions").and_then(Value::as_array_mut) {
        mark_bound(rows,&crate::terminal_client::home()?.join("codex-tasks"))?;
    }
    if latest {
        if let Ok(home) = crate::terminal_client::home() {
            attach_prediction(&mut page, &home.join("codex-tasks"));
        }
    }
    Ok((page,(child,reader)))
}

// History reads never start inference. Only the completion of the latest
// matching turn on this account can contribute a suggestion.
fn attach_prediction(page: &mut Value, base: &std::path::Path) {
    if page["thread"]["status"] == "active" || page["partial_history"] == true { return; }
    let Some(turn) = page["turns"].as_array().and_then(|t| t.last()) else { return };
    if turn["status"] != "completed" || !turn["id"].is_string() { return; }
    let Some(id) = page["thread"]["thread_id"].as_str().and_then(|s| uuid(s).ok()) else { return };
    let path = base.join("threads").join(id).join("prediction.json");
    let Ok(prediction) = super::store::read(&path) else { return };
    if prediction["turn_id"] != turn["id"] { return; }
    if prediction["pending"] == true {
        if path.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < Duration::from_secs(15)) {
            page["prediction_pending"] = Value::Bool(true);
        }
    } else if let Some(text) = prediction["text"].as_str().filter(|s| !s.is_empty() && s.chars().count() <= 2048) {
        page["suggestion"] = json!({"turn_id":turn["id"],"text":text});
    }
}

// The same cwd can host unrelated CLI threads and several Weviar projects.
// Keep private binding metadata on the executor.
fn mark_bound(rows:&mut [Value],base:&std::path::Path)->Result<()> {
    for row in rows {
        let id=row["thread_id"].as_str().context("缺少原生线程编号")?;
        if super::owned::thread_project(base,id)?.is_some() {
            row["project_bound"]=true.into();
        }
    }
    Ok(())
}

#[test]
fn only_bound_thread_is_marked_in_shared_directory(){
    let dir=tempfile::tempdir().unwrap();
    let id="00000000-0000-4000-8000-000000000001";
    let folder=dir.path().join("threads").join(id);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("project.json"),r#"{"id":"private"}"#).unwrap();
    let mut rows=[json!({"thread_id":id,"workspace":"/same"}),
        json!({"thread_id":"00000000-0000-4000-8000-000000000002","workspace":"/same"})];
    mark_bound(&mut rows,dir.path()).unwrap();
    assert_eq!(rows[0]["project_bound"],true);
    assert!(rows[1]["project_bound"].is_null());
    assert!(!json!(rows).to_string().contains("private"));
}

pub(super) fn read(args:&Value,history:bool) -> Result<Value> {
    // A one-shot SSH helper must reap its process before returning.
    Ok(query(start(crate::codex_provider::codex()?)?,args,history)?.0)
}

// Only the account's long-lived node may retain one idle read-only CLI.
// Concurrent reads never queue behind slow queries. This channel never
// resumes threads or starts model turns.
struct Idle {
    key:[super::probe::Identity;4],
    expires:Instant,
    session:Session,
    _wake:mpsc::Sender<()>,
}
static IDLE:Mutex<Option<Idle>>=Mutex::new(None);

pub(crate) fn node_read(args:&Value,history:bool) -> Result<Value> {
    pooled_read(crate::codex_provider::codex()?,args,history,Duration::from_secs(15))
}

pub(crate) fn close_reader() {
    let idle=IDLE.lock().unwrap_or_else(|e|e.into_inner()).take();
    drop(idle);
}

fn pooled_read(cmd:Command,args:&Value,history:bool,ttl:Duration) -> Result<Value> {
    let key=super::probe::identity(cmd.get_program().as_ref());
    let previous=IDLE.lock().unwrap_or_else(|e|e.into_inner()).take();
    let session=match previous {
        Some(mut idle) if idle.key==key && idle.expires>Instant::now() => {
            if idle.session.0.wait_for(Duration::ZERO)?.is_none() {idle.session} else {start(cmd)?}
        }
        _=>start(cmd)?,
    };
    let (result,session)=query(session,args,history)?;
    let (wake,rx)=mpsc::channel();
    let old=IDLE.lock().unwrap_or_else(|e|e.into_inner()).replace(Idle{
        key,expires:Instant::now()+ttl,session,_wake:wake});
    drop(old);
    std::thread::spawn(move || {
        // Taking/replacing a slot drops the sender and ends this timer.
        if matches!(rx.recv_timeout(ttl),Err(mpsc::RecvTimeoutError::Timeout)) {
            let mut slot=IDLE.lock().unwrap_or_else(|e|e.into_inner());
            if slot.as_ref().is_some_and(|idle| idle.expires<=Instant::now()) {
                let expired=slot.take();
                drop(slot);
                drop(expired);
            }
        }
    });
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    const ID: &str = "01234567-89ab-cdef-0123-456789abcdef";

    #[test]
    fn quota_is_read_only_and_redacts_account_data() {
        let bucket=json!({"primary":{"usedPercent":24,"windowDurationMins":10080,"resetsAt":123}});
        let (data,sent)=exchange(json!({"op":"codex-limits"}),false,vec![json!({
            "rateLimits":bucket,"rateLimitsByLimitId":{"codex":bucket},"accountId":"private"})]);
        assert_eq!(sent.len(),3);
        assert_eq!(sent[2]["method"],"account/rateLimits/read");
        assert_eq!(data["windows"].as_array().unwrap().len(),1);
        assert_eq!(data["windows"][0]["minutes"],10080);
        assert!(!data.to_string().contains("private"));
        assert!(limits(&json!({})).is_err());
    }

    fn exchange(args: Value, history: bool, replies: Vec<Value>) -> (Value, Vec<Value>) {
        let mut data = String::from("{\"id\":1,\"result\":{}}\n");
        for (i, result) in replies.into_iter().enumerate() {
            data.push_str(&format!("{}\n",json!({"id":i+2,"result":result})));
        }
        let mut reader = Reader { input: Vec::new(), output: data.as_bytes(), seq: 0 };
        let page = reader.page(&args, history).unwrap();
        let sent = reader.input.lines().map(|s|serde_json::from_str(&s.unwrap()).unwrap()).collect();
        (page, sent)
    }

    #[test]
    #[cfg(unix)]
    fn node_reader_reuses_one_process_then_expires_it() {
        let read=|| {
            let mut cmd=Command::new("sh");
            cmd.arg("-c").arg(r#"
                read init; echo '{"id":1,"result":{}}'; read ready
                for id in 2 3; do
                    read request || exit 1
                    printf '{"id":%s,"result":{"data":[],"nextCursor":"%s-%s"}}\n' "$id" "$$" "$id"
                done
                read closed
            "#);
            pooled_read(cmd,&json!({}),false,Duration::from_millis(500)).unwrap()["next_cursor"].clone()
        };
        let first=read();
        let second=read();
        assert_eq!(second,first.as_str().unwrap().replace("-2","-3"));
        for _ in 0..100 {
            if IDLE.lock().unwrap().is_none() {return;}
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("idle CLI wasn't released");
    }

    #[test]
    fn consecutive_pages_share_initialization_but_read_fresh_data() {
        let input=b"{\"id\":1,\"result\":{}}\n{\"id\":2,\"result\":{\"data\":[],\"nextCursor\":\"p\"}}\n{\"id\":3,\"result\":{\"data\":[]}}\n";
        let mut reader=Reader{input:Vec::new(),output:&input[..],seq:0};
        let first=reader.page(&json!({}),false).unwrap();
        let second=reader.page(&json!({"cursor":first["next_cursor"]}),false).unwrap();
        assert!(second["next_cursor"].is_null());
        let calls:Vec<Value>=reader.input.lines().map(|s|serde_json::from_str(&s.unwrap()).unwrap()).collect();
        assert_eq!(calls.len(),4);
        assert_eq!(calls[3]["method"],"thread/list");
        assert_eq!(calls[3]["params"]["cursor"],"p");
    }

    #[test]
    fn native_search_preserves_cursor_and_projects_only_public_metadata() {
        let (page, calls) = exchange(json!({"query":"回复内容","cursor":"a","archived":true}),false,
            vec![json!({"data":[{"thread":{"id":ID,"cwd":"/demo","name":"合成会话","path":"private"},
                     "snippet":"private"}],"nextCursor":"b"})]);
        assert_eq!(calls[2]["method"],"thread/search");
        assert_eq!(calls[2]["params"]["cursor"],"a");
        assert_eq!(calls[2]["params"]["archived"],true);
        assert_eq!(calls[2]["params"]["searchTerm"],"回复内容");
        assert_eq!(page["next_cursor"],"b");
        assert_eq!(page["sessions"][0]["title"],"合成会话");
        assert!(!page.to_string().contains("private"));
    }

    #[test]
    fn oversized_history_requeries_same_cursor_without_skipping_turns() {
        let turn = json!({"items":[{"type":"agentMessage","text":"x".repeat(140000)}]});
        let (page, calls) = exchange(json!({"thread_id":ID,"cursor":"start"}), true, vec![
            json!({"thread":{"id":ID}}),
            json!({"data":[turn,turn],"nextCursor":"two"}),
            json!({"data":[turn,turn],"nextCursor":"two"}),
            json!({"data":[turn],"nextCursor":"one"}),
        ]);
        assert_eq!(calls[5]["params"]["cursor"],"start");
        assert_eq!(calls[5]["params"]["limit"],1);
        assert_eq!(page["next_cursor"],"one");
        assert_eq!(page["turns"][0]["messages"][0]["text"].as_str().unwrap().len(),140000);
    }

    #[test]
    fn reduced_window_expires_when_thread_changes() {
        for (updated, expected) in [(100, 1), (101, 5)] {
            let (_, calls) = exchange(json!({"thread_id":ID,"limit":5,
                "window_hint":{"limit":1,"updated_at":100}}), true, vec![
                json!({"thread":{"id":ID,"updatedAt":updated}}), json!({"data":[]})]);
            assert_eq!(calls[3]["params"]["limit"], expected);
            assert!(calls[3]["params"].get("window_hint").is_none());
        }
    }

    #[test]
    fn long_tool_output_does_not_poison_the_next_history_request() {
        let huge = json!({"data":[{"items":[{"type":"commandExecution","output":"x".repeat(LINE_LIMIT as usize)}]}]});
        let (page,calls)=exchange(json!({"thread_id":ID,"cursor":"next","limit":5}), true, vec![
            json!({"thread":{"id":ID}}),huge,json!({"data":[{"id":"turn","items":[]}],"nextCursor":"older"})]);
        assert_eq!(calls[4]["params"]["cursor"],"next");
        assert_eq!(calls[4]["params"]["limit"],2);
        assert_eq!(page["next_cursor"],"older");
        assert_eq!(page["turns"][0]["id"],"turn");
    }

    #[test]
    fn summary_is_explicit_and_empty_index_falls_back_to_the_catalogue() {
        let (page,calls)=exchange(json!({"thread_id":ID,"limit":1}),true,vec![
            json!({"thread":{"id":ID}}),
            json!({"data":[{"items":[{"type":"agentMessage","text":"x".repeat(300_000)}]}]}),
            json!({"data":[{"items":[{"type":"agentMessage","text":"short"}]}]})]);
        assert_eq!(calls[4]["params"]["itemsView"],"summary");
        assert_eq!(page["partial_history"],true);
        let (list,requests)=exchange(json!({"index_only":true}),false,vec![
            json!({"data":[]}),json!({"data":[{"id":ID}]})]);
        assert_eq!(requests[2]["params"]["useStateDbOnly"],true);
        assert!(requests[3]["params"].get("useStateDbOnly").is_none());
        assert_eq!(list["sessions"][0]["thread_id"],ID);
    }

    #[test]
    fn predictions_are_only_attached_to_the_latest_completed_turn() {
        let root=tempfile::tempdir().unwrap();
        let dir=root.path().join("threads").join(ID);
        std::fs::create_dir_all(&dir).unwrap();
        let path=dir.join("prediction.json");
        let mut page=json!({"thread":{"thread_id":ID,"status":"idle"},"turns":[{"id":"now","status":"completed"}]});
        super::super::store::save(&path,&json!({"turn_id":"prior","text":"old"})).unwrap();
        attach_prediction(&mut page,root.path());
        assert!(page["suggestion"].is_null());
        super::super::store::save(&path,&json!({"turn_id":"now","text":"next"})).unwrap();
        page["thread"]["status"]=json!("active");
        attach_prediction(&mut page,root.path());
        assert!(page["suggestion"].is_null());
        page["thread"]["status"]=json!("idle");
        attach_prediction(&mut page,root.path());
        assert_eq!(page["suggestion"]["text"],"next");
    }

    #[test]
    fn old_cli_returns_an_actionable_error_without_resuming() {
        let mut reader = Reader { input:Vec::new(), output:&b"{\"id\":1,\"result\":{}}\n{\"id\":2,\"error\":{\"code\":-32601}}\n"[..], seq:0 };
        let err=reader.page(&json!({"query":"keyword"}),false).unwrap_err();
        assert!(err.to_string().contains("不支持 thread/search"));
        assert_eq!(reader.input.lines().count(),3);
    }

    #[test]
    fn same_turn_steer_preserves_intermediate_answers_and_correlates_the_input() {
        let (page, _) = exchange(json!({"thread_id":ID}), true, vec![
            json!({"thread":{"id":ID}}),
            json!({"data":[{"id":"turn","items":[
                {"type":"userMessage","content":[{"type":"text","text":"first"}]},
                {"type":"agentMessage","id":"note","text":"update"},
                {"type":"agentMessage","id":"ask","text":"question","questions":["private"]},
                {"type":"userMessage","clientId":"steer-id","content":[{"type":"text","text":"steer"}]},
                {"type":"agentMessage","id":"next","text":"reply"}
            ]}]})]);
        let messages = page["turns"][0]["messages"].as_array().unwrap();
        assert_eq!(messages.iter().map(|m| m["text"].as_str().unwrap()).collect::<Vec<_>>(),
            ["first","update","question","steer","reply"]);
        assert_eq!(messages[2]["item_id"], "ask");
        assert_eq!(messages[3]["input_id"], "steer-id");
        assert!(!page.to_string().contains("private"));
    }

    #[test]
    fn reading_a_page_never_resumes_and_does_not_return_reasoning_or_tool_payloads() {
        let (page, calls) = exchange(json!({"thread_id":ID}),true,vec![
            json!({"thread":{"id":ID}}),
            json!({"data":[{"id":"later","items":[{"type":"agentMessage","text":"answer"}]},
                {"id":"first","items":[{"type":"userMessage","content":[{"type":"text","text":"question"}]},
                {"type":"reasoning","text":"private"},{"type":"commandExecution","command":"private"}]}]})]);
        assert_eq!(calls.iter().map(|c|c["method"].as_str().unwrap()).collect::<Vec<_>>(),
            ["initialize","initialized","thread/read","thread/turns/list"]);
        assert_eq!(page["turns"][0]["messages"][0]["text"],"question");
        assert_eq!(page["turns"][1]["messages"][0]["text"],"answer");
        assert!(!page.to_string().contains("private"));
    }
}
