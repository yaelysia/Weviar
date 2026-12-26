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
use std::io::{Read, Seek, SeekFrom, Write};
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

fn path_matches(left: &Path, right: &Path, directory: bool) -> bool {
    left == right || (directory && right.starts_with(left))
}

#[cfg(target_os = "macos")]
fn volume_folds_case(path: &Path) -> bool {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    // pathconf queries the mounted volume, including case-sensitive APFS.
    unsafe { libc::pathconf(path.as_ptr(), libc::_PC_CASE_SENSITIVE) != 1 }
}

pub(super) fn overlaps(left: &Path, right: &Path, directory: bool) -> Result<bool> {
    if path_matches(left, right, directory) {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        let left = caseless::default_case_fold_str(&left.to_string_lossy());
        let right = caseless::default_case_fold_str(&right.to_string_lossy());
        if path_matches(Path::new(&left), Path::new(&right), directory) {
            return Ok(true);
        }
    }
    if !left.is_absolute() || !right.is_absolute() {
        return Ok(false);
    }
    // A reserved name can still be absent. Compare its remainder under the
    // deepest existing directory, including aliases such as bind mounts.
    for anchor in left.ancestors() {
        let id = match file_identity(anchor) {
            Ok(v) => v,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue
            }
            Err(e) => return Err(e.into()),
        };
        let suffix = left.strip_prefix(anchor)?;
        #[cfg(target_os = "macos")]
        let normalize = {
            use unicode_normalization::UnicodeNormalization;
            let fold = !suffix.as_os_str().is_empty() && volume_folds_case(anchor);
            move |path: &Path| -> PathBuf {
                let path = path.to_string_lossy();
                if fold {
                    super::batch::name_key(&path).into()
                } else {
                    path.nfd().collect::<String>().into()
                }
            }
        };
        for other in right.ancestors() {
            let rest = right.strip_prefix(other)?;
            #[cfg(target_os = "macos")]
            let matches = path_matches(&normalize(suffix), &normalize(rest), directory);
            #[cfg(windows)]
            let matches = path_matches(
                Path::new(&caseless::default_case_fold_str(&suffix.to_string_lossy())),
                Path::new(&caseless::default_case_fold_str(&rest.to_string_lossy())),
                directory,
            );
            #[cfg(not(any(windows, target_os = "macos")))]
            let matches = path_matches(suffix, rest, directory);
            if matches {
                match file_identity(other) {
                    Ok(other_id) if other_id == id => return Ok(true),
                    Ok(_) => {}
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        break;
    }
    Ok(false)
}

type PathIdentity = (String, String);

fn local_identity(exe: &Path, path: PathBuf, backend: &str) -> Result<PathIdentity> {
    match super::path_names::local(exe, &path, backend) {
        Some(physical) => physical_identity(&physical),
        None => Ok((
            "unverified:local".into(),
            path.to_string_lossy().into_owned(),
        )),
    }
}

fn physical_identity(path: &Path) -> Result<PathIdentity> {
    let path = canonical(path)?;
    let value = path.to_str().context("规范路径含有不能区分的文件名。")?;
    Ok(("physical:local".into(), value.into()))
}

fn namespace(value: &str) -> &str {
    value
        .strip_prefix("physical:")
        .or_else(|| value.strip_prefix("sftp:"))
        .or_else(|| value.strip_prefix("unverified:"))
        .unwrap_or(value)
}

fn contains_path(parent: &PathIdentity, child: &PathIdentity, directory: bool) -> Result<bool> {
    if namespace(&parent.0) != namespace(&child.0) {
        return Ok(false);
    }
    ensure!(
        ![parent, child]
            .iter()
            .any(|p| p.0.starts_with("unverified:") || p.0.starts_with("peer/")),
        "无法确认同一设备上的真实路径是否重叠，请使用可验证的路径。"
    );
    comparable_anchors(parent, child)?;
    if namespace(&parent.0) == "local" {
        return overlaps(Path::new(&parent.1), Path::new(&child.1), directory);
    }
    let parent = parent.1.trim_end_matches('/');
    let child = child.1.trim_end_matches('/');
    let descendant = parent.is_empty()
        || child
            .strip_prefix(parent)
            .is_some_and(|suffix| suffix.starts_with('/'));
    Ok(parent == child || (directory && descendant))
}

fn comparable_anchors(a: &PathIdentity, b: &PathIdentity) -> Result<()> {
    let location = namespace(&a.0);
    if location == namespace(&b.0) && (location == "local" || location.starts_with("peer/")) {
        // SFTP resolves relative paths against the SSH account's home, which
        // fsinfo does not expose. Different anchors cannot prove disjointness.
        let anchor = |path: &str| {
            if location == "local" {
                let path = Path::new(path);
                (
                    path.is_absolute(),
                    path.components()
                        .take_while(|c| *c == Component::ParentDir)
                        .count(),
                )
            } else {
                (
                    path.starts_with('/'),
                    path.split('/').take_while(|part| *part == "..").count(),
                )
            }
        };
        ensure!(
            anchor(&a.1) == anchor(&b.1),
            "无法确认同一设备上不同基准的路径是否重叠，请使用绝对路径或等待当前任务完成。"
        );
    }
    Ok(())
}

fn paths_intersect(a: &PathIdentity, b: &PathIdentity) -> Result<bool> {
    if namespace(&a.0) == namespace(&b.0) {
        // Older paired receipts kept only the displayed path. A symlink or
        // relative name may refer to the other task's canonical destination.
        ensure!(
            ![a, b]
                .iter()
                .any(|p| p.0.starts_with("peer/") || p.0.starts_with("unverified:")),
            "无法确认同一设备上的真实路径是否重叠，请等待当前任务完成。"
        );
    }
    if namespace(&a.0) == "local" && namespace(&b.0) == "local" {
        ensure!(
            [a, b]
                .iter()
                .all(|p| p.0 != "local" || super::path_names::stable_path(Path::new(&p.1))),
            "无法确认本机编码路径是否重叠，请等待当前任务完成。"
        );
    }
    Ok(contains_path(a, b, true)? || contains_path(b, a, true)?)
}

#[derive(Debug)]
pub(crate) struct SlotsFull;
impl std::fmt::Display for SlotsFull {
    fn fmt(&self, f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        f.write_str("最多同时进行 2 个复制任务，请等待当前任务完成。")
    }
}
impl std::error::Error for SlotsFull {}

pub(super) fn check_running(
    jobs: &[Value],
    remotes: &[(&str, &str)],
    source: &PathIdentity,
    target: &PathIdentity,
) -> Result<()> {
    let mut running = jobs.iter().filter(|row| row["phase"] == "running");
    let Some(job) = running.next() else {
        return Ok(());
    };
    if running.next().is_some() { return Err(SlotsFull.into()); }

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

// Protocol-2 helpers prove an accelerated same-peer source by briefly placing
// a marker in its parent. A simultaneous directory reader must never copy it.
fn source_proof_parent(plan: &Value, source: &PathIdentity) -> Option<PathIdentity> {
    if plan["op"] != "copy" || super::helper::proof_dirs(plan).len() < 2 {
        return None;
    }
    let parent = if namespace(&source.0) == "local" {
        Path::new(&source.1).parent()?.to_string_lossy().into()
    } else {
        let (parent, _) = source.1.rsplit_once('/')?;
        if parent.is_empty() {
            "/".into()
        } else {
            parent.into()
        }
    };
    Some((source.0.clone(), parent))
}

fn proofs_released(folder: &Path) -> bool {
    if folder.join("proofs.done").is_file() {
        return true;
    }
    if !folder.join("proofs.legacy").is_file() {
        return false;
    }
    // Older helpers send no release notice. Their Rclone emits transfer
    // statistics only after the proof markers have left scope.
    (|| -> std::io::Result<bool> {
        let mut log = fs::File::open(folder.join("transfer.log"))?;
        let len = log.metadata()?.len();
        log.seek(SeekFrom::Start(len.saturating_sub(32768)))?;
        let mut bytes = Vec::new();
        log.take(32768).read_to_end(&mut bytes)?;
        Ok(bytes.split(|b| *b == b'\n').any(|line| {
            serde_json::from_slice::<Value>(line).is_ok_and(|v| v["stats"].is_object())
        }))
    })()
    .unwrap_or(false)
}

fn admit_source_proof(
    job: &Value,
    folder: &Path,
    source: &PathIdentity,
    directory: bool,
    proposed: Option<&PathIdentity>,
) -> Result<bool> {
    if directory {
        if let Some(value) = job.get("source_proof_parent") {
            let parent = serde_json::from_value(value.clone())?;
            ensure!(
                !contains_path(source, &parent, true)?
                    || proofs_released(
                        &folder.join(job["id"].as_str().context("复制任务编号无效。")?)
                    ),
                "对端正在此目录中验证复制路径，请稍后重试。"
            );
        }
    }
    // If a reader got there first, issue an ordinary Rclone copy, which
    // never writes into its source, instead of starting the helper.
    if let Some(parent) = proposed.filter(|_| job["directory"] == true) {
        let reader = serde_json::from_value(job["source_identity"].clone())?;
        return Ok(!contains_path(&reader, parent, true)?);
    }
    Ok(true)
}

pub(super) fn sftp_path(loc: &Location, arg: &str, child: &str) -> Result<(String,bool)> {
    let peer=loc.peer.as_ref().context("缺少设备存储身份。")?;
    let (_,root)=arg.split_once(':').context("无效的对端存储路径。")?;
    let path=if child.is_empty(){root.into()}else{locations::join(root,child,false)};
    let ordinary=path.split('/').all(|part|matches!(part,""|"."|"..") ||
        (peer.platform=="windows" && part.len()==2 && part.as_bytes()[0].is_ascii_alphabetic() && part.ends_with(':')) ||
        super::batch::portable_name(part));
    Ok((path,ordinary && std::env::var_os("RCLONE_SFTP_ENCODING").is_none()))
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
        let params = if op == "getfile" {
            let Some(params) = rclone::proof_params(arg, loc.windows_peer()) else {
                return Ok(None);
            };
            params
        } else if op == "stat" {
            let Some((fs, remote)) = rclone::listing_path(arg, loc.windows_peer()) else {
                return Ok(None);
            };
            json!({"fs":fs,"remote":remote,"opt":{"noMimeType":true}})
        } else {
            json!({"fs":arg})
        };
        self.pool.call(&loc.source, &id, exe, env, op, &params)
    }

    pub(super) fn rclone_stat(&self, exe: &Path, env: &Env, loc: &Location) -> Result<Value> {
        if let Some(item) = self.pooled_query(exe, env, loc, &loc.argument, "stat")?
            .and_then(|mut reply| reply.as_object_mut()?.remove("item"))
        {
            return Ok(item);
        }
        Ok(serde_json::from_reader(rclone::query(
            exe, env, "lsjson", &[&loc.argument], &["--stat", "--no-mimetype"],
        )?)?)
    }

    fn identity(
        &self,
        ssh: Option<&[String]>,
        prepared: Option<Option<&str>>,
        exe: &Path,
        env: &Env,
        loc: &Location,
        arg: &str,
        child: &str,
        endpoint: &str,
    ) -> Result<(PathIdentity,Option<String>)> {
        if loc.source == "local" {
            return Ok((local_identity(exe, Path::new(arg).join(child), "local")?,None));
        }
        if let Some(peer) = &loc.peer {
            let (path, ordinary) = sftp_path(loc,arg,child)?;
            let verified = match prepared {
                Some(value) => value.map(str::to_owned),
                None if ordinary => ssh.and_then(|args|self.resolve_sftp_path(peer,args,&path)),
                None => None,
            };
            let resolved = verified.is_some();
            let wire=verified.clone();
            let mut path = verified.unwrap_or(path);
            if peer.endpoint == endpoint {
                #[cfg(windows)]
                let path = backend_root(&path);
                if resolved {
                    return Ok((physical_identity(&PathBuf::from(path))?,wire));
                }
                return Ok(((
                    "unverified:local".into(),
                    PathBuf::from(path).to_string_lossy().into(),
                ),None));
            }
            if peer.platform == "windows" {
                path = caseless::default_case_fold_str(&path);
            } else if peer.platform == "darwin" {
                // SFTP does not advertise APFS's volume-specific case setting.
                path = super::batch::name_key(&path);
            }
            if peer.platform != "windows" && path.starts_with("//") {
                path.remove(0);
            }
            let location = if resolved {
                format!("sftp:{}", loc.source)
            } else {
                loc.source.clone()
            };
            return Ok(((location, path),wire));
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
        if info["Features"]["IsLocal"] == true {
            #[cfg(windows)]
            let path = backend_root(path);
            let path = Path::new(&path).join(child);
            return Ok((local_identity(exe, path, name)?,None));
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
        Ok(((format!("remote/{name}"), value),None))
    }
    pub(super) fn copy(&self, host: &impl Host, req: &Value) -> Result<Value> {
        self.copy_impl(host,req,None,None).map(|(reply, _)| reply)
    }

    pub(super) fn copy_with_limit(&self, host: &impl Host, req: &Value, max_file_bytes: u64)
        -> Result<(Value, Option<super::transfer::InlineRead>)> {
        self.copy_impl(host,req,Some(max_file_bytes),None)
    }
    pub(crate) fn copy_submitted(&self,host:&impl Host,req:&Value,id:&str)->Result<Value> {
        ensure!(super::dispatch_receipt::valid_id(id),"派单任务编号无效。");
        self.copy_impl(host,req,None,Some(id)).map(|(reply, _)| reply)
    }
    fn copy_impl(&self, host: &impl Host, req: &Value, max_file_bytes: Option<u64>, forced_id: Option<&str>)
        -> Result<(Value, Option<super::transfer::InlineRead>)> {
        let requested_id = if forced_id.is_none() { req["request_id"].as_str().map(str::to_owned) } else { None };
        let original_request = json!({"source":req["source"],"destination":req["destination"],"directory":req["directory"]});
        if let Some(id) = &requested_id {
            ensure!(id.len()==32 && id.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)),
                "复制 request_id 必须为32位小写十六进制。");
            if let Some(reply)=self.replay_copy(id,&original_request)? {
                return Ok((reply, None));
            }
        }
        // An assigned ID only names the job. It does not promise a replay.
        let id = match forced_id.or(requested_id.as_deref()).or(req["assigned_id"].as_str()) {
            Some(id) => id.to_owned(),
            None => rclone::token()?,
        };
        ensure!(super::dispatch_receipt::valid_id(&id), "复制任务编号无效。");
        let stage = self.starts.enter(&id);
        stage.at("检查来源和目标");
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
        for location in [&req["source"],&req["destination"]] {
            if location["source"].as_str().is_some_and(|s|s.starts_with("remote/")) {
                if let Some(revision)=location.get("cloud_revision"){
                    let key=self.check_cloud_revision(&exe,revision.as_str().context("云盘配置代次无效。")?)?;
                    ensure!(config.as_ref()==Some(&key),"云盘配置已变化，请重新选择。");
                }
            }
        }
        let names = if uses_remote {
            rclone::remotes(&exe, &env)?
        } else {
            vec![]
        };
        let source = locations::resolve(self, host, &req["source"], &mut env, &names)?;
        let dest = locations::resolve(self, host, &req["destination"], &mut env, &names)?;
        for peer in [&source.peer, &dest.peer].into_iter().flatten() {
            if peer.mesh_incarnation.is_some() { host.connect_ahead(&peer.endpoint); }
        }
        let name = &source.name;
        ensure!(
            !matches!(name.as_str(), "" | "." | ".."),
            "请选择目录中的文件或子目录。"
        );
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
            let actual = if let Some(row) = native::source_stat(&source, &env, &exe)? {
                row
            } else {
                self.rclone_stat(&exe, &env, &source)?
            };
            ensure!(
                actual["IsDir"].as_bool() == Some(directory),
                "来源类型已变化，请刷新后重新选择。"
            );
            if let Some(id) = req["source"].get("object_id") {
                ensure!(*id == actual["ID"], "来源项目已变化，请刷新后重新选择。");
            }
            if let Some(limit) = max_file_bytes {
                ensure!(!directory && actual["Size"].as_u64().is_some_and(|size| size <= limit),
                    "正文读取要求文件大小已知且不超过 1 MiB。");
            }
            Ok(actual)
        };
        // Rclone expects a directory root for fsinfo; resolve a file via its parent.
        let mut env_left = env.clone();
        let left = if directory {
            source.argument.clone()
        } else {
            locations::resolve(
                self,
                host,
                &bind(&source, &source.parent),
                &mut env_left,
                &names,
            )?
            .argument
        };
        let ssh_for = |location: &Location| {
            location
                .peer
                .as_ref()
                .map(|peer| host.ssh(&peer.endpoint, &peer.connection))
                .transpose()
        };
        let source_ssh = ssh_for(&source)?;
        let dest_ssh = if source.source == dest.source {
            source_ssh.clone()
        } else {
            ssh_for(&dest)?
        };
        let (actual, (source_identity,source_wire), (target_identity,target_wire)) =
            std::thread::scope(|scope| -> Result<_> {
                let stat = scope.spawn(stat);
                let batch = if source.peer.is_some() && dest.peer.is_some() && source_ssh.is_some()
                    && source_ssh == dest_ssh && source.source == dest.source {
                    let (a,oa)=sftp_path(&source,&left,if directory {""} else {name})?;
                    let (b,ob)=sftp_path(&dest,&dest.argument,name)?;
                    (oa && ob).then(||self.resolve_sftp_paths(source.peer.as_ref().unwrap(),source_ssh.as_ref().unwrap(),&[a,b]))
                }else{None};
                let prepared_source = batch.as_ref().map(|v|v[0].clone());
                let (source_ssh_ref, exe_ref, env_ref, source_ref, left_ref) =
                    (source_ssh.as_deref(), &exe, &env_left, &source, &left);
                let src = scope.spawn(move || {
                    self.identity(
                        source_ssh_ref,
                        prepared_source.as_ref().map(|v|v.as_deref()),
                        exe_ref,
                        env_ref,
                        source_ref,
                        left_ref,
                        if directory { "" } else { name },
                        endpoint,
                    )
                });
                let dst = self.identity(
                    dest_ssh.as_deref(),
                    batch.as_ref().map(|v|v[1].as_deref()),
                    &exe,
                    &env,
                    &dest,
                    &dest.argument,
                    name,
                    endpoint,
                )?;
                Ok((
                    stat.join()
                        .map_err(|_| anyhow::anyhow!("来源检查失败。"))??,
                    src.join()
                        .map_err(|_| anyhow::anyhow!("路径检查失败。"))??,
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
        let mut segments = None;
        if max_file_bytes.is_none() && !directory && dest.source == "local"
            && source.peer.as_ref().is_some_and(|peer| peer.mesh_incarnation.is_some())
            && target_identity.0 == "physical:local" && native::standard_local(&exe, &env)
            && native::plain_local_path(Path::new(&target.path))
            && !std::env::vars_os().any(|(key, _)| {
                let key = key.to_string_lossy();
                key.starts_with("RCLONE_") && key != "RCLONE_CONFIG"
            })
        {
            if let Some(size) = actual["Size"].as_u64().filter(|size| *size >= super::segmented::MIN_SIZE) {
                if actual["ModTime"].as_str().is_some_and(|value| !value.is_empty()) {
                    segments = Some(super::segmented::Plan {
                        program: exe.clone(),
                        source: source.argument.clone(),
                        endpoint: source.peer.as_ref().map(|p|p.endpoint.clone()),
                        target: PathBuf::from(&target_identity.1),
                        size,
                        modified: actual["ModTime"].as_str().unwrap().to_owned(),
                        object: actual["ID"].clone(),
                    });
                }
            }
        }
        let mut plan = Value::Null;
        if let Some(p) = dest.peer.as_ref().filter(|p| {
            p.can_transfer && matches!(p.platform.as_str(), "windows" | "darwin" | "linux")
        }) {
            let op = if source.source == dest.source
                && (directory || actual["Size"].as_u64().is_some_and(|n| n >= 1024 * 1024))
            {
                Some("copy")
            } else if source.source == "local"
                && directory
                && source_identity.0 == "physical:local"
                && native::standard_local(&exe, &env)
                && native::plain_local_path(Path::new(&source.path))
                && canonical(Path::new(&source.path))
                    .is_ok_and(|p| p == Path::new(&source_identity.1))
            {
                Some("upload")
            } else {
                None
            };
            let options = std::env::vars_os().any(|(k, _)| {
                let k = k.to_string_lossy();
                k.starts_with("RCLONE_") && k != "RCLONE_CONFIG"
            });
            if let Some(op) = op.filter(|_| !options) {
                let mut ssh = dest_ssh.context("缺少目标设备的 SSH 连接。")?;
                let destination = ssh.pop().context("缺少 SSH 目标。")?;
                ensure!(ssh.pop().as_deref() == Some("-tt"), "SSH 参数无效。");
                ssh.extend([
                    "-T".into(),
                    "-o".into(),
                    "StrictHostKeyChecking=yes".into(),
                    destination,
                ]);
                plan = json!({"op":op,"ssh":ssh,"endpoint":p.endpoint,"connection":p.connection,"platform":p.platform,"native_helper":p.native_helper,"rclone":exe,"remote":dest.argument.split(':').next(),
                    "source":source.path,"folder":dest.path,"target":target.path,"directory":directory,
                    "sourceStat":{"IsDir":actual["IsDir"],"Size":actual["Size"],"ModTime":actual["ModTime"]}});
            }
        }
        let op = if directory { "copy" } else { "copyto" };
        let folder = self.folder();
        let task_owner=host.resource_member().ok().flatten();
        stage.at("确认读写位置");
        let mut grants=match super::resource_transfer::acquire(self,host,&id,&exe,&env,
            (&source,source_wire.as_deref()),(&target,target_wire.as_deref()),forced_id.is_some()) {
            Ok(grants)=>grants,
            Err(error)=>{
                // Another submission may have published this same ID while
                // we waited for its owner-resource acquisition lock.
                if requested_id.is_some() {
                    if let Some(reply)=self.replay_copy(&id,&original_request)? {return Ok((reply,None));}
                }
                return Err(error);
            }
        };
        // Older peers do not pin a native version across separate opens.
        // Keep their single-stream copy path even if ModTime is available.
        if !grants.versioned_read { segments=None; }
        let source_arg=grants.argument(&source);
        let target_arg=grants.argument(&target);
        if grants.managed() {
            grants.configure(&mut env)?;
            if let Some(ref mut segment)=segments {segment.source=source_arg.clone();}
            // The archive receiver participates in the same owner grant
            // when supported; otherwise retain the guarded SFTP fallback.
            grants.configure_archive(&mut plan,&source_arg,&target_arg)?;
        }
        let mut local_claims=Vec::new();
        for (identity,write) in [(&source_identity,false),(&target_identity,true)] {
            if identity.0=="physical:local" {
                local_claims.push(super::reservation::Claim::new(Path::new(&identity.1),write)?);
            }
        }
        // Only an ordinary member file with a confirmed owner grant can
        // bypass the staged copy. Cloud/legacy/custom backends are unchanged.
        let direct_limit = max_file_bytes.filter(|_| !directory && !uses_remote
            && source.peer.is_some() && grants.managed()
            && source_identity.0.starts_with("sftp:")
            && target_identity.0 == "physical:local"
            && native::standard_local(&exe, &env)
            && native::plain_local_path(Path::new(&target.path))
            && rclone::pool_allowed(&env));
        // Rclone copy --create-empty-src-dirs still needs an explicit mkdir
        // for an entirely empty root. For an ordinary local target that
        // already exists after a successful copy, that second process is
        // redundant. Leave remote and custom local paths unchanged.
        let mkdir_if_missing = (directory && dest.source == "local"
            && target_identity.0 == "physical:local"
            && native::standard_local(&exe, &env)
            && native::plain_local_path(Path::new(&target.path)))
            .then(|| PathBuf::from(&target_identity.1));
        let mut inline = None;
        stage.at("启动复制");
        let reply = host.authorize_copy(&binds,||{
            let _jobs=self.jobs.lock().unwrap();
            ensure!(!self.closed.load(Ordering::Acquire),"节点正在退出。");
            if requested_id.is_some() {
                if let Some(reply)=self.replay_copy(&id,&original_request)? {return Ok(reply);}
            }
            if let Some(id)=forced_id{
                // Inbound receipt pruning shares this admission lock. Do
                // not publish a worker whose old request expired during
                // preflight and whose durable start gate was removed.
                let journal=super::dispatch_receipt::Journal::open(&self.state,false)?;
                let row=journal.get(id)?.context("原派单受理回执已过期。")?;
                ensure!(row["phase"]=="pending","原派单已受理或结束。");
            }
            if config.is_some() {ensure!(rclone::config_key(&exe,&Env::new())==config,"云盘配置已变化，请重新浏览并选择文件。");}
            crate::node::private_directory(&folder)?;let jobs=records(&folder)?;
            let remotes = cloud::scope(&src, &dst);
            check_running(&jobs, &remotes, &source_identity, &target_identity)?;
            // Keep the account-local admission lock until job publication.
            // The independently launched archive helper can add proof
            // claims without taking this node process's jobs mutex.
            let resource_table=if self.state.join("storage-reservations").is_dir(){
                Some(super::reservation::Table::open(&self.state)?)
            }else{None};
            if let Some(table)=&resource_table{
                table.reap(&self.state,&|g|self.resource_released(g))?;
                if table.busy()? {
                    ensure!(![&source_identity,&target_identity].iter().any(|i|i.0=="unverified:local"),"无法验证本机资源占用路径。");
                    table.check(&local_claims,None)?;
                }
            }
            let mut proof_parent = source_proof_parent(&plan, &source_identity);
            for job in jobs.iter().filter(|row| row["phase"] == "running") {
                if !admit_source_proof(job, &folder, &source_identity, directory, proof_parent.as_ref())? {
                    plan = Value::Null;
                    proof_parent = None;
                }
            }
            if proof_parent.is_some() { plan["proof_notice"] = json!(true); }
            let now = now();
            // Internal reads share admission and accounting with copies, but
            // never evict a user's twelve transfer-history rows.
            let old = history_to_remove(&jobs, max_file_bytes.is_some());
            let mut ledger=self.ledger.lock().unwrap();ledger.retain(&old,&folder,now)?;
            let cloud_flags=ledger.flags(&remotes,&jobs,&folder,now,if directory{None}else{actual["Size"].as_u64()},
                &std::env::var("RCLONE_DISABLE").unwrap_or_default(),max_file_bytes)?;drop(ledger);
            let mut command_flags=flags(directory);
            // WSL's UNC provider can expose the allocation unit as the file
            // length. Keep Rclone's actual length and checksum verification.
            if cfg!(windows) && dest.source=="local" && super::dispatch::wsl_share(&dest.path).is_some() {
                command_flags.push("--local-no-preallocate");
            }
            command_flags.extend(cloud_flags.iter().map(String::as_str));
            let mut commands=vec![rclone::cli(&exe,op,&[&source_arg,&target_arg],&command_flags)];
            if directory{commands.push(rclone::cli(&exe,"mkdir",&[&target_arg],&["--dry-run=false","--use-json-log"]));}
            self.remove_history(&old)?;
            let job=folder.join(&id);
            ensure!(!job.try_exists()?,"复制任务编号已存在。");
            stage.check()?;
            crate::node::private_directory(&job)?;
            let mut row=json!({"id":id,"name":name,"target":target.path,"phase":"running","lifetime_version":1,"lifecycle":"active","created":now,
                "source":src,"destination":dst,"directory":directory,
                "source_identity":source_identity,"target_identity":target_identity});
            if requested_id.is_some() { row["original_request"] = original_request.clone(); }
            if let Some(owner)=&task_owner {row["task_owner"]=serde_json::to_value(owner)?;}
            if forced_id.is_some(){row["dispatch_request_id"]=json!(id);}
            if max_file_bytes.is_some() { row["purpose"] = json!("read"); }
            if segments.is_some() { row["mode"] = json!("segmented"); }
            if let Some(times) = stage.slow() { row["prepare_ms"] = times; }
            if let Some(parent) = proof_parent { row["source_proof_parent"] = json!(parent); }
            if !remotes.is_empty(){row["cloud_month"]=json!(chrono::DateTime::from_timestamp(now as i64,0).unwrap().format("%Y-%m").to_string());}
            // Lock before publishing the running receipt; execute the
            // read outside the admission/peer locks.
            let inline_lock = if direct_limit.is_some() {
                let lock = fs::OpenOptions::new().create_new(true).read(true).write(true)
                    .open(job.join("worker.lock"))?;
                lock.lock()?;
                row["mode"] = json!("bounded-read");
                Some(lock)
            } else { None };
            super::lifetime::persist(&job.join("job.json"),&row)?;
            drop(resource_table);
            grants.adopt();
            if let (Some(limit), Some(lock)) = (direct_limit, inline_lock) {
                let count = format!("--count={}", limit.saturating_add(1));
                let mut flags = vec![count.as_str(), "--retries=1", "--low-level-retries=1",
                    "--dry-run=false", "--use-json-log"];
                flags.extend(cloud_flags.iter().map(String::as_str));
                let args = rclone::cli(&exe, "cat", &[&source_arg], &flags);
                inline = Some(super::transfer::InlineRead {
                    folder: job, row, lock, args, env,
                    limit, expected: actual["Size"].as_u64().context("正文大小未知。")?,
                });
                return Ok(json!({"job":id,"task_owner":task_owner}));
            }
            let launch=(||->Result<()>{
                let launcher=self.app.parent().context("安装目录无效。")?.join(if cfg!(windows){"Wevia.exe"}else{"wevia"});
                let mut cmd=Command::new(if launcher.is_file(){launcher}else{std::env::current_exe()?});
                cmd.arg("__storage-transfer").arg(&job).envs(&env).env("RCLONE_LOG_FILE","").env("RCLONE_SYSLOG","false").env("RCLONE_LOG_SYSTEMD","false")
                    .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null());
                crate::node::detached(&mut cmd);
                let mut p=cmd.spawn()?;
                let mut input=p.stdin.take().context("复制工作进程缺少输入。")?;
                let request=json!({"commands":commands,"peer":plan,"segments":segments,
                    "mkdir_if_missing":mkdir_if_missing});
                let sent=serde_json::to_writer(&mut input,&request);let flush=input.flush();drop(input);
                self.wait_for_transfer(p,row.clone());
                sent?;flush?;Ok(())
            })();
            if let Err(err)=launch{row["phase"]=json!("error");row["error"]=json!(err.to_string());row["failure"]=json!({"code":"transfer_failed","message":err.to_string()});
                crate::node::write_json(&job.join("job.json"),&row)?;return Err(err);}
            self.invalidate(&row);Ok(json!({"job":id,"task_owner":task_owner}))
        })?;
        Ok((reply, inline))
    }

    fn replay_copy(&self,id:&str,request:&Value)->Result<Option<Value>> {
        let Some(old)=self.task_record(id)? else{return Ok(None);};
        ensure!(old["original_request"]==*request,"同一复制请求ID不能用于不同参数。");
        Ok(Some(json!({"job":id,"phase":old["phase"],"replayed":true,"task_owner":old["task_owner"]})))
    }
}

pub(super) fn history_to_remove(jobs: &[Value], reading: bool) -> Vec<Value> {
    if reading {
        return Vec::new();
    }
    let running = jobs.iter().filter(|row| row["purpose"] != "read" && row["phase"] == "running").count();
    jobs.iter().filter(|row| row["purpose"] != "read" && row["phase"] != "running"
        && (row["mode"]!="native" || row["phase"]=="complete" || row["checkpoint_discarded"]==true))
        .skip(11usize.saturating_sub(running)).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_reads_do_not_evict_or_count_towards_user_history_retention() {
        let mut jobs: Vec<_> = (0..12).map(|id| json!({"id":id,"phase":"complete"})).collect();
        jobs.insert(0, json!({"id":"internal","purpose":"read","phase":"running"}));
        jobs.push(json!({"id":"old-read","purpose":"read","phase":"error"}));
        assert!(history_to_remove(&jobs, true).is_empty());
        assert_eq!(history_to_remove(&jobs, false), [json!({"id":11,"phase":"complete"})]);
    }

    #[test]
    fn native_resume_data_survives_other_transfer_history_pruning() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let runtime=Runtime::new(temp.path().into(),temp.path().into());
        let mut jobs:Vec<Value>=(0..12).map(|id|json!({"id":format!("{id:032x}"),"phase":"complete"})).collect();
        for (id,phase) in [(12,"error"),(13,"cancelled"),(14,"complete")] {
            jobs.push(json!({"id":format!("{id:032x}"),"mode":"native","phase":phase,
                "native_request":{"source":{"source":"local","path":"/synthetic"}},"created":0}));
        }
        for row in &jobs {
            let path=runtime.folder().join(row["id"].as_str().unwrap());
            crate::node::private_directory(&path.join("files"))?;
            super::super::lifetime::persist(&path.join("job.json"),row)?;
            fs::write(path.join("files/confirmed.json"),b"synthetic per-file receipt")?;
        }
        let old=history_to_remove(&jobs,false);
        assert_eq!(old.iter().map(|row|row["id"].clone()).collect::<Vec<_>>(),
            vec![json!(format!("{:032x}",11)),json!(format!("{:032x}",14))]);
        runtime.remove_history(&old)?;
        for id in [12,13] {
            assert_eq!(fs::read(runtime.folder().join(format!("{id:032x}")).join("files/confirmed.json"))?,
                b"synthetic per-file receipt");
        }
        let completed=format!("{:032x}",14);
        assert!(!runtime.folder().join(&completed).exists());
        let row=runtime.task_snapshot(&completed)?.unwrap();
        assert_eq!(row["phase"],"complete");
        assert_eq!(row["history_pruned"],true);
        assert_eq!(row["native_request"],jobs.last().unwrap()["native_request"]);
        Ok(())
    }

    #[test]
    fn original_request_and_owner_survive_detailed_history_cleanup() -> Result<()> {
        let temp=tempfile::tempdir()?;
        let runtime=Runtime::new(temp.path().into(),temp.path().into());
        let id="a".repeat(32);
        let request=json!({"source":{"source":"local","path":"/source"},
            "destination":{"source":"local","path":"/destination"},"directory":false});
        let owner=json!({"device":"original-owner","account":"original-account"});
        let row=json!({"id":id,"phase":"complete","original_request":request,"task_owner":owner});
        let path=runtime.folder().join(&id);
        crate::node::private_directory(&path)?;
        super::super::lifetime::persist(&path.join("job.json"),&row)?;
        let before=runtime.replay_copy(&id,&request)?.unwrap();
        runtime.remove_history(&[row])?;
        assert!(!path.exists());
        let after=runtime.replay_copy(&id,&request)?.unwrap();
        assert_eq!(after,before);
        assert_eq!(after["task_owner"],owner);
        let mut changed=request;changed["destination"]["path"]=json!("/another");
        assert!(runtime.replay_copy(&id,&changed).is_err());
        assert!(runtime.task_record("../../another-account").is_err());
        Ok(())
    }

    #[test]
    fn concurrent_peer_writes_require_comparable_sftp_paths() {
        let at = |path: &str| ("sftp:peer/fixture".to_owned(), path.to_owned());
        assert!(paths_intersect(&at("photos/image"), &at("/home/account/photos/image")).is_err());
        assert!(paths_intersect(&at("../account/photos/image"), &at("photos/image")).is_err());
        assert!(!paths_intersect(&at("photos/image"), &at("other/image")).unwrap());
        assert!(contains_path(&at("photos"), &at("/home/account/photos/image"), true).is_err());
        let unverified = ("peer/fixture".into(), "other/image".into());
        assert!(paths_intersect(&unverified, &at("/canonical/place")).is_err());
        assert!(!paths_intersect(
            &unverified,
            &("sftp:peer/other".into(), "other/image".into())
        )
        .unwrap());
        let local = |path: &Path| ("local".to_owned(), path.to_str().unwrap().to_owned());
        let temp = tempfile::tempdir().unwrap();
        assert!(paths_intersect(&local(temp.path()), &local(Path::new("photos/image"))).is_err());
    }

    #[test]
    fn peer_path_reservations_use_device_identity_and_complete_components() {
        let peer_a = format!("sftp:peer/{}", "a".repeat(64));
        let peer_b = format!("sftp:peer/{}", "b".repeat(64));
        let at = |device: &str, path: &str| (device.to_owned(), path.to_owned());
        let source = at(&peer_a, "/shared/input");
        let target = at(&peer_a, "/shared/out");
        let running =
            [json!({"phase":"running", "source_identity":source, "target_identity":target})];
        assert!(check_running(&running, &[], &source, &at(&peer_b, "/shared/out")).is_ok());
        assert!(check_running(&running, &[], &source, &at(&peer_a, "/shared/outside")).is_ok());
        for path in ["/", "/shared", "/shared/out", "/shared/out/subdir"] {
            assert!(check_running(&running, &[], &source, &at(&peer_a, path)).is_err());
        }
    }

    #[test]
    fn helpers_do_not_write_proofs_inside_running_directory_reads() {
        let temp = tempfile::tempdir().unwrap();
        let at = |path: &str| ("sftp:peer/fixture".into(), path.into());
        let root = at("/photos");
        let parent = at("/photos/album");
        let file = at("/photos/album/picture");
        let reader = json!({"directory":true, "source_identity":root});
        assert!(!admit_source_proof(&reader, temp.path(), &file, false, Some(&parent)).unwrap());
        assert!(
            admit_source_proof(&reader, temp.path(), &file, false, Some(&at("/other"))).unwrap()
        );
        let active = json!({"id":"job","directory":false,"source_proof_parent":parent});
        let folder = temp.path().join("job");
        fs::create_dir(&folder).unwrap();
        assert!(admit_source_proof(&active, temp.path(), &root, true, None).is_err());
        fs::write(folder.join("proofs.done"), []).unwrap();
        assert!(admit_source_proof(&active, temp.path(), &root, true, None).unwrap());
        fs::remove_file(folder.join("proofs.done")).unwrap();
        fs::write(folder.join("proofs.legacy"), []).unwrap();
        fs::write(folder.join("transfer.log"), b"{\"stats\":{\"bytes\":2}}\n").unwrap();
        assert!(admit_source_proof(&active, temp.path(), &root, true, None).unwrap());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn absent_mac_names_respect_volume_case_and_canonical_unicode() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        assert_eq!(
            overlaps(&base.join("Sample"), &base.join("sample/child"), true).unwrap(),
            volume_folds_case(base)
        );
        assert!(overlaps(&base.join("café"), &base.join("cafe\u{301}/child"), true).unwrap());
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
