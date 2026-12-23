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
