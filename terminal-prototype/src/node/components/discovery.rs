//! The idle node checks cached CLI credentials and the dashboard's health in
//! process. Python starts only to restore a verified user's optional adapter.
use super::{bin, executable, home, install_binary};
use crate::{agent::transport::ChildGroup, capabilities};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{Read, Seek},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime},
};

pub fn claude_cli() -> Option<PathBuf> {
    let home = home().ok()?;
    if let Some(raw) = env::var_os("WEVIA_CLAUDE_CLI").filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        let path = p.strip_prefix("~").map(|s| home.join(s)).unwrap_or(p);
        return executable(&path.to_string_lossy());
    }
    executable("claude").or_else(|| {
        let mut paths = vec![home
            .join(".local/bin")
            .join(format!("claude{}", env::consts::EXE_SUFFIX))];
        if cfg!(windows) {
            paths.push(
                PathBuf::from(env::var_os("APPDATA").unwrap_or(home.into())).join("npm/claude.cmd"),
            );
        } else {
            paths.extend([
                "/opt/homebrew/bin/claude".into(),
                "/usr/local/bin/claude".into(),
            ]);
        }
        paths
            .into_iter()
            .find_map(|p| executable(&p.to_string_lossy()))
    }).or_else(|| {
        #[cfg(windows)]
        if let Some(root) = env::var_os("LOCALAPPDATA").map(PathBuf::from).filter(|p| p.is_absolute()) {
            return desktop_cli(&root);
        }
        None
    })
}

// Desktop installs each CLI update under a new version and payload directory.
// Only consider completed installs, never recursively search the user's profile.
#[cfg(any(windows, test))]
fn desktop_cli(root: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    for app in ["Claude-3p", "Claude"] {
        for version in fs::read_dir(root.join(app).join("claude-code")).into_iter().flatten().flatten() {
            let name = version.file_name();
            let Some(name) = name.to_str() else {continue};
            let Some(parts) = name.split('.').map(|s| s.parse::<u32>().ok()).collect::<Option<Vec<_>>>() else {continue};
            if parts.len() != 3 || !version.file_type().is_ok_and(|t| t.is_dir()) {continue}
            for entry in fs::read_dir(version.path()).into_iter().flatten().flatten() {
                let dir = entry.path();
                let hash = entry.file_name();
                let Some(hash) = hash.to_str() else {continue};
                if hash.len()!=12 || !entry.file_type().is_ok_and(|t| t.is_dir()) {continue}
                let marker = dir.join(".verified");
                if !fs::symlink_metadata(&marker).is_ok_and(|m|m.is_file() && (64..=66).contains(&m.len())) {continue}
                let Ok(mark) = fs::read_to_string(marker) else {continue};
                let mark = mark.trim();
                if mark.len()!=64 || !mark.starts_with(hash) || !mark.bytes().all(|b| b.is_ascii_hexdigit()) {continue}
                let path = dir.join("claude.exe");
                if let Ok(meta) = fs::symlink_metadata(&path) {
                    if meta.is_file() && meta.len() > 0 {
                        candidates.push((parts.clone(), meta.modified().ok(), path));
                    }
                }
            }
        }
    }
    candidates.into_iter().max().map(|(_,_,path)| path)
}

fn registered(config: &Path, url: &str) -> Result<bool> {
    let raw = match fs::read(config) {
        Ok(bytes) => bytes,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    let value: Value = serde_json::from_slice(raw.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&raw))?;
    ensure!(value.is_object(), "Claude Code 用户配置格式无效。");
    let Some(servers) = value.get("mcpServers") else {return Ok(false)};
    ensure!(servers.is_object(), "Claude Code MCP 配置格式无效。");
    let Some(server) = servers.get("wevia") else {return Ok(false)};
    ensure!(server == &json!({"type":"http","url":url}), "Claude Code 已有不同的 wevia MCP 配置，已保留原配置。");
    Ok(true)
}

pub(super) fn ensure_mcp(port: u16) -> Result<()> {
    let config = env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty())
        .map(PathBuf::from).unwrap_or(home()?).join(".claude.json");
    let url = format!("http://127.0.0.1:{port}/mcp");
    if registered(&config, &url)? {return Ok(())}
    let cli = claude_cli().context("未找到 Claude Code CLI，未注册织域 MCP。")?;
    let result = query(&cli, &["mcp","add","--scope","user","--transport","http","wevia",&url]);
    // A concurrent registration or a timed-out CLI may already have committed.
    if registered(&config, &url)? {return Ok(())}
    result?;
    anyhow::bail!("未能确认 Claude Code 用户级织域 MCP 注册，请检查 CLI 和配置目录。")
}
pub fn claude_state(node: &Path) -> Result<PathBuf> {
    let path = env::var_os("WEVIA_CLAUDE_STATE")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or(
            node.parent()
                .context("状态目录无效。")?
                .join("claude-console"),
        );
    Ok(dunce::canonicalize(&path).or_else(|_| std::path::absolute(&path))?)
}

#[derive(Eq, PartialEq)]
struct Fingerprint(PathBuf, Option<(SystemTime, u64, u64)>);
impl Fingerprint {
    fn read(p: &Path) -> Self {
        let info = fs::metadata(p).ok().and_then(|m| {
            #[cfg(unix)]
            let id = std::os::unix::fs::MetadataExt::ino(&m);
            #[cfg(windows)]
            let id = std::os::windows::fs::MetadataExt::creation_time(&m);
            Some((m.modified().ok()?, m.len(), id))
        });
        Self(p.to_owned(), info)
    }
}
#[derive(Default)]
struct Cache {
    version: Option<(Fingerprint, String)>,
    login: Option<(Fingerprint, Instant, bool)>,
}

fn query(cli: &Path, args: &[&str]) -> Result<(Option<i32>, Vec<u8>)> {
    let mut file = tempfile::tempfile()?;
    let mut child = ChildGroup::spawn(
        Command::new(cli)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(file.try_clone()?),
    )?;
    let status = child
        .wait_for(Duration::from_secs(8))?
        .context("Claude CLI 检测超过 8 秒。")?;
    ensure!(
        file.metadata()?.len() <= 1 << 20,
        "Claude CLI 返回的数据过大。"
    );
    file.rewind()?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    Ok((status.code(), data))
}
fn authorized(code: Option<i32>, data: &[u8]) -> Result<bool> {
    let value: Value =
        serde_json::from_slice(data).context("Claude Code 没有返回可识别的登录状态。")?;
    match (code, value["loggedIn"].as_bool()) {
        (Some(0), Some(v)) => Ok(v),
        (Some(1), Some(false)) => Ok(false),
        _ => anyhow::bail!("请在该设备上运行 claude auth status 核对。"),
    }
}
impl Cache {
    fn account(&mut self, cli: &Path, config: &Path, force: bool) -> Result<(String, bool)> {
        let identity = Fingerprint::read(cli);
        if force
            || self
                .version
                .as_ref()
                .is_none_or(|(key, _)| *key != identity)
        {
            self.login = None;
            self.version = None;
            let (code, raw) = query(cli, &["--version"])?;
            let first = String::from_utf8_lossy(&raw)
                .trim()
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(100)
                .collect::<String>();
            ensure!(
                code == Some(0) && !first.is_empty(),
                "请检查该账户的 Claude Code 安装。"
            );
            self.version = Some((identity, first));
        }
        let credentials = Fingerprint::read(&config.join(".credentials.json"));
        if force
            || self.login.as_ref().is_none_or(|(key, at, _)| {
                *key != credentials || at.elapsed() >= Duration::from_secs(300)
            })
        {
            self.login = None;
            let (code, raw) = query(cli, &["auth", "status"])?;
            self.login = Some((credentials, Instant::now(), authorized(code, &raw)?));
        }
        Ok((
            self.version.as_ref().unwrap().1.clone(),
            self.login.as_ref().unwrap().2,
        ))
    }
}
fn report(label: &str, message: &str) -> Value {
    json!({"label":label,"message":message,"ready":false})
}

fn console_python(app: &Path) -> Option<PathBuf> {
    let embedded = app.join("runtime/python.exe");
    if cfg!(windows) && embedded.is_file() { Some(embedded) }
    else { executable(if cfg!(windows) { "python.exe" } else { "python3" }) }
}

pub(crate) fn sdk_command(app: &Path, op: &str) -> Result<Command> {
    let mut cmd = Command::new(console_python(app).context("找不到 Claude 控制台 Python")?);
    cmd.args(["-B","-X","utf8"]).arg(app.join("wevia_sdk.py")).arg(op);
    Ok(cmd)
}

pub(crate) fn sdk_status(app: &Path) -> Value {
    sdk_command(app, "probe").and_then(|mut cmd| super::super::update::output(&mut cmd, 10, 4096))
        .ok().and_then(|data| serde_json::from_slice(&data).ok())
        .unwrap_or_else(|| json!({"ready":false,"installable":false}))
}

pub fn claude(app: &Path, state: &Path, force: bool) -> Result<Value> {
    let mut report = discover(app, state, force)?;
    if report["native_history"] == true {
        report["sdk"] = json!({"ready":true,"installable":false});
    } else if report["native_history"] == false && !force {
        // Reuse dashboard health on idle probes. Agent management does a
        // separate interpreter check before offering to install anything.
        let missing = home()?.join(".local/share/claude-workbench/sdk").try_exists().is_ok_and(|v| !v);
        report["sdk"] = json!({"ready":false,"installable":missing});
    } else if claude_cli().is_some() {
        report["sdk"] = sdk_status(app);
    }
    Ok(report)
}

fn discover(app: &Path, state: &Path, force: bool) -> Result<Value> {
    let Some(cli) = claude_cli() else {
        return Ok(report(
            "未找到 Claude Code",
            "请在节点服务使用的用户账户中安装 CLI，或配置 WEVIA_CLAUDE_CLI。",
        ));
    };
    let config = env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or(home()?.join(".claude"));
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    let info = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .account(&cli, &config, force);
    let version = match info {
        Ok((v, true)) => v,
        Ok((_, false)) => {
            return Ok(report(
                "Claude Code 待登录",
                "请在节点服务使用的用户账户中完成登录。",
            ))
        }
        Err(e) => return Ok(report("Claude Code 检测失败", &e.to_string())),
    };
    let console_state = claude_state(state)?;
    let release = super::super::version(app)?;
    let def =
        capabilities::definition(capabilities::CLAUDE).context("找不到 Claude Code 能力定义。")?;
    if let Ok(health) = crate::console::health(&console_state,Duration::from_secs(2)) {
        {
            let owner = super::super::manage::account_name()?;
            if health["app"] != def["application"]
                || health["owner"] != owner
                || (!health["state"].is_null()
                    && health["state"].as_str() != console_state.to_str())
            {
                return Ok(report(
                    "Claude Code 控制台端口已占用",
                    "该端口由其他账户、状态目录或程序使用。",
                ));
            }
            if health["version"] == release
                && health["root"].as_str() == app.to_str()
                && health["state"].as_str() == console_state.to_str()
                && health["codex_owner_port"].as_u64() == Some(u64::from(super::super::LocalNode::configured_port()?))
            {
                let mut result=if health["native_history"] == true {
                    json!({"label":"Claude Code 可用","message":version,"ready":true,"native_history":true})
                } else {
                    json!({"label":"Claude Code 可用 · 原生历史受限","message":format!("{version}。可新建和继续织域已管理的会话，读取外部历史需要在控制台 Python 中安装 claude-agent-sdk。"),"ready":true,"native_history":false})
                };
                for flag in ["native_rename","native_fork","extended_operations","github_watch_operations","agent_panel"] {
                    result[flag]=json!(health[flag]==true);
                }
                return Ok(result);
            }
        }
    }
    let Some(python) = console_python(app) else {
        return Ok(report(
            "缺少 Claude 适配运行时",
            "本机 Claude Code 适配需要 Python。",
        ));
    };
    let managed = state.join("managed").join(format!(
        "workbench-terminal-{release}{}",
        env::consts::EXE_SUFFIX
    ));
    if !managed.is_file() {
        install_binary(&bin(app, "workbench-terminal")?, &managed)?;
    }
    let mut cmd = Command::new(python);
    cmd.args(["-B", "-X", "utf8"])
        .arg(app.join("wevia_claude.py"))
        .arg(console_state)
        .arg(managed)
        .arg("--node-state")
        .arg(state)
        .arg(format!("--verified-version={version}"))
        .env("WEVIA_CLAUDE_CLI", cli)
        .env("WEVIA_CODEX_OWNER", "1");
    let result = super::super::update::output(&mut cmd, 40, 1 << 20)
        .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?));
    Ok(result.unwrap_or_else(|e| report("Claude Code 控制台检测失败", &e.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn desktop_cli_prefers_latest_complete_version() {
        let root = tempfile::tempdir().unwrap();
        let install = |app: &str, version: &str, complete: bool| {
            let dir = root.path().join(app).join("claude-code").join(version).join("0123456789ab");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("claude.exe");
            fs::write(&path, b"fixture").unwrap();
            if complete {
                fs::write(dir.join(".verified"), format!("0123456789ab{}", "0".repeat(52))).unwrap();
            }
            path
        };
        install("Claude", "2.1.9", true);
        let newest = install("Claude-3p", "2.1.10", true);
        install("Claude-3p", "2.1.11", false);
        assert_eq!(desktop_cli(root.path()), Some(newest));
    }

    #[test]
    fn user_mcp_distinguishes_missing_matching_and_conflicting() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        let url = "http://127.0.0.1:18769/mcp";
        assert!(!registered(&path,url).unwrap());
        fs::write(&path, br#"{"mcpServers":{"other":{}}}"#).unwrap();
        assert!(!registered(&path,url).unwrap());
        fs::write(&path, json!({"mcpServers":{"wevia":{"type":"http","url":url}}}).to_string()).unwrap();
        assert!(registered(&path,url).unwrap());
        assert!(registered(&path,"http://127.0.0.1:9999/mcp").is_err());
        fs::write(&path, b"{").unwrap();
        assert!(registered(&path,url).is_err());
    }
    #[test]
    fn login_requires_an_explicit_boolean_and_consistent_exit_status() {
        assert!(authorized(Some(0), br#"{"loggedIn":true,"provider":"fixture"}"#).unwrap());
        assert!(!authorized(Some(1), br#"{"loggedIn":false}"#).unwrap());
        assert!(authorized(Some(1), br#"{"loggedIn":true}"#).is_err());
        assert!(authorized(Some(0), br#"{"loggedIn":"false"}"#).is_err());
        assert!(authorized(Some(2), br#"{"loggedIn":false}"#).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn cache_tracks_cli_identity_credentials_expiry_and_manual_refresh() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("cli");
        let log = dir.path().join("calls");
        fs::write(&cli,format!("#!/bin/sh\necho \"$1\" >> '{}'\nif [ \"$1\" = --version ]; then echo 'third party CLI'; else echo '{{\"loggedIn\":true}}'; fi\n",log.display())).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let mut cache = Cache::default();
        let check = |cache: &mut Cache, force: bool| {
            assert_eq!(
                cache.account(&cli, dir.path(), force).unwrap(),
                ("third party CLI".into(), true)
            );
            fs::read_to_string(&log).unwrap().lines().count()
        };
        assert_eq!(check(&mut cache, false), 2);
        assert_eq!(check(&mut cache, false), 2);
        fs::write(dir.path().join(".credentials.json"), "{}").unwrap();
        assert_eq!(check(&mut cache, false), 3);
        cache.login.as_mut().unwrap().1 = Instant::now() - Duration::from_secs(300);
        assert_eq!(check(&mut cache, false), 4);
        assert_eq!(check(&mut cache, true), 6);
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(&cli)
            .unwrap()
            .write_all(b"# changed\n")
            .unwrap();
        assert_eq!(check(&mut cache, false), 8);
    }
}
