use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use workbench_terminal_prototype::node::private_directory;
use workbench_terminal_prototype::terminal_client as terminal;

struct TerminalService(Child);

impl Drop for TerminalService {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn protocol_one_owner_keeps_its_worker_but_never_receives_a_new_start() {
    use std::{fs, net::{TcpListener, TcpStream}};
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("terminal");
    private_directory(&home).unwrap();
    let old = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = old.local_addr().unwrap();
    fs::write(home.join("server.info"), format!("{} fixture\n",address.port())).unwrap();
    fs::write(home.join("server.pid"), std::process::id().to_string()).unwrap();
    let peer = thread::spawn(move || {
        for connection in old.incoming() {
            let mut stream = connection.unwrap();
            let Ok(frame) = terminal::read_frame(&mut stream) else { break };
            let header = String::from_utf8(frame).unwrap();
            let reply = match header.split(' ').nth(1).unwrap() {
                "ping" => "+1",
                "service-info" => "-Unknown terminal command",
                "list" => "+[]",
                "process-status" if header.contains("aaaaaaaaaaaaaaaa") =>
                    r#"+{"running":true,"started":false,"pid":111}"#,
                "process-status" | "process-stop" => r#"+{"running":false,"started":false}"#,
                _ => panic!("unexpected request to old service: {header}"),
            };
            terminal::write_frame(&mut stream,reply.as_bytes()).unwrap();
        }
    });
    assert!(terminal::client(&home, "ping", "").is_ok());
    assert!(terminal::client(&home, "new", "").is_err());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_workbench-terminal"));
    cmd.env("WORKBENCH_TERMINAL_HOME", &home);
    let mut server = TerminalService(cmd.arg("serve").spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(8);
    while terminal::current(&home).is_err() {
        assert!(Instant::now() < deadline && server.0.try_wait().unwrap().is_none());
        thread::sleep(Duration::from_millis(40));
    }
    let key = "aaaaaaaaaaaaaaaa";
    for op in ["process-status", "process-start", "process-stop"] {
        let (_, bytes) = terminal::request(&home,op,key,(op=="process-start").then_some(b"duplicate")).unwrap();
        let result:Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["running"],op!="process-stop");
        if op!="process-stop" { assert_eq!(result["pid"],111); }
    }
    // A malformed new start must be rejected by this service's own parser.
    let err = terminal::request(&home,"process-start","bbbbbbbbbbbbbbbb",Some(b"bad")).unwrap_err();
    assert!(err.to_string().contains("absolute working directory"),"{err}");
    drop(server);
    drop(TcpStream::connect(address).unwrap());
    peer.join().unwrap();
}

fn rpc(home: &Path, request: &Value) -> Value {
    let mut command = Command::new(env!("CARGO_BIN_EXE_workbench"));
    command.env("WORKBENCH_TERMINAL_HOME", home).env("WEVIA_TEST_WORKER_VALUE", "a=b");
    #[cfg(windows)]
    command.env("=C:", r"C:\Windows");
    let mut child = command.arg("terminal-rpc").stdin(Stdio::piped())
        .stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(STANDARD.encode(request.to_string()).as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "terminal-rpc exited with {}", output.status);
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(text.starts_with(['\r', '\n']), request["ack"] == true, "the confirmation precedes the reply");
    let decoded = STANDARD.decode(text.trim()).unwrap();
    let reply: Value = serde_json::from_slice(&decoded).unwrap();
    assert!(reply["value"].is_object(), "{reply}");
    reply["value"].clone()
}

#[test]
fn background_worker_inherits_normal_environment_and_records_spawn_rejection() {
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join("terminal");
    private_directory(&directory).unwrap();
    let home = directory.as_path();
    let mut server = TerminalService(Command::new(env!("CARGO_BIN_EXE_workbench-terminal"))
        .arg("serve").env("WORKBENCH_TERMINAL_HOME", home)
        .env_remove("WEVIA_TEST_WORKER_VALUE").spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(8);
    while !home.join("server.info").is_file() {
        assert!(Instant::now() < deadline && server.0.try_wait().unwrap().is_none(), "terminal service did not start");
        thread::sleep(Duration::from_millis(30));
    }

    let id = "1234567890abcdef1234567890abcdef";
    let script = if cfg!(windows) {
        "[Console]::Out.Write($env:WEVIA_TEST_WORKER_VALUE)"
    } else {
        "printf '%s' \"$WEVIA_TEST_WORKER_VALUE\""
    };
    let start = json!({"op":"background-start", "request_id":id, "command":script, "cwd":home, "timeout_seconds":60});
    let first = rpc(home, &start);
    assert!(matches!(first["phase"].as_str(), Some("queued" | "running" | "complete")), "{first}");
    // One request covers the whole run and brings the end of the output.
    let ended = rpc(home, &json!({"op":"background-wait", "id":id, "seconds":60}));
    let status = ended["record"].clone();
    assert_eq!(status["phase"], "complete", "{ended}");
    assert_eq!(ended["stdout"], json!({"tail":"a=b", "bytes":3}));
    assert_eq!(status, rpc(home, &json!({"op":"background-get", "id":id})));
    assert_eq!(status["exit_code"], 0);
    assert_eq!(rpc(home, &json!({"op":"background-output", "id":id, "stream":"stdout"}))["data"], "a=b");
    assert_eq!(rpc(home, &start), status);

    let id = "abcdef1234567890abcdef1234567890";
    private_directory(&home.join("command-jobs").join(id).join("worker.log")).unwrap();
    let start = json!({"op":"background-start", "request_id":id, "command":script, "cwd":home});
    let rejected = rpc(home, &start);
    assert_eq!(rejected["phase"], "error", "{rejected}");
    assert!(rejected["exit_code"].is_null());
    assert!(rejected["message"].as_str().unwrap().starts_with("后台命令未启动："));
    assert_eq!(rpc(home, &json!({"op":"background-get", "id":id})), rejected);
    assert_eq!(rpc(home, &start), rejected);
}

#[test]
fn a_repeated_short_command_returns_the_first_result_without_running_again() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("terminal");
    private_directory(&home).unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    let wait = |seconds: u64| rpc(&home, &json!({"op":"background-wait", "id":id, "seconds":seconds}));
    assert_eq!(wait(0), json!({"missing":true}));
    let script = if cfg!(windows) {
        "Add-Content -LiteralPath runs.txt -Value x; Start-Sleep -Seconds 2; [Console]::Out.Write('结果'); exit 3"
    } else {
        "echo x >> runs.txt; sleep 2; printf 结果; exit 3"
    };
    let run = json!({"op":"run-once", "receipt":id, "ack":true, "command":script, "cwd":temp.path(), "timeout_seconds":30});
    // The second request arrives while the command is still running.
    let results: Vec<Value> = thread::scope(|scope| {
        let calls: Vec<_> = (0..2).map(|_| scope.spawn(|| rpc(&home, &run))).collect();
        calls.into_iter().map(|call| call.join().unwrap()).collect()
    });
    for result in results.iter().chain([&rpc(&home, &run)]) {
        assert_eq!((&result["exit_code"], &result["stdout"]), (&json!(3), &json!("结果")), "{result}");
    }
    assert_eq!(std::fs::read_to_string(temp.path().join("runs.txt")).unwrap().lines().count(), 1);
    // A lost reply is looked up through the ordinary task operations.
    let ended = wait(0);
    assert_eq!((&ended["record"]["exit_code"], &ended["stdout"]["tail"]), (&json!(3), &json!("结果")));
    assert_eq!(rpc(&home, &json!({"op":"background-output", "id":id, "stream":"stdout"}))["data"], "结果");
}
