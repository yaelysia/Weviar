//! Rclone CLI and isolated, authenticated read-only RC client pool.
use crate::agent::transport::ChildGroup;
use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

pub type Env = BTreeMap<String, String>;
const REPLY: u64 = 8 * 1024 * 1024;

pub(crate) fn packaged(app: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let arch = crate::node::arch();
    ["tool-bin", "output/rclone"]
        .into_iter()
        .map(move |folder| app.join(folder).join(&arch).join(PROGRAM))
}

const PROGRAM: &str = if cfg!(windows) {
    "rclone.exe"
} else {
    "rclone"
};

pub fn program(app: &Path) -> Option<PathBuf> {
    packaged(app).find(|p| executable(p, true)).or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|p| p.join(PROGRAM))
            .find(|p| executable(p, false))
    })
}

#[cfg(unix)]
fn executable(path: &Path, packaged: bool) -> bool {
    use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};
    let Ok(meta) = path.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(name) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let can_run = || unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 };
    if can_run() {
        return true;
    }
    packaged
        && std::fs::set_permissions(
            path,
            std::fs::Permissions::from_mode(meta.permissions().mode() | 0o100),
        )
        .is_ok()
        && can_run()
}

#[cfg(windows)]
fn executable(path: &Path, _packaged: bool) -> bool {
    path.is_file()
}

pub fn token() -> Result<String> {
    Ok(weviar_core::identity::random_hex::<16>()?)
}

// Only convert the terminal arguments returned by the authenticated peer lookup.
pub(super) fn transfer_ssh(mut argv: Vec<String>) -> Result<Vec<String>> {
    let target = argv.pop().context("缺少 SSH 目标。")?;
    ensure!(argv.pop().as_deref() == Some("-tt"), "SSH 参数无效。");
    argv.extend(["-T".into(), "-o".into(), "StrictHostKeyChecking=yes".into(), target]);
    Ok(argv)
}

pub(super) fn ssh_setting(args: &[String]) -> String {
    let mut result = String::with_capacity(args.iter().map(|s| s.len() + 3).sum());
    for arg in args {
        if !result.is_empty() { result.push(' '); }
        result.push('"');
        for part in arg.split_inclusive('"') {
            result.push_str(part);
            if part.ends_with('"') { result.push('"'); }
        }
        result.push('"');
    }
    result
}

// The cached REALPATH session must match the exact Rclone command.
pub(crate) fn sftp_command(ssh: Vec<String>) -> Result<String> {
    Ok(ssh_setting(&transfer_ssh(ssh)?))
}

pub fn cli(program: &Path, op: &str, paths: &[&str], flags: &[&str]) -> Vec<String> {
    let mut args = Vec::<String>::with_capacity(6 + flags.len() + paths.len());
    args.extend([
        program.to_string_lossy().into_owned(),
        op.into(),
        "--ask-password=false".into(),
        "--contimeout=15s".into(),
        "--timeout=60s".into(),
    ]);
    args.extend(flags.iter().map(|s| s.to_string()));
    args.push("--".into());
    args.extend(paths.iter().map(|s| s.to_string()));
    args
}

fn base_cmd(program: &Path, env: &Env) -> Command {
    let mut cmd = Command::new(program);
    cmd.envs(env).stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    cmd
}

fn query_timeout(env: &Env) -> Duration {
    if env.keys().any(|key| key.starts_with("RCLONE_CONFIG_WEVIA_") && key.ends_with("_SSH")) {
        return Duration::from_secs(crate::node::mesh_gateway::SSH_PROBE_TIMEOUT_SECS);
    }
    Duration::from_secs(50)
}

pub fn query(program: &Path, env: &Env, op: &str, paths: &[&str], flags: &[&str]) -> Result<File> {
    query_with_timeout(program, env, op, paths, flags, query_timeout(env))
}

fn query_with_timeout(
    program: &Path, env: &Env, op: &str, paths: &[&str], flags: &[&str],
    timeout: Duration,
) -> Result<File> {
    let mut out = tempfile::tempfile()?;
    let mut err = tempfile::tempfile()?;
    let args = cli(program, op, paths, flags);
    let mut process = ChildGroup::spawn(
        base_cmd(program, env)
            .args(&args[1..])
            .stdout(out.try_clone()?)
            .stderr(err.try_clone()?),
    )?;
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = process.wait_for(Duration::ZERO)? {
            if !status.success() {
                let len = err.seek(SeekFrom::End(0))?;
                err.seek(SeekFrom::Start(len.saturating_sub(32768)))?;
                let mut bytes = Vec::new();
                err.take(32768).read_to_end(&mut bytes)?;
                bail!(
                    "{}",
                    super::transfer::failure_bytes(&bytes)["message"]
                        .as_str()
                        .unwrap_or("Rclone 执行失败。")
                );
            }
            break;
        }
        if Instant::now() >= deadline {
            // The owned group also ends SSH and its ProxyCommand on return.
            bail!("读取存储超时，请检查设备连接后重试。");
        }
        thread::sleep(Duration::from_millis(5));
    }
    out.rewind()?;
    Ok(out)
}

pub fn valid_remote(s: &str) -> bool {
    !s.is_empty()
        && s.as_bytes()[0].is_ascii()
        && (s.as_bytes()[0].is_ascii_alphanumeric() || s.starts_with('_'))
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._@+-".contains(&b))
}

pub fn pool_allowed(env: &Env) -> bool {
    standard_options::<false>(env)
}

// The relevant prefixes are ASCII even when a process key is not UTF-8.
pub(super) fn standard_options<const CHECK_LOCAL: bool>(env: &Env) -> bool {
    const LOCAL: &[u8] = b"RCLONE_CONFIG_LOCAL_";
    let allowed = |k: &[u8]| {
        (!k.starts_with(b"RCLONE_") || k == b"RCLONE_CONFIG" || k.starts_with(b"RCLONE_CONFIG_"))
            && !(CHECK_LOCAL && k.get(..LOCAL.len()).is_some_and(|p| p.eq_ignore_ascii_case(LOCAL)))
    };
    env.keys().all(|k| allowed(k.as_bytes())) && std::env::vars_os().all(|(k, _)| allowed(k.as_encoded_bytes()))
}

// Segmented copies and archive helpers cannot reproduce inherited remote overrides.
pub(super) fn helper_allowed() -> bool {
    std::env::vars_os().all(|(key, _)| {
        let key = key.as_encoded_bytes();
        !key.starts_with(b"RCLONE_") || key == b"RCLONE_CONFIG"
    })
}

pub fn stamp(path: &Path) -> std::io::Result<String> {
    let m = path.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(format!(
            "{}:{}:{}:{}:{}:{}:{}:{}",
            m.dev(),
            m.ino(),
            m.ctime(),
            m.ctime_nsec(),
            m.mtime(),
            m.mtime_nsec(),
            m.len(),
            m.mode()
        ))
    }
    #[cfg(windows)]
    {
        use std::hash::{DefaultHasher, Hash, Hasher};
        use std::os::windows::fs::MetadataExt;
        let mut hash = DefaultHasher::new();
        same_file::Handle::from_path(path)?.hash(&mut hash);
        // On WSL the synthesized creation time can change on first open or
        // enumeration. Retain the file ID, write time, length and attributes.
        let wsl=path.to_str().and_then(super::dispatch::wsl_share).is_some();
        Ok(format!(
            "{}:{}:{}:{}:{}",
            hash.finish(),
            if wsl {0} else {m.creation_time()},
            m.last_write_time(),
            m.file_size(),
            m.file_attributes()
        ))
    }
}

type ConfigVars = BTreeMap<std::ffi::OsString, std::ffi::OsString>;

fn config_vars(env: &Env) -> ConfigVars {
    std::env::vars_os().chain(env.iter().map(|(k, v)| (k.into(), v.into()))).collect()
}

fn config_paths(program: Option<&Path>, vars: &ConfigVars) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    if let Some(explicit) = vars.get(std::ffi::OsStr::new("RCLONE_CONFIG")) {
        if !explicit.is_empty() {
            paths.push(PathBuf::from(explicit));
        }
    } else {
        if let Some(program) = program {
            paths.push(program.canonicalize().ok()?.with_file_name("rclone.conf"));
        }
        for key in ["APPDATA", "XDG_CONFIG_HOME"] {
            if key != "APPDATA" || cfg!(windows) {
                if let Some(v) = vars
                    .get(std::ffi::OsStr::new(key))
                    .filter(|v| !v.is_empty())
                {
                    paths.push(PathBuf::from(v).join("rclone/rclone.conf"));
                }
            }
        }
        if let Some(home) = std::env::home_dir() {
            paths.extend([
                home.join(".config/rclone/rclone.conf"),
                home.join(".rclone.conf"),
            ]);
        }
        paths.push(".rclone.conf".into());
    }
    Some(paths)
}

pub(super) fn no_config_without_program(env: &Env) -> bool {
    let vars = config_vars(env);
    config_paths(None, &vars).is_some_and(|paths| paths.into_iter().all(|path| {
        match path.metadata() {
            // An absent or empty config cannot change local name encoding.
            Ok(meta) => meta.is_file() && meta.len() == 0,
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
    }))
}

pub fn config_key(program: &Path, env: &Env) -> Option<String> {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    let mut add = |v: &[u8]| {
        digest.update((v.len() as u64).to_be_bytes());
        digest.update(v);
    };
    add(program.as_os_str().as_encoded_bytes());
    let vars = config_vars(env);
    let paths = config_paths(Some(program), &vars)?;
    for path in paths {
        add(path.as_os_str().as_encoded_bytes());
        match stamp(&path) {
            Ok(s) => add(s.as_bytes()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => add(b"absent"),
            Err(_) => return None,
        }
    }
    for (k, v) in vars {
        add(k.as_encoded_bytes());
        add(v.as_encoded_bytes());
    }
    Some(format!("{:x}", digest.finalize()))
}

pub fn remotes(program: &Path, env: &Env) -> Result<Vec<String>> {
    let mut names = String::new();
    query(program, env, "listremotes", &[], &[])?.read_to_string(&mut names)?;
    Ok(names
        .lines()
        .filter_map(|line| line.strip_suffix(':'))
        .filter(|s| valid_remote(s))
        .map(str::to_owned)
        .collect())
}

pub(super) fn listing_path(argument: &str, windows: bool) -> Option<(String, String)> {
    let (alias, path) = argument.split_once(':')?;
    if path.starts_with("//") || path == ".." || path.starts_with("../") {
        return None;
    }
    if windows
        && path.len() >= 4
        && path.as_bytes()[0] == b'/'
        && path.as_bytes()[1].is_ascii_alphabetic()
        && path.as_bytes().get(2..4) == Some(b":/")
    {
        return Some((format!("{alias}:{}", &path[..4]), path[4..].into()));
    }
    let (root, rest) = path.strip_prefix('/').map_or(("", path), |s| ("/", s));
    Some((format!("{alias}:{root}"), rest.into()))
}

// A valid resource witness is 32 ASCII hex bytes. Read one extra byte
// to reject longer objects, without letting a changed witness grow the reply.
pub(super) const PROOF_READ_LIMIT: u64 = 33;

pub(super) fn proof_params(argument: &str, windows: bool) -> Option<Value> {
    let (fs, remote) = listing_path(argument, windows)?;
    if remote.is_empty() {
        return None;
    }
    Some(json!({"fs":fs,"remote":remote,"count":PROOF_READ_LIMIT,"maxSize":PROOF_READ_LIMIT}))
}

// An RC reader belongs to exactly one source and connection identity. Its
// negative cache goes away when the worker is retired or the identity changes.
#[derive(Default)]
struct LargeListings(std::collections::VecDeque<(Value,Instant)>);

impl LargeListings {
    fn remember(&mut self,params:&Value,now:Instant){
        if self.0.len()>=64 {self.0.pop_front();}
        self.0.push_back((params.clone(),now+Duration::from_secs(90)));
    }

    fn contains(&mut self,params:&Value,now:Instant)->bool{
        self.0.retain(|(_,expires)| *expires>now);
        self.0.iter().any(|(key,_)|key==params)
    }
}

struct Reader {
    large_listings: Mutex<LargeListings>,
    child: Mutex<Option<ChildGroup>>,
    ready: Mutex<mpsc::Receiver<u16>>,
    port: OnceLock<Option<u16>>,
    auth: String,
    http: ureq::Agent,
}
impl Reader {
    fn open(program: &Path, env: &Env) -> Result<Self> {
        let password = token()? + &token()?;
        let auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("wevia:{password}"))
        );
        let mut cmd = base_cmd(program, env);
        let mut child = ChildGroup::spawn(
            cmd.args([
                "rcd",
                "--rc-addr=127.0.0.1:0",
                "--rc-user=wevia",
                "--rc-no-auth=false",
                "--ask-password=false",
                "--contimeout=15s",
                "--timeout=60s",
                "--sftp-idle-timeout=3m",
                "--fs-cache-expire-duration=3m",
                "--log-level=NOTICE",
                "--use-json-log",
            ])
            .env("RCLONE_RC_PASS", password)
            .stdout(Stdio::null())
            .stderr(Stdio::piped()),
        )?;
        let stderr = child.inner().stderr.take().context("Rclone log missing")?;
        let (send, recv) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut send = Some(send);
            for line in BufReader::new(stderr)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if let Some(port) = line
                    .split_once("Serving remote control on http://127.0.0.1:")
                    .and_then(|(_, v)| v.split_once('/'))
                    .and_then(|(v, _)| v.parse::<u16>().ok())
                {
                    if let Some(tx) = send.take() {
                        let _ = tx.send(port);
                    }
                }
            }
        });
        let http = ureq::AgentBuilder::new()
            .try_proxy_from_env(false)
            .redirects(0)
            .timeout(query_timeout(env))
            .build();
        Ok(Self {
            large_listings: Mutex::default(),
            child: Mutex::new(Some(child)),
            ready: Mutex::new(recv),
            port: OnceLock::new(),
            auth,
            http,
        })
    }
    fn alive(&self) -> bool {
        self.child
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
            .is_some_and(|child| child.wait_for(Duration::ZERO).is_ok_and(|s| s.is_none()))
    }
    fn close(&self) {
        let child = self.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(child);
    }
}
impl Drop for Reader {
    fn drop(&mut self) {
        self.close();
    }
}

#[derive(Default)]
struct Workers {
    closed: bool,
    cache: HashMap<String, (String, Instant, Arc<Reader>)>,
    failures: HashMap<String, (String, Instant)>,
}

#[derive(Default)]
pub struct Pool {
    workers: Mutex<Workers>,
}
impl Pool {
    pub fn forget(&self, source: &str) {
        let mut w = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, r)) = w.cache.remove(source) {
            r.close();
        }
        w.failures.remove(source);
    }
    pub fn reap(&self) {
        let mut w = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        w.cache.retain(|_, (_, used, r)| {
            r.alive() && (Arc::strong_count(r) > 1 || used.elapsed() < Duration::from_secs(120))
        });
        w.failures.retain(|_, (_, t)| *t > Instant::now());
    }
    pub fn close(&self) {
        let mut w = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        w.closed = true;
        for (_, (_, _, reader)) in w.cache.drain() {
            reader.close();
        }
        w.failures.clear();
    }
    pub fn call(
        &self,
        source: &str,
        identity: &str,
        program: &Path,
        env: &Env,
        operation: &str,
        params: &Value,
    ) -> Result<Option<Value>> {
        ensure!(
            matches!(operation, "list" | "about" | "fsinfo" | "stat" | "getfile"),
            "未知存储读取操作。"
        );
        ensure!(operation != "getfile" || (
            params["count"].as_u64() == Some(PROOF_READ_LIMIT)
            && params["maxSize"].as_u64() == Some(PROOF_READ_LIMIT)
        ), "资源证明读取上限无效。");
        let reader = {
            let now = Instant::now();
            let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            if workers.closed {
                return Ok(None);
            }
            workers.cache.retain(|_, (_, used, r)| {
                r.alive() && (Arc::strong_count(r) > 1 || used.elapsed() < Duration::from_secs(120))
            });
            workers.failures.retain(|_, (_, expires)| *expires > now);
            if workers
                .cache
                .get(source)
                .is_some_and(|(id, _, _)| id != identity)
            {
                if let Some((_, _, r)) = workers.cache.remove(source) {
                    r.close();
                }
            }
            if workers
                .failures
                .get(source)
                .is_some_and(|(id, _)| id == identity)
            {
                return Ok(None);
            }
            if let Some((_, used, r)) = workers.cache.get_mut(source) {
                *used = now;
                Arc::clone(r)
            } else {
                if workers.cache.len() >= 6 {
                    let victim = workers
                        .cache
                        .iter()
                        .filter(|(_, (_, _, r))| Arc::strong_count(r) == 1)
                        .min_by_key(|(_, (_, used, _))| *used)
                        .map(|(k, _)| k.clone());
                    match victim {
                        Some(k) => {
                            workers.cache.remove(&k);
                        }
                        None => return Ok(None),
                    }
                }
                let Ok(r) = Reader::open(program, env) else {
                    workers.failures.insert(
                        source.into(),
                        (identity.into(), now + Duration::from_secs(30)),
                    );
                    return Ok(None);
                };
                let r = Arc::new(r);
                workers
                    .cache
                    .insert(source.into(), (identity.into(), now, Arc::clone(&r)));
                r
            }
        };
        if operation=="list" && reader.large_listings.lock().unwrap().contains(params,Instant::now()) {
            return Ok(None);
        }
        let Some(port) = reader.port.get_or_init(|| {
            reader
                .ready
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .ok()
        }) else {
            self.failed(source, identity, &reader);
            return Ok(None);
        };
        match reader
            .http
            .post(&format!("http://127.0.0.1:{port}/operations/{operation}"))
            .set("Authorization", &reader.auth)
            .send_json(params)
        {
            Ok(reply) => {
                let mut bytes = Vec::new();
                if let Err(e) = reply.into_reader().take(REPLY + 1).read_to_end(&mut bytes) {
                    self.failed(source, identity, &reader);
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) {
                        bail!("读取存储超时，请检查设备连接后重试。");
                    }
                    return Ok(None);
                }
                if bytes.len() as u64 > REPLY {
                    if operation=="list" {
                        reader.large_listings.lock().unwrap().remember(params,Instant::now());
                    }
                    return Ok(None);
                }
                let value = serde_json::from_slice::<Value>(&bytes)
                    .ok()
                    .filter(Value::is_object);
                if value.is_none() {
                    self.failed(source, identity, &reader);
                }
                Ok(value)
            }
            Err(ureq::Error::Status(_, _)) => Ok(None),
            Err(ureq::Error::Transport(e)) => {
                self.failed(source, identity, &reader);
                if e.to_string().to_ascii_lowercase().contains("timed out") {
                    bail!("读取存储超时，请检查设备连接后重试。");
                }
                Ok(None)
            }
        }
    }

    fn failed(&self, source: &str, identity: &str, reader: &Arc<Reader>) {
        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        if workers
            .cache
            .get(source)
            .is_some_and(|(_, _, cached)| Arc::ptr_eq(cached, reader))
        {
            workers.cache.remove(source);
            workers.failures.insert(
                source.into(),
                (identity.into(), Instant::now() + Duration::from_secs(30)),
            );
        }
    }

    pub fn listing(
        &self,
        source: &str,
        id: &str,
        program: &Path,
        env: &Env,
        arg: &str,
        windows: bool,
    ) -> Result<Option<File>> {
        let Some((fs, remote)) = listing_path(arg, windows) else {
            return Ok(None);
        };
        let Some(mut v) = self.call(
            source,
            id,
            program,
            env,
            "list",
            &json!({"fs":fs,"remote":remote,"opt":{"noMimeType":true,"recurse":false}}),
        )?
        else {
            return Ok(None);
        };
        let Some(rows) = v["list"].as_array_mut() else {
            return Ok(None);
        };
        if !rows
            .iter()
            .all(|r| r["Name"].is_string() && r["IsDir"].is_boolean() && r["Size"].is_i64())
        {
            return Ok(None);
        }
        rows.sort_by(|a, b| a["Name"].as_str().cmp(&b["Name"].as_str()));
        let mut file = tempfile::tempfile()?;
        {
            let mut out = std::io::BufWriter::new(&file);
            for r in rows {
                serde_json::to_writer(&mut out, r)?;
                writeln!(out)?;
            }
            out.flush()?;
        }
        file.rewind()?;
        Ok(Some(file))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sftp_preserves_arguments_and_rejects_non_terminal_input() {
        let args = ["ssh", "带 空格", "a\"b\"", "", "-tt", "peer"].map(String::from);
        assert_eq!(sftp_command(args.to_vec()).unwrap(),
            r#""ssh" "带 空格" "a""b""" "" "-T" "-o" "StrictHostKeyChecking=yes" "peer""#);
        assert!(transfer_ssh(vec![]).is_err());
        assert!(transfer_ssh(args[..4].to_vec()).is_err());
    }

    #[test]
    fn proof_read_uses_bounded_file_operation_and_preserves_backend_root() {
        assert_eq!(proof_params("member:/folder/.wevia-resource-proof", false),
            Some(json!({"fs":"member:/","remote":"folder/.wevia-resource-proof","count":33,"maxSize":33})));
        assert_eq!(proof_params("member:/C:/folder/.wevia-resource-proof", true),
            Some(json!({"fs":"member:/C:/","remote":"folder/.wevia-resource-proof","count":33,"maxSize":33})));
        assert!(proof_params("member:/", false).is_none());
        assert!(proof_params("member://ambiguous", false).is_none());
        let pool = Pool::default();
        pool.close();
        assert!(pool.call("peer/fixture", "binding", Path::new("unused"),
            &Env::new(), "getfile", &json!({"count":33})).is_err());
        assert!(pool.call("peer/fixture", "binding", Path::new("unused"),
            &Env::new(), "getfile", &proof_params("member:/proof", false).unwrap())
            .unwrap().is_none());
    }

    #[test]
    fn config_key_tracks_file_changes_and_uninspectable_candidates() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp.path().join("rclone");
        std::fs::write(&exe, []).unwrap();
        let mut env = Env::new();
        let config = tmp.path().join("configured.conf");
        env.insert("RCLONE_CONFIG".into(), config.to_str().unwrap().into());
        let absent = config_key(&exe, &env).unwrap();
        assert_eq!(config_key(&exe, &env).as_ref(), Some(&absent));
        std::fs::write(&config, b"[fixture]\ntype = local\n").unwrap();
        assert_ne!(config_key(&exe, &env).unwrap(), absent);
        // POSIX distinguishes ENOTDIR from a missing config. Windows may
        // report a missing path for the same fixture.
        #[cfg(unix)]
        {
            env.insert(
                "RCLONE_CONFIG".into(),
                config.join("child").to_str().unwrap().into(),
            );
            assert!(config_key(&exe, &env).is_none());
        }
    }

    #[test]
    fn closed_pool_does_not_attempt_to_start_readers() {
        let pool = Pool::default();
        pool.close();
        let tmp = tempfile::tempdir().unwrap();
        assert!(pool
            .call(
                "remote/demo",
                "config",
                &tmp.path().join("missing"),
                &Env::new(),
                "about",
                &json!({})
            )
            .unwrap()
            .is_none());
        let workers = pool.workers.lock().unwrap();
        assert!(workers.failures.is_empty() && workers.cache.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn only_packaged_programs_recover_the_execute_bit() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let exe = tmp
            .path()
            .join("tool-bin")
            .join(crate::node::arch())
            .join("rclone");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!executable(&exe, false));
        assert_eq!(program(tmp.path()).as_deref(), Some(exe.as_path()));
        assert_eq!(exe.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    }

    #[test]
    fn oversize_listings_only_skip_the_same_directory_on_the_same_reader_temporarily(){
        let big=json!({"fs":"demo:","remote":"large"});
        let small=json!({"fs":"demo:","remote":"small"});
        let now=Instant::now();
        let mut cache=LargeListings::default();
        cache.remember(&big,now);
        assert!(cache.contains(&big,now));
        assert!(!cache.contains(&small,now));
        assert!(!LargeListings::default().contains(&big,now));
        assert!(!cache.contains(&big,now+Duration::from_secs(91)));
    }

    #[cfg(unix)]
    #[test]
    fn disconnected_read_retires_only_its_reader_and_allows_cli_fallback() {
        use std::net::TcpListener;
        let server = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = server.local_addr().unwrap().port();
        let reply = thread::spawn(move || {
            let (mut client, _) = server.accept().unwrap();
            let mut input = BufReader::new(client.try_clone().unwrap());
            let mut line = String::new();
            let mut size = 0;
            loop {
                line.clear();
                if input.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = n.trim().parse().unwrap();
                }
            }
            let mut request = vec![0; size];
            input.read_exact(&mut request).unwrap();
            client.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"list\":").unwrap();
        });
        let (send, recv) = mpsc::channel();
        send.send(port).unwrap();
        let child = ChildGroup::spawn(
            Command::new("sh").args(["-c", "read item"]).stdin(Stdio::piped()),
        ).unwrap();
        let reader = Arc::new(Reader {
            large_listings: Mutex::default(),
            child: Mutex::new(Some(child)),
            ready: Mutex::new(recv),
            port: OnceLock::new(),
            auth: "fixture".into(),
            http: ureq::AgentBuilder::new()
                .try_proxy_from_env(false)
                .timeout(Duration::from_secs(3))
                .build(),
        });
        let pool = Pool::default();
        pool.workers.lock().unwrap().cache.insert(
            "remote/demo".into(),
            ("config".into(), Instant::now(), reader),
        );
        assert!(pool
            .call(
                "remote/demo",
                "config",
                Path::new("unused"),
                &Env::new(),
                "list",
                &json!({})
            )
            .unwrap()
            .is_none());
        reply.join().unwrap();
        let workers = pool.workers.lock().unwrap();
        assert!(workers.cache.is_empty());
        assert!(workers.failures.contains_key("remote/demo"));
    }

    // Use the same sh/sleep process-tree fixture as agent::transport. The
    // middle shell stands in for SSH and its child for the ProxyCommand.
    #[cfg(unix)]
    fn process_fixture(mode: &str) -> (tempfile::TempDir, PathBuf, Env) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("rclone-fixture");
        std::fs::write(&exe, r#"#!/bin/sh
sh -c 'sleep 30 & echo $! > "$WEVIAR_RCLONE_PROXY"; wait' &
echo $! > "$WEVIAR_RCLONE_SSH"
while [ ! -s "$WEVIAR_RCLONE_PROXY" ]; do sleep 0.01; done
printf fixture-output
case "$WEVIAR_RCLONE_MODE" in
    timeout) wait ;;
    success) exit 0 ;;
    error) exit 7 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let env = Env::from([
            ("WEVIAR_RCLONE_MODE".into(), mode.into()),
            ("WEVIAR_RCLONE_SSH".into(), dir.path().join("ssh.pid").to_str().unwrap().into()),
            ("WEVIAR_RCLONE_PROXY".into(), dir.path().join("proxy.pid").to_str().unwrap().into()),
        ]);
        (dir, exe, env)
    }

    #[cfg(unix)]
    fn fixture_pids(env: &Env) -> Vec<i32> {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let pids: Option<Vec<i32>> = ["WEVIAR_RCLONE_SSH", "WEVIAR_RCLONE_PROXY"]
                .iter()
                .map(|key| std::fs::read_to_string(&env[*key]).ok()?.trim().parse().ok())
                .collect();
            if let Some(pids) = pids { return pids; }
            assert!(Instant::now() < deadline, "process fixture did not start");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[cfg(unix)]
    fn assert_descendants_stopped(pids: &[i32]) {
        let running = |pid: i32| {
            let output = Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()])
                .output().unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            output.status.success() && !state.trim().is_empty() && !state.trim().starts_with('Z')
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        while pids.iter().any(|pid| running(*pid)) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        let remaining: Vec<_> = pids.iter().copied().filter(|pid| running(*pid)).collect();
        // Keep a deliberately failing regression from leaving its own fixture.
        for pid in &remaining { unsafe { libc::kill(*pid, libc::SIGKILL); } }
        assert!(remaining.is_empty(), "Rclone descendants survived cleanup: {remaining:?}");
    }

    #[cfg(unix)]
    #[test]
    fn query_cleans_descendants_on_timeout_success_and_error() {
        for mode in ["timeout", "success", "error"] {
            let (_dir, exe, env) = process_fixture(mode);
            let result = query_with_timeout(&exe, &env, "lsjson", &[], &[], Duration::from_secs(1));
            let pids = fixture_pids(&env);
            assert_descendants_stopped(&pids);
            match mode {
                "timeout" => assert!(result.unwrap_err().to_string().contains("读取存储超时")),
                "success" => {
                    let mut text = String::new();
                    result.unwrap().read_to_string(&mut text).unwrap();
                    assert_eq!(text, "fixture-output");
                }
                _ => assert!(result.is_err()),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn reader_close_and_drop_clean_descendants() {
        for explicit_close in [true, false] {
            let (_dir, exe, env) = process_fixture("timeout");
            let reader = Reader::open(&exe, &env).unwrap();
            let pids = fixture_pids(&env);
            assert!(reader.alive());
            if explicit_close {
                reader.close();
                assert!(!reader.alive());
                reader.close();
            }
            drop(reader);
            assert_descendants_stopped(&pids);
        }
    }
}
