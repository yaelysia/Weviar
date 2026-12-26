use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

fn identity() -> Value {
    json!(["device-a", "member", "incarnation", "demo"])
}
fn project_row() -> Value {
    json!({"name":"demo","id":"workspace"})
}
fn claude_page() -> Value {
    json!({"sessions":[{"phase":"working","session_ref":{"device":"device-a","owner_account":"demo","id":"native","session":"session-1"}}]})
}
#[test]
fn match_only_active_project_jobs_and_pin_session_owner() {
    let task =
        json!({"kind":"codex","owner_device":"device-a","owner_account":"demo","id":"codex_1"});
    let mut rows = vec![];
    let page = json!({"tasks":[{"task":task,"record":{"project_binding":{"id":"workspace"}},"phase":"running"},
        {"task":task,"record":{"project_binding":{"id":"other"}},"phase":"running"}],"next_cursor":100});
    let coverage = collect(&page, "codex", &project_row(), &identity(), &mut rows).unwrap();
    assert_eq!(coverage["complete"], false);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["task"], task);
    let mut bad = claude_page();
    bad["sessions"][0]["session_ref"]["owner_account"] = json!("wrong");
    assert!(collect(&bad, "claude", &project_row(), &identity(), &mut rows).is_err());
}

#[test]
fn watch_skips_unchanged_snapshots_and_ignores_unrelated_content() {
    let c = json!({"trigger":"progress","target":{"phase":"working","cursor":3,"session_ref":{"session":"session-1"}}});
    let mut live = json!({"phase":"working","session_id":"session-1","revision":3,"partial":"private","tools":[{"name":"Read","detail":"private"}]});
    let summary = live_summary(&live, &c["target"]).unwrap();
    assert!(!summary.to_string().contains("private"));
    assert!(triggered(&c, summary).unwrap().is_none());
    live["revision"] = json!(4);
    assert_eq!(
        triggered(&c, live_summary(&live, &c["target"]).unwrap())
            .unwrap()
            .unwrap()["finding"],
        "progress_changed"
    );
    live["pending"] = json!([{"details":"private"}]);
    assert_eq!(
        triggered(&c, live_summary(&live, &c["target"]).unwrap())
            .unwrap()
            .unwrap()["finding"],
        "waiting_input"
    );
    live["session_id"] = json!("different");
    assert!(live_summary(&live, &c["target"]).is_err());
}

#[test]
fn session_tools_require_persistent_grants() {
    let mut policy = Policy::default();
    policy.events = true;
    for k in [
        "device.directory.list",
        "project.workspace.list",
        "project.agent.sessions",
    ] {
        policy.grants.insert(k.into(), "allow".into());
    }
    policy
        .grants
        .insert("agent.claude.state".into(), "ask".into());
    assert_eq!(policy.session_tools().len(), 1);
    policy
        .grants
        .insert("agent.claude.state".into(), "allow".into());
    assert_eq!(policy.session_tools().len(), 2);
    assert!(!policy.can_watch("codex"));
}

// Explicit opt-in. Use the configured provider with production tool schemas, no device
// access, no forwarding of user history, and an in-memory session and memory database.
struct Replay {
    policy: Policy,
    finished: AtomicBool,
    checked: AtomicBool,
    idle: bool,
}
impl Host for Replay {
    fn validate_image(&self, url: &str) -> Result<()> {
        capabilities::validate_image_url(url)
    }
    fn tools(&self) -> Vec<Value> {
        self.policy.tools()
    }
    fn environment(&self) -> Value {
        json!({"online_sample":[{"name":"Desk","origin":true},{"name":"east-vps","origin":false},{"name":"west-vps","origin":false}],"events":true})
    }
    fn access(&self, name: &str, _: &Value) -> Access {
        if matches!(
            name,
            "list_devices" | "list_projects" | "find_sessions" | "inspect_agent"
        ) {
            Access::Read
        } else {
            Access::Deny
        }
    }
    fn call(&self, name: &str, a: Value) -> Result<Value> {
        let devices = json!([{"name":"east-vps","id":"device-a","reachable":true},{"name":"west-vps","id":"device-b","reachable":true}]);
        match name {
            "list_devices" => return Ok(json!({"devices":devices})),
            "list_projects" => return Ok(json!({"projects":[project_row()]})),
            "inspect_agent" if self.policy.can_inspect(name) => {
                return Ok(json!({"finding":"session_list_read","sessions_on_page":1}))
            }
            "find_sessions" => {}
            _ => bail!("本次只读场景不提供其他业务数据"),
        }
        let project = project_row();
        ensure!(
            a["project"]
                .as_str()
                .is_some_and(|p| p.eq_ignore_ascii_case("demo") || p == "workspace"),
            "未知项目"
        );
        if !a["device"].is_string() {
            return Ok(json!({"project_id":"workspace","devices":devices}));
        }
        let row = diagnostics::target(
            devices.as_array().unwrap(),
            a["device"].as_str().unwrap(),
            true,
        )?;
        ensure!(row["id"] == "device-a", "所选设备没有活动会话");
        let mut rows = vec![];
        self.checked.store(true, Ordering::Release);
        let mut page = claude_page();
        if self.idle {
            page["sessions"][0]["phase"] = json!("idle")
        }
        let claude = collect(&page, "claude", &project, &identity(), &mut rows)?;
        let codex = collect(
            &json!({"tasks":[]}),
            "codex",
            &project,
            &identity(),
            &mut rows,
        )?;
        if !self.idle {
            rows[0]["summary"] = live_summary(
                &json!({"session_id":"session-1","phase":"working","revision":3,"tools":[{"name":"Test","status":"running"}]}),
                &rows[0],
            )?;
            rows[0]["watchable"] = json!(true);
        }
        Ok(view(
            &row,
            &project,
            rows,
            json!({"claude":claude,"codex":codex}),
        ))
    }
    fn bind_condition(&self, v: &Value) -> Result<Value> {
        ensure!(
            v["kind"] == "session" && v["target"]["session_ref"]["session"] == "session-1",
            "未选中原会话"
        );
        let mut c = v.clone();
        c["identity"] = identity();
        Ok(c)
    }
    fn condition(&self, c: &Value) -> Result<Option<Value>> {
        let end = self.finished.load(Ordering::Acquire);
        triggered(
            c,
            json!({"phase":if end{"idle"}else{"working"},"cursor":if end{4}else{3}}),
        )
    }
}

#[test]
#[ignore = "真实 API 会计费，须显式指定本机配置"]
fn configured_provider_picture() -> Result<()> {
    // A synthetic 192 x 112 split-colour PNG, with no metadata or text.
    let url="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAMAAAABwCAIAAADHdOglAAACL0lEQVR4nO3NsQ0AIAAEod9/ad3AlitM6NnZvgf95+m/Tv95+q/Tf57+6/Sfp/86/efpv07/efqv03+e/uv0n6f/Ov3n6b9O/3n6r9N/nv7r9J+n/zr95+m/Tv95+q/Tf57+6/Sfp/86/efpv07/efqv03+e/uv0n6f/Ov3n6b9O/3n6r9N/nv7r9J+n/zr95+m/Tv95+q/Tf57+6/Sfp/86/efpv07/efqv03+e/uv0n6f/Ov3n6b9O/3n6r9N/nv7r9J+n/zr95+m/Tv95+q/Tf57+6/Sfp/86/efpv07/efqv03+e/uv0n6f/Ov3n6b9O/3n6r9N/nv7r9J+n/zr95+m/Tv95+q/Tf57+6/Sfp/86/efpv07/efqv03+e/uv0n6f/Ov3n6b9O/3n6r9N/nv7r9J+n/zr95+m/Tv95+q/Tf57+6/Sfp/86/efpv07/efqv03+e/uv0n6f/Ov3n6b9O/3n6r9N/nv7r9J+n/zr95+m/Tv95+q/Tf57+6/Sfp/86/efpv07/efqv03+e/uv0n6f/Ov3n6b9O/3n6r9N/nv7r9J+n/zr95+m/Tv95+q/Tf57+6/Sfp/86/efpv07/efqv03+e/uv0n6f/Ov3n6b9O/3n6r9N/nv7r9J+n/zr95+m/Tv95+q/Tf57+6/Sfp/86/efpv07/efqv03+e/uv0n6f/Ov3n6b9O/3n6r9N/nv7r9J+n/zr95+m/Tv95+q/Tf57+6/RfdwGPH7DeD1MizAAAAABJRU5ErkJggg==";
    let path = std::env::var_os("WEVIA_AI_EVAL_SETTINGS").context("未指定测试配置")?;
    let settings = settings::Settings::load(std::path::Path::new(&path))?;
    let mut cfg = settings.selected().context("缺少配置")?.config(true)?;
    ensure!(
        cfg["vision"] == true && cfg["remote_only"] != true,
        "本机未启用图片"
    );
    cfg["max_tokens"] = json!(1024);
    cfg["window"] = json!(16384);
    cfg["turn_budget"] = json!({"calls":1,"extra":0,"tokens":10000});
    let host = Arc::new(Replay {
        policy: Policy::default(),
        finished: AtomicBool::new(false),
        checked: AtomicBool::new(false),
        idle: true,
    });
    let rt = Assistant::open(std::path::Path::new(":memory:"))?;
    let id=rt.request(&json!({"op":"start","text":"请按从左到右的顺序说出图中两个色块的颜色，只回答两个颜色名。","inline_images":[url]}),host.clone(),cfg.clone())?["id"].clone();
    for _ in 0..1000 {
        let view = rt.request(&json!({"op":"get","session":id}), host.clone(), Value::Null)?;
        if view["state"] == "Completed" || view["state"] == "Paused" {
            let reply = view["events"].as_array().unwrap().last().unwrap()["text"]
                .as_str()
                .unwrap_or_default();
            let correct = reply
                .find('红')
                .zip(reply.find('蓝'))
                .is_some_and(|(red, blue)| red < blue);
            println!(
                "state={} attempts={} tokens={} correct={correct}",
                view["state"], view["budget"]["attempts"], view["budget"]["tokens"]
            );
            ensure!(
                view["state"] == "Completed" && correct,
                "模型未正确识别色块"
            );
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }
    bail!("图片验证超时")
}

#[test]
#[ignore = "真实 API 会计费，须显式指定本机配置"]
fn configured_provider_session_replay() -> Result<()> {
    let path = std::env::var_os("WEVIA_AI_EVAL_SETTINGS").context("未指定测试配置")?;
    let settings = settings::Settings::load(std::path::Path::new(&path))?;
    let profile = settings.selected().context("缺少配置")?;
    let policy = Policy::from_profile(profile);
    ensure!(
        policy.can_watch("claude") && policy.allowed_read("task.record.list"),
        "当前权限不足"
    );
    let mut cfg = profile.config(true)?;
    ensure!(cfg["remote_only"] != true, "评测需要本机已配置的模型");
    cfg["window"] = json!(32768);
    cfg["max_tokens"] = json!(2048);
    cfg["turn_budget"] = json!({"calls":8,"extra":0,"tokens":80000});
    let model = cfg["model"].clone();
    let rt = Assistant::open(std::path::Path::new(":memory:"))?;
    let idle = std::env::var("WEVIA_AI_EVAL_CASE").as_deref() == Ok("idle");
    let host = Arc::new(Replay {
        policy,
        finished: AtomicBool::new(false),
        checked: AtomicBool::new(false),
        idle,
    });
    let request = |q: Value| rt.request(&q, host.clone(), cfg.clone());
    let id = request(json!({"op":"start","text":"帮我跟踪 VPS 上 demo 项目正在运行的会话"}))?["id"]
        .clone();
    request(json!({"op":"append","session":id,"text":"东边的 east-vps"}))?;
    let poll = || -> Result<Value> {
        for _ in 0..1500 {
            let s = request(json!({"op":"get","session":id}))?;
            if !matches!(
                s["state"].as_str(),
                Some("Running" | "WaitingModel" | "WaitingTool")
            ) {
                println!("model={model} state={} calls={} attempts={} tokens={} estimated={} tools={} waits={}",s["state"],s["budget"]["calls"],s["budget"]["attempts"],s["budget"]["tokens"],s["budget"]["estimated"],s["activity"],s["waits"].as_array().map_or(0,Vec::len));
                for e in s["events"].as_array().unwrap() {
                    if e["kind"] == "tool" || e["kind"] == "assistant" {
                        println!(
                            "{}",
                            e["text"]
                                .as_str()
                                .unwrap_or_default()
                                .chars()
                                .take(220)
                                .collect::<String>()
                        );
                    }
                }
                return Ok(s);
            }
            thread::sleep(Duration::from_millis(100));
        }
        bail!("评测超时")
    };
    let s = poll()?;
    ensure!(
        host.checked.load(Ordering::Acquire),
        "未核实正确的项目和设备"
    );
    if idle {
        ensure!(
            s["state"] == "Completed"
                && s["waits"].as_array().is_some_and(Vec::is_empty)
                && s["events"].as_array().unwrap().iter().any(|e| e["text"]
                    .as_str()
                    .is_some_and(|x| x.starts_with("find_sessions · 已返回"))),
            "未核实空闲状态或错误地登记了等待"
        );
        return Ok(());
    }
    ensure!(
        s["state"] == "Completed"
            && s["waits"].as_array().is_some_and(|w| w.len() == 1)
            && s["waits"][0]["condition"]["kind"] == "session",
        "未建立实际会话等待"
    );
    let wait = s["waits"][0].clone();
    rt.wake(id.as_str().unwrap(), &wait, host.clone(), cfg.clone())?;
    let still = request(json!({"op":"get","session":id}))?;
    ensure!(
        still["state"] == "Completed"
            && still["waits"].as_array().is_some_and(|w| w.len() == 1)
            && still["budget"] == s["budget"],
        "静默等待产生新请求"
    );
    host.finished.store(true, Ordering::Release);
    rt.wake(id.as_str().unwrap(), &wait, host.clone(), cfg.clone())?;
    let end = poll()?;
    ensure!(
        end["state"] == "Completed" && end["waits"].as_array().is_some_and(Vec::is_empty),
        "未正确报告终态"
    );
    Ok(())
}
