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
fn fixture() -> Value {
    json!({"id":"a","title":"测试","state":"WaitingModel","messages":[{"role":"user","content":"query"}],"events":[]})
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
