//! Install the independent terminal and CLI. Python is used only to discover
//! and start the optional Claude SDK dashboard when a Claude CLI is present.
use super::{
    arch, data_home, private_directory,
    transport::{atomic, quiet},
    write_json,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub fn home() -> Result<PathBuf> {
    env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .context("找不到用户主目录。")
}
pub fn bin(app: &Path, name: &str) -> Result<PathBuf> {
    let name = format!("{name}{}", env::consts::EXE_SUFFIX);
    ["terminal-bin", "output/terminal"]
        .iter()
        .map(|d| app.join(d).join(arch()).join(&name))
        .find(|p| p.is_file())
        .context("节点包缺少此平台的组件。")
}
pub fn executable(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    let check = |path: PathBuf| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            path.metadata()
                .ok()
                .is_some_and(|st| st.is_file() && st.permissions().mode() & 0o111 != 0)
                .then_some(path)
        }
        #[cfg(windows)]
        {
            path.is_file().then_some(path)
        }
    };
    if p.components().count() > 1 {
        return check(p.to_owned());
    }
    for folder in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        for suffix in if cfg!(windows) {
            &["", ".exe", ".cmd", ".bat"][..]
        } else {
            &[""][..]
        } {
            if let Some(path) = check(folder.join(format!("{name}{suffix}"))) {
                return Some(path);
            }
        }
    }
    None
}

pub fn install_binary(source: &Path, to: &Path) -> Result<()> {
    let data = fs::read(source)?;
    if executable(to.to_str().unwrap_or_default()).is_none()
        || fs::read(to).ok().as_deref() != Some(&data)
    {
        private_directory(to.parent().context("安装目录缺失。")?)?;
        atomic(to, &data, true)?;
    }
    Ok(())
}
fn cli(state: &Path) -> PathBuf {
    state
        .join("agent-bin")
        .join(format!("workbench{}", env::consts::EXE_SUFFIX))
}
pub fn terminal_program() -> Result<PathBuf> {
    Ok(data_home()?
        .join("terminal")
        .join(format!("workbench-terminal{}", env::consts::EXE_SUFFIX)))
}
pub fn invocation(state: &Path) -> String {
    let c = cli(state);
    let s = c.to_string_lossy();
    if cfg!(windows) {
        format!("& '{}'", s.replace('\'', "''"))
    } else {
        shell_words::quote(&s).into_owned()
    }
}
fn skill(agent: &str) -> Result<PathBuf> {
    Ok(home()?
        .join(match agent {
            "codex" => ".agents",
            "claude-code" => ".claude",
            _ => bail!("请选择 Claude Code 或 Codex。"),
        })
        .join("skills/workbench-remote/SKILL.md"))
}
const MARKER: &str = "<!-- Managed by Claude Workbench -->";

pub fn managed_skills(state: &Path) -> Vec<String> {
    let prefix = format!("{} ", invocation(state));
    ["claude-code", "codex"]
        .into_iter()
        .filter(|a| {
            skill(a)
                .ok()
                .and_then(|p| fs::read_to_string(p).ok())
                .is_some_and(|v| v.contains(MARKER) && v.lines().any(|l| l.starts_with(&prefix)))
        })
        .map(str::to_owned)
        .collect()
}

pub fn install_skill(app: &Path, state: &Path, agent: &str) -> Result<Value> {
    let path = skill(agent)?;
    let template = fs::read_to_string(app.join("skills/workbench-remote/SKILL.md"))?;
    let previous = match fs::read_to_string(&path) {
        Ok(s) => Some(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    ensure!(
        previous.as_ref().is_none_or(|s| s.contains(MARKER)),
        "已存在同名 Skill，请保留或重命名后再接入：{}",
        path.display()
    );
    let text = template.replace("__WORKBENCH_COMMAND__", &invocation(state));
    if previous
        .as_deref()
        .map(|s| s.trim_start_matches('\u{feff}'))
        != Some(&text)
    {
        private_directory(path.parent().unwrap())?;
        atomic(&path, text.as_bytes(), false)?;
    }
    Ok(json!({"accepted":true,"skill":path}))
}

pub fn install_cli(app: &Path, state: &Path, port: u16) -> Result<()> {
    let source = bin(app, "workbench")?;
    let target = cli(state);
    install_binary(&source, &target)?;
    install_binary(
        &source,
        &data_home()?.join("bin").join(source.file_name().unwrap()),
    )?;
    let binding = data_home()?.join(format!("node-cli-{port}.json"));
    let value = json!({"command":dunce::canonicalize(target)?});
    if super::json_file(&binding).ok().as_ref() != Some(&value) {
        write_json(&binding, &value)?;
    }
    for agent in managed_skills(state) {
        install_skill(app, state, &agent)?;
    }
    Ok(())
}
pub fn ensure_terminal(app: &Path) -> Result<()> {
    let cmd = terminal_program()?;
    if let Err(err) = install_binary(&bin(app, "workbench-terminal")?, &cmd) {
        if !cfg!(windows)
            || !cmd.is_file()
            || !err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
        {
            return Err(err);
        }
    }
    super::update::output(Command::new(cmd).arg("ensure"), 6, 65536)?;
    Ok(())
}
pub fn terminal_ready() -> bool {
    terminal_program().ok().is_some_and(|cmd| {
        cmd.is_file() && super::update::output(Command::new(cmd).arg("ping"), 3, 65536).is_ok()
    })
}
pub fn show_argv(command: &[String]) -> String {
    if cfg!(windows) {
        format!(
            "& {}",
            command
                .iter()
                .map(|a| format!("'{}'", a.replace('\'', "''")))
                .collect::<Vec<_>>()
                .join(" ")
        )
    } else {
        shell_words::join(command)
    }
}
pub fn open_terminal(command: &[String]) -> Result<Value> {
    let display = show_argv(command);
    let mut launched = false;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
        let mut session = 0;
        if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if session != 0 {
            Command::new(&command[0])
                .args(&command[1..])
                .creation_flags(0x10)
                .spawn()?;
            launched = true;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let script="on run argv\n tell application \"Terminal\"\n do script item 1 of argv\n activate\n end tell\nend run";
        let mut cmd = Command::new("osascript");
        cmd.args(["-e", script, &display]);
        super::detached(&mut cmd);
        cmd.stdout(Stdio::null())
            .stderr(Stdio::null())
            .stdin(Stdio::null())
            .spawn()?;
        launched = true;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if env::var_os("DISPLAY").is_some() || env::var_os("WAYLAND_DISPLAY").is_some() {
        for (name, flag) in [
            ("x-terminal-emulator", "-e"),
            ("gnome-terminal", "--"),
            ("konsole", "-e"),
            ("xterm", "-e"),
        ] {
            if let Some(bin) = executable(name) {
                let mut cmd = Command::new(bin);
                cmd.arg(flag).args(command);
                super::detached(&mut cmd);
                cmd.stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .stdin(Stdio::null())
                    .spawn()?;
                launched = true;
                break;
            }
        }
    }
    Ok(json!({"accepted":true,"launched":launched,"ssh_command":display}))
}

pub fn terminal_command(command: &[String], op: &str) -> Result<Value> {
    if op == "attach" {
        return open_terminal(command);
    }
    ensure!(
        !command.is_empty() && matches!(op, "list" | "new" | "close"),
        "终端操作无效。"
    );
    let data = super::update::output(Command::new(&command[0]).args(&command[1..]), 30, 4 << 20)?;
    if op == "close" {
        return Ok(json!({"accepted":true}));
    }
    let value: Value = serde_json::from_slice(&data)?;
    Ok(if op == "list" {
        json!({"sessions":value})
    } else {
        json!({"session":value})
    })
}

pub fn claude(app: &Path, state: &Path) -> Result<Value> {
    let report = |label: &str, msg: &str| json!({"label":label,"message":msg,"ready":false});
    let home = home()?;
    let cli = if let Some(p) = env::var_os("WEVIA_CLAUDE_CLI") {
        executable(&p.to_string_lossy())
    } else {
        executable("claude").or_else(|| {
            [
                home.join(".local/bin").join(if cfg!(windows) {
                    "claude.exe"
                } else {
                    "claude"
                }),
                PathBuf::from("/opt/homebrew/bin/claude"),
                PathBuf::from("/usr/local/bin/claude"),
                env::var_os("APPDATA")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.clone())
                    .join("npm/claude.cmd"),
            ]
            .into_iter()
            .find(|p| executable(&p.to_string_lossy()).is_some())
        })
    };
    let Some(cli) = cli else {
        return Ok(report(
            "未找到 Claude Code",
            "请在节点服务使用的用户账户中安装 CLI，或配置 WEVIA_CLAUDE_CLI。",
        ));
    };
    let python = if cfg!(windows) && app.join("runtime/python.exe").is_file() {
        Some(app.join("runtime/python.exe"))
    } else {
        executable(if cfg!(windows) {
            "python.exe"
        } else {
            "python3"
        })
    };
    let Some(python) = python else {
        return Ok(report(
            "缺少 Claude 适配运行时",
            "本机 Claude Code 适配需要 Python。",
        ));
    };
    let managed = state.join("managed").join(format!(
        "workbench-terminal-{}{}",
        super::version(app)?,
        env::consts::EXE_SUFFIX
    ));
    if !managed.is_file() {
        install_binary(&bin(app, "workbench-terminal")?, &managed)?;
    }
    let mut cmd = Command::new(python);
    cmd.args(["-B", "-X", "utf8"])
        .arg(app.join("wevia_claude.py"))
        .arg(
            state
                .parent()
                .context("状态目录无效")?
                .join("claude-console"),
        )
        .arg(managed)
        .arg("--node-state")
        .arg(state)
        .env("WEVIA_CLAUDE_CLI", cli);
    Ok(serde_json::from_slice(&super::update::output(
        quiet(&mut cmd),
        55,
        1 << 20,
    )?)?)
}
