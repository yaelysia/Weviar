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

struct TerminalService(Child);

impl Drop for TerminalService {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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
    let decoded = STANDARD.decode(String::from_utf8(output.stdout).unwrap().trim()).unwrap();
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
    let start = json!({"op":"background-start", "request_id":id, "command":script, "cwd":home, "timeout_seconds":10});
    let first = rpc(home, &start);
    assert!(matches!(first["phase"].as_str(), Some("queued" | "running" | "complete")), "{first}");
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        let status = rpc(home, &json!({"op":"background-get", "id":id}));
        if !matches!(status["phase"].as_str(), Some("queued" | "running")) {
            break status;
        }
        assert!(Instant::now() < deadline, "{status}");
        thread::sleep(Duration::from_millis(40));
    };
    assert_eq!(status["phase"], "complete", "{status}");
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
