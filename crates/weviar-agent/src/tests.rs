use super::*;
struct Dummy;
impl Host for Dummy {
    fn tools(&self) -> Vec<Value> {
        vec![]
    }
    fn call(&self, _: &str, _: Value) -> Result<Value> {
        panic!("no external call")
    }
}

#[test]
fn lost_receipt_never_replays_a_write_on_resume() {
    struct Lost(std::sync::atomic::AtomicUsize);
    impl Host for Lost {
        fn access(&self, _: &str, _: &Value) -> Access {
            Access::Write
        }
        fn tools(&self) -> Vec<Value> {
            vec![json!({"function":{"name":"effect"}})]
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            self.0.fetch_add(1, Ordering::SeqCst);
            bail!("disconnected after commit")
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    let host = Arc::new(Lost(std::sync::atomic::AtomicUsize::new(0)));
    let cfg = json!({"model":"mock","url":"http://localhost"});
    let calls = vec![json!({"id":"a1","function":{"name":"effect","arguments":"{}"}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    s["state"] = json!("Paused");
    rt.lock().unwrap().save(&s).unwrap();
    let flag = AtomicBool::new(false);
    for _ in 0..2 {
        assert!(rt
            .tool_round(
                "a",
                &flag,
                &cfg,
                host.as_ref(),
                &host.tools(),
                calls.clone(),
                10000
            )
            .is_err());
    }
    assert!(rt
        .request(&json!({"op":"resume","session":"a"}), host.clone(), cfg)
        .is_err());
    assert_eq!(host.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        rt.lock().unwrap().load("a").unwrap()["inflight"]["call"]["id"],
        "a1"
    );
    let mut settle = json!({"session":"a","op":"resolve-stop","ticket":"wrong","text":"已核对"});
    assert!(rt.request(&settle, host.clone(), Value::Null).is_err());
    settle["ticket"] = rt.lock().unwrap().load("a").unwrap()["inflight"]["ticket"].clone();
    rt.request(&settle, host.clone(), Value::Null).unwrap();
    let closed = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(closed["state"], "Cancelled");
    assert!(closed["inflight"].is_null());
    assert!(rt.request(&settle, host.clone(), Value::Null).is_err());
    assert_eq!(host.0.load(Ordering::SeqCst), 1);
}

#[test]
fn appended_input_supersedes_an_unapproved_write() {
    struct Ask;
    impl Host for Ask {
        fn access(&self, _: &str, _: &Value) -> Access {
            Access::Ask
        }
        fn tools(&self) -> Vec<Value> {
            vec![json!({"function":{"name":"effect"}})]
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            panic!("superseded write dispatched")
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    let calls = vec![json!({"id":"a1","function":{"name":"effect","arguments":"{}"}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    s["pending"] = json!(["先检查"]);
    rt.lock().unwrap().save(&s).unwrap();
    let flag = AtomicBool::new(false);
    assert!(rt.tool_round("a", &flag, &json!({}), &Ask, &Ask.tools(), calls, 10000).unwrap());
    let s = rt.lock().unwrap().load("a").unwrap();
    assert!(s["approval"].is_null());
    assert!(text(&s["answers"][0]["content"]).contains("未提交"));
}

#[test]
fn queued_wake_is_bound_to_revision_and_cannot_fire_twice() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("WaitingEvent");
    s["wait"] = json!({"ticket":"ticket","revision":"v1","condition":{"kind":"delay","until":1}});
    rt.lock().unwrap().save(&s).unwrap();
    let cfg = json!({"model":"mock","url":"http://localhost","events":true,"revision":"v2"});
    rt.wake("a", &s["wait"], Arc::new(Dummy), cfg.clone())
        .unwrap();
    assert_eq!(rt.waiting().unwrap().len(), 1);
    rt.request(
        &json!({"op":"stop","session":"a"}),
        Arc::new(Dummy),
        Value::Null,
    )
    .unwrap();
    let mut current = cfg;
    current["revision"] = json!("v1");
    assert!(rt.wake("a", &s["wait"], Arc::new(Dummy), current).is_err());
    assert!(rt.waiting().unwrap().is_empty());
}
#[test]
fn successful_empty_error_and_nested_timeout_have_distinct_status() {
    for err in [json!(""), json!(null), json!(false)] {
        assert!(!progress::failed(&json!({"error":err,"reachable":true})));
    }
    let out = progress::normalize(json!({"error":json!({"error":"读取组件超时。"}).to_string()}));
    assert_eq!(out["error"], "读取组件超时。");
    assert_eq!(out["error_code"], "timeout");
}

#[test]
fn parallel_lookups_coalesce_without_losing_ids_and_use_character_cursors() {
    struct Reader(std::sync::atomic::AtomicUsize);
    impl Host for Reader {
        fn tools(&self) -> Vec<Value> {
            vec![
                json!({"function":{"name":"get_device_status"}}),
                json!({"function":{"name":"read_result"}}),
            ]
        }
        fn access(&self, _: &str, _: &Value) -> Access {
            Access::Read
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"error":"","name":"测试".repeat(420)}))
        }
    }
    let host = Reader(std::sync::atomic::AtomicUsize::new(0));
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    let calls: Vec<_> = ["x", "y"]
        .into_iter()
        .map(|id| json!({"id":id,"function":{"name":"get_device_status","arguments":"{}"}}))
        .collect();
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    rt.lock().unwrap().save(&s).unwrap();
    let flag = AtomicBool::new(false);
    rt.tool_round("a", &flag, &json!({}), &host, &host.tools(), calls, 2400)
        .unwrap();
    assert_eq!(host.0.load(Ordering::SeqCst), 1);
    let mut s = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(s["messages"][2]["tool_call_id"], "x");
    assert_eq!(s["messages"][3]["tool_call_id"], "y");
    assert_eq!(s["events"][0]["text"], "get_device_status · 已返回");
    let preview: Value = serde_json::from_str(text(&s["messages"][2]["content"])).unwrap();
    assert_eq!(preview["next"], 100);
    assert!(preview["chars"].as_u64() < preview["bytes"].as_u64());
    let next = json!({"ref":preview["ref"],"offset":preview["next"]});
    let calls =
        vec![json!({"id":"z","function":{"name":"read_result","arguments":next.to_string()}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    rt.lock().unwrap().save(&s).unwrap();
    rt.tool_round("a", &flag, &json!({}), &host, &host.tools(), calls, 2400)
        .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let more: Value = serde_json::from_str(text(&s["messages"][5]["content"])).unwrap();
    assert_eq!(more["next"], 300);
    let original = json!({"error":"","name":"测试".repeat(420)}).to_string();
    assert_eq!(
        format!("{}{}", text(&preview["preview"]), text(&more["text"])),
        original.chars().take(300).collect::<String>()
    );
}

#[test]
fn task_followup_keeps_submission_and_observation_in_one_result() {
    struct Submit(std::sync::atomic::AtomicUsize);
    impl Host for Submit {
        fn tools(&self) -> Vec<Value> {
            vec![json!({"function":{"name":"call_capability"}})]
        }
        fn access(&self, _: &str, _: &Value) -> Access {
            Access::Write
        }
        fn bind_condition(&self, c: &Value) -> Result<Value> {
            Ok(c.clone())
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"accepted":true,"task":{"kind":"command","id":"job42"}}))
        }
    }
    let host = Submit(std::sync::atomic::AtomicUsize::new(0));
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let cfg = json!({"events":true,"revision":"r"});
    let mut s = fixture();
    let args = json!({"id":"terminal.background.start","follow_task":true,"arguments":{}});
    let calls =
        vec![json!({"id":"a1","function":{"name":"call_capability","arguments":args.to_string()}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    rt.lock().unwrap().save(&s).unwrap();
    let flag = AtomicBool::new(false);
    assert!(!rt
        .tool_round("a", &flag, &cfg, &host, &host.tools(), calls.clone(), 10000)
        .unwrap());
    let mut s = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(s["state"], "WaitingEvent");
    assert_eq!(s["wait"]["condition"]["task"]["id"], "job42");
    let wait = s["wait"].take();
    actions::settle_wait(&mut s, &wait, json!({"phase":"complete"})).unwrap();
    s["state"] = json!("Running");
    rt.lock().unwrap().save(&s).unwrap();
    rt.tool_round("a", &flag, &cfg, &host, &host.tools(), calls, 10000)
        .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let out: Value = serde_json::from_str(text(&s["messages"][2]["content"])).unwrap();
    assert_eq!(out["task"]["id"], "job42");
    assert_eq!(out["observation"]["phase"], "complete");
    assert_eq!(s["progress"]["phase"], "verified");
    assert_eq!(host.0.load(Ordering::SeqCst), 1);
}

fn fixture() -> Value {
    json!({"id":"a","title":"测试","state":"WaitingModel","messages":[{"role":"user","content":"query"}],"events":[]})
}

#[test]
fn parallel_session_results_remain_watchable_and_stop_only_cancels_the_wait() {
    struct Bound;
    impl Host for Bound {
        fn tools(&self) -> Vec<Value> {
            vec![json!({"function":{"name":"watch_session"}})]
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            panic!("watching must never dispatch an action")
        }
        fn bind_condition(&self, c: &Value) -> Result<Value> {
            let mut c = c.clone();
            c["identity"] = json!(["a", "m", "generation", "owner"]);
            Ok(c)
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["skills"] = json!(["持续跟踪"]);
    for (i, id) in ["a", "b"].iter().enumerate() {
        let mut view = json!({"device":id,"project_id":"p","active":[{"device":id,"project_id":"p","identity":[id,"m","generation","owner"],"provider":"claude","watchable":true}]});
        evidence::observe(&mut s, "find_sessions", &mut view, i + 1);
        assert!(view["active"][0].get("identity").is_none());
    }
    assert_eq!(s["targets"].as_array().unwrap().len(), 2);
    assert!(continuity::watch(&s, &json!({"target":"s2-1"}), &Bound, json!({})).is_err());
    let calls = vec![
        json!({"id":"w","function":{"name":"watch_session","arguments":json!({"target":"s1-1"}).to_string()}}),
    ];
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    rt.lock().unwrap().save(&s).unwrap();
    rt.tool_round(
        "a",
        &AtomicBool::new(false),
        &json!({"events":true}),
        &Bound,
        &Bound.tools(),
        calls,
        30000,
    )
    .unwrap();
    let waiting = rt.waiting().unwrap();
    assert_eq!(waiting[0].1["condition"]["device"], "a");
    rt.request(
        &json!({"op":"stop","session":"a"}),
        Arc::new(Bound),
        Value::Null,
    )
    .unwrap();
    assert!(rt.waiting().unwrap().is_empty());
    assert_eq!(
        rt.lock().unwrap().load("a").unwrap()["tracking"],
        "interrupted"
    );
}

#[test]
fn reduced_permissions_exclude_old_tool_content_and_block_saved_pages() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = json!({"id":"a","events":[{"kind":"tool"}],"policy":{"agent.claude.state":"allow"},
        "messages":[{"role":"system","content":SYSTEM},{"role":"user","content":"只看当前项目"},
            {"role":"assistant","content":"private reply"},{"role":"tool","content":"private data"}],
        "summary":{"text":"private summary"},"facts":{"state":"private facts"}});
    let cfg = json!({"grants":{"agent.claude.state":"ask"}});
    continuity::restrict(&mut s, &cfg);
    let flag = AtomicBool::new(false);
    let history = rt.history(&s, &cfg, 10000, &flag, &Dummy).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1]["content"], "只看当前项目");
    assert!(s["facts"].is_null() && s["summary"].is_null());
    let args = json!({"ref":"r1"});
    let calls =
        vec![json!({"id":"x","function":{"name":"read_result","arguments":args.to_string()}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    let g = rt.lock().unwrap();
    g.db.execute("INSERT INTO results VALUES('a','r1','private data')", [])
        .unwrap();
    g.save(&s).unwrap();
    drop(g);
    rt.tool_round(
        "a",
        &flag,
        &cfg,
        &Dummy,
        &[json!({"function":{"name":"read_result"}})],
        calls,
        20000,
    )
    .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let result = text(&s["messages"][5]["content"]);
    assert!(result.contains("授权已收紧") && !result.contains("private data"));
}

#[test]
fn old_project_page_and_batch_schema_survive_when_window_has_room() {
    let page = json!({"text":format!("{}project-id",".".repeat(1500)),"next":2000});
    let schema = json!({"result_ref":"r9","operations":[{"id":"test","inputSchema":{"required":["target"]}}]});
    let history = vec![
        json!({"role":"assistant","tool_calls":[{"id":"a","function":{"name":"read_result","arguments":"{}"}},{"id":"b","function":{"name":"describe_capability"}}]}),
        json!({"role":"tool","tool_call_id":"a","content":page.to_string()}),
        json!({"role":"tool","tool_call_id":"b","content":schema.to_string()}),
        json!({"role":"assistant","content":"observed"}),
        json!({"role":"user","content":"next"}),
    ];
    let view = context::prepare(&history, 10000).unwrap();
    assert_eq!(view["messages"], json!(history));
}

#[test]
fn repeated_pages_cannot_reset_stagnation_by_changing_offset() {
    let mut s = fixture();
    for i in 0..3 {
        let args = json!({"ref":"r1","offset":i*300});
        push(
            &mut s,
            json!({"role":"assistant","tool_calls":[{"id":"a","function":{"name":"read_result","arguments":args.to_string()}}]}),
        );
        progress::complete(
            &mut s,
            &[json!({"content":json!({"already_read":true,"offset":i*300}).to_string()})],
        );
    }
    assert_eq!(s["progress"]["close"], true);
    assert_eq!(s["activity"]["pages"], 3);
    let error = progress::normalize(json!({"error":"操作不存在或未授权，请按关键词查找可用操作"}));
    assert_eq!(error["error_code"], "unavailable");
}

#[test]
fn appended_pictures_do_not_leak_into_prior_reply_or_next_turn() {
    let mut s = fixture();
    for i in 0..2 {
        event(&mut s, "user", "picture");
        let msg = pictures::message(&mut s, "picture", &[json!(format!("img{i}"))]).unwrap();
        if i == 0 {
            push(&mut s, msg)
        } else {
            s["pending"] = json!([msg]);
        }
    }
    pictures::retire(&mut s, false);
    assert_eq!(pictures::count_images(&s), 1);
    consume(&mut s);
    let mut input = s["messages"].as_array().unwrap().clone();
    pictures::attach(&mut input, &s).unwrap();
    assert_eq!(input[2]["content"][1]["image_url"]["url"], "img1");
    assert!(input[1]["content"].is_string());
    pictures::retire(&mut s, true);
    assert!(s["uploads"].is_null());
}

#[test]
fn tool_details_match_repeated_calls_and_redact_media_and_secrets() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    let calls: Vec<_> = (0..2)
        .map(|i| {
            json!({"id":i.to_string(),"function":{"name":"inspect_device",
        "arguments":json!({"device":format!("demo-{i}"),"api_key":"sensitive"}).to_string()}})
        })
        .collect();
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    for i in 0..2 {
        event(&mut s, "tool", "inspect_device · 已返回");
        push(
            &mut s,
            json!({"role":"tool","tool_call_id":i.to_string(),"content":json!({"answer":i,
            "image_url":"data:image/png;base64,hidden","nested":{"token":"sensitive","accessToken":"sensitive","refreshToken":"sensitive","authToken":"sensitive","sessionToken":"sensitive","idToken":"sensitive","clientSecret":"sensitive","tokenCount":7}}).to_string()}),
        );
    }
    let g = rt.lock().unwrap();
    for section in ["arguments", "result"] {
        let view = trace::details(&g, &s, &json!({"seq":2,"section":section})).unwrap();
        let content = text(&view["text"]);
        assert!(!content.contains("sensitive") && !content.contains("base64"));
        assert!(content.contains('1'));
        if section == "result" {
            assert!(content.contains("\"tokenCount\": 7"));
        }
    }
}

#[test]
fn older_mislabeled_dsml_completion_is_recoverable_without_replay() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let frame = "<｜DSML｜ calls>\n<｜DSML｜ invoke name=\"call_capability\">";
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["closing"] = json!("tokens");
    s["calls"] = json!(36);
    push(&mut s, json!({"role":"assistant","content":frame}));
    event(&mut s, "assistant", frame);
    event(&mut s, "status", "follow-up status");
    rt.lock().unwrap().save(&s).unwrap();
    let list = rt
        .request(&json!({"op":"list"}), Arc::new(Dummy), Value::Null)
        .unwrap();
    assert_eq!(list["sessions"][0]["state"], "Paused");
    let v = rt
        .request(
            &json!({"op":"get","session":"a"}),
            Arc::new(Dummy),
            Value::Null,
        )
        .unwrap();
    assert_eq!(v["state"], "Paused");
    assert_eq!(v["budget"]["can_answer"], true);
    assert!(!v.to_string().contains("DSML"));
    assert_eq!(budget::preview(frame), "");
    assert!(!budget::malformed("说明 DSML 的普通文字"));
}

#[test]
fn old_stopped_turn_can_answer_without_restarting_work() {
    let mut s = fixture();
    s["state"] = json!("Cancelled");
    s["tokens"] = json!(253297);
    s["attempts"] = json!(22);
    s["calls"] = json!(22);
    let old = budget::report(&s);
    assert_eq!(old["hit"], "tokens");
    assert_eq!(old["can_answer"], true);
    budget::grant(&mut s, &json!({}), true).unwrap();
    assert_eq!(budget::closing(&s, &json!({}), &[], &[]), Some("answer"));
    assert_eq!(s["limits"]["calls"], 23);
    assert_eq!(s["tokens"], 253297);
    s["inflight"] = json!({"ticket":"unknown"});
    assert_eq!(budget::report(&s)["can_answer"], false);
}

#[test]
fn new_input_clears_repair_closing_without_resetting_budget() {
    let mut s = fixture();
    budget::grant(&mut s, &json!({}), false).unwrap();
    s["calls"] = json!(2);
    s["tokens"] = json!(123);
    s["repair_answer"] = json!(true);
    assert_eq!(budget::closing(&s, &json!({}), &[], &[]), Some("answer"));
    s["closing"] = json!("answer");
    s["answer_only"] = json!(true);
    s["pending"] = json!(["重新检查设备"]);
    consume(&mut s);
    assert_eq!(budget::closing(&s, &json!({}), &[], &[]), None);
    assert!(s["closing"].is_null());
    assert_eq!(s["calls"], 2);
    assert_eq!(s["tokens"], 123);
    assert_eq!(s["messages"][1]["content"], "重新检查设备");
    s["repair_answer"] = json!(true);
    budget::reset_answer_mode(&mut s);
    assert_eq!(budget::closing(&s, &json!({}), &[], &[]), None);
}

#[test]
fn reserve_an_answer_for_retry_or_nearby_token_limit() {
    let mut s = fixture();
    s["limits"] = json!({"calls":8,"attempts":10,"tokens":100000});
    s["attempts"] = json!(9);
    assert!(!budget::can_summarize(&s, &json!({})));
    assert_eq!(budget::closing(&s, &json!({}), &[], &[]), Some("attempts"));
    s["attempts"] = json!(8);
    s["tokens"] = json!(88000);
    s["last_cost"] = json!(5600);
    assert_eq!(
        budget::closing(&s, &json!({"max_tokens":1000}), &[], &[]),
        Some("tokens")
    );
    s["limits"]["tokens"] = json!(0);
    assert_eq!(
        budget::closing(&s, &json!({"max_tokens":1000}), &[], &[]),
        None
    );
}

#[test]
fn reopen_pauses_only_incomplete_turns() {
    let path = std::env::temp_dir().join(format!(
        "wv-ai-{}-{}.sqlite",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    {
        let rt = Runtime::open(&path).unwrap();
        let g = rt.lock().unwrap();
        let mut s = fixture();
        g.save(&s).unwrap();
        s["id"] = json!("b");
        s["state"] = json!("Completed");
        g.save(&s).unwrap();
    }
    {
        let rt = Runtime::open(&path).unwrap();
        let g = rt.lock().unwrap();
        assert_eq!(g.load("a").unwrap()["state"], "Paused");
        assert_eq!(g.load("b").unwrap()["state"], "Completed");
    }
    std::fs::remove_file(path).unwrap();
}
#[test]
fn append_survives_stop_and_late_results_are_fenced() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let c = Arc::new(AtomicBool::new(false));
    {
        let mut g = rt.lock().unwrap();
        g.save(&fixture()).unwrap();
        g.jobs.insert(
            "a".to_owned(),
            Active {
                cancel: c.clone(),
                draft: "partial".to_owned(),
            },
        );
    }
    let cfg = json!({"model":"dummy","url":"http://localhost"});
    rt.request(
        &json!({"op":"append","session":"a","text":"不要启动"}),
        Arc::new(Dummy),
        cfg,
    )
    .unwrap();
    rt.request(
        &json!({"op":"stop","session":"a"}),
        Arc::new(Dummy),
        Value::Null,
    )
    .unwrap();
    assert!(check(&c).is_err());
    let mut s = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(s["state"], "Cancelled");
    consume(&mut s);
    assert_eq!(s["messages"][1]["content"], "不要启动");
    assert!(s["pending"].is_null());
}

#[test]
fn appended_input_during_automatic_repair_reopens_tools() {
    exercise_repair_with_new_input("append", true);
}

#[test]
fn correction_during_automatic_repair_reopens_tools() {
    exercise_repair_with_new_input("correct", false);
}

fn exercise_repair_with_new_input(op: &str, malformed_retry: bool) {
    struct RepairHost {
        requests: Mutex<Vec<bool>>,
        waiting: AtomicBool,
        released: AtomicBool,
        malformed_retry: bool,
    }
    impl Host for RepairHost {
        fn candidates(&self) -> Vec<String> { vec!["fixture-worker".into()] }
        fn tools(&self) -> Vec<Value> {
            vec![json!({"type":"function","function":{"name":"inspect_fixture","description":"read fixture","parameters":{"type":"object"}}})]
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> { panic!("no actual tool call") }
        fn remote(&self, _: &str, req: &Inference<'_>, _: &mut dyn FnMut(&str)) -> Result<Value> {
            let n = {
                let mut requests = self.requests.lock().unwrap();
                requests.push(!req.tools.is_empty());
                requests.len()
            };
            if n == 2 {
                self.waiting.store(true, Ordering::Release);
                let until = std::time::Instant::now() + Duration::from_secs(5);
                while !self.released.load(Ordering::Acquire) {
                    ensure!(std::time::Instant::now() < until, "fixture wait timed out");
                    thread::sleep(Duration::from_millis(5));
                }
            }
            let content = if n == 1 || (n == 2 && self.malformed_retry) {
                "<tool_call>invalid"
            } else if n == 2 { "old reply" } else { "new reply" };
            Ok(json!({"finish_reason":"stop","message":{"role":"assistant","content":content},"usage":{"total_tokens":5}}))
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let host = Arc::new(RepairHost {
        requests: Mutex::new(Vec::new()),
        waiting: AtomicBool::new(false),
        released: AtomicBool::new(false),
        malformed_retry,
    });
    let cfg = json!({"model":"fixture","url":"http://localhost","remote_only":true,"max_tokens":4096});
    let id = rt.request(&json!({"op":"start","text":"old task"}),host.clone(),cfg.clone()).unwrap()["id"].as_str().unwrap().to_owned();
    let until = std::time::Instant::now()+Duration::from_secs(5);
    while !host.waiting.load(Ordering::Acquire) {
        assert!(std::time::Instant::now()<until, "repair never started");
        thread::sleep(Duration::from_millis(5));
    }
    rt.request(&json!({"op":op,"session":id,"text":"new task"}),host.clone(),cfg).unwrap();
    host.released.store(true, Ordering::Release);
    let until = std::time::Instant::now()+Duration::from_secs(5);
    loop {
        let state = rt.lock().unwrap().load(&id).unwrap();
        if state["state"] == "Completed" {
            assert!(state["repair_answer"].is_null());
            assert_eq!(state["messages"].as_array().unwrap().last().unwrap()["content"], "new reply");
            break;
        }
        assert!(std::time::Instant::now()<until, "state={state}");
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(*host.requests.lock().unwrap(), vec![true,false,true]);
}

#[test]
fn minimum_input_fits_first_request_with_runtime_tools() {
    let cfg = json!({"window":4096});
    let required = minimum_input(&cfg, vec![]) as usize;
    assert!((2049..4096).contains(&required));
    let tools = inference_tools(&cfg, vec![]);
    let mut history = vec![json!({"role":"system"}), json!({"role":"user","content":"你好"})];
    skills::inject(&json!({}), &mut history, &tools);
    assert!(context::prepare(&history, required - request_overhead(&tools)).is_ok());
    assert!(minimum_input(&json!({"memory":true}), vec![]) > required as u64);
}

#[test]
fn poll_versions_and_pages_do_not_hide_old_open_sessions() -> Result<()> {
    let rt = Runtime::open(Path::new(":memory:"))?;
    let mut s = fixture();
    s["state"] = json!("WaitingEvent");
    s["title"] = json!("会话\n\"}, 🦀");
    for _ in 0..10_000 { event(&mut s, "status", "进展"); }
    s["events"][17]["text"] = json!("转义\n ]} \" 🦀");
    rt.lock()?.save(&s)?;
    let request = |req: Value| rt.request(&req, Arc::new(Dummy), Value::Null);
    let first = request(json!({"op":"get","session":"a","after":9999}))?;
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    let poll = json!({"op":"get","session":"a","after":10000,"known_version":first["version"]});
    let same = request(poll.clone())?;
    assert_eq!(same["same"], true);
    assert!(same.to_string().len() < 200);
    event(&mut s, "assistant", "更新");
    rt.lock()?.save(&s)?;
    let next = request(poll)?;
    assert_eq!(next["events"][0]["seq"], 10001);
    assert_ne!(next["version"], first["version"]);
    // Exercise the actual long-session write path. A raw reader from an
    // earlier release must still see the original events and absolute IDs.
    {
        let inner = rt.lock()?;
        let mut work = inner.load("a")?;
        assert_eq!(event_count(&work), 10001);
        assert_eq!(work["events"], json!([]));
        inner.save(&work)?;
        let stale = work.clone();
        event(&mut work, "user", "图片");
        assert_eq!(pictures::message(&mut work, "图片", &[json!("inline")])?["upload"], "10002");
        event(&mut work, "tool", "工具记录");
        trace::mark(&mut work, 0, 12, String::new());
        inner.save(&work)?;
        assert!(inner.save(&stale).is_err());
        let old: String = inner.db.query_row("SELECT body FROM sessions WHERE id='a'", [], |r| r.get(0))?;
        let restored: Value = serde_json::from_str(&old)?;
        assert!(restored.get("_event_base").is_none());
        assert_eq!(restored["title"], s["title"]);
        assert_eq!(restored["events"][0], s["events"][0]);
        assert_eq!(restored["events"][17], s["events"][17]);
        assert_eq!(restored["events"][10000], s["events"][10000]);
        assert_eq!(restored["events"][10001]["image_count"], 1);
        assert_eq!(restored["events"][10002]["seq"], 10003);
        assert_eq!(restored["events"][10002]["elapsed_ms"], 12);
        assert_eq!(inner.snapshot("a", true)?.1, restored);
    }
    for i in 0..201 {
        let mut other = fixture();
        other["id"] = json!(format!("done-{i}"));
        other["state"] = json!("Completed");
        rt.lock()?.save(&other)?;
    }
    let page = request(json!({"op":"list"}))?;
    let older = request(json!({"op":"list","before":page["next"]}))?;
    assert_eq!(older["sessions"][1]["id"], "a");
    let waiting = request(json!({"op":"list","open":true,"before":page["next"]}))?;
    assert_eq!(waiting["sessions"][0]["id"], "a");
    request(json!({"op":"stop","session":"a"}))?;
    let stopped = request(json!({"op":"get","session":"a","after":10003}))?;
    assert_eq!(stopped["state"], "Cancelled");
    assert_eq!(stopped["events"][0]["seq"], 10004);
    // On reconnect, an old writer may have reordered the JSON fields.
    rt.lock()?.db.execute("UPDATE session_list SET head_bytes=NULL,event_count=NULL", [])?;
    let full = rt.lock()?.load("a")?;
    assert_eq!(full["events"][10003]["seq"], 10004);
    assert_eq!(full["events"][17]["text"], s["events"][17]["text"]);
    Ok(())
}

#[test]
fn restart_invalidates_cached_running_state_and_lists_repairable_answers() -> Result<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch("CREATE TABLE sessions(id TEXT UNIQUE NOT NULL, body TEXT NOT NULL);")?;
    let mut broken = fixture();
    broken["id"] = json!("broken");
    broken["state"] = json!("Completed");
    broken["closing"] = json!("attempts");
    push(&mut broken, json!({"role":"assistant","content":"<tool_call>"}));
    db.execute_batch("CREATE INDEX waiting_sessions ON sessions(id) WHERE json_extract(body,'$.state')='WaitingEvent';")?;
    let mut waiting = fixture();
    waiting["id"] = json!("pending");
    waiting["state"] = json!("WaitingEvent");
    waiting["wait"] = json!({"ticket":"old","condition":{"kind":"delay","until":42}});
    db.execute("INSERT INTO sessions VALUES('pending',?)", [waiting.to_string()])?;
    db.execute("INSERT INTO sessions VALUES('broken',?)", [broken.to_string()])?;
    db.execute("INSERT INTO sessions VALUES('a',?)", [fixture().to_string()])?;
    let version = db.last_insert_rowid();
    let rt = Runtime::from_connection(db)?;
    assert_eq!(rt.waiting()?, vec![("pending".to_owned(), waiting["wait"].clone())]);
    rt.note_wait_error("pending", &waiting["wait"])?;
    assert_eq!(rt.waiting()?[0].1["notice"], "检查等待条件失败，正在重试");
    let get = rt.request(&json!({"op":"get","session":"a","known_version":version}), Arc::new(Dummy), Value::Null)?;
    assert_eq!(get["state"], "Paused");
    assert_ne!(get["version"], version);
    let open = rt.lock()?.list(&json!({"open":true}))?;
    assert!(open["sessions"].as_array().unwrap().iter().any(|item|
        item["id"] == "broken" && item["state"] == "Paused"));
    assert_eq!(open["sessions"][1]["state"], "Paused");
    Ok(())
}

#[test]
fn appended_requirement_preempts_a_prepared_model_attempt() -> Result<()> {
    let rt = Runtime::open(Path::new(":memory:"))?;
    let prepared = fixture();
    rt.lock()?.save(&prepared)?;
    let version = rt.lock()?.version("a")?;
    let mut current = prepared.clone();
    event(&mut current, "user", "先等等");
    rt.lock()?.save(&current)?;
    let result = rt.infer("a", &json!({}), &[], &[json!({})], &AtomicBool::new(false),
        &Dummy, Some((version, prepared, json!({}))), &mut |_| {})?;
    assert!(result.is_none());
    assert_eq!(rt.lock()?.load("a")?, current);
    Ok(())
}

#[test]
fn rejected_responses_charge_and_pause_in_one_commit() -> Result<()> {
    struct Empty;
    impl Host for Empty {
        fn candidates(&self) -> Vec<String> { vec!["fixture".into()] }
        fn tools(&self) -> Vec<Value> { vec![] }
        fn call(&self, _: &str, _: Value) -> Result<Value> { panic!("unexpected tool") }
        fn environment(&self) -> Value { json!({"device":"local"}) }
        fn remote(&self, _: &str, _: &Inference<'_>, _: &mut dyn FnMut(&str)) -> Result<Value> {
            Ok(json!({"finish_reason":"stop","message":{"role":"assistant","content":""},"usage":{"total_tokens":17}}))
        }
    }
    let rt = Runtime::open(Path::new(":memory:"))?;
    let cfg = json!({"model":"fixture","url":"http://localhost","remote_only":true,"max_tokens":4096});
    let id = rt.request(&json!({"op":"start","text":"你好"}), Arc::new(Empty), cfg)?["id"].clone();
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (version, s) = rt.lock()?.snapshot(text(&id), false)?;
        if s["state"] == "Paused" {
            assert_eq!(s["tokens"], 17);
            assert_eq!(s["error"], "模型返回空内容");
            assert!(s["environment"].is_null());
            assert_eq!(version, 3); // start, dispatch, rejected response
            break;
        }
        ensure!(std::time::Instant::now() < until, "fixture timeout: {s}");
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
