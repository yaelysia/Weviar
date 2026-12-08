use super::{
    cloud,
    locations::{self, Location},
    native,
    rclone::{self, Env},
    runtime::{now, records, Host, Runtime},
};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;

pub(super) const COPY_FLAGS: [&str; 12] = [
    "--immutable",
    "--ignore-times",
    "--ignore-existing=false",
    "--no-check-dest=false",
    "--inplace=false",
    "--dry-run=false",
    "--retries=1",
    "--log-level=INFO",
    "--stats=1s",
    "--stats-one-line",
    "--stats-log-level=NOTICE",
    "--use-json-log",
];
pub fn flags(directory: bool) -> Vec<&'static str> {
    let mut flags = COPY_FLAGS.to_vec();
    if directory {
        flags.push("--create-empty-src-dirs");
    }
    flags
}

pub(super) fn canonical(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            // A Windows disk prefix such as \\?\C: is not its volume root.
            // Open only complete filesystem paths after their root is present.
            Component::Prefix(_) | Component::RootDir => out.push(component.as_os_str()),
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            Component::Normal(name) => {
                out.push(name);
                match dunce::canonicalize(&out) {
                    Ok(p) => out = p,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    Ok(out)
}
#[cfg(windows)]
fn backend_root(path: &str) -> PathBuf {
    // SFTP on the local Windows endpoint may report /C:/..., and Rclone
    // local/alias backends can report the extended root with forward slashes.
    let bytes = path.as_bytes();
    let path = if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
    {
        &path[1..]
    } else {
        path
    };
    PathBuf::from(path.replace('/', "\\"))
}
#[cfg(unix)]
fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(path)?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn file_identity(path: &Path) -> std::io::Result<same_file::Handle> {
    same_file::Handle::from_path(path)
}

pub(super) fn overlaps(left: &Path, right: &Path, directory: bool) -> Result<bool> {
    // Canonicalization cannot recover the casing of a destination that a
    // running worker has not created yet.
    #[cfg(windows)]
    {
        let left = caseless::default_case_fold_str(&left.to_string_lossy());
        let right = caseless::default_case_fold_str(&right.to_string_lossy());
        if left == right || (directory && Path::new(&right).starts_with(&left)) {
            return Ok(true);
        }
    }
    if left == right || (directory && right.starts_with(left)) {
        return Ok(true);
    }
    // A relative SFTP path on a self-pair is relative to the SSH account's
    // home. Looking it up under the node worker's current directory is wrong.
    if !left.is_absolute() || !right.is_absolute() {
        return Ok(false);
    }
    let Ok(a) = file_identity(left) else {
        return Ok(false);
    };
    for p in right
        .ancestors()
        .take(if directory { usize::MAX } else { 1 })
    {
        match file_identity(p) {
            Ok(b) if b == a => return Ok(true),
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(false)
}

type PathIdentity = (String, String);

fn contains_path(parent: &PathIdentity, child: &PathIdentity, directory: bool) -> Result<bool> {
    if parent.0 != child.0 {
        return Ok(false);
    }
    if parent.0 == "local" {
        return overlaps(Path::new(&parent.1), Path::new(&child.1), directory);
    }
    let parent = parent.1.trim_end_matches('/');
    let child = child.1.trim_end_matches('/');
    let descendant = parent.is_empty()
        || child.strip_prefix(parent).is_some_and(|suffix| suffix.starts_with('/'));
    Ok(parent == child || (directory && descendant))
}

fn paths_intersect(a: &PathIdentity, b: &PathIdentity) -> Result<bool> {
    if a.0 == b.0 && (a.0 == "local" || a.0.starts_with("peer/")) {
        // SFTP resolves relative paths against the SSH account's home, which
        // fsinfo does not expose. Different anchors cannot prove disjointness.
        let anchor = |path: &str| {
            if a.0 == "local" {
                let path = Path::new(path);
                (path.is_absolute(), path.components().take_while(|c| *c == Component::ParentDir).count())
            } else {
                (path.starts_with('/'), path.split('/').take_while(|part| *part == "..").count())
            }
        };
        ensure!(
            anchor(&a.1) == anchor(&b.1),
            "无法确认同一设备上不同基准的路径是否重叠，请使用绝对路径或等待当前任务完成。"
        );
    }
    Ok(contains_path(a, b, true)? || contains_path(b, a, true)?)
}

fn check_running(
    jobs: &[Value],
    remotes: &[(&str, &str)],
    source: &PathIdentity,
    target: &PathIdentity,
) -> Result<()> {
    let mut running = jobs.iter().filter(|row| row["phase"] == "running");
    let Some(job) = running.next() else {
        return Ok(());
    };
    ensure!(
        running.next().is_none(),
        "最多同时进行 2 个复制任务，请等待当前任务完成。"
    );

    for (remote, _) in cloud::scope(&job["source"], &job["destination"]) {
        ensure!(
            !remotes.iter().any(|(name, _)| *name == remote),
            "云盘 {remote} 已有复制任务正在进行，请等待其完成。"
        );
    }
    // Older workers have display paths only. They cannot establish that a
    // new task is independent, particularly when a backend is an alias.
    let identity = |key: &str| -> Result<PathIdentity> {
        serde_json::from_value(job[key].clone())
            .context("无法确定运行中复制任务的路径，请等待其完成。")
    };
    let existing_target = identity("target_identity")?;
    let existing_source = identity("source_identity")?;
    ensure!(
        !paths_intersect(target, &existing_target)?
            && !paths_intersect(source, &existing_target)?
            && !paths_intersect(target, &existing_source)?,
        "目标与正在进行的复制任务重叠，请选择其他目录。"
    );
    Ok(())
}

impl Runtime {
    pub(super) fn pooled_query(
        &self,
        exe: &Path,
        env: &Env,
        loc: &Location,
        arg: &str,
        op: &str,
    ) -> Result<Option<Value>> {
        if loc.source == "local" {
            return Ok(None);
        }
        let mut isolated = env.clone();
        let prefix = format!(
            "RCLONE_CONFIG_WEVIA_{}_",
            self.alias_prefix()?.to_ascii_uppercase()
        );
        let own = loc
            .peer
            .as_ref()
            .map(|p| format!("{prefix}{}_", p.endpoint.to_ascii_uppercase()));
        isolated.retain(|key, _| {
            !key.starts_with(&prefix) || own.as_ref().is_some_and(|prefix| key.starts_with(prefix))
        });
        let env = &isolated;
        let Some(id) = self.pooled_id(loc, exe, env)? else {
            return Ok(None);
        };
        let params = if op == "stat" {
            let Some((fs, remote)) = rclone::listing_path(arg, loc.windows_peer()) else {
                return Ok(None);
            };
            json!({"fs":fs,"remote":remote,"opt":{"noMimeType":true}})
        } else {
            json!({"fs":arg})
        };
        self.pool.call(&loc.source, &id, exe, env, op, &params)
    }
    fn identity(
        &self,
        exe: &Path,
        env: &Env,
        loc: &Location,
        arg: &str,
        child: &str,
        endpoint: &str,
    ) -> Result<PathIdentity> {
        if loc.source == "local" {
            return Ok((
                "local".into(),
                canonical(&Path::new(arg).join(child))?
                    .to_string_lossy()
                    .into(),
            ));
        }
        if let Some(peer) = loc.peer.as_ref().filter(|p| p.endpoint != endpoint) {
            // Paired locations are direct SFTP mounts. Their Rclone name is
            // random per node process; the endpoint remains stable on restart.
            let (_, root) = arg.split_once(':').context("无效的对端存储路径。")?;
            let mut path = if child.is_empty() {
                root.to_owned()
            } else {
                locations::join(root, child, false)
            };
            if peer.platform == "windows" {
                path = caseless::default_case_fold_str(&path);
            } else if matches!(peer.platform.as_str(), "linux" | "darwin") && path.starts_with("//") {
                // POSIX SFTP resolves a leading double slash at its filesystem root.
                path.remove(0);
            }
            return Ok((loc.source.clone(), path));
        }
        let info = self.pooled_query(exe, env, loc, arg, "fsinfo")?;
        let info = match info.filter(|v| {
            v.get("Name").is_some() && v.get("Root").is_some() && v.get("Features").is_some()
        }) {
            Some(v) => v,
            None => serde_json::from_reader(rclone::query(
                exe,
                env,
                "backend",
                &["features", arg],
                &[],
            )?)?,
        };
        let name = info["Name"]
            .as_str()
            .context("Rclone 返回了无效的后端名称。")?;
        let path = info["Root"]
            .as_str()
            .context("Rclone 返回了无效的后端根路径。")?;
        let self_pair = loc.peer.as_ref().is_some_and(|peer| peer.endpoint == endpoint);
        if info["Features"]["IsLocal"] == true || self_pair {
            #[cfg(windows)]
            let path = backend_root(path);
            let path = Path::new(&path).join(child);
            let key = if self_pair && !path.is_absolute() { path } else { canonical(&path)? };
            return Ok(("local".into(), key.to_string_lossy().into()));
        }
        let mut value = if child.is_empty() {
            path.into()
        } else {
            locations::join(path, child, false)
        };
        if info["Features"]["CaseInsensitive"] == true
            || env
                .get(&format!("RCLONE_CONFIG_{}_SHELL_TYPE", name.to_uppercase()))
                .is_some_and(|s| s == "powershell")
        {
            value = caseless::default_case_fold_str(&value);
        }
        Ok((format!("remote/{name}"), value))
    }
    pub(super) fn copy(&self, host: &impl Host, req: &Value) -> Result<Value> {
        let directory = req["directory"]
            .as_bool()
            .context("请选择要复制的文件或目录。")?;
        let exe = self.program()?;
        let mut env = Env::new();
        let uses_remote = [&req["source"], &req["destination"]].iter().any(|v| {
            v["source"]
                .as_str()
                .is_some_and(|s| s.starts_with("remote/"))
        });
        let config = if uses_remote {
            rclone::config_key(&exe, &env)
        } else {
            None
        };
        let names = if uses_remote {
            rclone::remotes(&exe, &env)?
        } else {
            vec![]
        };
        let source = locations::resolve(self, host, &req["source"], &mut env, &names)?;
        let dest = locations::resolve(self, host, &req["destination"], &mut env, &names)?;
        let name = &source.name;
        ensure!(!name.is_empty(), "请选择目录中的文件或子目录。");
        ensure!(
            !(dest.windows_peer() || (cfg!(windows) && dest.source == "local"))
                || !name.contains(['\\', ':']),
            "此文件名不能直接复制到 Windows。"
        );
        let target_path = locations::join(&dest.path, name, dest.source == "local");
        let bind = |v: &Location, path: &str| {
            let mut value = json!({"source":v.source,"path":path});
            if let Some(p) = &v.peer {
                value["connection"] = json!(p.connection);
            }
            value
        };
        let target = locations::resolve(self, host, &bind(&dest, &target_path), &mut env, &names)?;
        let device = host.device();
        let endpoint = device["endpoint"].as_str().unwrap_or("");
        let stat = || -> Result<Value> {
            let actual = if let Some(row) = native::try_local(&source, &env, native::stat)? {
                row
            } else {
                let pooled = self.pooled_query(&exe, &env, &source, &source.argument, "stat")?;
                match pooled.filter(|v| v.get("item").is_some()) {
                    Some(v) => v["item"].clone(),
                    None => serde_json::from_reader(rclone::query(
                        &exe,
                        &env,
                        "lsjson",
                        &[&source.argument],
                        &["--stat", "--no-mimetype"],
                    )?)?,
                }
            };
            ensure!(
                actual["IsDir"].as_bool() == Some(directory),
                "来源类型已变化，请刷新后重新选择。"
            );
            if let Some(id) = req["source"].get("object_id") {
                ensure!(*id == actual["ID"], "来源项目已变化，请刷新后重新选择。");
            }
            Ok(actual)
        };
        // Rclone expects a directory root for fsinfo; resolve a file via its parent.
        let mut env_left = env.clone();
        let left = if directory {
            source.argument.clone()
        } else {
            locations::resolve(self, host, &bind(&source, &source.parent), &mut env_left, &names)?.argument
        };
        let (actual, source_identity, target_identity) = std::thread::scope(|scope| -> Result<_> {
            let stat = scope.spawn(stat);
            let src = scope.spawn(|| {
                self.identity(&exe, &env_left, &source, &left, if directory { "" } else { name }, endpoint)
            });
            let dst = self.identity(&exe, &env, &dest, &dest.argument, name, endpoint)?;
            Ok((
                stat.join().map_err(|_| anyhow::anyhow!("来源检查失败。"))??,
                src.join().map_err(|_| anyhow::anyhow!("路径检查失败。"))??,
                dst,
            ))
        })?;
        ensure!(
            !contains_path(&source_identity, &target_identity, directory)?,
            "源和目标重叠，请选择其他目录。"
        );
        let binds: Vec<_> = [&source, &dest]
            .iter()
            .filter_map(|l| {
                l.peer
                    .as_ref()
                    .map(|p| (p.endpoint.clone(), p.connection.clone()))
            })
            .collect();
        let label = |l: &Location| {
            if l.source == "local" {
                device["name"].as_str().unwrap_or("").to_owned()
            } else if let Some(p) = &l.peer {
                p.name.clone()
            } else {
                l.source.strip_prefix("remote/").unwrap_or("").into()
            }
        };
        let src = json!({"source":source.source,"name":label(&source),"path":source.path});
        let dst = json!({"source":dest.source,"name":label(&dest),"path":dest.path});
        let mut plan = Value::Null;
        if let Some(p) = dest.peer.as_ref().filter(|p| {
            p.can_transfer && matches!(p.platform.as_str(), "windows" | "darwin" | "linux")
        }) {
            let op = if source.source == dest.source
                && (directory || actual["Size"].as_u64().is_some_and(|n| n >= 1024 * 1024))
            {
                Some("copy")
            } else if source.source == "local" && directory {
                Some("upload")
            } else {
                None
            };
            let options = std::env::vars_os().any(|(k, _)| {
                let k = k.to_string_lossy();
                k.starts_with("RCLONE_") && k != "RCLONE_CONFIG"
            });
            if let Some(op) = op.filter(|_| !options) {
                let mut ssh = host.ssh(&p.endpoint, &p.connection)?;
                let destination = ssh.pop().context("缺少 SSH 目标。")?;
                ensure!(ssh.pop().as_deref() == Some("-tt"), "SSH 参数无效。");
                ssh.extend([
                    "-T".into(),
                    "-o".into(),
                    "StrictHostKeyChecking=yes".into(),
                    destination,
                ]);
                plan = json!({"op":op,"ssh":ssh,"platform":p.platform,"rclone":exe,"remote":dest.argument.split(':').next(),
                    "source":source.path,"folder":dest.path,"target":target.path,"directory":directory,
                    "sourceStat":{"IsDir":actual["IsDir"],"Size":actual["Size"],"ModTime":actual["ModTime"]}});
            }
        }
        let op = if directory { "copy" } else { "copyto" };
        let folder = self.folder();
        host.authorize_copy(&binds,||{
            let _jobs=self.jobs.lock().unwrap();
            ensure!(!self.closed.load(Ordering::Acquire),"节点正在退出。");
            if config.is_some() {ensure!(rclone::config_key(&exe,&Env::new())==config,"云盘配置已变化，请重新浏览并选择文件。");}
            crate::node::private_directory(&folder)?;let jobs=records(&folder)?;
            let remotes = cloud::scope(&src, &dst);
            check_running(&jobs, &remotes, &source_identity, &target_identity)?;
            let now = now();
            let running = jobs.iter().filter(|row| row["phase"] == "running").count();
            // Keep eleven rows plus the task being created. A long-running
            // transfer may be older than all of the retained history.
            let old: Vec<_> = jobs.iter().filter(|row| row["phase"] != "running")
                .skip(11 - running).cloned().collect();
            let mut ledger=self.ledger.lock().unwrap();ledger.retain(&old,&folder,now)?;
            let cloud_flags=ledger.flags(&remotes,&jobs,&folder,now,if directory{None}else{actual["Size"].as_u64()},
                &std::env::var("RCLONE_DISABLE").unwrap_or_default())?;drop(ledger);
            let mut command_flags=flags(directory);
            command_flags.extend(cloud_flags.iter().map(String::as_str));
            let mut commands=vec![rclone::cli(&exe,op,&[&source.argument,&target.argument],&command_flags)];
            if directory{commands.push(rclone::cli(&exe,"mkdir",&[&target.argument],&["--dry-run=false","--use-json-log"]));}
            for row in old{let id=row["id"].as_str().context("复制任务编号无效。")?;fs::remove_dir_all(folder.join(id))?;}
            let id=rclone::token()?;let job=folder.join(&id);crate::node::private_directory(&job)?;
            let mut row=json!({"id":id,"name":name,"target":target.path,"phase":"running","created":now,
                "source":src,"destination":dst,"directory":directory,
                "source_identity":source_identity,"target_identity":target_identity});
            if !remotes.is_empty(){row["cloud_month"]=json!(chrono::DateTime::from_timestamp(now as i64,0).unwrap().format("%Y-%m").to_string());}
            crate::node::write_json(&job.join("job.json"),&row)?;
            let launch=(||->Result<()>{
                let launcher=self.app.parent().context("安装目录无效。")?.join(if cfg!(windows){"Wevia.exe"}else{"wevia"});
                let mut cmd=Command::new(if launcher.is_file(){launcher}else{std::env::current_exe()?});
                cmd.arg("__storage-transfer").arg(&job).envs(&env).env("RCLONE_LOG_FILE","").env("RCLONE_SYSLOG","false").env("RCLONE_LOG_SYSTEMD","false")
                    .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
                crate::node::detached(&mut cmd);
                let mut p=cmd.spawn()?;
                let mut input=p.stdin.take().context("复制工作进程缺少输入。")?;
                let request=json!({"commands":commands,"peer":plan});
                let sent=serde_json::to_writer(&mut input,&request);let flush=input.flush();drop(input);
                self.wait_for_transfer(p,row.clone());
                sent?;flush?;Ok(())
            })();
            if let Err(err)=launch{row["phase"]=json!("error");row["error"]=json!(err.to_string());row["failure"]=json!({"code":"transfer_failed","message":err.to_string()});
                crate::node::write_json(&job.join("job.json"),&row)?;return Err(err);}
            self.invalidate(&row);Ok(json!({"job":id}))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_peer_writes_require_comparable_sftp_paths() {
        let at = |path: &str| ("peer/fixture".to_owned(), path.to_owned());
        assert!(paths_intersect(&at("photos/image"), &at("/home/account/photos/image")).is_err());
        assert!(paths_intersect(&at("../account/photos/image"), &at("photos/image")).is_err());
        assert!(!paths_intersect(&at("photos/image"), &at("other/image")).unwrap());
        let local = |path: &Path| ("local".to_owned(), path.to_str().unwrap().to_owned());
        let temp = tempfile::tempdir().unwrap();
        assert!(paths_intersect(&local(temp.path()), &local(Path::new("photos/image"))).is_err());
    }

    #[test]
    fn peer_path_reservations_use_device_identity_and_complete_components() {
        let peer_a = format!("peer/{}", "a".repeat(64));
        let peer_b = format!("peer/{}", "b".repeat(64));
        let at = |device: &str, path: &str| (device.to_owned(), path.to_owned());
        let source = at(&peer_a, "/shared/input");
        let target = at(&peer_a, "/shared/out");
        let running = [json!({"phase":"running", "source_identity":source, "target_identity":target})];
        assert!(check_running(&running, &[], &source, &at(&peer_b, "/shared/out")).is_ok());
        assert!(check_running(&running, &[], &source, &at(&peer_a, "/shared/outside")).is_ok());
        for path in ["/", "/shared", "/shared/out", "/shared/out/subdir"] {
            assert!(check_running(&running, &[], &source, &at(&peer_a, path)).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn hard_link_overlap_needs_only_metadata_access() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        let alias = tmp.path().join("alias");
        fs::write(&source, []).unwrap();
        fs::hard_link(&source, &alias).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o200)).unwrap();
        assert!(overlaps(&source, &alias, false).unwrap());
        assert!(!overlaps(&source, &tmp.path().join("new"), false).unwrap());
    }
    #[cfg(windows)]
    #[test]
    fn local_alias_identity_preserves_the_complete_windows_volume_root() {
        let tmp = tempfile::tempdir().unwrap();
        let parent = dunce::canonicalize(tmp.path()).unwrap();
        let verbatim = fs::canonicalize(tmp.path()).unwrap();
        let file = "fixture.txt";
        let expected = parent.join(file);
        let root = verbatim.to_str().unwrap();
        for spelling in [
            root.to_owned(),
            root.replace('\\', "/"),
            parent.to_string_lossy().into_owned(),
        ] {
            let candidate = backend_root(&spelling).join(file);
            assert_eq!(canonical(&candidate).unwrap(), expected);
        }
        let plain = parent.to_string_lossy().replace('\\', "/");
        if plain.as_bytes().get(1) == Some(&b':') {
            let sftp = backend_root(&format!("/{plain}")).join(file);
            assert_eq!(canonical(&sftp).unwrap(), expected);
        }
        fs::write(&expected, []).unwrap();
        assert!(overlaps(&expected, &canonical(&verbatim.join(file)).unwrap(), false).unwrap());
    }
}
