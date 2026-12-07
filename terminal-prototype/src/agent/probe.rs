//! Probe the installed provider in the node account. A successful handshake
//! and an authenticated account are both required before advertising Codex.
use super::transport::ChildGroup;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{mpsc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use std::{env, fs, io};

#[derive(PartialEq)]
struct Identity(PathBuf, Option<SystemTime>, u64, u64);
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
                        return Ok(false);
                    }
                    send(json!({"method":"initialized"}))?;
                    send(json!({"id":2,"method":"account/read","params":{"refreshToken":false}}))?;
                    initialized = true;
                } else if initialized && v["id"] == 2 {
                    let account = &v["result"]["account"];
                    return Ok(account.as_object().is_some_and(|v| !v.is_empty())
                        || v["result"]["requiresOpenaiAuth"] == false);
                }
            }
            Ok(false)
        };
        let _ = tx.send(run());
    });
    let reply = rx.recv_timeout(Duration::from_secs(5));
    drop(group);
    // Most readers stop when the process group closes its inherited pipes.
    // Bound cleanup as well if an external process inherited a write handle.
    match reply {
        Ok(result) => {
            let _ = reader.join();
            result
        }
        Err(_) => {
            if rx.recv_timeout(Duration::from_secs(3)).is_ok() {
                let _ = reader.join();
            }
            Ok(false)
        }
    }
}

pub fn ready(provider: &Path, force: bool) -> bool {
    static CACHE: Mutex<Option<([Identity; 3], Instant, bool)>> = Mutex::new(None);
    let home = env::var_os("CODEX_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(|s| PathBuf::from(s).join(".codex"))
        })
        .unwrap_or_default();
    let key = [
        stamp(provider.to_owned()),
        stamp(home.join("auth.json")),
        stamp(home.join("config.toml")),
    ];
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((old, at, result)) = cache.as_ref() {
        if !force && *old == key && at.elapsed() < Duration::from_secs(300) {
            return *result;
        }
    }
    let result = probe(provider).unwrap_or(false);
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
        fs::write(&command, "#!/bin/sh\nexit 17\n").unwrap();
        assert!(!probe(&command).unwrap_or(false));
    }
}
