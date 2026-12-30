//! Probe the installed provider in the node account. A successful handshake
//! and an authenticated account are both required before advertising Codex.
use super::transport::ChildGroup;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{atomic::{AtomicBool, Ordering}, mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs, io};

#[derive(PartialEq)]
pub(super) struct Identity(PathBuf, Option<SystemTime>, u64, u64);
fn stamp(path: PathBuf) -> Identity {
    let meta = fs::metadata(&path).ok();
    #[cfg(unix)]
    let inode = meta
        .as_ref()
        .map(std::os::unix::fs::MetadataExt::ino)
        .unwrap_or(0);
    #[cfg(not(unix))]
    let inode = 0;
    Identity(
        path,
        meta.as_ref().and_then(|m| m.modified().ok()),
        meta.map(|m| m.len()).unwrap_or(0),
        inode,
    )
}
// A signed-out CLI may still serve its local history. A failed handshake
// cannot be used as evidence for either reading or dispatching.
fn probe(provider: &Path) -> io::Result<bool> {
    let mut cmd = Command::new(provider);
    cmd.args(["codex-provider", "probe-stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut group = ChildGroup::spawn(&mut cmd)?;
    let mut input = group.inner().stdin.take().unwrap();
    let output = group.inner().stdout.take().unwrap();
    let (tx, rx) = mpsc::sync_channel(1);
    let initialized = Arc::new(AtomicBool::new(false));
    let handshake = Arc::clone(&initialized);
    let reader = std::thread::spawn(move || {
        let run = || -> io::Result<bool> {
            let mut send = |v: Value| -> io::Result<()> {
                serde_json::to_writer(&mut input, &v)?;
                input.write_all(b"\n")?;
                input.flush()
            };
            send(
                json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"wevia-probe","version":"1"},
                "capabilities":{"experimentalApi":true}}}),
            )?;
            let mut initialized = false;
            for line in BufReader::new(output).lines() {
                let v: Value = serde_json::from_str(&line?)?;
                if v.get("method").is_some() {
                    continue;
                }
                if v["id"] == 1 && !initialized {
                    if !v["result"].is_object() {
                        return Err(io::Error::other("Codex 初始化失败"));
                    }
                    send(json!({"method":"initialized"}))?;
                    handshake.store(true, Ordering::Release);
                    send(json!({"id":2,"method":"account/read","params":{"refreshToken":false}}))?;
                    initialized = true;
                } else if initialized && v["id"] == 2 {
                    if !v["result"].is_object() {
                        return Err(io::Error::other("Codex 账户探测失败"));
                    }
                    let account = &v["result"]["account"];
                    return Ok(account.as_object().is_some_and(|v| !v.is_empty())
                        || v["result"]["requiresOpenaiAuth"] == false);
                }
            }
            Err(io::Error::other("Codex 进程已退出"))
        };
        let _ = tx.send(run());
    });
    let reply = rx.recv_timeout(Duration::from_secs(5));
    drop(group);
    // Most readers stop when the process group closes its inherited pipes.
    // Bound cleanup as well if an external process inherited a write handle.
    let result = match reply {
        Ok(result) => {
            let _ = reader.join();
            result
        }
        Err(_) => {
            if rx.recv_timeout(Duration::from_secs(3)).is_ok() {
                let _ = reader.join();
            }
            Err(io::Error::new(io::ErrorKind::TimedOut, "Codex 探测超时"))
        }
    };
    // Network failures during account/read (e.g. workspace routing timeout)
    // must not hide locally stored conversations. Never offer dispatch then.
    if result.is_err() && initialized.load(Ordering::Acquire) {
        Ok(false)
    } else {
        result
    }
}

pub(super) fn home() -> PathBuf {
    env::var_os("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|s| PathBuf::from(s).join(".codex"))
        })
        .unwrap_or_default()
}

pub(super) fn identity(provider: &Path) -> [Identity; 4] {
    let home = home();
    [
        stamp(provider.to_owned()),
        stamp(home.join("auth.json")),
        stamp(home.join("config.toml")),
        stamp(crate::codex_provider::proxy_file().unwrap_or_default()),
    ]
}

// No credentials leave this process. A sign-in or profile change invalidates cached history.
pub(crate) fn history_scope() -> String {
    let root = home();
    let stamp = stamp(root.join("auth.json"));
    weviar_core::identity::hash(format!("{:?}:{:?}:{}:{}", root, stamp.1, stamp.2, stamp.3).as_bytes())
}

pub fn account(provider: &Path, force: bool) -> Option<bool> {
    static CACHE: Mutex<Option<([Identity; 4], Instant, Option<bool>)>> = Mutex::new(None);
    let key = identity(provider);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((old, at, result)) = cache.as_ref() {
        let ttl = if *result == Some(true) { 300 } else { 60 };
        if !force && *old == key && at.elapsed() < Duration::from_secs(ttl) {
            return *result;
        }
    }
    let result = probe(provider).ok();
    *cache = Some((key, Instant::now(), result));
    result
}

#[cfg(all(unix, test))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn account_probe_exchanges_only_metadata_with_the_provider() {
        let dir = tempfile::tempdir().unwrap();
        let command = dir.path().join("provider");
        fs::write(
            &command,
            r#"#!/bin/sh
[ "$1 $2" = "codex-provider probe-stdio" ] || exit 2
read -r req
case "$req" in *'"method":"initialize"'*) ;; *) exit 2;; esac
echo '{"id":1,"result":{}}'
read -r ack
read -r req
case "$req" in *'"method":"account/read"'*) ;; *) exit 2;; esac
echo '{"id":2,"result":{"account":null,"requiresOpenaiAuth":false}}'
"#,
        )
        .unwrap();
        fs::set_permissions(&command, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(probe(&command).unwrap());
        let script=fs::read_to_string(&command).unwrap();
        fs::write(&command,script.replace(r#""result":{"account":null,"requiresOpenaiAuth":false}"#,
            r#""error":{"code":-32603,"message":"workspace routing discovery timed out"}"#)).unwrap();
        assert!(!probe(&command).unwrap());
        fs::write(&command, "#!/bin/sh\nexit 17\n").unwrap();
        assert!(probe(&command).is_err());
    }
}
