use super::super::{
    arch,
    components::{self, bin, executable},
    data_home, detached, json_file, private_directory, write_json,
};
use crate::agent::transport::ChildGroup;
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, io};

pub(super) fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}
pub fn busy(v: &Value) -> bool {
    matches!(
        v["phase"].as_str(),
        Some("queued" | "running" | "checking" | "downloading" | "switching")
    )
}
pub(crate) fn output(
    cmd: &mut Command,
    timeout: u64,
    input: Option<&[u8]>,
    limit: usize,
) -> Result<Vec<u8>> {
    let mut stdout = tempfile::tempfile()?;
    let stdin = if let Some(data) = input {
        let mut f = tempfile::tempfile()?;
        f.write_all(data)?;
        f.rewind()?;
        Stdio::from(f)
    } else {
        Stdio::null()
    };
    let mut proc = ChildGroup::spawn(
        cmd.stdin(stdin)
            .stdout(stdout.try_clone()?)
            .stderr(Stdio::null()),
    )?;
    let code = proc
        .wait_for(Duration::from_secs(timeout))?
        .context("命令超时。")?;
    ensure!(code.success(), "命令执行失败。");
    stdout.seek(SeekFrom::Start(0))?;
    let mut buf = Vec::new();
    stdout.take(limit as u64).read_to_end(&mut buf)?;
    Ok(buf)
}
fn text_output(cmd: &mut Command) -> String {
    cmd.env("LC_ALL", "C");
    output(cmd, 8, None, 65_536)
        .ok()
        .map(|b| String::from_utf8_lossy(&b).trim().to_owned())
        .unwrap_or_default()
}

// cli-info runs the version probe with the provider's resolved environment
// (including an nvm Node directory when the node service lacks it in PATH).
fn provider_info(provider: &Path) -> Option<(PathBuf, String)> {
    let bytes = output(
        Command::new(provider).args(["codex-provider", "cli-info"]),
        8,
        None,
        65_536,
    )
    .ok()?;
    let (path, version) = std::str::from_utf8(&bytes).ok()?.split_once('\0')?;
    Some((PathBuf::from(path), version.trim().to_owned()))
}
fn installed_provider() -> Option<PathBuf> {
    let path = data_home()
        .ok()?
        .join("bin")
        .join(format!("workbench{}", env::consts::EXE_SUFFIX));
    path.is_file().then_some(path)
}
fn cli(app: &Path, name: &str) -> Option<PathBuf> {
    if name == "codex" {
        if let Some(provider) = installed_provider() {
            return provider_info(&provider).map(|(path, _)| path);
        }
        if let Some(value) = env::var_os("WORKBENCH_CODEX") {
            return executable(&value.to_string_lossy());
        }
    }
    if name == "rclone" {
        for d in ["tool-bin", "output/rclone"] {
            let p = app
                .join(d)
                .join(arch())
                .join(format!("rclone{}", env::consts::EXE_SUFFIX));
            if let Some(p) = executable(&p.to_string_lossy()) {
                return Some(p);
            }
        }
    }
    if name == "claude" {
        return components::claude_cli();
    }
    components::user_executable(name)
}
pub(super) fn version(app: &Path, name: &str) -> Value {
    if name == "codex" {
        if let Some(provider) = installed_provider() {
            return match provider_info(&provider) {
                Some((_, version)) => version_row(true, &version),
                None => version_row(false, ""),
            };
        }
    }
    let path = cli(app, name);
    let value = path
        .as_ref()
        .map(|p| {
            text_output(
                Command::new(p)
                    .arg("--version")
                    .env("COREPACK_ENABLE_NETWORK", "0")
                    .env("COREPACK_ENABLE_AUTO_PIN", "0")
                    .env("RUSTUP_AUTO_INSTALL", "0"),
            )
        })
        .unwrap_or_default();
    version_row(path.is_some(), &value)
}
fn version_row(installed: bool, value: &str) -> Value {
    json!({"installed":installed,"version":value.lines().next().filter(|s|!s.is_empty()).map(|s|s.chars().take(256).collect::<String>())})
}

fn folder(state: &Path, kind: &str) -> Result<PathBuf> {
    ensure!(
        matches!(kind, "power" | "codex" | "claude-code"),
        "未知管理任务。"
    );
    Ok(state.join("management-jobs").join(kind))
}
fn read_status(dir: &Path) -> Value {
    json_file(&dir.join("status.json")).unwrap_or_else(|_| json!({"phase":"idle"}))
}
fn lock(dir: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("operation.lock"))
}
fn fresh(v: &Value) -> bool {
    v["phase"] == "queued" && now() - v["created"].as_f64().unwrap_or(0.) < 30.
}
pub fn job_status(state: &Path, kind: &str) -> Result<Value> {
    let dir = folder(state, kind)?;
    let mut row = read_status(&dir);
    if !busy(&row) || fresh(&row) {
        return Ok(row);
    }
    let file = lock(&dir)?;
    match file.try_lock() {
        Ok(()) => {
            row = read_status(&dir);
            if busy(&row) && !fresh(&row) {
                row["phase"] = "error".into();
                row["message"] = "任务已中断或节点已重新启动，请核对实际状态。".into();
            }
        }
        Err(std::fs::TryLockError::WouldBlock) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(row)
}
fn power(action: &str) -> Result<Command> {
    ensure!(
        matches!(action, "shutdown" | "reboot" | "sleep"),
        "未知电源操作。"
    );
    #[cfg(target_os = "linux")]
    let args = vec![
        "systemctl",
        "--no-ask-password",
        match action {
            "shutdown" => "poweroff",
            "reboot" => "reboot",
            _ => "suspend",
        },
    ];
    #[cfg(target_os = "macos")]
    let args = if action == "sleep" {
        vec!["/usr/bin/pmset", "sleepnow"]
    } else {
        vec![
            "/sbin/shutdown",
            if action == "shutdown" { "-h" } else { "-r" },
            "now",
        ]
    };
    #[cfg(windows)]
    let args = if action == "sleep" {
        vec!["powershell.exe","-NoProfile","-NonInteractive","-Command",
        "Add-Type -AssemblyName System.Windows.Forms; if (-not [System.Windows.Forms.Application]::SetSuspendState([System.Windows.Forms.PowerState]::Suspend,$false,$false)) { exit 1 }"]
    } else {
        vec![
            "shutdown.exe",
            if action == "shutdown" { "/s" } else { "/r" },
            "/t",
            "0",
        ]
    };
    let mut cmd = Command::new(executable(args[0]).context("目标系统缺少电源管理命令。")?);
    cmd.args(&args[1..]);
    Ok(cmd)
}
pub(super) fn supported_power() -> Vec<&'static str> {
    ["shutdown", "reboot", "sleep"]
        .into_iter()
        .filter(|a| power(a).is_ok())
        .collect()
}
fn agent(app: &Path, kind: &str, action: &str) -> Result<Command> {
    if kind == "claude-code" && action == "install-sdk" {
        ensure!(components::claude_cli().is_some(), "请先安装 Claude Code。");
        return components::sdk_command(app, "install");
    }
    ensure!(
        matches!(kind, "codex" | "claude-code") && matches!(action, "install" | "update"),
        "未知 Agent 或安装操作。"
    );
    let path = cli(app, if kind == "codex" { "codex" } else { "claude" });
    match (action, path.as_ref()) {
        ("update", None) => bail!("尚未安装该 Agent。"),
        ("install", Some(_)) => bail!("Agent 已安装，请使用更新。"),
        ("update", Some(p)) if kind == "claude-code" => {
            #[cfg(windows)]
            ensure!(!p.ancestors().nth(3).is_some_and(|dir| dir.ends_with("claude-code")),
                "内置 CLI 由 Claude 桌面版管理，请更新桌面应用。");
            let mut c = Command::new(p);
            c.arg("update");
            return Ok(c);
        }
        _ => {}
    }
    let npm = cli(app, "npm").context("目标账户没有 npm，无法通过 npm 安装或更新。")?;
    let package = if kind == "codex" {
        "@openai/codex"
    } else {
        "@anthropic-ai/claude-code"
    };
    if let Some(p) = path.filter(|_| kind == "codex" && action == "update") {
        let root = text_output(Command::new(&npm).args(["root", "--global"]));
        ensure!(!root.is_empty(), "无法识别 npm 全局安装。");
        let root = Path::new(&root);
        let dir = root.join(package);
        let manifest = json_file(&dir.join("package.json"))?;
        let entry = manifest["bin"]["codex"]
            .as_str()
            .or(manifest["bin"].as_str())
            .filter(|s| !s.is_empty())
            .context("npm 全局包没有 Codex 入口。")?;
        let resolved = dunce::canonicalize(p)?;
        let matches = dunce::canonicalize(dir.join(entry)).is_ok_and(|v| v == resolved)
            || (cfg!(windows)
                && root
                    .parent()
                    .and_then(|p| dunce::canonicalize(p.join("codex.cmd")).ok())
                    .as_ref()
                    == Some(&resolved));
        ensure!(
            matches,
            "此节点使用的 Codex 不属于当前 npm 全局安装，请通过原安装渠道更新。"
        );
    }
    let mut cmd = Command::new(npm);
    cmd.args(["install", "--global", &format!("{package}@latest")]);
    Ok(cmd)
}
fn fixed_command(app: &Path, kind: &str, op: &str) -> Result<Command> {
    if kind == "power" {
        power(op)
    } else {
        agent(app, kind, op)
    }
}
pub fn start_job(app: &Path, state: &Path, kind: &str, action: &str,
    finished: impl FnOnce() + Send + 'static) -> Result<Value> {
    fixed_command(app, kind, action)?;
    let dir = folder(state, kind)?;
    private_directory(&dir)?;
    let mut key = [0; 16];
    getrandom::getrandom(&mut key).map_err(|e| anyhow!("{e}"))?;
    let id: String = key.iter().map(|b| format!("{b:02x}")).collect();
    let lock = lock(&dir)?;
    lock.try_lock().context("该管理任务正在执行。")?;
    let old = read_status(&dir);
    ensure!(!fresh(&old), "该管理任务正在执行。");
    let mut row = json!({"id":id,"action":action,"phase":"queued","created":now()});
    // A task reader can see the new ID as soon as status.json is published.
    // Replace the previous task's log before exposing this receipt.
    let log = File::create(dir.join("job.log"))?;
    write_json(&dir.join("status.json"), &row)?;
    let launched = (|| -> Result<std::process::Child> {
        let mut cmd = Command::new(bin(app, "workbench")?);
        cmd.arg("manage-job")
            .arg(app)
            .arg(state)
            .args([kind, &id, action])
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        detached(&mut cmd);
        Ok(cmd.spawn()?)
    })();
    match launched {
        Ok(mut child) => {
            std::thread::spawn(move || {
                if child.wait().is_ok() { finished(); }
            });
        }
        Err(e) => {
            row["phase"] = "error".into();
            row["message"] = e.to_string().into();
            write_json(&dir.join("status.json"), &row)?;
            return Err(e);
        }
    }
    Ok(json!({"accepted":true,"job":id}))
}
pub fn run_job(app: &Path, state: &Path, kind: &str, id: &str, action: &str) -> Result<()> {
    let dir = folder(state, kind)?;
    let lock = lock(&dir)?;
    // The parent holds this lock across spawn, then releases as it returns.
    // Matching the queued identity also makes duplicate worker starts harmless.
    lock.lock()?;
    let mut row = read_status(&dir);
    if row["id"] != id || row["phase"] != "queued" || row["action"] != action {
        return Ok(());
    }
    row["phase"] = "running".into();
    write_json(&dir.join("status.json"), &row)?;
    let result = (|| -> Result<()> {
        if kind == "power" {
            std::thread::sleep(Duration::from_secs(2));
        }
        let mut cmd = fixed_command(app, kind, action)?;
        cmd.stdin(Stdio::null());
        let mut child = ChildGroup::spawn(&mut cmd)?;
        let code = child
            .wait_for(Duration::from_secs(if kind == "power" { 45 } else { 600 }))?
            .context("管理任务超时。")?;
        ensure!(code.success(), "管理命令失败：{code}");
        if kind == "power" {
            row["message"] = "系统命令已返回成功。".into();
        } else {
            let info = version(app, if kind == "codex" { "codex" } else { "claude" });
            ensure!(
                info["installed"] == true && info["version"].is_string(),
                "安装命令已结束，但节点未找到可运行的 CLI；请检查目标账户 PATH。"
            );
            row["version"] = info["version"].clone();
            if action == "install-sdk" {
                ensure!(components::sdk_status(app)["ready"] == true, "Claude Agent SDK 复检失败。");
                row["message"] = "Claude Agent SDK 已安装并验证。".into();
            }
        }
        Ok(())
    })();
    if let Err(e) = result {
        let detail: String = e.to_string().chars().take(500).collect();
        eprintln!("{detail}");
        row["phase"] = "error".into();
        row["message"] = detail.into();
    } else {
        row["phase"] = "complete".into();
    }
    write_json(&dir.join("status.json"), &row)
}
pub(super) fn network_interfaces() -> String {
    #[cfg(windows)] let args=vec!["powershell.exe","-NoProfile","-NonInteractive","-Command","[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); Get-NetIPAddress | Select-Object InterfaceAlias,IPAddress,PrefixLength | Format-Table -AutoSize | Out-String -Width 200"];
    #[cfg(not(windows))]
    let args = if cfg!(target_os = "linux") && executable("ip").is_some() {
        vec!["ip", "-brief", "address"]
    } else {
        vec!["ifconfig"]
    };
    text_output(Command::new(args[0]).args(&args[1..]))
        .chars()
        .take(16000)
        .collect()
}
