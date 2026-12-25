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
    rt.tool_round("a", &flag, &json!({}), &host, &host.tools(), calls, 2000)
        .unwrap();
    assert_eq!(host.0.load(Ordering::SeqCst), 1);
    let mut s = rt.lock().unwrap().load("a").unwrap();
    assert_eq!(s["messages"][2]["tool_call_id"], "x");
    assert_eq!(s["messages"][3]["tool_call_id"], "y");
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
    let more: Value = serde_json::from_str(text(&s["messages"][5]["content"])).unwrap();
    assert_eq!(more["next"], 200);
    assert_eq!(
        text(&more["text"]),
        original.chars().take(200).collect::<String>()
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
    assert_eq!(host.0.load(Ordering::SeqCst), 1);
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
        fn preflight(&self, id: &str, params: &Value, _: bool) -> Result<()> {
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
        fn preflight(&self, id: &str, params: &Value, _: bool) -> Result<()> {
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
    let view = context::prepare(&history, 10000).unwrap();
    assert_eq!(view["messages"], json!(history));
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
    let view = context::prepare(&history, initial - 200).unwrap();
    assert_eq!(view["compacted"], true);
    let replaced: Value =
        serde_json::from_str(text(&view["messages"][1]["content"])).unwrap();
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
    let body = (0..30).map(|_| format!("needle{}", "x".repeat(100))).collect::<Vec<_>>().join("");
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
    assert!(context::estimate(&out) <= 500, "estimate {}", context::estimate(&out));
}
