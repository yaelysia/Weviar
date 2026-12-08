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
    })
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

pub fn claude(app: &Path, state: &Path, force: bool) -> Result<Value> {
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
    static HTTP: OnceLock<ureq::Agent> = OnceLock::new();
    let client = HTTP.get_or_init(|| {
        ureq::AgentBuilder::new()
            .try_proxy_from_env(false)
            .redirects(0)
            .timeout(Duration::from_millis(500))
            .build()
    });
    let url = format!(
        "http://127.0.0.1:{}/health",
        def["port"].as_u64().context("能力端口无效。")?
    );
    if let Ok(res) = client.get(&url).call() {
        if (200..300).contains(&res.status()) {
            let health = serde_json::from_reader::<_, Value>(res.into_reader().take(64 << 10))
                .unwrap_or(Value::Null);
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
                for flag in ["native_rename","native_fork","extended_operations","github_watch_operations"] {
                    result[flag]=json!(health[flag]==true);
                }
                return Ok(result);
            }
        }
    }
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
