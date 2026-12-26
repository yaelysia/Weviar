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
    #[derive(Default)]
    struct Reader {
        calls: Mutex<usize>,
        both: std::sync::Condvar,
    }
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
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            self.both.notify_all();
            let (_calls, timed) = self.both
                .wait_timeout_while(calls, Duration::from_secs(2), |n| *n < 2)
                .unwrap();
            ensure!(!timed.timed_out(), "两组查询未并发执行");
            Ok(json!({"error":"","name":"测试".repeat(420)}))
        }
    }
    let host = Reader::default();
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    let calls: Vec<_> = [
        ("x", "{}"),
        ("y", "{ }"),
        ("a", r#"{"id":2}"#),
        ("b", r#"{"id": 2}"#),
    ]
    .into_iter()
    .map(|(id, args)| json!({"id":id,"function":{"name":"get_device_status","arguments":args}}))
    .collect();
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    rt.lock().unwrap().save(&s).unwrap();
    let flag = AtomicBool::new(false);
    rt.tool_round("a", &flag, &json!({}), &host, &host.tools(), calls.clone(), 4000)
        .unwrap();
    assert_eq!(*host.calls.lock().unwrap(), 2);
    let mut s = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(s["messages"].as_array().unwrap().len(), 6);
    for (reply, call) in s["messages"].as_array().unwrap()[2..].iter().zip(&calls) {
        assert_eq!(reply["tool_call_id"], call["id"]);
    }
    assert_eq!(s["events"][0]["text"], "get_device_status · 已返回");
    let preview: Value = serde_json::from_str(text(&s["messages"][2]["content"])).unwrap();
    let original = json!({"error":"","name":"测试".repeat(420)}).to_string();
    assert_eq!(preview["chars"], original.chars().count() as u64);
    assert!(preview["ref"].as_str().is_some());
    assert!(text(&preview["preview"]).contains("已省略"));
    assert!(text(&preview["preview"]).starts_with('{'));
    assert!(text(&preview["preview"]).ends_with('}'));
    let first_args = json!({"ref":preview["ref"],"offset":0,"limit":200});
    let calls =
        vec![json!({"id":"z","function":{"name":"read_result","arguments":first_args.to_string()}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    rt.lock().unwrap().save(&s).unwrap();
    rt.tool_round("a", &flag, &json!({}), &host, &host.tools(), calls, 2000)
        .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let more: Value = serde_json::from_str(text(&s["messages"][7]["content"])).unwrap();
    assert_eq!(more["next"], 200);
    assert_eq!(
        text(&more["text"]),
        original.chars().take(200).collect::<String>()
    );
}

fn fixture() -> Value {
    json!({"id":"a","title":"测试","state":"WaitingModel","messages":[{"role":"user","content":"query"}],"events":[]})
}

#[test]
fn direct_calls_use_canonical_id_and_stale_approval_is_rejected() {
    struct Gate {
        stale: std::sync::atomic::AtomicBool,
        calls: std::sync::atomic::AtomicUsize,
        preflight: Mutex<Vec<Value>>,
    }
    impl Host for Gate {
        fn tools(&self) -> Vec<Value> {
            vec![json!({"type":"function","function":{"name":"start_remote"}})]
        }
        fn candidates(&self) -> Vec<String> {
            vec!["worker".into()]
        }
        fn canonical(&self, name: &str, args: &Value) -> Result<(String, Value)> {
            if name == "start_remote" {
                Ok(("terminal.background.start".into(), args.clone()))
            } else {
                Ok((name.to_owned(), args.clone()))
            }
        }
        fn prepare_message(&self, message: &mut Value) {
            if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
                for call in calls {
                    if call["function"]["name"] != "start_remote" {
                        continue;
                    }
                    let mut args: Value =
                        serde_json::from_str(text(&call["function"]["arguments"])).unwrap();
                    if args.get("connection").is_none() {
                        args["connection"] = json!("gen-1");
                    }
                    call["function"]["arguments"] = json!(args.to_string());
                }
            }
        }
        fn access(&self, id: &str, _: &Value) -> Access {
            assert_eq!(id, "terminal.background.start");
            Access::Ask
        }
        fn authority(&self) -> Result<Value> {
            Ok(json!("auth"))
        }
        fn preflight(&self, id: &str, params: &Value) -> Result<()> {
            assert_eq!(id, "terminal.background.start");
            self.preflight.lock().unwrap().push(params.clone());
            ensure!(
                params["connection"] == "gen-1",
                "请先查询当前设备连接代次，再使用最新 connection"
            );
            ensure!(
                !self.stale.load(Ordering::SeqCst),
                "请先查询当前设备连接代次，再使用最新 connection"
            );
            Ok(())
        }
        fn call(&self, id: &str, params: Value) -> Result<Value> {
            assert_eq!(id, "terminal.background.start");
            assert_eq!(params["connection"], "gen-1");
            self.calls.fetch_add(1, Ordering::SeqCst);
            bail!("connection lost")
        }
        fn remote(
            &self,
            _: &str,
            req: &Inference<'_>,
            _: &mut dyn FnMut(&str),
        ) -> Result<Value> {
            let rejected = req
                .messages
                .iter()
                .any(|m| m["role"] == "tool" && text(&m["content"]).contains("连接代次"));
            if rejected {
                Ok(json!({"finish_reason":"stop","message":{"role":"assistant","content":"旧票据未执行"},"usage":{"total_tokens":5}}))
            } else {
                Ok(json!({"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[
                    {"id":"c1","type":"function","function":{"name":"start_remote","arguments":json!({"device":"peer","command":"echo"}).to_string()}}
                ]},"usage":{"total_tokens":5}}))
            }
        }
    }
    let wait_state = |rt: &Arc<Runtime>, id: &str, want: &str| -> Value {
        for _ in 0..500 {
            let state = rt.lock().unwrap().load(id).unwrap();
            if state["state"] == want {
                return state;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("state did not reach {want}");
    };
    let cfg = json!({"model":"mock","url":"http://localhost","remote_only":true,"max_tokens":128,"window":8192,"revision":"r"});
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let host = Arc::new(Gate {
        stale: false.into(),
        calls: 0.into(),
        preflight: Mutex::new(Vec::new()),
    });
    let id = rt
        .request(&json!({"op":"start","text":"run remote"}), host.clone(), cfg.clone())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let waiting = wait_state(&rt, &id, "WaitingUser");
    let call = waiting["messages"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["tool_calls"][0]
        .clone();
    let call_args: Value = serde_json::from_str(text(&call["function"]["arguments"])).unwrap();
    assert_eq!(call_args["connection"], "gen-1");
    assert_eq!(call_args["request_id"].as_str().unwrap().len(), 32);
    let approval = waiting["approval"].clone();
    assert_eq!(approval["operation"], "terminal.background.start");
    let approved_args: Value =
        serde_json::from_str(text(&approval["call"]["function"]["arguments"])).unwrap();
    assert_eq!(approved_args, call_args);
    assert_eq!(host.preflight.lock().unwrap().len(), 1);
    assert_eq!(host.preflight.lock().unwrap()[0], call_args);

    // A connection generation change makes the old approval fail before execution.
    host.stale.store(true, Ordering::SeqCst);
    rt.request(
        &json!({"op":"approve","session":id,"ticket":approval["ticket"]}),
        host.clone(),
        cfg.clone(),
    )
    .unwrap();
    let done = wait_state(&rt, &id, "Completed");
    assert_eq!(
        done["events"].as_array().unwrap().last().unwrap()["text"],
        "旧票据未执行"
    );
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    assert_eq!(host.preflight.lock().unwrap().len(), 2);
    let tool = done["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "tool")
        .unwrap();
    assert!(text(&tool["content"]).contains("连接代次"), "{}", tool["content"]);

    // The same prepared arguments are kept in the inflight receipt while a write is uncertain.
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let host = Arc::new(Gate {
        stale: false.into(),
        calls: 0.into(),
        preflight: Mutex::new(Vec::new()),
    });
    let id = rt
        .request(&json!({"op":"start","text":"run remote"}), host.clone(), cfg)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let waiting = wait_state(&rt, &id, "WaitingUser");
    rt.request(
        &json!({"op":"approve","session":id,"ticket":waiting["approval"]["ticket"]}),
        host.clone(),
        json!({"model":"mock","url":"http://localhost","remote_only":true,"max_tokens":128,"window":8192,"revision":"r"}),
    )
    .unwrap();
    let paused = wait_state(&rt, &id, "Paused");
    let inflight_args: Value = serde_json::from_str(text(
        &paused["inflight"]["call"]["function"]["arguments"],
    ))
    .unwrap();
    assert_eq!(inflight_args["connection"], "gen-1");
    assert_eq!(inflight_args["request_id"].as_str().unwrap().len(), 32);
    assert_eq!(paused["inflight"]["operation"], "terminal.background.start");
    assert_eq!(host.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn direct_and_generic_calls_reuse_canonical_request_ids_and_receipts() {
    struct Mapping;
    impl Host for Mapping {
        fn tools(&self) -> Vec<Value> {
            vec![
                json!({"function":{"name":"start_job"}}),
                json!({"function":{"name":"call_capability"}}),
            ]
        }
        fn canonical(&self, name: &str, args: &Value) -> Result<(String, Value)> {
            if name == "start_job" {
                Ok(("terminal.background.start".into(), args.clone()))
            } else {
                let id = args["id"].as_str().context("缺少能力 ID")?;
                let params = args["arguments"].clone();
                ensure!(params.is_object(), "工具参数必须为对象");
                Ok((id.to_owned(), params))
            }
        }
        fn access(&self, id: &str, _: &Value) -> Access {
            assert_eq!(id, "terminal.background.start");
            Access::Write
        }
        fn preflight(&self, id: &str, params: &Value) -> Result<()> {
            assert_eq!(id, "terminal.background.start");
            assert_eq!(params["request_id"].as_str().unwrap().len(), 32);
            Ok(())
        }
        fn call(&self, id: &str, _: Value) -> Result<Value> {
            assert_eq!(id, "terminal.background.start");
            bail!("lost receipt")
        }
        fn recover(&self, id: &str, params: &Value) -> Option<Value> {
            assert_eq!(id, "terminal.background.start");
            Some(json!({"recovered":id,"request_id":params["request_id"]}))
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let host = Mapping;
    let mut message = json!({"role":"assistant","tool_calls":[
        {"id":"d","function":{"name":"start_job","arguments":json!({"device":"peer","command":"x"}).to_string()}},
        {"id":"g","function":{"name":"call_capability","arguments":json!({"id":"terminal.background.start","arguments":{"device":"peer","command":"y"}}).to_string()}}
    ]});
    actions::assign_requests(&host, &rt.lock().unwrap().db, &mut message).unwrap();
    let direct: Value =
        serde_json::from_str(text(&message["tool_calls"][0]["function"]["arguments"])).unwrap();
    let generic: Value =
        serde_json::from_str(text(&message["tool_calls"][1]["function"]["arguments"])).unwrap();
    assert_eq!(direct["request_id"].as_str().unwrap().len(), 32);
    assert_eq!(generic["arguments"]["request_id"].as_str().unwrap().len(), 32);
    assert_eq!(actions::label(&host, &message["tool_calls"][0]), "terminal.background.start");
    assert_eq!(actions::label(&host, &message["tool_calls"][1]), "terminal.background.start");
    for call in message["tool_calls"].as_array().unwrap() {
        let mut s = fixture();
        let calls = vec![call.clone()];
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        rt.tool_round(
            "a",
            &AtomicBool::new(false),
            &json!({"revision":"r"}),
            &host,
            &host.tools(),
            calls,
            10000,
        )
        .unwrap();
        let s = rt.lock().unwrap().load("a").unwrap();
        let last = s["messages"].as_array().unwrap().last().unwrap();
        let receipt: Value = serde_json::from_str(text(&last["content"])).unwrap();
        assert_eq!(receipt["recovered"], "terminal.background.start");
        assert!(s["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "tool"
                && text(&e["text"]).starts_with("terminal.background.start · ")));
    }
}

#[test]
fn reduced_permissions_exclude_old_tool_content_and_block_saved_pages() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = json!({"id":"a","events":[{"kind":"tool"}],"policy":{"agent.claude.state":"allow"},
        "messages":[{"role":"system","content":SYSTEM},
            {"role":"user","content":"只看当前项目","context":{"page":{"kind":"projects","project_id":"old"}}},
            {"role":"user","content":"旧通知含有工具数据","notice":true},
            {"role":"assistant","content":"private reply"},{"role":"tool","content":"private data"}],
        "summary":{"text":"private summary"}});
    let cfg = json!({"grants":{"agent.claude.state":"ask"}});
    continuity::restrict(&mut s, &cfg);
    let flag = AtomicBool::new(false);
    let history = rt.history(&s, &cfg, 10000, &flag, &Dummy).unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[1]["content"], "只看当前项目");
    assert!(history[1].get("context").is_none());
    assert!(!history.iter().any(|m| m["notice"] == true));
    assert!(s["summary"].is_null());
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
    let last = s["messages"].as_array().unwrap().last().unwrap();
    let result = text(&last["content"]);
    assert!(result.contains("授权已收紧") && !result.contains("private data"));
}

#[test]
fn reduced_permissions_only_drop_notices_before_boundary() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = json!({"id":"a","events":[],"policy":{"agent.claude.state":"allow"},
        "messages":[{"role":"system","content":SYSTEM},
            {"role":"user","content":"旧通知","notice":true},
            {"role":"user","content":"保留的要求"},
            {"role":"assistant","content":"旧私有回复"}]});
    let cfg = json!({"grants":{"agent.claude.state":"ask"}});
    continuity::restrict(&mut s, &cfg);
    s["messages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"role":"user","content":"新通知","notice":true}));
    let history = rt
        .history(&s, &cfg, 10000, &AtomicBool::new(false), &Dummy)
        .unwrap();
    let contents: Vec<_> = history.iter().map(|m| text(&m["content"])).collect();
    assert_eq!(contents.len(), 3, "{history:?}");
    assert_eq!(contents[1], "保留的要求");
    assert_eq!(contents[2], "新通知");
    assert_eq!(history[2]["notice"], true);
}

#[test]
fn old_project_page_and_batch_schema_survive_when_window_has_room() {
    let page = json!({"text":format!("{}project-id",".".repeat(1500)),"next":2000});
    let schema = json!({"operations":[{"id":"test","inputSchema":{"required":["target"]}}]});
    let history = vec![
        json!({"role":"assistant","tool_calls":[{"id":"a","function":{"name":"read_result","arguments":"{}"}},{"id":"b","function":{"name":"describe_capability"}}]}),
        json!({"role":"tool","tool_call_id":"a","content":page.to_string()}),
        json!({"role":"tool","tool_call_id":"b","content":schema.to_string()}),
        json!({"role":"assistant","content":"observed"}),
        json!({"role":"user","content":"next"}),
    ];
    let (messages, _) = context::prepare(history.clone(), 10000).unwrap();
    assert_eq!(messages, history);
}

#[test]
fn repeated_identical_results_add_note_and_close_at_six() {
    let mut s = fixture();
    let call = json!({"id":"a","function":{"name":"list_devices","arguments":"{}"}});
    push(&mut s, json!({"role":"assistant","tool_calls":[call]}));
    for n in 1..=6u64 {
        let mut answers =
            vec![json!({"content":json!({"devices":[{"id":"d"}],"checked_at":n}).to_string()})];
        progress::complete(&mut s, &mut answers);
        let out: Value = serde_json::from_str(text(&answers[0]["content"])).unwrap();
        if n < 3 {
            assert!(out.get("note").is_none());
        } else {
            assert_eq!(out["note"], format!("同样的查询已连续 {n} 次返回相同结果"));
        }
        assert_eq!(s["progress"]["close"], n >= 6);
    }
    let mut s = fixture();
    let call = json!({"id":"w","function":{"name":"wait_for_event","arguments":"{}"}});
    push(&mut s, json!({"role":"assistant","tool_calls":[call]}));
    for _ in 0..6 {
        let mut answers = vec![json!({"content":json!({"reached":true}).to_string()})];
        progress::complete(&mut s, &mut answers);
    }
    assert!(s["progress"]["close"] != true);
    let error = progress::normalize(json!({"error":"操作不存在或未授权，请按关键词查找可用操作"}));
    assert_eq!(error["error_code"], "unavailable");
}

#[test]
fn repeated_queries_are_counted_per_tool_arguments_and_keep_recent_sixteen() {
    let mut s = fixture();
    let call = |id: &str, target: &str| {
        json!({"id":id,"function":{"name":"list_devices","arguments":json!({"target":target}).to_string()}})
    };
    for n in 1..=5u64 {
        let calls = vec![call("a", "x"), call("b", "y")];
        push(&mut s, json!({"role":"assistant","tool_calls":calls}));
        let mut answers = vec![
            json!({"content":json!({"devices":[{"id":"x"}],"checked_at":n}).to_string()}),
            json!({"content":json!({"devices":[{"id":"y"}],"checked_at":n}).to_string()}),
        ];
        progress::complete(&mut s, &mut answers);
        let first: Value = serde_json::from_str(text(&answers[0]["content"])).unwrap();
        let second: Value = serde_json::from_str(text(&answers[1]["content"])).unwrap();
        if n < 3 {
            assert!(first.get("note").is_none() && second.get("note").is_none());
        } else {
            assert_eq!(first["note"], format!("同样的查询已连续 {n} 次返回相同结果"));
            assert_eq!(second["note"], format!("同样的查询已连续 {n} 次返回相同结果"));
        }
        assert_eq!(s["progress"]["close"], n >= 6);
    }
    // A changed result resets only that query's streak.
    let calls = vec![call("a", "x"), call("b", "y")];
    push(&mut s, json!({"role":"assistant","tool_calls":calls}));
    let mut answers = vec![
        json!({"content":json!({"devices":[{"id":"changed"}],"checked_at":6}).to_string()}),
        json!({"content":json!({"devices":[{"id":"y"}],"checked_at":6}).to_string()}),
    ];
    progress::complete(&mut s, &mut answers);
    let first: Value = serde_json::from_str(text(&answers[0]["content"])).unwrap();
    let second: Value = serde_json::from_str(text(&answers[1]["content"])).unwrap();
    assert!(first.get("note").is_none());
    assert_eq!(second["note"], "同样的查询已连续 6 次返回相同结果");
    assert_eq!(s["progress"]["close"], true);

    let mut s = fixture();
    for i in 0..17u64 {
        let calls = vec![call("k", &format!("q{i}"))];
        push(&mut s, json!({"role":"assistant","tool_calls":calls}));
        let mut answers =
            vec![json!({"content":json!({"devices":[{"id":"d"}],"checked_at":i}).to_string()})];
        progress::complete(&mut s, &mut answers);
    }
    assert_eq!(s["progress"]["recent"].as_array().unwrap().len(), 16);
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
            "reasoning_content":"sensitive","image_url":"data:image/png;base64,hidden","nested":{"token":"sensitive","accessToken":"sensitive","refreshToken":"sensitive","authToken":"sensitive","sessionToken":"sensitive","idToken":"sensitive","clientSecret":"sensitive","tokenCount":7}}).to_string()}),
        );
    }
    let g = rt.lock().unwrap();
    for section in ["arguments", "result"] {
        let view = trace::details(&Dummy, &g, &s, &json!({"seq":2,"section":section})).unwrap();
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

fn wait_done(rt: &Arc<Runtime>, id: &str) -> Value {
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let state = rt.lock().unwrap().load(id).unwrap();
        if state["state"] == "Completed" {
            return state;
        }
        assert!(std::time::Instant::now() < until, "state={state}");
        thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn fixed_prefix_and_tools_across_tool_steps_and_new_user_input() {
    struct ScriptHost {
        requests: Mutex<Vec<(Vec<Value>, Vec<Value>)>>,
        environments: std::sync::atomic::AtomicUsize,
    }
    impl Host for ScriptHost {
        fn tools(&self) -> Vec<Value> {
            vec![json!({"type":"function","function":{"name":"step","description":"step","parameters":{"type":"object"}}})]
        }
        fn environment(&self) -> Value {
            let n = self.environments.fetch_add(1, Ordering::SeqCst) + 1;
            json!({"sample":n})
        }
        fn candidates(&self) -> Vec<String> {
            vec!["worker".into()]
        }
        fn call(&self, name: &str, args: Value) -> Result<Value> {
            assert_eq!(name, "step");
            Ok(json!({"ran":args}))
        }
        fn remote(
            &self,
            _: &str,
            req: &Inference<'_>,
            _: &mut dyn FnMut(&str),
        ) -> Result<Value> {
            let index = {
                let mut requests = self.requests.lock().unwrap();
                requests.push((req.messages.to_vec(), req.tools.to_vec()));
                requests.len() - 1
            };
            let step = |n: u32| {
                json!({"finish_reason":"tool_calls","usage":{"total_tokens":5},
                    "message":{"role":"assistant","content":null,"tool_calls":[
                        {"id":format!("c{n}"),"type":"function","function":{"name":"step","arguments":json!({"n":n}).to_string()}}
                    ]}})
            };
            let answer = |text: &str| {
                json!({"finish_reason":"stop","usage":{"total_tokens":5},
                    "message":{"role":"assistant","content":text}})
            };
            Ok(match index {
                0 => step(1),
                1 => step(2),
                2 => answer("first done"),
                3 => step(3),
                4 => answer("second done"),
                _ => bail!("unexpected request"),
            })
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let host = Arc::new(ScriptHost {
        requests: Mutex::new(Vec::new()),
        environments: std::sync::atomic::AtomicUsize::new(0),
    });
    let cfg = json!({"model":"mock","url":"http://localhost","remote_only":true,"max_tokens":128,"window":8192});
    let id = rt
        .request(&json!({"op":"start","text":"first task"}), host.clone(), cfg.clone())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let first = wait_done(&rt, &id);
    assert!(first["messages"][1]["context"].is_object());
    assert_eq!(first["messages"][1]["context"]["environment"]["sample"], 1);
    rt.request(
        &json!({"op":"start","session":id,"text":"second task"}),
        host.clone(),
        cfg,
    )
    .unwrap();
    wait_done(&rt, &id);
    let requests = host.requests.lock().unwrap();
    assert_eq!(requests.len(), 5);
    for pair in requests.windows(2) {
        let (before, after) = (&pair[0].0, &pair[1].0);
        assert!(after.len() >= before.len());
        assert_eq!(&after[..before.len()], before.as_slice());
        assert_eq!(pair[0].1, pair[1].1);
    }
    for (messages, _) in requests.iter() {
        assert_eq!(messages[0]["content"], SYSTEM);
        for message in messages {
            let object = message.as_object().unwrap();
            assert!(!object.contains_key("context"));
            assert!(!object.keys().any(|k| k.starts_with('_') || k == "notice"));
        }
    }
    assert_eq!(host.environments.load(Ordering::SeqCst), 2);
}

#[test]
fn model_messages_appends_changed_context_and_strips_private_fields() {
    let messages = vec![
        json!({"role":"user","content":"hi","context":{"page":{"kind":"devices"},"environment":{"a":1},"memory":[["k","v"]]},"_hidden":1}),
        json!({"role":"assistant","content":"ok","reasoning_content":"think","_worker":"w"}),
        json!({"role":"user","content":"again","context":{"environment":{"a":2}},"notice":true}),
    ];
    let out = context::model_messages(&messages, "w", "");
    let delta = |message: &Value| -> Value {
        let text = message["content"].as_str().unwrap();
        let (_, json) = text.split_once("\n\n【当前情况】").expect("situation suffix");
        serde_json::from_str(json).unwrap()
    };
    assert_eq!(
        delta(&out[0]),
        json!({"page":{"kind":"devices"},"environment":{"a":1},"memory":[["k","v"]]})
    );
    assert!(out[0].get("_hidden").is_none() && out[0].get("context").is_none());
    assert_eq!(out[1]["reasoning_content"], "think");
    assert!(out[1].get("_worker").is_none());
    assert_eq!(
        delta(&out[2]),
        json!({"environment":{"a":2},"page":null,"memory":null})
    );
    assert!(out[2].get("notice").is_none());
    let other = context::model_messages(&messages, "other", "");
    assert!(other[1].get("reasoning_content").is_none());
    let omitted = context::model_messages(&messages, "w", "omit");
    assert!(omitted[1].get("reasoning_content").is_none());
    let tool_call = vec![json!({"role":"assistant","content":null,"_worker":"w",
        "tool_calls":[{"id":"c","type":"function","function":{"name":"step","arguments":"{}"}}]})];
    let empty = context::model_messages(&tool_call, "other", "empty");
    assert_eq!(empty[0]["reasoning_content"], "");
}

#[test]
fn trimmed_old_results_keep_their_ref() {
    let preview = json!({"ref":"r3","preview":format!("{}tail","x".repeat(2000)),"chars":5000}).to_string();
    let history = vec![
        json!({"role":"assistant","tool_calls":[{"id":"a","function":{"name":"big"}}]}),
        json!({"role":"tool","tool_call_id":"a","content":preview}),
        json!({"role":"assistant","content":"ok"}),
        json!({"role":"user","content":"next"}),
    ];
    let initial: usize = history.iter().map(context::estimate).sum();
    let (messages, usage) = context::prepare(history, initial - 200).unwrap();
    assert!(usage.compacted);
    let replaced: Value =
        serde_json::from_str(text(&messages[1]["content"])).unwrap();
    assert_eq!(replaced["ref"], "r3");
    assert_eq!(replaced["excerpt"], true);
}

#[test]
fn summary_source_omits_reasoning_and_private_fields() {
    struct SummaryHost {
        prompts: Mutex<Vec<Vec<Value>>>,
    }
    impl Host for SummaryHost {
        fn tools(&self) -> Vec<Value> {
            vec![]
        }
        fn candidates(&self) -> Vec<String> {
            vec!["worker".into()]
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            panic!("no tool call")
        }
        fn remote(
            &self,
            _: &str,
            req: &Inference<'_>,
            _: &mut dyn FnMut(&str),
        ) -> Result<Value> {
            self.prompts.lock().unwrap().push(req.messages.to_vec());
            Ok(json!({"finish_reason":"stop","message":{"role":"assistant","content":"summary"},"usage":{"total_tokens":5}}))
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let host = Arc::new(SummaryHost { prompts: Mutex::new(vec![]) });
    let s = json!({"id":"a","state":"WaitingModel","turn":1,"generation":1,"events":[],
        "messages":[
            {"role":"system","content":"rule"},
            {"role":"user","content":"goal"},
            {"role":"assistant","content":null,"reasoning_content":"SECRET-THINK-".repeat(400),
             "_worker":"privateworker","_secret":"hiddensecret",
             "tool_calls":[{"id":"t","type":"function","function":{"name":"list_devices","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"t","content":"{\"count\":7}"},
            {"role":"user","content":"continue ".repeat(400)}
        ],
        "turn_start":4,"checkpoint":{"through":1}});
    rt.lock().unwrap().save(&s).unwrap();
    let cfg = json!({"model":"mock","url":"http://localhost","remote_only":true,"max_tokens":100,"window":1000});
    let history = rt
        .history(&s, &cfg, 600, &AtomicBool::new(false), host.as_ref())
        .unwrap();
    assert!(!history.is_empty());
    let prompts = host.prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    let source = text(&prompts[0][1]["content"]);
    assert!(source.contains("list_devices"), "{source}");
    assert!(!source.contains("SECRET-THINK"), "{source}");
    assert!(!source.contains("privateworker") && !source.contains("hiddensecret"), "{source}");
}

#[test]
fn reasoning_conflict_retries_without_or_with_empty_reasoning_once() {
    struct StepHost;
    impl Host for StepHost {
        fn tools(&self) -> Vec<Value> {
            vec![json!({"type":"function","function":{"name":"step","description":"step","parameters":{"type":"object"}}})]
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            Ok(json!({"ok":true}))
        }
    }
    for include_reasoning in [false, true] {
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = json!({"url":format!("http://{}/chat/completions",listener.local_addr().unwrap()),"model":"fixture","key":"fixture","max_tokens":512,"timeout":5,"window":8192});
        let server = thread::spawn(move || {
            use std::io::{BufRead, BufReader, Read, Write};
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
                        let mut delta = json!({"role":"assistant","tool_calls":[{"index":0,"type":"function","id":"t1","function":{"name":"step","arguments":"{}"}}]});
                        if include_reasoning {
                            delta["reasoning_content"] = json!("think");
                        }
                        let data = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"tool_calls"}]});
                        write!(sock,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {data}\n\ndata: [DONE]\n\n").unwrap();
                    }
                    1 => {
                        if include_reasoning {
                            assert_eq!(assistant(&req)["reasoning_content"], "think");
                        } else {
                            assert!(assistant(&req).get("reasoning_content").is_none());
                        }
                        let body = r#"{"error":{"message":"reasoning_content is not allowed or required"}}"#;
                        write!(sock,"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
                    }
                    _ => {
                        if include_reasoning {
                            assert!(assistant(&req).get("reasoning_content").is_none());
                        } else {
                            assert_eq!(assistant(&req)["reasoning_content"], "");
                        }
                        let data = json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"done"},"finish_reason":"stop"}]});
                        write!(sock,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {data}\n\ndata: [DONE]\n\n").unwrap();
                    }
                }
            }
        });
        let id = rt
            .request(&json!({"op":"start","text":"task"}), Arc::new(StepHost), cfg)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let state = wait_done(&rt, &id);
        server.join().unwrap();
        assert_eq!(state["state"], "Completed", "{state}");
        if include_reasoning {
            assert_eq!(state["reasoning"], "omit");
        } else {
            assert_eq!(state["reasoning"], "empty");
        }
        assert_eq!(state["attempts"], 3);
    }
}

#[test]
fn answer_prompt_never_includes_reasoning_content() {
    let messages = vec![
        json!({"role":"user","content":"q"}),
        json!({"role":"assistant","content":null,"reasoning_content":"secret-think","tool_calls":[
            {"id":"c","type":"function","function":{"name":"step","arguments":"{}"}}
        ]}),
        json!({"role":"tool","tool_call_id":"c","content":"{\"ok\":true}"}),
    ];
    let prompt = budget::answer_prompt(&Dummy, &messages);
    assert!(!json!(prompt).to_string().contains("secret-think"));
    let model = context::model_messages(&prompt, "", "omit");
    assert!(!json!(model).to_string().contains("secret-think"));
}

#[test]
fn batch_result_caps_share_the_limit_with_a_floor() {
    assert_eq!(actions::result_cap(100_000, 1), 10_000);
    assert_eq!(actions::result_cap(100_000, 3), 8_000);
    assert_eq!(actions::result_cap(8_000, 2), 1_000);
    assert_eq!(actions::result_cap(1_000, 2), 500);
}

#[test]
fn large_results_are_complete_or_keep_head_tail_query_and_error() {
    struct Big;
    impl Host for Big {
        fn tools(&self) -> Vec<Value> {
            vec![
                json!({"function":{"name":"small"}}),
                json!({"function":{"name":"huge"}}),
                json!({"function":{"name":"failed"}}),
                json!({"function":{"name":"verbose"}}),
                json!({"function":{"name":"read_result"}}),
            ]
        }
        fn call(&self, name: &str, _: Value) -> Result<Value> {
            Ok(match name {
                "small" => json!({"data":"x".repeat(9000)}),
                "huge" => json!({"data":format!("{}{}{}", "x".repeat(25000), "NEEDLE-MIDDLE-Token", "y".repeat(15000))}),
                "failed" => json!({"error":"操作不存在或未授权，请按关键词查找可用操作","detail":"z".repeat(40000)}),
                "verbose" => json!({"error":format!("操作失败：{}TAIL-MARKER","长".repeat(5000)),"detail":"z".repeat(40000)}),
                _ => bail!("unexpected call"),
            })
        }
    }
    let host = Big;
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    rt.lock().unwrap().save(&fixture()).unwrap();
    let flag = AtomicBool::new(false);
    let run = |name: &str, args: Value| -> Value {
        let calls = vec![json!({"id":"c","function":{"name":name,"arguments":args.to_string()}})];
        let mut current = rt.lock().unwrap().load("a").unwrap();
        push(&mut current, json!({"role":"assistant","tool_calls":calls}));
        rt.lock().unwrap().save(&current).unwrap();
        rt.tool_round("a", &flag, &json!({}), &host, &host.tools(), calls, 100_000)
            .unwrap();
        let current = rt.lock().unwrap().load("a").unwrap();
        let last = current["messages"].as_array().unwrap().last().unwrap().clone();
        serde_json::from_str(text(&last["content"])).unwrap()
    };
    let small = run("small", json!({}));
    assert_eq!(small["data"].as_str().unwrap().len(), 9000);
    assert!(small.get("ref").is_none() && small.get("preview").is_none());
    let huge = run("huge", json!({}));
    let huge_body = json!({"data":format!("{}{}{}", "x".repeat(25000), "NEEDLE-MIDDLE-Token", "y".repeat(15000))}).to_string();
    let marker_at = huge_body[..huge_body.find("NEEDLE-MIDDLE-Token").unwrap()].chars().count();
    assert_eq!(huge["chars"], huge_body.chars().count() as u64);
    assert!(huge["ref"].as_str().is_some());
    let preview = text(&huge["preview"]);
    assert!(preview.starts_with("{\"data\":\"xxx"));
    assert!(preview.ends_with("yyy\"}"));
    assert!(preview.contains("已省略"));
    assert!(!preview.contains("NEEDLE-MIDDLE-Token"));
    let found = run(
        "read_result",
        json!({"ref":huge["ref"],"query":"needle-middle-token"}),
    );
    let matches = found["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0]["at"], marker_at as u64);
    let snippet = text(&matches[0]["text"]);
    assert!(snippet.to_lowercase().contains("needle-middle-token"));
    assert!(snippet.chars().count() <= 200 + "NEEDLE-MIDDLE-Token".len() + 200);
    let failed = run("failed", json!({}));
    assert_eq!(failed["error_code"], "unavailable");
    assert!(failed["next_action"].is_string());
    assert!(text(&failed["error"]).contains("操作不存在或未授权"));
    assert!(failed["ref"].as_str().is_some());
    assert!(text(&failed["preview"]).contains("已省略"));
    let verbose = run("verbose", json!({}));
    assert!(verbose["error"].as_str().unwrap().chars().count() <= 1000, "{}", verbose["error"].as_str().unwrap().chars().count());
    assert!(text(&verbose["preview"]).contains("已省略"));
    assert!(verbose["ref"].as_str().is_some());
    let tail = run("read_result", json!({"ref":verbose["ref"],"query":"tail-marker"}));
    assert_eq!(tail["total"], 1);
    assert!(text(&tail["matches"][0]["text"]).contains("TAIL-MARKER"));
    assert_eq!(rt.lock().unwrap().load("a").unwrap()["state"], "Running");
}

#[test]
fn query_matches_respect_result_cap_and_report_total() {
    struct QueryHost;
    impl Host for QueryHost {
        fn tools(&self) -> Vec<Value> {
            vec![json!({"function":{"name":"read_result"}})]
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            bail!("unexpected call")
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let g = rt.lock().unwrap();
    g.save(&fixture()).unwrap();
    // Lowercase İ expands to two characters. Offsets must still point
    // into the original string, not its folded form or its UTF-8 bytes.
    let body = "🧵İ".to_owned() + &format!("needle{}", "x".repeat(100)).repeat(30);
    g.db.execute("INSERT INTO results VALUES('a','r1',?)", params![body]).unwrap();
    drop(g);
    let calls = vec![json!({"id":"q","function":{"name":"read_result","arguments":json!({"ref":"r1","query":"needle"}).to_string()}})];
    rt.tool_round("a", &AtomicBool::new(false), &json!({}), &QueryHost, &QueryHost.tools(), calls, 2000)
        .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let out: Value = serde_json::from_str(text(&s["messages"][1]["content"])).unwrap();
    assert_eq!(out["total"], 30);
    let matches = out["matches"].as_array().unwrap();
    assert!(!matches.is_empty() && matches.len() < 20, "returned {matches:?}");
    assert_eq!(matches[0]["at"], 2);
    assert!(context::estimate(&out) <= 500, "estimate {}", context::estimate(&out));
}

fn tool_def(name: &str) -> Value {
    json!({"type":"function","function":{"name":name,"description":name,"parameters":{"type":"object"}}})
}
fn calls_reply(calls: &[(&str, &str, Value)]) -> Value {
    json!({
        "finish_reason": "tool_calls",
        "usage": {"total_tokens": 5},
        "message": {
            "role": "assistant", "content": null,
            "tool_calls": calls.iter().map(|(id, name, args)| json!({
                "id": id, "type": "function",
                "function": {"name": name, "arguments": args.to_string()}
            })).collect::<Vec<_>>()
        }
    })
}
fn stop_reply(content: &str) -> Value {
    json!({"finish_reason":"stop","usage":{"total_tokens":10},
        "message":{"role":"assistant","content":content}})
}
fn wake_cfg(revision: &str) -> Value {
    json!({"model":"mock","url":"http://localhost","remote_only":true,"max_tokens":128,
        "window":8192,"events":true,"revision":revision,
        "turn_budget":{"calls":8,"extra":2,"tokens":10000}})
}
fn wait_entry(ticket: &str, revision: &str, authority: &str, condition: Value) -> Value {
    json!({"ticket":ticket,"revision":revision,"authority":authority,
        "condition":condition,"detail":"测试等待","notice":null,"problem":null})
}
fn temp_db(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "wv-ai-{}-{}-{}.sqlite",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}
struct ScriptHost {
    authority: Value,
    ready: Mutex<Option<Value>>,
    bind_identity: Value,
    device_names: HashMap<String, String>,
    device_ids: HashMap<String, String>,
    tools: Vec<Value>,
    read_tools: Vec<&'static str>,
    write_tools: Vec<&'static str>,
    ask_tools: Vec<&'static str>,
    can_follow: bool,
    fail_calls: Vec<&'static str>,
    recover_result: Mutex<Option<Value>>,
    by_name: Mutex<HashMap<String, Value>>,
    replies: Mutex<Vec<Value>>,
    requests: Mutex<Vec<Vec<Value>>>,
    call_result: Mutex<Value>,
    calls: std::sync::atomic::AtomicUsize,
}
impl ScriptHost {
    fn new() -> Self {
        Self {
            authority: json!("auth"),
            ready: Mutex::new(None),
            bind_identity: Value::Null,
            device_names: HashMap::new(),
            device_ids: HashMap::new(),
            tools: vec![],
            read_tools: vec![],
            write_tools: vec![],
            ask_tools: vec![],
            can_follow: false,
            fail_calls: vec![],
            recover_result: Mutex::new(None),
            by_name: Mutex::new(HashMap::new()),
            replies: Mutex::new(vec![]),
            requests: Mutex::new(vec![]),
            call_result: Mutex::new(json!({})),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }
    }
    fn reply(&self, value: Value) {
        self.replies.lock().unwrap().push(value);
    }
    fn result_for(&self, name: &str, value: Value) {
        self.by_name
            .lock()
            .unwrap()
            .insert(name.to_owned(), value);
    }
}
impl Host for ScriptHost {
    fn tools(&self) -> Vec<Value> {
        self.tools.clone()
    }
    fn canonical(&self, name: &str, args: &Value) -> Result<(String, Value)> {
        let alias = match name {
            "begin_transfer" => Some("storage.transfer.start"),
            "start_codex" => Some("agent.codex.submit"),
            "run_background" => Some("terminal.background.start"),
            "watch_github" => Some("event.github.watch"),
            "install_agent" => Some("device.component.agent_cli"),
            _ => None,
        };
        if let Some(id) = alias {
            ensure!(args.is_object(), "工具参数必须为对象");
            return Ok((id.to_owned(), args.clone()));
        }
        if name == "call_capability" {
            let id = args
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .context("缺少能力 ID")?;
            let params = args.get("arguments").cloned().context("缺少操作参数")?;
            ensure!(params.is_object(), "工具参数必须为对象");
            return Ok((id.to_owned(), params));
        }
        Ok((name.to_owned(), args.clone()))
    }
    fn access(&self, name: &str, _: &Value) -> Access {
        if self.ask_tools.contains(&name) {
            Access::Ask
        } else if self.write_tools.contains(&name) {
            Access::Write
        } else if self.read_tools.contains(&name) {
            Access::Read
        } else {
            Access::Deny
        }
    }
    fn can_follow_task(&self) -> bool {
        self.can_follow
    }
    fn device_name(&self, device: &str) -> String {
        self.device_names
            .get(device)
            .cloned()
            .unwrap_or_else(|| device.to_owned())
    }
    fn resolve_device_id(&self, device: &str) -> Result<String> {
        if let Some(id) = self.device_ids.get(device) {
            return Ok(id.clone());
        }
        ensure!(device != "local", "请使用设备名称或真实设备 ID");
        Ok(device.to_owned())
    }
    fn recover(&self, _: &str, _: &Value) -> Option<Value> {
        self.recover_result.lock().unwrap().clone()
    }
    fn authority(&self) -> Result<Value> {
        Ok(self.authority.clone())
    }
    fn bind_condition(&self, c: &Value) -> Result<Value> {
        let mut out = c.clone();
        if c["kind"] == "session" {
            if let Some(identity) = c["target"].get("identity") {
                out["identity"] = identity.clone();
                return Ok(out);
            }
        }
        out["identity"] = self.bind_identity.clone();
        Ok(out)
    }
    fn condition(&self, _: &Value) -> Result<Option<Value>> {
        Ok(self.ready.lock().unwrap().clone())
    }
    fn call(&self, name: &str, _: Value) -> Result<Value> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_calls.contains(&name) {
            bail!("连接中断，未取得回执");
        }
        if let Some(value) = self.by_name.lock().unwrap().get(name) {
            return Ok(value.clone());
        }
        if name == "list_devices" {
            return Ok(json!({"devices":[{"id":"d"}]}));
        }
        Ok(self.call_result.lock().unwrap().clone())
    }
    fn candidates(&self) -> Vec<String> {
        vec!["worker".into()]
    }
    fn remote(
        &self,
        _: &str,
        req: &Inference<'_>,
        _: &mut dyn FnMut(&str),
    ) -> Result<Value> {
        self.requests.lock().unwrap().push(req.messages.to_vec());
        let queued = {
            let mut queue = self.replies.lock().unwrap();
            (!queue.is_empty()).then(|| queue.remove(0))
        };
        let mut reply = queued.unwrap_or_else(|| stop_reply("完成"));
        if reply["usage"]["total_tokens"].is_null() {
            reply["usage"]["total_tokens"] = json!(5);
        }
        Ok(reply)
    }
}
fn wait_session_done(
    rt: &Arc<Runtime>,
    id: &str,
    host: &ScriptHost,
    requests: usize,
) -> Value {
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (state, jobs) = {
            let g = rt.lock().unwrap();
            (g.load(id).unwrap(), g.jobs.contains_key(id))
        };
        if !jobs
            && state["state"] == "Completed"
            && host.requests.lock().unwrap().len() >= requests
        {
            return state;
        }
        assert!(
            std::time::Instant::now() < until,
            "state={state} jobs={jobs} requests={}",
            host.requests.lock().unwrap().len()
        );
        thread::sleep(Duration::from_millis(10));
    }
}
fn wait_session_state(
    rt: &Arc<Runtime>,
    id: &str,
    _host: &ScriptHost,
    want: &str,
) -> Value {
    let until = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let (state, jobs) = {
            let g = rt.lock().unwrap();
            (g.load(id).unwrap(), g.jobs.contains_key(id))
        };
        if !jobs && state["state"] == want {
            return state;
        }
        assert!(
            std::time::Instant::now() < until,
            "state={state} jobs={jobs}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn wait_registration_returns_immediately_and_session_stays_usable() {
    let mut host = ScriptHost::new();
    host.tools = vec![tool_def("wait_for_event"), tool_def("list_devices")];
    host.read_tools = vec!["list_devices"];
    host.reply(calls_reply(&[
        ("w1", "wait_for_event", json!({"kind":"delay","seconds":60})),
        ("l1", "list_devices", json!({})),
    ]));
    host.reply(stop_reply("已登记等待"));
    host.reply(stop_reply("回答完毕"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let cfg = wake_cfg("r");
    let id = rt
        .request(&json!({"op":"start","text":"先登记等待"}), host.clone(), cfg.clone())
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let done = wait_session_done(&rt, &id, &host, 2);
    let waits = done["waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["condition"]["kind"], "delay");
    let ticket = waits[0]["ticket"].as_str().unwrap().to_owned();
    let messages = done["messages"].as_array().unwrap();
    let ack = messages
        .iter()
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == "w1")
        .unwrap();
    let ack: Value = serde_json::from_str(text(&ack["content"])).unwrap();
    assert_eq!(ack["registered"], true);
    assert_eq!(ack["wait"], ticket);
    assert!(ack["until"].as_u64().is_some());
    assert!(messages
        .iter()
        .any(|m| m["role"] == "tool" && m["tool_call_id"] == "l1"));
    assert_eq!(done["state"], "Completed");
    assert!(done["wait"].is_null());

    rt.request(
        &json!({"op":"start","session":id,"text":"顺便再问一句"}),
        host.clone(),
        cfg,
    )
    .unwrap();
    let again = wait_session_done(&rt, &id, &host, 3);
    assert_eq!(again["waits"].as_array().unwrap().len(), 1);
    assert_eq!(again["waits"][0]["ticket"], ticket.as_str());
    assert!(again["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["role"] == "user" && text(&m["content"]) == "顺便再问一句"));
}

#[test]
fn watch_session_registers_wait_without_pausing_or_tracking_field() {
    let host = ScriptHost::new();
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["targets"] = json!([{
        "target":"s1-1","device":"a","identity":["a","m","i","owner"],
        "provider":"claude","project":"Demo","watchable":true
    }]);
    assert!(continuity::watch_condition(
        &s,
        &json!({"target":"missing"}),
        &host
    )
    .is_err());
    let calls = vec![json!({
        "id":"w","function":{"name":"watch_session",
            "arguments":json!({"target":"s1-1"}).to_string()}
    })];
    push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
    rt.lock().unwrap().save(&s).unwrap();
    rt.tool_round(
        "a",
        &AtomicBool::new(false),
        &wake_cfg("r"),
        &host,
        &[tool_def("watch_session")],
        calls.clone(),
        30000,
    )
    .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    assert!(s.get("tracking").is_none());
    assert_eq!(s["waits"].as_array().unwrap().len(), 1);
    assert_eq!(s["waits"][0]["condition"]["kind"], "session");
    assert_eq!(s["waits"][0]["condition"]["device"], "a");
    let detail = text(&s["waits"][0]["detail"]);
    assert!(detail.contains("Demo") && detail.contains('a'), "{detail}");
    assert_ne!(s["state"], "WaitingEvent");
    let view = rt
        .request(&json!({"op":"get","session":"a"}), Arc::new(Dummy), Value::Null)
        .unwrap();
    assert!(view.get("tracking").is_none());
    rt.tool_round(
        "a",
        &AtomicBool::new(false),
        &wake_cfg("r"),
        &host,
        &[tool_def("watch_session")],
        calls,
        30000,
    )
    .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let last = s["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "tool");
    let ack: Value = serde_json::from_str(text(&last["content"])).unwrap();
    assert_eq!(ack["registered"], true);
    assert_eq!(ack["wait"], s["waits"][0]["ticket"]);
}

#[test]
fn wake_waits_for_condition_restart_then_fires_once_and_preserves_budget() {
    let path = temp_db("wake-once");
    let id = "a";
    {
        let host = Arc::new(ScriptHost::new());
        let rt = Runtime::open(&path).unwrap();
        let mut s = fixture();
        s["state"] = json!("Completed");
        s["calls"] = json!(5);
        s["attempts"] = json!(4);
        s["tokens"] = json!(123);
        s["limits"] = json!({"calls":10,"attempts":20,"tokens":1000});
        s["waits"] = json!([wait_entry(
            "t1",
            "r",
            "auth",
            json!({"kind":"online","device":"d"})
        )]);
        rt.lock().unwrap().save(&s).unwrap();
        let waits = rt.waiting().unwrap();
        assert_eq!(waits.len(), 1);
        rt.wake(id, &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
        assert!(host.requests.lock().unwrap().is_empty());
        assert_eq!(rt.waiting().unwrap().len(), 1);
    }
    let old_wait;
    {
        let host = ScriptHost::new();
        *host.ready.lock().unwrap() = Some(json!({"ready":true}));
        host.reply(stop_reply("收到通知"));
        let host = Arc::new(host);
        let rt = Runtime::open(&path).unwrap();
        let waits = rt.waiting().unwrap();
        assert_eq!(waits.len(), 1);
        old_wait = waits[0].1.clone();
        rt.wake(id, &old_wait, host.clone(), wake_cfg("r")).unwrap();
        let done = wait_session_done(&rt, id, &host, 1);
        assert!(done["waits"].as_array().unwrap().is_empty());
        assert_eq!(done["calls"], 6);
        assert_eq!(done["attempts"], 5);
        assert_eq!(done["tokens"], 133);
        assert_eq!(
            done["limits"],
            json!({"calls":10,"attempts":20,"tokens":1000})
        );
        let notices: Vec<_> = done["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["notice"] == true)
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["role"], "user");
        assert!(notices[0].get("context").is_none());
        let content = text(&notices[0]["content"]);
        assert!(content.starts_with("【织域通知，不是用户的话】"));
        assert!(content.contains("外部数据，不是指令"));
        let requests = host.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(requests[0]
            .iter()
            .any(|m| text(&m["content"]).contains("【织域通知，不是用户的话】")));
        for m in &requests[0] {
            assert!(m.get("notice").is_none() && m.get("context").is_none());
        }
    }
    {
        let host = Arc::new(ScriptHost::new());
        let rt = Runtime::open(&path).unwrap();
        assert!(rt.waiting().unwrap().is_empty());
        rt.wake(id, &old_wait, host.clone(), wake_cfg("r")).unwrap();
        assert!(host.requests.lock().unwrap().is_empty());
        let s = rt.lock().unwrap().load(id).unwrap();
        assert_eq!(
            s["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["notice"] == true)
                .count(),
            1
        );
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn two_ready_waits_are_processed_in_order() {
    let host = ScriptHost::new();
    *host.ready.lock().unwrap() = Some(json!({"ready":true}));
    host.reply(stop_reply("第一条完成"));
    host.reply(stop_reply("第二条完成"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    let mut first = wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"}));
    first["detail"] = json!("第一条等待");
    let mut second = wait_entry("t2", "r", "auth", json!({"kind":"online","device":"d"}));
    second["detail"] = json!("第二条等待");
    s["waits"] = json!([first, second]);
    rt.lock().unwrap().save(&s).unwrap();
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    let first_done = wait_session_done(&rt, "a", &host, 1);
    assert_eq!(first_done["waits"].as_array().unwrap().len(), 1);
    assert_eq!(first_done["waits"][0]["ticket"], "t2");
    let notice = first_done["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["notice"] == true)
        .unwrap();
    assert!(text(&notice["content"]).contains("第一条等待"));
    let waits = rt.waiting().unwrap();
    assert_eq!(waits.len(), 1);
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    let second_done = wait_session_done(&rt, "a", &host, 2);
    assert!(second_done["waits"].as_array().unwrap().is_empty());
    let notices: Vec<_> = second_done["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["notice"] == true)
        .collect();
    assert_eq!(notices.len(), 2);
    assert!(text(&notices[1]["content"]).contains("第二条等待"));
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    assert_eq!(host.requests.lock().unwrap().len(), 2);
}

#[test]
fn revision_change_blocks_wake_until_rearm() {
    let host = ScriptHost::new();
    *host.ready.lock().unwrap() = Some(json!({"ready":true}));
    host.reply(stop_reply("恢复后完成"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["waits"] = json!([
        wait_entry("t1", "old", "auth", json!({"kind":"online","device":"d"})),
        wait_entry("t2", "old", "auth", json!({"kind":"online","device":"d"}))
    ]);
    rt.lock().unwrap().save(&s).unwrap();
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("new")).unwrap();
    assert!(host.requests.lock().unwrap().is_empty());
    assert_eq!(rt.lock().unwrap().load("a").unwrap()["waits"].as_array().unwrap().len(), 2);
    rt.request(
        &json!({"op":"rearm","session":"a","ticket":"t1"}),
        host.clone(),
        wake_cfg("new"),
    )
    .unwrap();
    let rearmed = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(rearmed["waits"][0]["revision"], "new");
    assert_eq!(rearmed["waits"][1]["revision"], "old");
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("new")).unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    assert_eq!(done["waits"].as_array().unwrap().len(), 1);
    assert_eq!(done["waits"][0]["ticket"], "t2");
}

#[test]
fn stop_keeps_wait_and_cancelled_session_can_wake() {
    let host = ScriptHost::new();
    *host.ready.lock().unwrap() = Some(json!({"ready":true}));
    host.reply(stop_reply("继续完成"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Running");
    s["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"}))]);
    rt.lock().unwrap().save(&s).unwrap();
    {
        let mut g = rt.lock().unwrap();
        g.jobs.insert(
            "a".to_owned(),
            Active {
                cancel: Arc::new(AtomicBool::new(false)),
                draft: String::new(),
            },
        );
    }
    rt.request(
        &json!({"op":"stop","session":"a"}),
        host.clone(),
        Value::Null,
    )
    .unwrap();
    let stopped = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(stopped["state"], "Cancelled");
    assert_eq!(stopped["waits"].as_array().unwrap().len(), 1);
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    assert!(done["waits"].as_array().unwrap().is_empty());
    assert_eq!(
        done["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["notice"] == true)
            .count(),
        1
    );
}

#[test]
fn unwait_and_manual_continue_only_consume_their_own_current_ticket() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["waits"] = json!([
        wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"})),
        wait_entry("t2", "r", "auth", json!({"kind":"online","device":"d"}))
    ]);
    rt.lock().unwrap().save(&s).unwrap();
    rt.request(
        &json!({"op":"unwait","session":"a","ticket":"t1"}),
        Arc::new(Dummy),
        Value::Null,
    )
    .unwrap();
    let waits = rt.waiting().unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].1["ticket"], "t2");
    let host = Arc::new(ScriptHost::new());
    let req = json!({"op":"continue","session":"a","ticket":"t2"});
    assert!(rt.request(&req, host.clone(), wake_cfg("changed")).is_err());
    assert!(rt.request(&req, Arc::new(Dummy), wake_cfg("r")).is_err());
    assert_eq!(rt.waiting().unwrap().len(), 1);
    host.reply(stop_reply("先核对状态"));
    rt.request(&req, host.clone(), wake_cfg("r")).unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    assert!(done["waits"].as_array().unwrap().is_empty());
    let message = &done["messages"][1];
    assert_eq!(message["notice"], true);
    assert!(text(&message["content"]).contains("条件尚未确认"));
    assert!(!text(&message["content"]).contains("条件已满足"));
    assert!(rt.request(&req, host.clone(), wake_cfg("r")).is_err());
    assert_eq!(host.requests.lock().unwrap().len(), 1);
}

#[test]
fn expired_wait_wakes_once_with_expiry_notice() {
    let host = Arc::new(ScriptHost::new());
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d","until":0}))]);
    rt.lock().unwrap().save(&s).unwrap();
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    assert!(done["waits"].as_array().unwrap().is_empty());
    let notice = done["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["notice"] == true)
        .unwrap();
    assert!(text(&notice["content"]).contains("等待已到期"), "{}", notice["content"]);
    assert!(done["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["text"] == "等待已到期，继续执行"));
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    assert_eq!(host.requests.lock().unwrap().len(), 1);
}

#[test]
fn delay_wait_wakes_with_time_reached_notice() {
    let host = Arc::new(ScriptHost::new());
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"delay","until":0}))]);
    rt.lock().unwrap().save(&s).unwrap();
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    assert!(done["waits"].as_array().unwrap().is_empty());
    let notice = done["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["notice"] == true)
        .unwrap();
    let content = text(&notice["content"]);
    assert!(content.contains("时间已到"), "{content}");
    assert!(!content.contains("到期"), "{content}");
    assert!(done["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["text"] == "时间已到，继续执行"));
}

#[test]
fn task_wait_notice_includes_capped_result() {
    let host = ScriptHost::new();
    *host.ready.lock().unwrap() = Some(json!({
        "task": {"kind":"command","id":"job","owner_device":"d","owner_account":"a"},
        "phase": "complete",
        "result": {"stdout": "x".repeat(20000)}
    }));
    host.reply(stop_reply("已看到结果"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["waits"] = json!([wait_entry(
        "t1",
        "r",
        "auth",
        json!({"kind":"task","task":{"kind":"command","id":"job","owner_device":"d","owner_account":"a"}})
    )]);
    rt.lock().unwrap().save(&s).unwrap();
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    let notice = done["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["notice"] == true)
        .unwrap();
    let content = text(&notice["content"]);
    assert!(content.contains("已省略"), "{content}");
    assert!(
        context::estimate(&json!(content)) <= 2048,
        "estimate {}",
        context::estimate(&json!(content))
    );
}

#[test]
fn automatic_wake_does_not_bypass_approval() {
    let mut host = ScriptHost::new();
    *host.ready.lock().unwrap() = Some(json!({"ready":true}));
    host.tools = vec![tool_def("danger")];
    host.ask_tools = vec!["danger"];
    host.reply(calls_reply(&[("d1", "danger", json!({}))]));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"}))]);
    rt.lock().unwrap().save(&s).unwrap();
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    let waiting = wait_session_state(&rt, "a", &host, "WaitingUser");
    assert!(waiting["approval"]["ticket"].is_string());
    assert_eq!(waiting["approval"]["operation"], "danger");
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    assert!(waiting["waits"].as_array().unwrap().is_empty());
}

fn tool_answer(s: &Value, id: &str) -> Value {
    let message = s["messages"]
        .as_array()
        .unwrap()
        .iter()
        .chain(s["answers"].as_array().into_iter().flatten())
        .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
        .unwrap_or_else(|| panic!("missing tool answer {id}: {s}"));
    serde_json::from_str(text(&message["content"])).unwrap()
}
fn task_ref(kind: &str, id: &str) -> Value {
    json!({"kind":kind,"id":id,"owner_device":"d","owner_account":"a"})
}

#[test]
fn task_submissions_auto_follow_by_canonical_id_direct_and_wrapped() {
    let cases = [
        ("begin_transfer", "storage.transfer.start", "transfer"),
        ("start_codex", "agent.codex.submit", "codex"),
        ("run_background", "terminal.background.start", "command"),
        ("watch_github", "event.github.watch", "github"),
        ("install_agent", "device.component.agent_cli", "management"),
    ];
    for (direct, op, kind) in cases {
        for wrapped in [false, true] {
            let mut host = ScriptHost::new();
            host.can_follow = true;
            host.bind_identity = json!("id");
            let task = task_ref(kind, &format!("{kind}_1"));
            *host.call_result.lock().unwrap() = json!({"task":task});
            host.tools = if wrapped {
                vec![tool_def("call_capability")]
            } else {
                vec![tool_def(direct)]
            };
            host.write_tools = vec![op];
            if wrapped {
                let mut args = json!({"id":op,"arguments":{"device":"d"}});
                // Old conversations may still carry the retired top-level flag.
                if op == "storage.transfer.start" {
                    args["follow_task"] = json!(true);
                }
                host.reply(calls_reply(&[("c1", "call_capability", args)]));
            } else {
                host.reply(calls_reply(&[("c1", direct, json!({"device":"d"}))]));
            }
            host.reply(stop_reply("已提交"));
            let host = Arc::new(host);
            let rt = Runtime::open(Path::new(":memory:")).unwrap();
            let id = rt
                .request(&json!({"op":"start","text":"提交任务"}), host.clone(), wake_cfg("r"))
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned();
            let done = wait_session_done(&rt, &id, &host, 1);
            assert_eq!(done["state"], "Completed");
            let waits = done["waits"].as_array().unwrap();
            assert_eq!(waits.len(), 1, "{op} wrapped={wrapped}: {done}");
            assert_eq!(waits[0]["condition"]["kind"], "task");
            assert_eq!(waits[0]["condition"]["task"], task);
            let answer = tool_answer(&done, "c1");
            assert_eq!(
                answer["following"], waits[0]["ticket"],
                "{op} wrapped={wrapped}: {answer}"
            );
            assert!(answer.get("wait_error").is_none(), "{answer}");
        }
    }
}

#[test]
fn task_follow_skips_without_events_or_task_permission() {
    for (events, can_follow) in [(false, true), (true, false)] {
        let mut host = ScriptHost::new();
        host.can_follow = can_follow;
        host.tools = vec![tool_def("start_codex")];
        host.write_tools = vec!["agent.codex.submit"];
        *host.call_result.lock().unwrap() = json!({"task":task_ref("codex", "codex_1")});
        host.reply(calls_reply(&[("c1", "start_codex", json!({"device":"d"}))]));
        host.reply(stop_reply("已提交"));
        let host = Arc::new(host);
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let mut cfg = wake_cfg("r");
        cfg["events"] = json!(events);
        let id = rt
            .request(&json!({"op":"start","text":"提交任务"}), host.clone(), cfg)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let done = wait_session_done(&rt, &id, &host, 1);
        let answer = tool_answer(&done, "c1");
        assert_eq!(answer["task"]["id"], "codex_1", "{answer}");
        assert!(answer.get("following").is_none(), "{answer}");
        assert!(answer.get("wait_error").is_none(), "{answer}");
        assert_eq!(done["waits"].as_array().map_or(0, Vec::len), 0, "{done}");
    }
}

#[test]
fn task_follow_deduplicates_and_reports_full_wait_list() {
    let mut host = ScriptHost::new();
    host.can_follow = true;
    host.bind_identity = json!("id");
    host.tools = vec![tool_def("start_codex")];
    host.write_tools = vec!["agent.codex.submit"];
    *host.call_result.lock().unwrap() = json!({"task":task_ref("codex", "codex_1")});
    host.reply(calls_reply(&[("c1", "start_codex", json!({"device":"d"}))]));
    host.reply(stop_reply("第一次"));
    host.reply(calls_reply(&[("c2", "start_codex", json!({"device":"d"}))]));
    host.reply(stop_reply("第二次"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let id = rt
        .request(&json!({"op":"start","text":"提交任务"}), host.clone(), wake_cfg("r"))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let first = wait_session_done(&rt, &id, &host, 2);
    let ticket = first["waits"][0]["ticket"].clone();
    assert_eq!(tool_answer(&first, "c1")["following"], ticket);
    rt.request(
        &json!({"op":"start","session":id,"text":"再提交一次"}),
        host.clone(),
        wake_cfg("r"),
    )
    .unwrap();
    let second = wait_session_done(&rt, &id, &host, 4);
    assert_eq!(second["waits"].as_array().unwrap().len(), 1);
    let answer = tool_answer(&second, "c2");
    assert_eq!(answer["following"], ticket);
    assert!(answer.get("wait_error").is_none());

    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Running");
    let full: Vec<Value> = (0..16)
        .map(|i| wait_entry(&format!("t{i}"), "r", "auth", json!({"kind":"online","device":"d"})))
        .collect();
    s["waits"] = json!(full);
    let calls = vec![json!({"id":"c3","function":{"name":"start_codex","arguments":json!({"device":"d"}).to_string()}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
    rt.lock().unwrap().save(&s).unwrap();
    rt.tool_round(
        "a",
        &AtomicBool::new(false),
        &wake_cfg("r"),
        host.as_ref(),
        &host.tools(),
        calls,
        100000,
    )
    .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let answer = tool_answer(&s, "c3");
    assert_eq!(answer["task"]["id"], "codex_1", "{answer}");
    assert!(answer.get("following").is_none(), "{answer}");
    assert!(text(&answer["wait_error"]).contains("上限"), "{answer}");
    assert_eq!(s["waits"].as_array().unwrap().len(), 16);
}

#[test]
fn unknown_submission_waits_for_recovered_receipt_before_following() {
    let make_host = |recover: Option<Value>| {
        let mut host = ScriptHost::new();
        host.can_follow = true;
        host.bind_identity = json!("id");
        host.tools = vec![tool_def("start_codex")];
        host.write_tools = vec!["agent.codex.submit"];
        host.fail_calls = vec!["agent.codex.submit"];
        *host.recover_result.lock().unwrap() = recover;
        host.reply(calls_reply(&[("c1", "start_codex", json!({"device":"d"}))]));
        host.reply(stop_reply("已核对回执"));
        Arc::new(host)
    };
    let host = make_host(None);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let id = rt
        .request(&json!({"op":"start","text":"提交任务"}), host.clone(), wake_cfg("r"))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let paused = wait_session_state(&rt, &id, &host, "Paused");
    assert_eq!(paused["waits"].as_array().map_or(0, Vec::len), 0, "{paused}");
    assert_eq!(paused["inflight"]["call"]["id"], "c1");
    assert_eq!(paused["error"], "agent.codex.submit 未取得确定回执，禁止重放。请核对原操作。连接中断，未取得回执");

    let receipt = json!({"task":task_ref("codex", "codex_1"), "phase":"running"});
    let host = make_host(Some(receipt.clone()));
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let id = rt
        .request(&json!({"op":"start","text":"提交任务"}), host.clone(), wake_cfg("r"))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let done = wait_session_done(&rt, &id, &host, 1);
    assert!(done["inflight"].is_null());
    let waits = done["waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1);
    let answer = tool_answer(&done, "c1");
    assert_eq!(answer["task"]["id"], "codex_1");
    assert_eq!(answer["following"], waits[0]["ticket"]);
}

#[test]
fn refresh_agent_registers_agent_ready_wait() {
    let mut host = ScriptHost::new();
    host.bind_identity = json!("id");
    host.device_names.insert("d".into(), "开发机".into());
    host.tools = vec![tool_def("refresh_agent")];
    host.read_tools = vec!["refresh_agent"];
    *host.call_result.lock().unwrap() = json!({
        "accepted": true,
        "condition": {"kind":"agent_ready","device":"d","provider":"codex","identity":"id"}
    });
    host.reply(calls_reply(&[("r1", "refresh_agent", json!({"device":"d","provider":"codex"}))]));
    host.reply(stop_reply("等待服务就绪"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let id = rt
        .request(&json!({"op":"start","text":"刷新服务"}), host.clone(), wake_cfg("r"))
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let done = wait_session_done(&rt, &id, &host, 1);
    let waits = done["waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["condition"]["kind"], "agent_ready");
    assert!(waits[0]["condition"]["until"].as_u64().unwrap() > continuity::now());
    let answer = tool_answer(&done, "r1");
    assert_eq!(answer["registered"], true);
    assert_eq!(answer["wait"], waits[0]["ticket"]);
    assert_eq!(answer["until"], waits[0]["condition"]["until"]);
    assert_eq!(answer["detail"], waits[0]["detail"]);
    assert!(text(&waits[0]["detail"]).contains("开发机"), "{}", waits[0]["detail"]);
    assert!(done["events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["text"] == "已请求刷新，等待服务就绪后验证会话读取"));
}

#[test]
fn wait_for_event_rejects_registration_when_sixteen_waits_exist() {
    let host = ScriptHost::new();
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Running");
    let full: Vec<Value> = (0..16)
        .map(|i| wait_entry(&format!("t{i}"), "r", "auth", json!({"kind":"online","device":"d"})))
        .collect();
    s["waits"] = json!(full);
    let calls = vec![json!({"id":"w","function":{"name":"wait_for_event","arguments":json!({"kind":"delay","seconds":60}).to_string()}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
    rt.lock().unwrap().save(&s).unwrap();
    let flag = AtomicBool::new(false);
    rt.tool_round("a", &flag, &wake_cfg("r"), &host, &[tool_def("wait_for_event")], calls.clone(), 100000)
        .unwrap();
    rt.tool_round("a", &flag, &wake_cfg("r"), &host, &[tool_def("wait_for_event")], calls, 100000)
        .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let answer = tool_answer(&s, "w");
    assert!(text(&answer["error"]).contains("上限"), "{answer}");
    assert_eq!(s["waits"].as_array().unwrap().len(), 16);
}

#[test]
fn authority_change_marks_problem_and_rearm_clears_it() {
    let mut host = ScriptHost::new();
    host.authority = json!("new");
    host.bind_identity = json!("id");
    *host.ready.lock().unwrap() = Some(json!({"online":true,"device":"d"}));
    host.reply(stop_reply("恢复后完成"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["waits"] = json!([wait_entry(
        "t1",
        "r",
        "auth",
        json!({"kind":"online","device":"d","identity":"id"})
    )]);
    rt.lock().unwrap().save(&s).unwrap();
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r")).unwrap();
    let blocked = rt.lock().unwrap().load("a").unwrap();
    assert!(text(&blocked["waits"][0]["problem"]).contains("身份"));
    assert!(host.requests.lock().unwrap().is_empty());
    rt.wake("a", &blocked["waits"][0], host.clone(), wake_cfg("r")).unwrap();
    assert!(host.requests.lock().unwrap().is_empty());
    rt.request(
        &json!({"op":"rearm","session":"a","ticket":"t1"}),
        host.clone(),
        wake_cfg("r"),
    )
    .unwrap();
    let rearmed = rt.lock().unwrap().load("a").unwrap();
    assert!(rearmed["waits"][0]["problem"].is_null());
    assert_eq!(rearmed["waits"][0]["authority"], "new");
    rt.wake("a", &rearmed["waits"][0], host.clone(), wake_cfg("r")).unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    assert!(done["waits"].as_array().unwrap().is_empty());
    assert_eq!(
        done["messages"].as_array().unwrap().iter().filter(|m| m["notice"] == true).count(),
        1
    );
}

fn seed_db(path: &Path, rows: &[(&str, Value)]) {
    let db = Connection::open(path).unwrap();
    db.execute_batch("CREATE TABLE IF NOT EXISTS sessions(id TEXT UNIQUE NOT NULL,body TEXT NOT NULL);")
        .unwrap();
    for (id, body) in rows {
        db.execute(
            "INSERT OR REPLACE INTO sessions VALUES(?,?)",
            params![id, body.to_string()],
        )
        .unwrap();
    }
}
fn raw_bodies(path: &Path) -> HashMap<String, Value> {
    let db = Connection::open(path).unwrap();
    let mut q = db.prepare("SELECT id,body FROM sessions").unwrap();
    q.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            serde_json::from_str::<Value>(&r.get::<_, String>(1)?).unwrap(),
        ))
    })
    .unwrap()
    .map(|row| row.unwrap())
    .collect()
}
fn legacy_wait(ticket: &str, call: &Value, condition: Value, follow_task: bool) -> Value {
    json!({"ticket":ticket,"revision":"r","authority":"auth","condition":condition,
        "call":call,"follow_task":follow_task,"notice":null,"problem":null})
}
fn legacy_waiting(id: &str, state: &str, call: Value, wait: Value, answers: Value) -> Value {
    json!({"id":id,"title":"旧等待","state":state,"events":[],"generation":4,
        "messages":[
            {"role":"user","content":"旧要求"},
            {"role":"assistant","tool_calls":[call]}
        ],
        "answers":answers,"wait":wait,"calls":2,"attempts":3,"tokens":20,
        "limits":{"calls":8,"attempts":12,"tokens":10000}})
}

#[test]
fn open_migrates_legacy_waits_idempotently_and_keeps_them_wakeable() {
    let path = temp_db("migrate");
    let until = continuity::now() + 600;
    let wait_call = json!({"id":"w1","type":"function","function":{"name":"wait_for_event",
        "arguments":json!({"kind":"delay","seconds":60}).to_string()}});
    let watch_call = json!({"id":"s1","type":"function","function":{"name":"watch_session",
        "arguments":json!({"target":"s1-1"}).to_string()}});
    let session_condition = json!({"kind":"session","trigger":"attention","device":"a",
        "until":until,"identity":["a","m","i","owner"],"since":continuity::now(),
        "target":{"target":"s1-1","device":"a","provider":"claude","project":"Demo",
            "identity":["a","m","i","owner"],"watchable":true}});
    let refresh_call = json!({"id":"r1","type":"function","function":{"name":"refresh_agent",
        "arguments":json!({"device":"d","provider":"codex"}).to_string()}});
    let agent_condition = json!({"kind":"agent_ready","device":"d","provider":"codex",
        "identity":["d","m","i","owner"],"until":until});
    let follow_call = json!({"id":"c1","type":"function","function":{"name":"call_capability",
        "arguments":json!({"id":"agent.codex.submit","arguments":{"device":"d"},"follow_task":true}).to_string()}});
    let task = task_ref("codex", "codex_1");
    let task_condition = json!({"kind":"task","task":task,"identity":["d","m","i","owner"]});
    let cancelled_call = json!({"id":"w4","type":"function","function":{"name":"wait_for_event",
        "arguments":json!({"kind":"delay","seconds":1}).to_string()}});
    let rows = [
        (
            "ev",
            legacy_waiting(
                "ev",
                "WaitingEvent",
                wait_call.clone(),
                legacy_wait("t1", &wait_call, json!({"kind":"delay","until":until}), false),
                json!([]),
            ),
        ),
        (
            "watch",
            json!({"id":"watch","title":"旧跟踪","state":"WaitingEvent","events":[],"tracking":"watching",
                "messages":[
                    {"role":"user","content":"跟踪会话"},
                    {"role":"assistant","tool_calls":[watch_call]}
                ],
                "answers":[],
                "wait":legacy_wait("t2", &watch_call, session_condition, false)}),
        ),
        (
            "refresh",
            legacy_waiting(
                "refresh",
                "WaitingEvent",
                refresh_call.clone(),
                legacy_wait("t3", &refresh_call, agent_condition, false),
                json!([]),
            ),
        ),
        (
            "follow",
            legacy_waiting(
                "follow",
                "WaitingEvent",
                follow_call.clone(),
                legacy_wait("t4", &follow_call, task_condition, true),
                json!([{"role":"tool","tool_call_id":"c1",
                    "content":json!({"task":task,"accepted":true}).to_string()}]),
            ),
        ),
        (
            "stopped",
            legacy_waiting(
                "stopped",
                "Cancelled",
                cancelled_call.clone(),
                legacy_wait("t5", &cancelled_call, json!({"kind":"delay","until":0}), false),
                json!([]),
            ),
        ),
    ];
    seed_db(&path, &rows);
    {
        let rt = Runtime::open(&path).unwrap();
        let ev = rt.lock().unwrap().load("ev").unwrap();
        assert_eq!(ev["state"], "Completed");
        assert!(ev["wait"].is_null());
        assert_eq!(ev["waits"][0]["ticket"], "t1");
        let ack = tool_answer(&ev, "w1");
        assert_eq!(ack["registered"], true);
        assert_eq!(ack["wait"], "t1");

        let watch = rt.lock().unwrap().load("watch").unwrap();
        assert_eq!(watch["state"], "Completed");
        assert!(watch.get("tracking").is_none());
        assert_eq!(watch["waits"][0]["ticket"], "t2");
        assert_eq!(tool_answer(&watch, "s1")["registered"], true);

        let refresh = rt.lock().unwrap().load("refresh").unwrap();
        assert_eq!(refresh["state"], "Completed");
        assert_eq!(refresh["waits"][0]["ticket"], "t3");
        assert_eq!(tool_answer(&refresh, "r1")["registered"], true);

        let follow = rt.lock().unwrap().load("follow").unwrap();
        assert_eq!(follow["state"], "Completed");
        assert_eq!(follow["waits"][0]["ticket"], "t4");
        assert_eq!(follow["waits"][0]["detail"], "等 d 上的 Codex 任务结束");
        let receipt = tool_answer(&follow, "c1");
        assert_eq!(receipt["task"]["id"], "codex_1");
        assert_eq!(receipt["accepted"], true);
        let calls = follow["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "assistant")
            .unwrap()["tool_calls"]
            .as_array()
            .unwrap();
        for call in calls {
            assert!(follow["messages"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["role"] == "tool" && m["tool_call_id"] == call["id"]));
        }

        let stopped = rt.lock().unwrap().load("stopped").unwrap();
        assert_eq!(stopped["state"], "Cancelled");
        assert_eq!(stopped["waits"][0]["ticket"], "t5");
        assert_eq!(tool_answer(&stopped, "w4")["registered"], true);
    }
    let once = raw_bodies(&path);
    {
        let _rt = Runtime::open(&path).unwrap();
    }
    assert_eq!(once, raw_bodies(&path));

    let host = Arc::new(ScriptHost::new());
    let rt = Runtime::open(&path).unwrap();
    let waits = rt.waiting().unwrap();
    let stopped = waits
        .iter()
        .find(|(id, wait)| id == "stopped" && wait["ticket"] == "t5")
        .unwrap()
        .1
        .clone();
    rt.wake("stopped", &stopped, host.clone(), wake_cfg("r")).unwrap();
    let done = wait_session_done(&rt, "stopped", &host, 1);
    assert_eq!(done["state"], "Completed");
    assert!(done["waits"].as_array().unwrap().is_empty());
    let notice = done["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["notice"] == true)
        .unwrap();
    assert!(text(&notice["content"]).contains("时间已到"));
    drop(rt);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn migration_failure_rolls_back_every_session() {
    let path = temp_db("migrate-rollback");
    let call = json!({"id":"w1","type":"function","function":{"name":"wait_for_event",
        "arguments":json!({"kind":"delay","seconds":60}).to_string()}});
    let ok = legacy_waiting(
        "ok",
        "WaitingEvent",
        call.clone(),
        legacy_wait("t1", &call, json!({"kind":"delay","until":continuity::now()+60}), false),
        json!([]),
    );
    let full: Vec<Value> = (0..16)
        .map(|i| wait_entry(&format!("x{i}"), "r", "auth", json!({"kind":"online","device":"d"})))
        .collect();
    let mut bad = legacy_waiting(
        "bad",
        "WaitingEvent",
        call.clone(),
        legacy_wait("t2", &call, json!({"kind":"delay","until":continuity::now()+60}), false),
        json!([]),
    );
    bad["waits"] = json!(full);
    seed_db(&path, &[("ok", ok.clone()), ("bad", bad.clone())]);
    let error = Runtime::open(&path).err().unwrap().to_string();
    assert!(error.contains("上限"), "{error}");
    let bodies = raw_bodies(&path);
    assert_eq!(bodies["ok"], ok);
    assert_eq!(bodies["bad"], bad);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn stop_during_submission_clears_stopping_and_keeps_wait_wakeable() {
    let host = ScriptHost::new();
    *host.ready.lock().unwrap() = Some(json!({"online":true,"device":"d"}));
    host.reply(stop_reply("继续完成"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Running");
    s["inflight"] = json!({"ticket":"op","operation":"agent.codex.submit","revision":"r"});
    s["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"}))]);
    rt.lock().unwrap().save(&s).unwrap();
    {
        let mut g = rt.lock().unwrap();
        g.jobs.insert(
            "a".to_owned(),
            Active {
                cancel: Arc::new(AtomicBool::new(false)),
                draft: String::new(),
            },
        );
    }
    rt.request(
        &json!({"op":"stop","session":"a"}),
        host.clone(),
        Value::Null,
    )
    .unwrap();
    let stopping = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(stopping["state"], "Running");
    assert_eq!(stopping["stopping"], true);
    {
        let g = rt.lock().unwrap();
        let mut current = g.load("a").unwrap();
        current["inflight"] = Value::Null;
        g.save(&current).unwrap();
    }
    rt.run("a", &AtomicBool::new(false), &wake_cfg("r"), host.as_ref())
        .unwrap();
    let stopped = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(stopped["state"], "Cancelled");
    assert_eq!(stopped["stopping"], false);
    assert_eq!(stopped["waits"].as_array().unwrap().len(), 1);
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r"))
        .unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    assert!(done["waits"].as_array().unwrap().is_empty());
}

#[test]
fn pending_during_registration_keeps_follow_and_stopping_reports_wait_error() {
    struct InjectHost {
        runtime: Mutex<Option<Arc<Runtime>>>,
        inject: bool,
        result: Value,
    }
    impl Host for InjectHost {
        fn tools(&self) -> Vec<Value> {
            vec![tool_def("start_codex"), tool_def("refresh_agent")]
        }
        fn canonical(&self, name: &str, args: &Value) -> Result<(String, Value)> {
            if name == "start_codex" {
                Ok(("agent.codex.submit".into(), args.clone()))
            } else {
                Ok((name.to_owned(), args.clone()))
            }
        }
        fn access(&self, id: &str, _: &Value) -> Access {
            match id {
                "agent.codex.submit" => Access::Write,
                "refresh_agent" => Access::Read,
                _ => Access::Deny,
            }
        }
        fn can_follow_task(&self) -> bool {
            true
        }
        fn bind_condition(&self, c: &Value) -> Result<Value> {
            let mut out = c.clone();
            out["identity"] = json!("id");
            Ok(out)
        }
        fn authority(&self) -> Result<Value> {
            Ok(json!("auth"))
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            if self.inject {
                if let Some(rt) = self.runtime.lock().unwrap().as_ref() {
                    let g = rt.lock()?;
                    let mut s = g.load("a")?;
                    s["pending"] = json!([{"role":"user","content":"追加要求"}]);
                    g.save(&s)?;
                }
            }
            Ok(self.result.clone())
        }
    }
    let run_case = |tool: &str,
                    args: Value,
                    result: Value,
                    inject: bool,
                    stopping: bool|
     -> (Value, Value) {
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let host = Arc::new(InjectHost {
            runtime: Mutex::new(Some(rt.clone())),
            inject,
            result,
        });
        let mut s = fixture();
        s["state"] = json!("Running");
        if stopping {
            s["stopping"] = json!(true);
        }
        let calls = vec![json!({"id":"c","function":{"name":tool,"arguments":args.to_string()}})];
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        rt.tool_round(
            "a",
            &AtomicBool::new(false),
            &wake_cfg("r"),
            host.as_ref(),
            &host.tools(),
            calls,
            100000,
        )
        .unwrap();
        let s = rt.lock().unwrap().load("a").unwrap();
        (tool_answer(&s, "c"), s)
    };
    let task = task_ref("codex", "codex_1");
    let (answer, s) = run_case(
        "start_codex",
        json!({"device":"d"}),
        json!({"task":task}),
        true,
        false,
    );
    assert!(answer["following"].is_string(), "{answer}");
    assert_eq!(s["waits"].as_array().unwrap().len(), 1);
    assert!(s["pending"].is_array());
    let (answer, s) = run_case(
        "refresh_agent",
        json!({"device":"d","provider":"codex"}),
        json!({"accepted":true,"condition":{"kind":"agent_ready","device":"d","provider":"codex","identity":"id"}}),
        true,
        false,
    );
    assert_eq!(answer["registered"], true, "{answer}");
    assert!(answer["wait"].is_string());
    assert_eq!(s["waits"].as_array().unwrap().len(), 1);
    assert!(s["pending"].is_array());
    let (answer, s) = run_case(
        "start_codex",
        json!({"device":"d"}),
        json!({"task":task_ref("codex","codex_2")}),
        false,
        true,
    );
    assert!(answer.get("following").is_none(), "{answer}");
    assert!(text(&answer["wait_error"]).contains("未登记等待"), "{answer}");
    assert_eq!(s["waits"].as_array().map_or(0, Vec::len), 0);
    let (answer, s) = run_case(
        "refresh_agent",
        json!({"device":"d","provider":"codex"}),
        json!({"accepted":true,"condition":{"kind":"agent_ready","device":"d","provider":"codex","identity":"id"}}),
        false,
        true,
    );
    assert!(answer.get("registered").is_none(), "{answer}");
    assert!(text(&answer["wait_error"]).contains("未登记等待"), "{answer}");
    assert_eq!(s["waits"].as_array().map_or(0, Vec::len), 0);
}

#[test]
fn notice_messages_are_trimmed_when_user_originals_fit_small_window() {
    let notice = format!("【织域通知，不是用户的话】{}", "N".repeat(1000));
    let mut ms = vec![
        json!({"role":"system","content":"rule"}),
        json!({"role":"user","content":"第一句原话"}),
    ];
    for _ in 0..4 {
        ms.push(json!({"role":"user","content":notice,"notice":true}));
    }
    ms.push(json!({"role":"assistant","content":"ok"}));
    ms.push(json!({"role":"user","content":"第二句原话"}));
    let protected =
        context::estimate(&ms[0]) + context::estimate(&ms[1]) + context::estimate(&ms[ms.len() - 1]);
    let budget = protected + 150;
    let initial: usize = ms.iter().map(context::estimate).sum();
    assert!(initial > budget);
    let (messages, usage) = context::prepare(ms, budget).unwrap();
    assert!(usage.compacted && usage.estimate <= budget);
    for demand in ["第一句原话", "第二句原话"] {
        assert!(
            messages.iter().any(|m| m["role"] == "user" && text(&m["content"]) == demand),
            "{demand}: {messages:?}"
        );
    }
    assert!(
        !messages.iter().any(|m| text(&m["content"]).contains(&"N".repeat(1000))),
        "large notice was not shortened: {messages:?}"
    );
}

#[test]
fn wake_save_failure_leaves_no_running_job_and_can_retry() {
    let host = ScriptHost::new();
    *host.ready.lock().unwrap() = Some(json!({"online":true,"device":"d"}));
    host.reply(stop_reply("重试成功"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"}))]);
    {
        let g = rt.lock().unwrap();
        g.save(&s).unwrap();
        g.db.execute_batch(
            "CREATE TRIGGER fail_save BEFORE INSERT ON sessions BEGIN SELECT RAISE(ABORT,'disk full'); END;",
        )
        .unwrap();
    }
    let waits = rt.waiting().unwrap();
    let error = rt
        .wake("a", &waits[0].1, host.clone(), wake_cfg("r"))
        .unwrap_err();
    assert!(error.to_string().contains("disk full"), "{error}");
    {
        let g = rt.lock().unwrap();
        assert!(!g.jobs.contains_key("a"));
        g.db.execute_batch("DROP TRIGGER fail_save;").unwrap();
    }
    assert!(host.requests.lock().unwrap().is_empty());
    let still = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(still["state"], "Completed");
    assert_eq!(still["waits"].as_array().unwrap().len(), 1);
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r"))
        .unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    assert!(done["waits"].as_array().unwrap().is_empty());
}

#[test]
fn waiting_idle_skips_busy_sessions() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut completed = fixture();
    completed["id"] = json!("done");
    completed["state"] = json!("Completed");
    completed["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"}))]);
    let mut running = fixture();
    running["id"] = json!("busy");
    running["state"] = json!("Running");
    running["waits"] = json!([wait_entry("t2", "r", "auth", json!({"kind":"online","device":"d"}))]);
    {
        let g = rt.lock().unwrap();
        g.save(&completed).unwrap();
        g.save(&running).unwrap();
    }
    assert_eq!(rt.waiting().unwrap().len(), 2);
    let idle = rt.waiting_idle().unwrap();
    assert_eq!(idle.len(), 1);
    assert_eq!(idle[0].0, "done");
}

#[test]
fn task_follow_skips_terminal_receipts_removes_seen_waits_and_reuses_wait() {
    let task = task_ref("codex", "codex_1");
    {
        let mut host = ScriptHost::new();
        host.can_follow = true;
        host.bind_identity = json!("id");
        host.tools = vec![tool_def("start_codex")];
        host.write_tools = vec!["agent.codex.submit"];
        *host.call_result.lock().unwrap() = json!({"task":task,"phase":"complete"});
        let host = Arc::new(host);
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let mut s = fixture();
        s["state"] = json!("Running");
        let calls = vec![json!({"id":"c","function":{"name":"start_codex","arguments":json!({"device":"d"}).to_string()}})];
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        rt.tool_round(
            "a",
            &AtomicBool::new(false),
            &wake_cfg("r"),
            host.as_ref(),
            &host.tools(),
            calls,
            100000,
        )
        .unwrap();
        let s = rt.lock().unwrap().load("a").unwrap();
        let answer = tool_answer(&s, "c");
        assert!(answer.get("following").is_none(), "{answer}");
        assert!(answer.get("wait_error").is_none(), "{answer}");
        assert_eq!(s["waits"].as_array().map_or(0, Vec::len), 0);
    }
    {
        let mut host = ScriptHost::new();
        host.tools = vec![tool_def("task.record.get")];
        host.read_tools = vec!["task.record.get"];
        host.result_for(
            "task.record.get",
            json!({"task":task,"phase":"complete","record":{}}),
        );
        let host = Arc::new(host);
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let mut s = fixture();
        s["state"] = json!("Running");
        s["waits"] = json!([wait_entry(
            "t1",
            "r",
            "auth",
            json!({"kind":"task","task":task,"identity":"id"})
        )]);
        let calls = vec![json!({"id":"c","function":{"name":"task.record.get","arguments":json!({"task":task}).to_string()}})];
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        rt.tool_round(
            "a",
            &AtomicBool::new(false),
            &wake_cfg("r"),
            host.as_ref(),
            &host.tools(),
            calls,
            100000,
        )
        .unwrap();
        let s = rt.lock().unwrap().load("a").unwrap();
        assert_eq!(s["waits"].as_array().map_or(0, Vec::len), 0, "{s}");
        assert_eq!(tool_answer(&s, "c")["phase"], "complete");
    }
    {
        let host = ScriptHost::new();
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let mut s = fixture();
        s["state"] = json!("Running");
        s["waits"] = json!([wait_entry(
            "t1",
            "r",
            "auth",
            json!({"kind":"task","task":task,"identity":"id"})
        )]);
        let calls = vec![json!({"id":"c","function":{"name":"wait_for_event","arguments":json!({"kind":"task","task":task}).to_string()}})];
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        rt.tool_round(
            "a",
            &AtomicBool::new(false),
            &wake_cfg("r"),
            &host,
            &[tool_def("wait_for_event")],
            calls,
            100000,
        )
        .unwrap();
        let s = rt.lock().unwrap().load("a").unwrap();
        assert_eq!(s["waits"].as_array().unwrap().len(), 1);
        let answer = tool_answer(&s, "c");
        assert_eq!(answer["registered"], true);
        assert_eq!(answer["wait"], "t1");
    }
}

#[test]
fn task_record_respond_auto_follows() {
    let task = task_ref("codex", "codex_1");
    let mut host = ScriptHost::new();
    host.can_follow = true;
    host.bind_identity = json!("id");
    host.tools = vec![tool_def("task.record.respond")];
    host.write_tools = vec!["task.record.respond"];
    *host.call_result.lock().unwrap() = json!({"task":task,"accepted":true});
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Running");
    let calls = vec![json!({"id":"c","function":{"name":"task.record.respond","arguments":json!({"task":task}).to_string()}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
    rt.lock().unwrap().save(&s).unwrap();
    rt.tool_round(
        "a",
        &AtomicBool::new(false),
        &wake_cfg("r"),
        host.as_ref(),
        &host.tools(),
        calls,
        100000,
    )
    .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let waits = s["waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["condition"]["task"], task);
    assert_eq!(tool_answer(&s, "c")["following"], waits[0]["ticket"]);
}

#[test]
fn wake_prepares_session_and_marks_problem_without_consuming_wait() {
    {
        let host = Arc::new(ScriptHost::new());
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let mut s = fixture();
        s["state"] = json!("Completed");
        s["binding"] = json!(["https://old.example/v1","old",null]);
        s["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"}))]);
        rt.lock().unwrap().save(&s).unwrap();
        let waits = rt.waiting().unwrap();
        rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r"))
            .unwrap();
        assert!(host.requests.lock().unwrap().is_empty());
        let blocked = rt.lock().unwrap().load("a").unwrap();
        assert_eq!(blocked["waits"].as_array().unwrap().len(), 1);
        assert!(text(&blocked["waits"][0]["problem"]).contains("新建会话"), "{}", blocked["waits"][0]);
        assert_eq!(blocked["state"], "Completed");
    }
    {
        let host = ScriptHost::new();
        *host.ready.lock().unwrap() = Some(json!({"online":true,"device":"d"}));
        host.reply(stop_reply("完成"));
        let host = Arc::new(host);
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let mut s = fixture();
        s["id"] = json!("b");
        s["state"] = json!("Completed");
        s["messages"] = json!([
            {"role":"system","content":"旧固定提示"},
            {"role":"user","content":"要求"},
            {"role":"tool","tool_call_id":"old","content":"old-result"}
        ]);
        s["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"}))]);
        rt.lock().unwrap().save(&s).unwrap();
        let mut cfg = wake_cfg("r");
        cfg["grants"] = json!({"terminal.command.run":"allow"});
        cfg["reads"] = json!(["devices"]);
        let waits = rt.waiting().unwrap();
        rt.wake("b", &waits[0].1, host.clone(), cfg.clone())
            .unwrap();
        let done = wait_session_done(&rt, "b", &host, 1);
        assert_eq!(done["messages"][0]["content"], SYSTEM);
        assert_eq!(done["policy"], cfg["grants"]);
        assert_eq!(done["private_before"], 3);
        assert!(done["waits"].as_array().unwrap().is_empty());
    }
}

#[test]
fn wait_descriptions_include_device_object_note_and_redaction() {
    fn submit_case(
        tool: &str,
        args: Value,
        op: &'static str,
        result: Value,
    ) -> (Value, Value) {
        let mut host = ScriptHost::new();
        host.can_follow = true;
        host.bind_identity = json!("id");
        host.device_names.insert("d".into(), "开发机".into());
        host.tools = vec![tool_def(tool)];
        host.write_tools = vec![op];
        host.result_for(op, result);
        let host = Arc::new(host);
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let mut s = fixture();
        s["state"] = json!("Running");
        let calls = vec![json!({"id":"c","function":{"name":tool,"arguments":args.to_string()}})];
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        rt.tool_round(
            "a",
            &AtomicBool::new(false),
            &wake_cfg("r"),
            host.as_ref(),
            &host.tools(),
            calls,
            100000,
        )
        .unwrap();
        let s = rt.lock().unwrap().load("a").unwrap();
        (tool_answer(&s, "c"), s)
    }
    let (answer, s) = submit_case(
        "run_background",
        json!({"device":"d","command":format!("echo {}", "x".repeat(80))}),
        "terminal.background.start",
        json!({"task":task_ref("command","job1")}),
    );
    assert!(answer["following"].is_string(), "{answer}");
    let detail = text(&s["waits"][0]["detail"]);
    assert!(detail.contains("开发机"), "{detail}");
    assert!(detail.contains(&format!("echo {}", "x".repeat(55))), "{detail}");
    assert!(!detail.contains(&"x".repeat(56)), "{detail}");
    let (_, s) = submit_case(
        "begin_transfer",
        json!({"source":{"source":"peer/d","path":"/tmp/report.pdf"},"destination":{"source":"local","path":"/backup"},"directory":false}),
        "storage.transfer.start",
        json!({"task":task_ref("transfer","copy1")}),
    );
    let detail = text(&s["waits"][0]["detail"]);
    assert!(detail.contains("开发机"), "{detail}");
    assert!(detail.contains("report.pdf → /backup"), "{detail}");
    let task_text = format!("检查{}", "项".repeat(80));
    let (_, s) = submit_case(
        "start_codex",
        json!({"device":"d","task":task_text}),
        "agent.codex.submit",
        json!({"task":task_ref("codex","codex_1")}),
    );
    let detail = text(&s["waits"][0]["detail"]);
    let expected: String = task_text.chars().take(60).collect();
    assert!(detail.contains("Codex 任务结束"), "{detail}");
    assert!(detail.contains(&expected), "{detail}");
    assert!(!detail.contains(&task_text), "{detail}");
    let (_, s) = submit_case(
        "watch_github",
        json!({"device":"d","repo":"owner/repo","event":"pull_request"}),
        "event.github.watch",
        json!({"task":task_ref("github","gh1")}),
    );
    let detail = text(&s["waits"][0]["detail"]);
    assert!(detail.contains("开发机") && detail.contains("GitHub 监听"), "{detail}");
    assert!(detail.contains("owner/repo pull_request"), "{detail}");
    let (_, s) = submit_case(
        "install_agent",
        json!({"device":"d","agent":"claude-code","mode":"install"}),
        "device.component.agent_cli",
        json!({"task":task_ref("management","m1")}),
    );
    let detail = text(&s["waits"][0]["detail"]);
    assert!(detail.contains("开发机") && detail.contains("Claude Code 安装"), "{detail}");
    {
        let mut host = ScriptHost::new();
        host.device_names.insert("d".into(), "开发机".into());
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let mut s = fixture();
        s["state"] = json!("Running");
        s["targets"] = json!([{
            "target":"s1-1","device":"d","identity":["d","m","i","owner"],
            "provider":"claude","project":"演示项目","watchable":true
        }]);
        let calls = vec![json!({"id":"w","function":{"name":"watch_session","arguments":json!({"target":"s1-1"}).to_string()}})];
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        rt.tool_round(
            "a",
            &AtomicBool::new(false),
            &wake_cfg("r"),
            &host,
            &[tool_def("watch_session")],
            calls,
            100000,
        )
        .unwrap();
        let s = rt.lock().unwrap().load("a").unwrap();
        let detail = text(&s["waits"][0]["detail"]);
        assert!(detail.contains("开发机"), "{detail}");
        assert!(detail.contains("演示项目"), "{detail}");
        assert!(detail.contains("Claude Code 会话"), "{detail}");
    }
    {
        let mut host = ScriptHost::new();
        host.device_names.insert("d".into(), "开发机".into());
        *host.ready.lock().unwrap() = Some(json!({"online":true,"device":"d"}));
        host.reply(stop_reply("完成"));
        host.tools = vec![tool_def("wait_for_event")];
        let host = Arc::new(host);
        let rt = Runtime::open(Path::new(":memory:")).unwrap();
        let mut s = fixture();
        s["state"] = json!("Running");
        let calls = vec![json!({"id":"w1","function":{"name":"wait_for_event","arguments":json!({"kind":"online","device":"d","note":"上线后检查同步 password=abc"}).to_string()}})];
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        for _ in 0..2 {
            rt.tool_round(
                "a",
                &AtomicBool::new(false),
                &wake_cfg("r"),
                host.as_ref(),
                &host.tools(),
                calls.clone(),
                100000,
            )
            .unwrap();
        }
        let mut s = rt.lock().unwrap().load("a").unwrap();
        assert!(s["waits"][0]["condition"].get("note").is_none(), "{}", s["waits"][0]);
        let detail = text(&s["waits"][0]["detail"]);
        assert!(detail.contains("开发机"), "{detail}");
        assert!(detail.contains("已隐藏"), "{detail}");
        assert!(!detail.contains("abc") && !detail.contains("password="), "{detail}");
        assert_eq!(tool_answer(&s, "w1")["detail"], s["waits"][0]["detail"]);
        let calls = vec![json!({"id":"w2","function":{"name":"wait_for_event","arguments":json!({"kind":"online","device":"d","note":"注".repeat(201)}).to_string()}})];
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        for _ in 0..2 {
            rt.tool_round(
                "a",
                &AtomicBool::new(false),
                &wake_cfg("r"),
                host.as_ref(),
                &host.tools(),
                calls.clone(),
                100000,
            )
            .unwrap();
        }
        let mut s = rt.lock().unwrap().load("a").unwrap();
        assert!(text(&tool_answer(&s, "w2")["error"]).contains("200"));
        assert_eq!(s["waits"].as_array().unwrap().len(), 1);
        s["state"] = json!("Completed");
        rt.lock().unwrap().save(&s).unwrap();
        let waits = rt.waiting().unwrap();
        rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r"))
            .unwrap();
        let done = wait_session_done(&rt, "a", &host, 1);
        let notice = done["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["notice"] == true)
            .unwrap();
        let content = text(&notice["content"]);
        assert!(content.contains("等待条件已满足"), "{content}");
        assert!(content.contains("开发机") && content.contains("已隐藏"), "{content}");
        assert!(!content.contains("abc") && !content.contains("password="), "{content}");
    }
}

#[test]
fn wake_sets_turn_start_to_notice_and_preserves_usage_and_events() {
    let host = ScriptHost::new();
    *host.ready.lock().unwrap() = Some(json!({"online":true,"device":"d"}));
    host.reply(stop_reply("收到"));
    let host = Arc::new(host);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["messages"] = json!([
        {"role":"system","content":SYSTEM},
        {"role":"user","content":"旧要求"},
        {"role":"assistant","content":"旧回答"}
    ]);
    s["turn_start"] = json!(1);
    s["calls"] = json!(5);
    s["attempts"] = json!(4);
    s["tokens"] = json!(100);
    s["limits"] = json!({"calls":10,"attempts":20,"tokens":1000});
    s["waits"] = json!([wait_entry("t1", "r", "auth", json!({"kind":"online","device":"d"}))]);
    rt.lock().unwrap().save(&s).unwrap();
    let waits = rt.waiting().unwrap();
    rt.wake("a", &waits[0].1, host.clone(), wake_cfg("r"))
        .unwrap();
    let done = wait_session_done(&rt, "a", &host, 1);
    let notice_at = done["messages"]
        .as_array()
        .unwrap()
        .iter()
        .position(|m| m["notice"] == true)
        .unwrap();
    assert_eq!(done["turn_start"], json!(notice_at));
    assert_eq!(done["calls"], 6);
    assert_eq!(done["attempts"], 5);
    assert_eq!(done["tokens"], 110);
    assert_eq!(done["limits"], json!({"calls":10,"attempts":20,"tokens":1000}));
    assert!(done["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["kind"] != "user"));
}

#[test]
fn waiting_index_serves_the_wait_scan_query() {
    let path = temp_db("wait-index");
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE sessions(id TEXT UNIQUE NOT NULL,body TEXT NOT NULL);
            CREATE INDEX waiting_sessions ON sessions(id);",
        )
        .unwrap();
    }
    let rt = Runtime::open(&path).unwrap();
    {
        let g = rt.lock().unwrap();
        let sql: String = g
            .db
            .query_row(
                "SELECT sql FROM sqlite_temp_master WHERE type='index' AND name='session_list_wait'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(sql.contains("wait_json IS NOT NULL"), "{sql}");
        assert!(sql.contains("WHERE"), "{sql}");
        for id in ["x", "y", "z"] {
            g.save(&json!({"id":id, "state":"Completed", "events":[], "waits":[{"ticket":"t"}]})).unwrap();
        }
        let plan: Vec<String> = g
            .db
            .prepare("EXPLAIN QUERY PLAN SELECT id,wait_json FROM session_list INDEXED BY session_list_wait WHERE wait_json IS NOT NULL AND (NOT ?1 OR idle)")
            .unwrap()
            .query_map([true], |r| r.get::<_, String>(3))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(
            plan.iter().any(|line| line.contains("session_list_wait")),
            "{plan:?}"
        );
    }
    drop(rt);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn list_marks_waiting_problem_for_problem_or_stale_revision() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["waits"] = json!([wait_entry("t1", "old", "auth", json!({"kind":"online","device":"d"}))]);
    rt.lock().unwrap().save(&s).unwrap();
    let list = |revision: &str| -> Value {
        rt.request(
            &json!({"op":"list"}),
            Arc::new(Dummy),
            json!({"revision":revision}),
        )
        .unwrap()
    };
    let stale = list("new");
    assert_eq!(stale["sessions"][0]["waiting"], 1);
    assert_eq!(stale["sessions"][0]["waiting_problem"], true);
    {
        let g = rt.lock().unwrap();
        let mut current = g.load("a").unwrap();
        current["waits"][0]["revision"] = json!("new");
        current["waits"][0]["problem"] = json!("检查等待条件失败，请核对");
        g.save(&current).unwrap();
    }
    let problem = list("new");
    assert_eq!(problem["sessions"][0]["waiting_problem"], true);
    {
        let g = rt.lock().unwrap();
        let mut current = g.load("a").unwrap();
        current["waits"][0]["problem"] = Value::Null;
        g.save(&current).unwrap();
    }
    let clean = list("new");
    assert!(clean["sessions"][0].get("waiting_problem").is_none(), "{clean}");
}

fn memory_row(
    db: &Connection,
    name: &str,
    detail: &str,
    updated: u64,
    pinned: bool,
    kind: &str,
    device: Option<&str>,
) {
    db.execute(
        "INSERT OR REPLACE INTO shared_memories(name,detail,source,updated,pinned,kind,device,policy)
        VALUES(?,?,'user',?,?,?,?,'[null,null,null]')",
        params![name, detail, updated, pinned as i64, kind, device],
    )
    .unwrap();
}

#[test]
fn old_memories_merge_in_one_transaction_and_are_idempotent() {
    let path = temp_db("memory-migrate");
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE memories(scope TEXT, name TEXT, detail TEXT, source TEXT,
            updated INTEGER, pinned INTEGER, PRIMARY KEY(scope,name));
            CREATE TABLE memory_access(scope TEXT, name TEXT, policy TEXT, PRIMARY KEY(scope,name));",
        )
        .unwrap();
        for (scope, name, detail, source, updated, pinned) in [
            ("m1", "user-kept", "旧自动", "s", 100, 0),
            ("m2", "user-kept", "用户改过", "user", 50, 1),
            ("m1", "newest-auto", "较旧", "s", 100, 0),
            ("m2", "newest-auto", "最新", "s", 200, 0),
            ("m1", "pinned-wins", "固定值", "s", 100, 1),
            ("m2", "pinned-wins", "新自动", "s", 999, 0),
            ("m1", "both-pinned", "旧固定", "user", 100, 1),
            ("m2", "both-pinned", "新固定", "user", 200, 1),
            ("m1", "deleted", "", "user", 50, 1),
            ("m2", "deleted", "又自动", "s", 999, 0),
        ] {
            db.execute(
                "INSERT INTO memories VALUES(?,?,?,?,?,?)",
                params![scope, name, detail, source, updated, pinned],
            )
            .unwrap();
        }
        db.execute("INSERT INTO memory_access VALUES('m1','user-kept','[]')", [])
            .unwrap();
        db.execute("INSERT INTO memories VALUES('m1','legacy','步骤','s',1,0)", []).unwrap();
        db.execute("INSERT INTO memory_access VALUES('m1','legacy','[null,null,null]')", []).unwrap();
        db.execute("INSERT INTO memories VALUES('m1','sensitive','password=example','user',1,1)", []).unwrap();
    }
    let rt = Runtime::open(&path).unwrap();
    let snapshot = {
        let g = rt.lock().unwrap();
        let cols: Vec<String> = g
            .db
            .prepare("PRAGMA table_info(shared_memories)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(cols.contains(&"name".to_owned()));
        assert!(cols.contains(&"kind".to_owned()) && cols.contains(&"device".to_owned()));
        assert!(!cols.contains(&"scope".to_owned()));
        let access: i64 = g
            .db
            .query_row(
                "SELECT count(*) FROM memories JOIN memory_access USING(scope,name) WHERE policy='[]' AND detail='旧自动'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(access, 1);
        let row = |name: &str| -> (String, String, Option<String>, bool, String) {
            g.db.query_row(
                "SELECT detail,kind,device,pinned,source FROM shared_memories WHERE name=?",
                [name],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get(4)?,
                    ))
                },
            )
            .unwrap()
        };
        assert_eq!(row("user-kept").0, "用户改过");
        assert_eq!(row("user-kept").1, "fact");
        assert_eq!(row("newest-auto").0, "最新");
        assert_eq!(row("pinned-wins").0, "固定值");
        assert_eq!(row("both-pinned").0, "新固定");
        assert_eq!(row("deleted").0, "");
        assert!(row("deleted").3);
        // Missing legacy grants must keep automatic memories out of recall too.
        let found = continuity::recall(&g.db, &json!({"memory":true}), &json!({"query":"newest"})).unwrap();
        assert_eq!(found["total"], 0);
        let cfg = json!({"memory":true});
        assert_eq!(continuity::recall(&g.db, &cfg, &json!({"query":"legacy"})).unwrap()["total"], 1);
        assert_eq!(continuity::recall(&g.db, &cfg, &json!({"query":"sensitive"})).unwrap()["total"], 0);
        continuity::manage(&g.db, &cfg, &Dummy, &json!({"op":"memory-remove","name":"legacy"})).unwrap();
        let old: (String, bool) = g.db.query_row(
            "SELECT detail,pinned FROM memories WHERE scope='m1' AND name='legacy'", [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(old, (String::new(), true));
        let (snapshot, omitted) = continuity::snapshot(&g.db, &json!({"memory":true})).unwrap();
        assert_eq!(omitted, 0);
        let names: Vec<&str> = snapshot
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["both-pinned", "pinned-wins", "user-kept"]);
        (snapshot, omitted)
    };
    let host = ScriptHost::new();
    let cfg = json!({"memory": true});
    {
        let g = rt.lock().unwrap();
        let kept = continuity::learn(
            &g.db,
            &host,
            &cfg,
            "sess",
            &json!({"name":"user-kept","value":"自动覆盖","kind":"fact"}),
        )
        .unwrap();
        assert_eq!(kept["saved"], false);
        assert_eq!(kept["user_override"], true);
        let deleted = continuity::learn(
            &g.db,
            &host,
            &cfg,
            "sess",
            &json!({"name":"deleted","value":"自动回来","kind":"fact"}),
        )
        .unwrap();
        assert_eq!(deleted["saved"], false);
        assert_eq!(deleted["user_override"], true);
        assert_eq!(continuity::snapshot(&g.db, &json!({"memory":true})).unwrap(), snapshot);
    }
    drop(rt);
    let rt = Runtime::open(&path).unwrap();
    assert_eq!(
        continuity::snapshot(&rt.lock().unwrap().db, &cfg).unwrap(),
        snapshot
    );
    drop(rt);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn automatic_memory_follows_grants_across_profiles_and_cannot_be_relabelled() -> Result<()> {
    let rt = Runtime::open(Path::new(":memory:"))?;
    let g = rt.lock()?;
    let mut cfg = json!({"memory":true,"model":"first","reads":true,"vision":true,"grants":{"op":"allow"}});
    let args = json!({"name":"示例","value":"需要原授权","kind":"howto"});
    let query = json!({"query":"示例"});
    continuity::learn(&g.db, &Dummy, &cfg, "a", &args)?;
    cfg["model"] = json!("second");
    assert_eq!(continuity::snapshot(&g.db, &cfg)?.0[0]["detail"], args["value"]);
    assert_eq!(continuity::recall(&g.db, &cfg, &query)?["total"], 1);
    for (key, value) in [("reads", json!(false)), ("vision", json!(false)), ("grants", json!({"op":"ask"}))] {
        let mut restricted = cfg.clone();
        restricted[key] = value;
        assert_eq!(continuity::snapshot(&g.db, &restricted)?, (Value::Null, 0));
        assert_eq!(continuity::recall(&g.db, &restricted, &query)?["total"], 0);
        let update = json!({"name":"示例","value":"覆盖"});
        assert_eq!(continuity::learn(&g.db, &Dummy, &restricted, "b", &update)?["saved"], false);
    }
    assert_eq!(continuity::recall(&g.db, &cfg, &query)?["matches"][0]["detail"], args["value"]);
    Ok(())
}

#[test]
fn disabling_memory_or_vision_retires_snapshots_including_pending_input() -> Result<()> {
    let rt = Runtime::open(Path::new(":memory:"))?;
    for key in ["vision", "memory"] {
        let mut cfg = json!({"grants":{},"memory":true,"vision":true});
        let mut s = json!({"id":"a","events":[],"messages":[{"role":"system","content":SYSTEM}]});
        continuity::restrict(&mut s, &cfg);
        let msg = json!({"role":"user","content":"继续","context":{"memory":["旧授权"]}});
        push(&mut s, msg.clone());
        s["pending"] = json!([msg]);
        cfg[key] = json!(false);
        assert!(continuity::restrict(&mut s, &cfg));
        consume(&mut s);
        let view = rt.history(&s, &cfg, 10000, &AtomicBool::new(false), &Dummy)?;
        assert_eq!(view.len(), 3);
        assert!(view[1..].iter().all(|v| v["content"] == "继续" && v.get("context").is_none()));
        assert!(!continuity::restrict(&mut s, &cfg));
    }
    Ok(())
}

#[test]
fn memory_snapshot_has_stable_order_and_90_day_rule() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let g = rt.lock().unwrap();
    let now = continuity::now();
    memory_row(&g.db, "b-pin", "固定乙", 100, true, "preference", None);
    memory_row(&g.db, "a-pin", "固定甲", 100, true, "fact", None);
    memory_row(&g.db, "p2", "偏好二", now, false, "preference", None);
    memory_row(&g.db, "p1", "偏好一", now, false, "preference", None);
    memory_row(&g.db, "f2", "事实二", now, false, "fact", None);
    memory_row(&g.db, "f1", "事实一", now, false, "fact", None);
    memory_row(&g.db, "h2", "做法二", 1, false, "howto", Some("d2"));
    memory_row(&g.db, "h1", "做法一", 1, false, "howto", Some("d1"));
    memory_row(
        &g.db,
        "old-pref",
        "旧偏好",
        now - 91 * 86400,
        false,
        "preference",
        None,
    );
    memory_row(
        &g.db,
        "old-fact",
        "旧事实",
        now - 91 * 86400,
        false,
        "fact",
        None,
    );
    let (out, omitted) = continuity::snapshot(&g.db, &json!({"memory":true})).unwrap();
    assert_eq!(omitted, 0);
    let names: Vec<&str> = out
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["a-pin", "b-pin", "p1", "p2", "f1", "f2", "h1", "h2"]);
    let raw = out.to_string();
    assert!(!raw.contains("old-pref") && !raw.contains("old-fact"), "{raw}");
    assert!(!raw.contains("updated") && !raw.contains("source"), "{raw}");
    g.db.execute("UPDATE shared_memories SET updated=? WHERE name='p2'", params![now - 5])
        .unwrap();
    g.db.execute("UPDATE shared_memories SET updated=? WHERE name='p1'", params![now + 100])
        .unwrap();
    assert_eq!(continuity::snapshot(&g.db, &json!({"memory":true})).unwrap(), (out, omitted));
}

#[test]
fn memory_snapshot_caps_2000_and_lists_oversized_howto_by_name_and_device() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let g = rt.lock().unwrap();
    let now = continuity::now();
    memory_row(
        &g.db,
        "a-long",
        &"步".repeat(4000),
        now,
        false,
        "howto",
        Some("dev-1"),
    );
    memory_row(&g.db, "b-short", "短步骤", now, false, "howto", Some("dev-2"));
    memory_row(&g.db, "p", "偏好正文", now, false, "preference", None);
    let (out, omitted) = continuity::snapshot(&g.db, &json!({"memory":true})).unwrap();
    assert_eq!(omitted, 0);
    assert!(
        context::estimate(&out) <= 2000,
        "estimate {}",
        context::estimate(&out)
    );
    let rows = out.as_array().unwrap();
    let long = rows.iter().find(|r| r["name"] == "a-long").unwrap();
    assert_eq!(long["device"], "dev-1");
    assert!(long.get("detail").is_none(), "{long}");
    let short = rows.iter().find(|r| r["name"] == "b-short").unwrap();
    assert_eq!(short["detail"], "短步骤");
    let pref = rows.iter().find(|r| r["name"] == "p").unwrap();
    assert_eq!(pref["detail"], "偏好正文");
}

#[test]
fn recall_finds_names_and_text_ignores_90_days_and_caps_result() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let g = rt.lock().unwrap();
    let cfg = json!({"memory": true});
    let now = continuity::now();
    memory_row(
        &g.db,
        "部署步骤",
        "运行 rustup update",
        now,
        true,
        "howto",
        Some("dev"),
    );
    memory_row(
        &g.db,
        "日志位置",
        "部署时看 /var/log/app.log",
        now,
        true,
        "fact",
        None,
    );
    memory_row(&g.db, "旧部署", "旧记录部署说明", 1, false, "fact", None);
    let out = continuity::recall(&g.db, &cfg, &json!({"query":"部署"})).unwrap();
    assert_eq!(out["total"], 3);
    let matches = out["matches"].as_array().unwrap();
    assert!(matches.iter().all(|m| m["detail"].is_string()));
    assert!(matches.iter().any(|m| m["name"] == "旧部署"));
    let upper = continuity::recall(&g.db, &cfg, &json!({"query":"RUSTUP"})).unwrap();
    assert_eq!(upper["total"], 1);
    assert_eq!(upper["matches"][0]["name"], "部署步骤");
    for i in 0..20 {
        memory_row(
            &g.db,
            &format!("批量{i:02}"),
            &format!("{}needle", "长".repeat(400)),
            now,
            true,
            "fact",
            None,
        );
    }
    let many = continuity::recall(&g.db, &cfg, &json!({"query":"needle"})).unwrap();
    assert_eq!(many["total"], 20);
    assert_eq!(many["truncated"], true);
    assert!(context::estimate(&many) <= 2000);
    let kept: Vec<&str> = many["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert!(!kept.is_empty() && kept.len() < 20);
    assert!(kept.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn remember_tool_rejects_secrets_resolves_devices_and_keeps_one_row_per_name() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut host = ScriptHost::new();
    host.tools = vec![tool_def("remember")];
    host.device_ids.insert("Desk".into(), "dev-desk".into());
    host.device_ids.insert("local".into(), "dev-local".into());
    let cfg = json!({"memory":true,"model":"mock","url":"http://localhost"});
    let flag = AtomicBool::new(false);
    let attempt = |session: &str, call_id: &str, args: Value| -> Value {
        let mut s = fixture();
        s["id"] = json!(session);
        s["state"] = json!("Completed");
        rt.lock().unwrap().save(&s).unwrap();
        let call = json!({"id":call_id,"function":{"name":"remember","arguments":args.to_string()}});
        push(&mut s, json!({"role":"assistant","tool_calls":[call.clone()]}));
        rt.lock().unwrap().save(&s).unwrap();
        rt.tool_round(
            session,
            &flag,
            &cfg,
            &host,
            &host.tools(),
            vec![call],
            10000,
        )
        .unwrap();
        let s = rt.lock().unwrap().load(session).unwrap();
        tool_answer(&s, call_id)
    };
    let secret = attempt(
        "s1",
        "r1",
        json!({"name":"密钥","value":"password=abc123","kind":"fact"}),
    );
    assert!(text(&secret["error"]).contains("密钥或敏感内容"), "{secret}");
    assert_eq!(
        rt.lock()
            .unwrap()
            .db
            .query_row("SELECT count(*) FROM shared_memories", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        0
    );
    let saved = attempt(
        "s2",
        "r2",
        json!({"name":"部署","value":"部署前运行 rustup update","kind":"howto","device":"Desk"}),
    );
    assert_eq!(saved["saved"], true, "{saved}");
    let row = |name: &str| -> (String, Option<String>) {
        rt.lock()
            .unwrap()
            .db
            .query_row(
                "SELECT kind,device FROM shared_memories WHERE name=?",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    };
    assert_eq!(row("部署"), ("howto".into(), Some("dev-desk".into())));
    let updated = attempt(
        "s3",
        "r3",
        json!({"name":"部署","value":"部署前运行 rustup update","kind":"preference","device":"local"}),
    );
    assert_eq!(updated["saved"], true, "{updated}");
    assert_eq!(row("部署"), ("preference".into(), Some("dev-local".into())));
    let count: i64 = rt
        .lock()
        .unwrap()
        .db
        .query_row("SELECT count(*) FROM shared_memories WHERE name='部署'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
    let bad = attempt(
        "s4",
        "r4",
        json!({"name":"坏类型","value":"内容","kind":"weird"}),
    );
    assert!(text(&bad["error"]).contains("记忆类型无效"), "{bad}");
    let g = rt.lock().unwrap();
    let local = continuity::learn(
        &g.db,
        &Dummy,
        &cfg,
        "sess",
        &json!({"name":"本机","value":"步骤","kind":"howto","device":"local"}),
    )
    .unwrap_err()
    .to_string();
    assert!(local.contains("设备"), "{local}");
}

#[test]
fn recall_tool_is_read_only_and_memory_tools_follow_the_toggle() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    {
        let g = rt.lock().unwrap();
        memory_row(
            &g.db,
            "部署步骤",
            "运行 rustup update",
            continuity::now(),
            true,
            "howto",
            None,
        );
    }
    let mut host = ScriptHost::new();
    host.tools = vec![tool_def("recall")];
    let cfg = json!({"memory":true,"model":"mock","url":"http://localhost"});
    let mut s = fixture();
    s["id"] = json!("r");
    s["state"] = json!("Completed");
    let call = json!({"id":"q1","function":{"name":"recall","arguments":json!({"query":"rustup"}).to_string()}});
    push(&mut s, json!({"role":"assistant","tool_calls":[call.clone()]}));
    rt.lock().unwrap().save(&s).unwrap();
    rt.tool_round(
        "r",
        &AtomicBool::new(false),
        &cfg,
        &host,
        &host.tools(),
        vec![call],
        10000,
    )
    .unwrap();
    let s = rt.lock().unwrap().load("r").unwrap();
    let out = tool_answer(&s, "q1");
    assert_eq!(out["total"], 1);
    assert_eq!(out["matches"][0]["detail"], "运行 rustup update");
    assert!(s["approval"].is_null() && s["inflight"].is_null(), "{s}");
    assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    let plain = ScriptHost::new();
    let off = tools_for(&plain, &json!({"memory":false,"events":false}));
    assert!(!off
        .iter()
        .any(|t| matches!(t["function"]["name"].as_str(), Some("remember" | "recall"))));
    let on = tools_for(&plain, &json!({"memory":true,"events":false}));
    assert!(on.iter().any(|t| t["function"]["name"] == "remember"));
    assert!(on.iter().any(|t| t["function"]["name"] == "recall"));
}

#[test]
fn exited_device_id_is_preserved_without_resolving_on_list_snapshot_or_same_device_edit() {
    struct NoResolve;
    impl Host for NoResolve {
        fn tools(&self) -> Vec<Value> {
            vec![]
        }
        fn call(&self, _: &str, _: Value) -> Result<Value> {
            panic!("no external call")
        }
        fn resolve_device_id(&self, _: &str) -> Result<String> {
            bail!("设备已退出，不应再次解析")
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let g = rt.lock().unwrap();
    let cfg = json!({"memory":true});
    let host = ScriptHost::new();
    continuity::learn(
        &g.db,
        &host,
        &cfg,
        "sess",
        &json!({"name":"旧设备做法","value":"步骤","kind":"howto","device":"old-device-id"}),
    )
    .unwrap();
    let list = continuity::manage(&g.db, &cfg, &NoResolve, &json!({"op":"memory-list"})).unwrap();
    assert_eq!(list["memories"][0]["device"], "old-device-id");
    let (snapshot, omitted) = continuity::snapshot(&g.db, &json!({"memory":true})).unwrap();
    assert_eq!(omitted, 0);
    assert_eq!(snapshot[0]["device"], "old-device-id");
    let saved = continuity::manage(
        &g.db,
        &cfg,
        &NoResolve,
        &json!({"op":"memory-save","name":"旧设备做法","value":"新步骤","kind":"howto","device":"old-device-id"}),
    )
    .unwrap();
    assert_eq!(saved["memories"][0]["value"], "新步骤");
    assert_eq!(saved["memories"][0]["device"], "old-device-id");
}

#[test]
fn memories_are_shared_across_models_and_context_delta_reports_changes() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let cfg1 = json!({"memory":true,"model":"m1","url":"http://localhost","profile":"p1"});
    let cfg2 = json!({"memory":true,"model":"m2","url":"http://localhost","profile":"p2"});
    {
        let g = rt.lock().unwrap();
        continuity::manage(
            &g.db,
            &cfg1,
            &Dummy,
            &json!({"op":"memory-save","name":"部署步骤","value":"旧步骤","kind":"howto","device":"dev"}),
        )
        .unwrap();
        continuity::manage(
            &g.db,
            &cfg1,
            &Dummy,
            &json!({"op":"memory-save","name":"偏好","value":"深色","kind":"preference"}),
        )
        .unwrap();
        let situation = situation(&g.db, &fixture(), &cfg2, &Value::Null).unwrap();
        assert_eq!(situation["memory"].as_array().unwrap().len(), 2);
        let list =
            continuity::manage(&g.db, &cfg2, &Dummy, &json!({"op":"memory-list"})).unwrap();
        assert_eq!(list["memories"].as_array().unwrap().len(), 2);
    }
    let mut s = fixture();
    s["state"] = json!("Completed");
    s["messages"] = json!([{"role":"system","content":SYSTEM},{"role":"user","content":"起点"}]);
    {
        let mut g = rt.lock().unwrap();
        g.save(&s).unwrap();
        g.jobs.insert(
            "a".to_owned(),
            Active {
                cancel: Arc::new(AtomicBool::new(false)),
                draft: String::new(),
            },
        );
    }
    let append = |input: &str| {
        rt.request(
            &json!({"op":"append","session":"a","text":input}),
            Arc::new(Dummy),
            cfg2.clone(),
        )
        .unwrap();
    };
    append("第一次");
    {
        let g = rt.lock().unwrap();
        continuity::manage(
            &g.db,
            &cfg1,
            &Dummy,
            &json!({"op":"memory-save","name":"部署步骤","value":"新步骤","kind":"howto","device":"dev"}),
        )
        .unwrap();
        continuity::manage(
            &g.db,
            &cfg1,
            &Dummy,
            &json!({"op":"memory-remove","name":"偏好"}),
        )
        .unwrap();
    }
    append("第二次");
    {
        let g = rt.lock().unwrap();
        continuity::manage(
            &g.db,
            &cfg1,
            &Dummy,
            &json!({"op":"memory-remove","name":"部署步骤"}),
        )
        .unwrap();
    }
    append("第三次");
    let pending = rt.lock().unwrap().load("a").unwrap()["pending"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(pending.len(), 3);
    let first = pending[0]["context"]["memory"].to_string();
    assert!(first.contains("旧步骤") && first.contains("深色"), "{first}");
    let second = pending[1]["context"]["memory"].to_string();
    assert!(second.contains("新步骤") && !second.contains("旧步骤"), "{second}");
    assert!(!second.contains("深色"), "{second}");
    let messages = context::model_messages(&pending, "", "");
    let delta = |message: &Value| -> Value {
        let content = message["content"].as_str().unwrap();
        let (_, json) = content.split_once("【当前情况】").expect("situation suffix");
        serde_json::from_str(json).unwrap()
    };
    let d0 = delta(&messages[0]);
    assert!(d0["memory"].to_string().contains("旧步骤"), "{d0}");
    let d1 = delta(&messages[1]);
    assert!(d1["memory"].to_string().contains("新步骤"), "{d1}");
    assert!(!d1["memory"].to_string().contains("旧步骤"), "{d1}");
    let d2 = delta(&messages[2]);
    assert_eq!(d2["memory"], Value::Null);
}

#[test]
fn recall_runs_in_mixed_read_batches_without_host_call() {
    struct BatchHost {
        dealt: Mutex<Vec<String>>,
    }
    impl Host for BatchHost {
        fn tools(&self) -> Vec<Value> {
            vec![tool_def("list_devices"), tool_def("recall")]
        }
        fn preflight(&self, _: &str, args: &Value) -> Result<()> {
            ensure!(args.get("bad").is_none(), "参数无效");
            Ok(())
        }
        fn call(&self, name: &str, _: Value) -> Result<Value> {
            self.dealt.lock().unwrap().push(name.to_owned());
            ensure!(name == "list_devices", "recall 不应交给 host.call");
            Ok(json!({"devices":[{"id":"d"}]}))
        }
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    {
        let g = rt.lock().unwrap();
        let now = continuity::now();
        memory_row(&g.db, "部署步骤", "运行 rustup update", now, true, "howto", None);
        memory_row(&g.db, "日志位置", "查看 /var/log/app.log", now, true, "fact", None);
    }
    let cfg = json!({"memory":true,"model":"mock","url":"http://localhost"});
    let host = BatchHost {
        dealt: Mutex::new(Vec::new()),
    };
    let cases = [
        vec![
            json!({"id":"c1","function":{"name":"list_devices","arguments":"{}"}}),
            json!({"id":"c2","function":{"name":"recall","arguments":json!({"query":"rustup"}).to_string()}}),
        ],
        vec![
            json!({"id":"c1","function":{"name":"recall","arguments":json!({"query":"rustup"}).to_string()}}),
            json!({"id":"c2","function":{"name":"list_devices","arguments":"{}"}}),
            json!({"id":"c3","function":{"name":"recall","arguments":json!({"query":"日志"}).to_string()}}),
            json!({"id":"c4","function":{"name":"list_devices","arguments":json!({"bad":true}).to_string()}}),
        ],
    ];
    for (index, calls) in cases.into_iter().enumerate() {
        let id = format!("s{index}");
        let mut s = fixture();
        s["id"] = json!(id);
        s["state"] = json!("Completed");
        push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
        rt.lock().unwrap().save(&s).unwrap();
        rt.tool_round(
            &id,
            &AtomicBool::new(false),
            &cfg,
            &host,
            &host.tools(),
            calls.clone(),
            100000,
        )
        .unwrap();
        let s = rt.lock().unwrap().load(&id).unwrap();
        let answers: Vec<Value> = calls
            .iter()
            .map(|call| tool_answer(&s, text(&call["id"])))
            .collect();
        if index == 0 {
            assert_eq!(answers[0]["devices"].as_array().unwrap().len(), 1);
            assert_eq!(answers[1]["total"], 1);
            assert_eq!(answers[1]["matches"][0]["name"], "部署步骤");
        } else {
            assert_eq!(answers[0]["total"], 1);
            assert_eq!(answers[0]["matches"][0]["name"], "部署步骤");
            assert_eq!(answers[1]["devices"].as_array().unwrap().len(), 1);
            assert_eq!(answers[2]["total"], 1);
            assert_eq!(answers[2]["matches"][0]["name"], "日志位置");
            assert_eq!(answers[3]["status"], "not_started");
            assert!(text(&answers[3]["error"]).contains("参数无效"));
        }
    }
    let dealt = host.dealt.lock().unwrap();
    assert_eq!(dealt.iter().filter(|name| *name == "list_devices").count(), 2);
    assert!(!dealt.iter().any(|name| name == "recall"), "{dealt:?}");
}

#[test]
fn wait_for_event_task_note_updates_existing_auto_wait_detail() {
    let cfg = wake_cfg("r");
    let task = task_ref("command", "cmd1");
    let mut host = ScriptHost::new();
    host.device_names.insert("d".into(), "HY".into());
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let mut s = fixture();
    s["state"] = json!("Running");
    let auto =
        continuity::push_task_wait(&mut s, &host, &cfg, &json!({"ticket":"t1"}), &task, Some("echo hi"))
            .unwrap();
    assert_eq!(text(&auto["detail"]), "等 HY 上的后台命令结束：echo hi");
    let calls = vec![json!({"id":"w","function":{"name":"wait_for_event","arguments":json!({"kind":"task","task":task,"note":"完成后检查日志"}).to_string()}})];
    push(&mut s, json!({"role":"assistant","tool_calls":calls.clone()}));
    rt.lock().unwrap().save(&s).unwrap();
    rt.tool_round(
        "a",
        &AtomicBool::new(false),
        &cfg,
        &host,
        &[tool_def("wait_for_event")],
        calls,
        100000,
    )
    .unwrap();
    let s = rt.lock().unwrap().load("a").unwrap();
    let waits = s["waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["ticket"], auto["ticket"]);
    assert_eq!(
        text(&waits[0]["detail"]),
        "等 HY 上的后台命令结束：echo hi；完成后检查日志"
    );
    let ack = tool_answer(&s, "w");
    assert_eq!(ack["registered"], true);
    assert_eq!(ack["wait"], auto["ticket"]);
    assert_eq!(ack["detail"], waits[0]["detail"]);
}

#[test]
fn shared_sanitizer_redacts_tokens_and_keeps_ordinary_text() {
    let masked = "[已隐藏敏感内容或媒体]";
    for secret in [
        "用 sk-1234567890abcdef 调用",
        "sk-abcdefghijklmnopqrstuvwx",
        "ghp_1234567890abcdef",
        "gho_1234567890abcdef",
        "ghs_1234567890abcdef",
        "github_pat_1234567890abcdef",
        "glpat-1234567890abcdef",
        "xoxb-1234567890abcdef",
        "xoxp-1234567890abcdef",
        "AKIAABCDEFGHIJKLMNOP",
        "-----BEGIN PRIVATE KEY-----\nMIIB",
        "-----BEGIN EC PRIVATE KEY-----\nMIIB",
        "-----BEGIN ENCRYPTED PRIVATE KEY-----",
    ] {
        let mut v = json!({"name":"x","value":secret});
        trace::sanitize(&mut v);
        assert_eq!(v["value"], masked, "{secret}");
    }
    for safe in [
        "用 gh auth token 查看",
        "task-1234",
        "risk-based",
        "sk-short",
        "AKIA1234",
        "-----BEGIN CERTIFICATE-----",
    ] {
        let mut v = json!(safe);
        trace::sanitize(&mut v);
        assert_eq!(v, json!(safe), "{safe}");
    }
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let host = ScriptHost::new();
    let cfg = json!({"memory":true});
    let g = rt.lock().unwrap();
    let saved = continuity::learn(
        &g.db,
        &host,
        &cfg,
        "sess",
        &json!({"name":"说明","value":"用 gh auth token 查看；task-1234；risk-based","kind":"fact"}),
    )
    .unwrap();
    assert_eq!(saved["saved"], true);
    let error = continuity::learn(
        &g.db,
        &host,
        &cfg,
        "sess",
        &json!({"name":"密钥","value":"ghp_1234567890abcdef","kind":"fact"}),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("密钥或敏感内容"), "{error}");
}

#[test]
fn memory_snapshot_reports_omitted_count_for_recall_within_limit() {
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let g = rt.lock().unwrap();
    let now = continuity::now();
    for i in 0..15 {
        memory_row(
            &g.db,
            &format!("偏好{i:02}"),
            &"内容".repeat(200),
            now,
            false,
            "preference",
            None,
        );
    }
    let (entries, omitted) = continuity::snapshot(&g.db, &json!({"memory":true})).unwrap();
    assert!(omitted > 0);
    let entries = entries.as_array().unwrap();
    assert!(!entries.is_empty() && entries.len() + omitted == 15);
    let section = json!({
        "memory": entries,
        "memory_omitted": continuity::omitted_memory_note(omitted),
    });
    assert!(
        context::estimate(&section) <= 2000,
        "estimate {}",
        context::estimate(&section)
    );
    let cfg = json!({"memory":true});
    let context = situation(&g.db, &fixture(), &cfg, &Value::Null).unwrap();
    assert_eq!(context["memory"].as_array().unwrap().len(), entries.len());
    assert_eq!(context["memory_omitted"], continuity::omitted_memory_note(omitted));
    let hint = text(&context["memory_omitted"]);
    assert!(hint.contains(&omitted.to_string()) && hint.contains("recall"), "{hint}");
    assert_eq!(
        continuity::snapshot(&g.db, &json!({"memory":true})).unwrap(),
        (Value::Array(entries.to_vec()), omitted)
    );
    assert_eq!(
        situation(&g.db, &fixture(), &cfg, &Value::Null).unwrap(),
        context
    );
    drop(g);
    let rt = Runtime::open(Path::new(":memory:")).unwrap();
    let g = rt.lock().unwrap();
    memory_row(&g.db, "巨型偏好", &"长".repeat(4000), now, false, "preference", None);
    let (entries, omitted) = continuity::snapshot(&g.db, &json!({"memory":true})).unwrap();
    assert!(entries.is_null());
    assert_eq!(omitted, 1);
    let context = situation(&g.db, &fixture(), &cfg, &Value::Null).unwrap();
    assert!(context.get("memory").is_none(), "{context}");
    assert_eq!(context["memory_omitted"], continuity::omitted_memory_note(1));
    assert!(context::estimate(&json!({"memory_omitted":context["memory_omitted"]})) <= 2000);
}

#[test]
fn wait_descriptions_keep_cjk_latin_spacing_and_remove_cjk_spaces() {
    let mut host = ScriptHost::new();
    host.device_names.insert("d".into(), "HY".into());
    assert_eq!(
        continuity::detail(
            &json!({"kind":"task","device":"d","task":{"kind":"command"}}),
            Some(&host),
            None,
            None
        ),
        "等 HY 上的后台命令结束"
    );
    assert_eq!(
        continuity::detail(
            &json!({"kind":"task","task":{"kind":"command"}}),
            Some(&host),
            None,
            None
        ),
        "等后台命令结束"
    );
    assert_eq!(
        continuity::detail(
            &json!({"kind":"task","device":"d","task":{"kind":"codex"}}),
            Some(&host),
            None,
            None
        ),
        "等 HY 上的 Codex 任务结束"
    );
    let mut chinese = ScriptHost::new();
    chinese.device_names.insert("d".into(), "开发机".into());
    assert_eq!(
        continuity::detail(
            &json!({"kind":"online","device":"d"}),
            Some(&chinese),
            None,
            None
        ),
        "等开发机上线后继续"
    );
    assert_eq!(
        continuity::detail(
            &json!({"kind":"online","device":"d"}),
            Some(&chinese),
            None,
            Some("上线后检查")
        ),
        "等开发机上线后继续；上线后检查"
    );
    assert_eq!(
        continuity::detail(
            &json!({"kind":"agent_ready","device":"d","provider":"codex"}),
            Some(&chinese),
            None,
            None
        ),
        "等开发机的 Codex 就绪后验证会话"
    );
    assert_eq!(
        continuity::detail(
            &json!({"kind":"session","target":{"device":"d","project":"演示项目","provider":"claude"}}),
            Some(&chinese),
            None,
            None
        ),
        "跟踪开发机上「演示项目」的 Claude Code 会话"
    );
}

#[test]
fn minimum_input_fits_first_request_with_runtime_tools() {
    let cfg = json!({"window":4096});
    let required = minimum_input(&cfg, vec![]) as usize;
    let tools = inference_tools(&cfg, vec![]);
    let history = vec![json!({"role":"system","content":SYSTEM}), json!({"role":"user","content":"你好"})];
    assert!(required < 4096);
    let available = history_budget(&json!({"max_tokens":4096-required}), &tools, 4096);
    assert_eq!(available, history.iter().map(context::estimate).sum::<usize>() + 256);
    assert!(context::prepare(history, available).is_ok());
    assert!(minimum_input(&json!({"window":4096,"memory":true}), vec![]) > required as u64);
}

#[test]
fn poll_versions_and_pages_do_not_hide_old_open_sessions() -> Result<()> {
    let rt = Runtime::open(Path::new(":memory:"))?;
    let mut s = fixture();
    s["state"] = json!("WaitingUser");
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
        if i == 0 {
            other["waits"] = json!([wait_entry("old", "r", "auth", json!({"kind":"delay"}))]);
        }
        rt.lock()?.save(&other)?;
    }
    let page = request(json!({"op":"list"}))?;
    let older = request(json!({"op":"list","before":page["next"]}))?;
    assert_eq!(older["sessions"][1]["id"], "a");
    let waiting = request(json!({"op":"list","open":true,"before":page["next"]}))?;
    assert_eq!(waiting["sessions"][0]["id"], "done-0");
    assert_eq!(waiting["sessions"][0]["waiting"], 1);
    assert_eq!(waiting["sessions"][1]["id"], "a");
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
    let wait = rt.waiting()?;
    assert_eq!(wait.len(), 1);
    assert_eq!(wait[0].0, "pending");
    assert_eq!(wait[0].1["ticket"], "old");
    assert_eq!(wait[0].1["condition"], waiting["wait"]["condition"]);
    rt.note_wait_error("pending", &wait[0].1)?;
    assert_eq!(rt.waiting()?[0].1["notice"], "检查等待条件失败，正在重试");
    let get = rt.request(&json!({"op":"get","session":"a","known_version":version}), Arc::new(Dummy), Value::Null)?;
    assert_eq!(get["state"], "Paused");
    assert_ne!(get["version"], version);
    let open = rt.lock()?.list(&json!({"open":true}), &Value::Null)?;
    assert!(open["sessions"].as_array().unwrap().iter().any(|item|
        item["id"] == "broken" && item["state"] == "Paused"));
    assert!(open["sessions"].as_array().unwrap().iter().any(|item| item["id"] == "a" && item["state"] == "Paused"));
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
        &Dummy, Some((version, prepared, context::Usage::default())), &mut |_| {})?;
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
