//! Detached updater. The selected slot changes only after its own PID, version,
//! node identity and state directory have been verified over the loopback API.
use super::{
    arch, json_file, launch_node, node_log, operation_lock, private_directory, read_pid, version, write_json,
    LocalNode, POLL,
};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use zip::ZipArchive;

pub(crate) mod staged;
pub(crate) mod android;

const REPOSITORY: &str = "yaelysia/Weviar";
const MAX_DOWNLOAD: u64 = 100 * 1024 * 1024;
const MAX_UNPACKED: u64 = 250 * 1024 * 1024;

pub fn version_key(value: &str) -> Result<[u32; 4]> {
    fn number(field: &str) -> Result<u32> {
        ensure!(
            !field.is_empty()
                && field.len() <= 6
                && (field.len() == 1 || !field.starts_with('0'))
                && field.bytes().all(|b| b.is_ascii_digit()),
            "发布版本号无效。"
        );
        Ok(field.parse()?)
    }
    let (base, alpha) = value.split_once("-alpha.").unwrap_or((value, ""));
    let mut parts = base.split('.');
    let mut out = [0, 0, 0, u32::MAX];
    for part in &mut out[..3] {
        *part = number(parts.next().context("发布版本号无效。")?)?;
    }
    ensure!(parts.next().is_none(), "发布版本号无效。");
    if base != value {
        out[3] = number(alpha)?;
        ensure!(out[3] > 0, "实验版序号必须大于零。");
    }
    Ok(out)
}

pub fn valid_slot(slot: &str, version: &str) -> bool {
    version_key(version).is_ok()
        && slot.strip_prefix(&format!("v{version}-")).is_some_and(|s| weviar_core::identity::hex_id(s, 32))
}

pub(crate) fn output(cmd: &mut Command, timeout: u64, limit: u64) -> Result<Vec<u8>> {
    output_until(cmd, timeout, limit, || false)
}

pub(super) fn output_until(cmd: &mut Command, timeout: u64, limit: u64, cancelled: impl Fn() -> bool) -> Result<Vec<u8>> {
    ensure!(!cancelled(), "外部程序已取消。");
    let mut file = tempfile::tempfile()?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(file.try_clone()?)
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(timeout);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "外部程序退出（{status}）。");
            break;
        }
        if cancelled() || Instant::now() >= deadline || file.metadata()?.len() > limit {
            let _ = child.kill();
            let _ = child.wait();
            ensure!(!cancelled(), "外部程序已取消。");
            bail!("外部程序超时或输出超出上限。");
        }
        thread::sleep(Duration::from_millis(50));
    }
    ensure!(file.metadata()?.len() <= limit, "外部程序输出过大。");
    file.rewind()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn gh() -> Command {
    let mut cmd = Command::new("gh");
    cmd.env("GH_PROMPT_DISABLED", "1");
    cmd
}

fn release(reference: &str) -> Result<Option<(Value, bool)>> {
    let api = format!("repos/{REPOSITORY}/releases/{reference}");
    if let Ok(data) = output(gh().args(["api", &api]), 45, 8 << 20) {
        return Ok(Some((serde_json::from_slice(&data)?, true)));
    }
    let client = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(12))
        .user_agent("Wevia")
        .build();
    let reply = match client
        .get(&format!("https://api.github.com/{api}"))
        .set("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(reply) => reply,
        Err(ureq::Error::Status(404, _)) => return Ok(None),
        Err(ureq::Error::Status(code, response)) if code == 429 || (code == 403 &&
            (response.header("X-RateLimit-Remaining") == Some("0") || response.header("Retry-After").is_some())) =>
            bail!("这台下载设备查询 GitHub 发行信息时遇到限流，请稍后重试或选择其他下载设备。"),
        Err(ureq::Error::Status(code, _)) => bail!("下载设备查询 GitHub 发行信息失败（HTTP {code}）。"),
        Err(error) => return Err(error).context("无法取得 Weviar 的 GitHub 发行信息。"),
    };
    let mut data = Vec::new();
    reply
        .into_reader()
        .take((8 << 20) + 1)
        .read_to_end(&mut data)?;
    ensure!(data.len() <= 8 << 20, "发行信息过大。");
    Ok(Some((serde_json::from_slice(&data)?, false)))
}

fn release_version<'a>(release: &'a Value, expected: Option<&str>) -> Result<&'a str> {
    let new = release["tag_name"]
        .as_str()
        .and_then(|tag| tag.strip_prefix('v'))
        .context("发布标签无效。")?;
    let alpha = version_key(new)?[3] != u32::MAX;
    ensure!(release["draft"] != true, "所选发行尚未公开。");
    if let Some(expected) = expected {
        ensure!(new == expected, "发行包与所选版本不一致，请重新检查。");
    }
    ensure!(if alpha { expected.is_some() && release["prerelease"] == true } else { release["prerelease"] != true },
        "GitHub 发行类型与所选版本不一致。");
    Ok(new)
}

fn release_asset<'a>(release: &'a Value, config: &Value, target: &str, new: &str) -> Result<&'a Value> {
    let name = config["archives"][target]
        .as_str()
        .context("最新版本暂无此平台的节点包。")?
        .replace("{version}", new);
    let asset = release["assets"]
        .as_array()
        .and_then(|items| items.iter().find(|asset| asset["name"] == name))
        .context("最新版本暂无此平台的节点包。")?;
    let hash = asset["digest"]
        .as_str()
        .and_then(|hash| hash.strip_prefix("sha256:"))
        .unwrap_or("");
    ensure!(weviar_core::identity::hex_id(hash, 64),
        "GitHub 未提供此安装包的 SHA-256。");
    ensure!(asset["size"].as_u64().is_some_and(|n| (1..=MAX_DOWNLOAD).contains(&n)), "安装包大小无效。");
    Ok(asset)
}

fn selected<'a>(release: &'a Value, config: &Value, target: &str, expected: Option<&str>) -> Result<(&'a str, Option<&'a Value>)> {
    let new = release_version(release, expected)?;
    if version_key(new)? <= version_key(config["version"].as_str().context("当前版本无效。")?)? {
        return Ok((new, None));
    }
    Ok((new, Some(release_asset(release, config, target, new)?)))
}

// The provider checks a release once for the batch, even if several targets
// start together. Never use an older tag to answer a fresh "latest" query.
fn provider_release(expected: Option<&str>) -> Result<Option<(Value, bool)>> {
    static RECENT: std::sync::Mutex<Option<(Instant, Value, bool)>> = std::sync::Mutex::new(None);
    let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
    let reference = if let Some(expected) = expected {
        version_key(expected)?;
        if let Some((at, data, auth)) = recent.as_ref() {
            if at.elapsed() < Duration::from_secs(600) && release_version(data, Some(expected)).is_ok() {
                return Ok(Some((data.clone(), *auth)));
            }
        }
        format!("tags/v{expected}")
    } else {
        "latest".into()
    };
    let result = release(&reference)?;
    if let Some((data, auth)) = &result {
        release_version(data, expected)?;
        *recent = Some((Instant::now(), data.clone(), *auth));
    }
    Ok(result)
}

pub fn catalog(app: &Path, expected: Option<&str>) -> Result<Value> {
    let config = json_file(&app.join("wevia-release.json"))?;
    ensure!(config["repository"] == REPOSITORY, "发行配置不属于 Weviar。");
    let Some((release, _)) = provider_release(expected)? else {
        ensure!(expected.is_none(), "所选发行版不存在或尚未公开。");
        return Ok(json!({"latest":null,"targets":[]}));
    };
    let version = release_version(&release, expected)?;
    let targets: Vec<_> = config["archives"].as_object().context("发行包配置无效。")?
        .keys()
        .filter(|target| release_asset(&release, &config, target, version).is_ok())
        .collect();
    Ok(json!({"latest":version,"targets":targets}))
}

fn download(version: &str, asset: &Value, path: &Path, authenticated: bool) -> Result<()> {
    let size = asset["size"]
        .as_u64()
        .filter(|n| (1..=MAX_DOWNLOAD).contains(n))
        .context("安装包大小无效。")?;
    let name = asset["name"].as_str().context("安装包名称无效。")?;
    if authenticated {
        output(
            gh().args([
                "release",
                "download",
                &format!("v{version}"),
                "--repo",
                REPOSITORY,
                "--pattern",
                name,
                "--output",
            ])
            .arg(path),
            180,
            1 << 20,
        )?;
    } else {
        let reply = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(180))
            .user_agent("Wevia")
            .build()
            .get(&format!(
                "https://github.com/{REPOSITORY}/releases/download/v{version}/{name}"
            ))
            .call()?;
        io::copy(
            &mut reply.into_reader().take(size + 1),
            &mut File::create(path)?,
        )?;
    }
    verify_archive(asset, path)
}

// Shared by direct download and the future member-staged installation path.
fn verify_archive(asset: &Value, path: &Path) -> Result<()> {
    let size = asset["size"].as_u64()
        .filter(|n| (1..=MAX_DOWNLOAD).contains(n))
        .context("安装包大小无效。")?;
    let mut file = File::open(path)?;
    ensure!(
        file.metadata()?.len() == size,
        "安装包大小与 GitHub 发布记录不符。"
    );
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    ensure!(
        asset["digest"] == format!("sha256:{:x}", hash.finalize()),
        "安装包与 GitHub 发布的 SHA-256 不一致。"
    );
    Ok(())
}

fn unpack(archive: &Path, destination: &Path, new: &str, target: &str) -> Result<()> {
    let mut zip = ZipArchive::new(File::open(archive)?)?;
    ensure!(zip.len() <= 1000, "安装包解压后过大。");
    private_directory(destination)?;
    let mut left = MAX_UNPACKED;
    for i in 0..zip.len() {
        let mut file = zip.by_index(i)?;
        let path = file.enclosed_name().context("安装包包含无效路径。")?;
        ensure!(
            !file.name().contains(['\\', ':'])
                && !file.name().split('/').any(|p| p.starts_with('.'))
                && !path.as_os_str().is_empty()
                && (file.unix_mode().unwrap_or(0) & 0o170000 != 0o120000),
            "安装包包含无效路径。"
        );
        let size = file.size();
        left = left.checked_sub(size).context("安装包解压后过大。")?;
        let at = destination.join(path);
        if file.is_dir() {
            private_directory(&at)?;
            continue;
        }
        private_directory(at.parent().unwrap())?;
        let mut to = File::create_new(&at)?;
        ensure!(
            io::copy(&mut (&mut file).take(size + 1), &mut to)? == size,
            "安装包文件大小无效。"
        );
        #[cfg(unix)]
        if file.unix_mode().unwrap_or(0) & 0o100 != 0 {
            use std::os::unix::fs::PermissionsExt;
            let mode = to.metadata()?.permissions().mode() | 0o100;
            to.set_permissions(fs::Permissions::from_mode(mode))?;
        }
    }
    let app = destination.join("app");
    let bin = app.join("terminal-bin").join(target);
    for item in ["workbench", "workbench-terminal"] {
        ensure!(
            bin.join(format!("{item}{}", std::env::consts::EXE_SUFFIX))
                .is_file(),
            "安装包缺少此平台的组件。"
        );
    }
    ensure!(
        super::has_entry(&app)
            && (app.join("web/nodes.html").is_file() || app.join("nodes.html").is_file()),
        "安装包缺少 Rust 节点组件。"
    );
    ensure!(version(&app)? == new, "安装包版本与发布标签不一致。");
    Ok(())
}

fn same_identity(before: &Value, now: &Value) -> bool {
    before["state_id"] == now["state_id"]
        && (before["endpoint"] == "" || before["endpoint"] == now["endpoint"])
        && (before.get("mesh_ingress").is_none() || now["mesh_ingress"] == true)
}

fn verify(
    local: &LocalNode,
    child: &mut Child,
    state: &Path,
    v: &str,
    before: &Value,
) -> Result<()> {
    let end = Instant::now() + Duration::from_secs(25);
    loop {
        ensure!(child.try_wait()?.is_none(), "节点进程已退出。");
        if super::startup_pid(state)? == Some(child.id()) {
            let now = local.health();
            if now["version"] == v && same_identity(before, &now)
                && child.try_wait()?.is_none() && read_pid(state)? == Some(child.id()) {
                return Ok(());
            }
        }
        ensure!(Instant::now() < end, "节点启动验证未通过。");
        thread::sleep(POLL);
    }
}

fn stop_old(local: &LocalNode, state: &Path, pid: u32) -> Result<()> {
    let marker = state.join(format!("node-stop-{pid}"));
    File::create(&marker)?;
    let end = Instant::now() + Duration::from_secs(70);
    let result = (|| -> Result<()> {
        while read_pid(state)?.is_some() || !local.health().is_null() {
            ensure!(Instant::now() < end, "旧节点尚未退出。");
            thread::sleep(POLL);
        }
        // The Windows listener can briefly outlive publication of a clean PID file.
        super::wait_stopped(state, pid)
    })();
    let _ = fs::remove_file(marker);
    result
}

fn terminate_child(child: &mut Child, state: &Path) -> Result<()> {
    if child.try_wait()?.is_none() && read_pid(state).ok().flatten() == Some(child.id()) {
        // Let a failed candidate reap its own receiver and close open pools.
        let marker = state.join(format!("node-stop-{}", child.id()));
        File::create(&marker)?;
        let until = Instant::now() + Duration::from_secs(8);
        while child.try_wait()?.is_none() && Instant::now() < until {
            thread::sleep(POLL);
        }
        let _ = fs::remove_file(marker);
    }
    if child.try_wait()?.is_none() {
        if let Err(err) = child.kill() {
            if child.try_wait()?.is_none() {
                return Err(err.into());
            }
        }
        child.wait()?;
    }
    Ok(())
}

fn switch(
    app: &Path,
    state: &Path,
    pid: u32,
    candidate: Option<(&Path, &str, &str)>,
    workbench: bool,
) -> Result<()> {
    let local = LocalNode::new()?;
    let old = version(app)?;
    let id = super::state_id(state)?;
    let prepare = || -> Result<_> {
        let before = local.health();
        ensure!(
            before["version"] == old && before["state_id"] == id && read_pid(state)? == Some(pid),
            "节点面板进程已经变化，请重新检查。"
        );
        let log = node_log(state)?;
        if candidate.is_none() {
            thread::sleep(Duration::from_secs(1));
        }
        stop_old(&local, state, pid)?;
        Ok((before, log))
    };
    let (before, log) = prepare().inspect_err(|_| {
        // No candidate process has started, so its new slot can be removed.
        if let Some((slot, _, _)) = candidate {
            let _ = fs::remove_dir_all(slot);
        }
    })?;
    let Some((next, new, slot)) = candidate else {
        let mut child = launch_node(app, state, &log, workbench)?;
        if let Err(error) = verify(&local, &mut child, state, &old, &before) {
            let now = local.health();
            if child.try_wait()?.is_none()
                && read_pid(state)? == Some(child.id())
                && now["version"] == old
                && now["state_id"] == before["state_id"]
                && before["endpoint"].as_str().is_some_and(|e| !e.is_empty())
                && now["endpoint"].as_str().unwrap_or("").is_empty()
            {
                bail!("节点服务已重启，原接入身份尚未恢复，节点将继续重试。");
            }
            terminate_child(&mut child, state)?;
            return Err(error);
        }
        return Ok(());
    };
    let mut candidate_process = None;
    let attempt = (|| -> Result<()> {
        let mut child = launch_node(&next.join("app"), state, &log, workbench)?;
        let checked = verify(&local, &mut child, state, new, &before);
        candidate_process = Some(child);
        checked?;
        write_json(
            &state.join("updates/current.json"),
            &json!({"version":new,"slot":slot}),
        )
    })();
    if let Err(error) = attempt {
        if let Some(child) = candidate_process.as_mut() {
            terminate_child(child, state)?;
        }
        let now = local.health();
        let current_pid = if candidate_process.is_some() {
            super::startup_pid(state)?
        } else {
            read_pid(state)?
        };
        let same_state = before["state_id"].as_str().is_some_and(|s| !s.is_empty())
            && before["state_id"] == now["state_id"];
        if current_pid.is_some()
            && (current_pid == Some(pid) || same_state)
            && now["version"] == old
            && same_identity(&before, &now)
        {
            let _ = fs::remove_dir_all(next);
            bail!("新版启动失败：{error}，旧版节点已在线。");
        }
        ensure!(
            now.is_null()
                && (current_pid.is_none()
                    || current_pid == candidate_process.as_ref().map(Child::id)),
            "新版节点启动失败，发现其他节点状态，未另启旧版。"
        );
        let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, local.port))
            .context("节点端口仍在使用，未另启旧版。")?;
        drop(probe);
        let _ = fs::remove_dir_all(next);
        let mut restored = launch_node(app, state, &log, workbench)?;
        verify(&local, &mut restored, state, &old, &before).context("旧版恢复未通过验证。")?;
        bail!("新版节点启动失败：{error}，已恢复旧版。");
    }
    Ok(())
}

fn process_commands() -> Result<Vec<u8>> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("powershell.exe");
        c.args(["-NoProfile","-NonInteractive","-Command",
        "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); (Get-CimInstance Win32_Process -Property CommandLine -ErrorAction Stop).CommandLine"]);
        c
    };
    #[cfg(unix)]
    let mut cmd = {
        let mut c = Command::new("ps");
        c.args(["-axww", "-o", "command="]);
        c
    };
    output(&mut cmd, 8, 32 << 20)
}

fn process_commands_with_hooks(state: &Path) -> Result<Vec<u8>> {
    let projects = super::components::claude_state(state)?.join("projects");
    add_referenced_hook_commands(&projects, process_commands()?)
}

fn add_referenced_hook_commands(projects: &Path, mut commands: Vec<u8>) -> Result<Vec<u8>> {
    if !projects.is_dir() {
        return Ok(commands);
    }
    let processes = String::from_utf8_lossy(&commands).to_ascii_lowercase();
    for project in fs::read_dir(projects)? {
        let project = project?.path();
        let mut routes = vec![project.clone()];
        let sessions = project.join("sessions");
        if sessions.is_dir() {
            for route in fs::read_dir(sessions)? {
                routes.push(route?.path());
            }
        }
        for route in routes {
            let runs = route.join("terminal-runs");
            if !runs.is_dir() {
                continue;
            }
            for run in fs::read_dir(runs)? {
                let run = run?;
                let name = run.file_name().to_string_lossy().to_ascii_lowercase();
                if name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit()) && processes.contains(&name) {
                    // The CLI references settings.json. The hook interpreter
                    // and script referenced by that file may still be in an old slot.
                    let settings = run.path().join("settings.json");
                    if settings.is_file() {
                        commands.push(b'\n');
                        commands.extend(fs::read(settings)?);
                    }
                }
            }
        }
    }
    Ok(commands)
}

fn prune(versions: &Path, old: &Path, installed: &Path, snapshot: impl FnOnce() -> Result<Vec<u8>>) {
    let Ok(items) = fs::read_dir(versions) else {
        return;
    };
    let old_slot = old
        .strip_prefix(versions)
        .ok()
        .and_then(|p| p.components().next())
        .map(|c| versions.join(c));
    let unused: Vec<_> = items
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let (v, _) = name.strip_prefix('v')?.split_once('-')?;
            let path = entry.path();
            (path != installed
                && Some(&path) != old_slot.as_ref()
                && valid_slot(&name, v)
                && entry.file_type().ok()?.is_dir())
            .then_some(path)
        })
        .collect();
    if unused.is_empty() {
        return;
    }
    let Ok(raw) = snapshot() else {
        return;
    };
    // Even the enumerator itself would appear in a successful process list.
    if raw.iter().all(u8::is_ascii_whitespace) {
        return;
    }
    let commands = String::from_utf8_lossy(&raw);
    #[cfg(windows)]
    let commands = commands.to_ascii_lowercase();
    for path in unused {
        // Workers may have been launched with a relative path. The validated
        // slot name includes its random installation ID.
        if path.file_name().and_then(|n| n.to_str()).is_some_and(|slot| !commands.contains(slot)) {
            let _ = fs::remove_dir_all(path);
        }
    }
}

// Both direct and member-provided packages reach the same unpack/switch path.
// The caller holds the updater operation lock and has verified the archive.
fn install_archive(app:&Path,state:&Path,pid:u32,workbench:bool,archive:&Path,v:&str,target:&str,
    report:&impl Fn(Value)->Result<()>) -> Result<()> {
    let folder=&state.join("updates");
    let versions = folder.join("versions");
    private_directory(&versions)?;
    let temp = tempfile::Builder::new()
        .prefix("install-")
        .tempdir_in(folder)?;
    let staging = temp.path().join("node");
    unpack(archive, &staging, v, target)?;
    let slot = format!("v{v}-{}", weviar_core::identity::random_hex::<16>()?);
    let next = versions.join(&slot);
    fs::rename(&staging, &next)?;
    report(json!({"phase":"switching","latest":v,"slot":slot}))?;
    switch(app, state, pid, Some((&next, v, &slot)), workbench)?;
    report(json!({"phase":"complete","latest":v,"slot":slot}))?;
    prune(&versions, app, &next, || process_commands_with_hooks(state));
    Ok(())
}

pub fn run(
    app: &Path,
    state: &Path,
    action: &str,
    pid: u32,
    expected: &str,
    workbench: bool,
) -> Result<()> {
    if action == "install" {
        version_key(expected)?;
    }
    ensure!(
        matches!(action, "restart" | "check" | "install" | "install-staged"),
        "未知更新操作。"
    );
    let folder = state.join("updates");
    private_directory(&folder)?;
    let lock = operation_lock(&folder)?;
    match lock.try_lock() {
        Ok(()) => (),
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    if action=="install-staged"{
        return staged::run_install(app,state,pid,expected,workbench);
    }
    let report = |value: Value| write_json(&folder.join("status.json"), &value);
    let perform = || -> Result<()> {
        report(json!({"phase":"checking"}))?;
        if action == "restart" {
            report(json!({"phase":"switching","message":"正在重启节点服务。"}))?;
            switch(app, state, pid, None, workbench)?;
            return report(json!({"phase":"complete","message":"节点服务已重启。"}));
        }
        let config = json_file(&app.join("wevia-release.json"))?;
        ensure!(
            config["repository"] == REPOSITORY,
            "发行配置不属于 Weviar。"
        );
        let reference = if action == "install" {
            format!("tags/v{expected}")
        } else {
            "latest".into()
        };
        let Some((release, authenticated)) = release(&reference)? else {
            if action == "install" {
                bail!("所选发行包已不可用，请重新检查。");
            }
            return report(json!({"phase":"no_release","message":"Weviar 尚无正式发行。"}));
        };
        let target = arch();
        let (v, asset) = selected(&release, &config, &target, (action == "install").then_some(expected))?;
        let Some(asset) = asset else {
            return report(json!({"phase":"up_to_date","latest":v}));
        };
        if action == "check" {
            return report(json!({"phase":"available","latest":v}));
        }
        report(json!({"phase":"downloading","latest":v}))?;
        let temp = tempfile::Builder::new().prefix("download-").tempdir_in(&folder)?;
        let archive = temp.path().join("node.zip");
        download(v, asset, &archive, authenticated)?;
        install_archive(app,state,pid,workbench,&archive,v,&target,&report)?;
        Ok(())
    };
    if let Err(e) = perform() {
        report(json!({"phase":"error","message":e.to_string()}))?;
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prune_keeps_active_slots_and_defers_cleanup_without_a_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let versions = tmp.path();
        let slot = |n: u8| {
            let path = versions.join(format!("v1.2.3-{n:032x}"));
            fs::create_dir(&path).unwrap();
            path
        };
        let old = slot(1);
        let installed = slot(2);
        let worker = slot(3);
        let idle = slot(4);
        let previous_app = old.join("app");
        prune(versions, &previous_app, &installed, || bail!("snapshot unavailable"));
        assert!(idle.is_dir() && worker.is_dir());
        prune(versions, &previous_app, &installed, || Ok(b"\r\n ".to_vec()));
        assert!(idle.is_dir() && worker.is_dir());
        let command = format!("worker {}/app/run", worker.file_name().unwrap().to_str().unwrap());
        prune(versions, &previous_app, &installed, || Ok(command.into_bytes()));
        assert!(old.is_dir() && installed.is_dir() && worker.is_dir());
        assert!(!idle.exists());
    }

    #[test]
    fn prune_retains_slot_needed_by_live_claude_hook() {
        let temp = tempfile::tempdir().unwrap();
        let versions = temp.path().join("versions");
        let previous = versions.join(format!("v1.2.3-{:032x}", 1));
        let current = versions.join(format!("v1.2.4-{:032x}", 2));
        let hook = versions.join(format!("v1.2.2-{:032x}", 3));
        for slot in [&previous, &current, &hook] {
            fs::create_dir_all(slot).unwrap();
        }
        let projects = temp.path().join("projects");
        let run = projects.join("p_example/sessions/v_example/terminal-runs").join("a".repeat(32));
        fs::create_dir_all(&run).unwrap();
        let settings = run.join("settings.json");
        fs::write(&settings, json!({"command":hook.join("app/cc_terminal.py")}).to_string()).unwrap();
        let process = format!("claude --settings {}",settings.display()).into_bytes();
        prune(&versions, &previous, &current, || add_referenced_hook_commands(&projects, process));
        assert!(hook.is_dir());
        prune(&versions, &previous, &current, || add_referenced_hook_commands(&projects, b"other terminal".to_vec()));
        assert!(!hook.exists());
    }

    #[test]
    fn interrupted_update_is_recognized_only_after_the_owner_releases_the_lock() {
        let state = tempfile::tempdir().unwrap();
        let updates = state.path().join("updates");
        private_directory(&updates).unwrap();
        write_json(&updates.join("status.json"), &json!({"phase":"switching"})).unwrap();
        let owner = operation_lock(&updates).unwrap();
        owner.try_lock().unwrap();
        assert_eq!(status(state.path())["phase"], "switching");
        drop(owner);
        assert_eq!(status(state.path())["phase"], "error");
    }
    #[test]
    fn staged_archive_uses_the_same_verification_and_unpack_path() -> Result<()> {
        use std::io::Write;
        use zip::write::SimpleFileOptions;
        let tmp = tempfile::tempdir()?;
        let archive = tmp.path().join("received.zip");
        let target = arch();
        let new = "9.8.7";
        let suffix = std::env::consts::EXE_SUFFIX;
        let mut zip = zip::ZipWriter::new(File::create(&archive)?);
        let manifest = json!({"version":new,"node_runtime":"rust"});
        let entries = [
            (if cfg!(windows) {"Wevia.exe"}else{"wevia"}.to_owned(), b"fixture".to_vec()),
            ("app/wevia-release.json".to_owned(), serde_json::to_vec(&manifest)?),
            ("app/web/nodes.html".to_owned(), b"fixture".to_vec()),
            (format!("app/terminal-bin/{target}/workbench{suffix}"), b"fixture".to_vec()),
            (format!("app/terminal-bin/{target}/workbench-terminal{suffix}"), b"fixture".to_vec()),
        ];
        for (name, bytes) in entries {
            zip.start_file(name, SimpleFileOptions::default())?;
            zip.write_all(&bytes)?;
        }
        zip.finish()?;
        let bytes = fs::read(&archive)?;
        let asset = json!({"size":bytes.len(),"digest":format!("sha256:{:x}",Sha256::digest(&bytes))});
        verify_archive(&asset, &archive)?;
        unpack(&archive, &tmp.path().join("valid"), new, &target)?;
        assert!(unpack(&archive, &tmp.path().join("wrong-version"), "9.8.8", &target).is_err());
        assert!(unpack(&archive, &tmp.path().join("wrong-platform"), new, "unsupported").is_err());
        let mut wrong = asset.clone();
        wrong["digest"] = json!(format!("sha256:{}", "0".repeat(64)));
        assert!(verify_archive(&wrong, &archive).is_err());
        wrong = asset.clone();
        wrong["size"] = json!(bytes.len() + 1);
        assert!(verify_archive(&wrong, &archive).is_err());
        let mut damaged = bytes;
        damaged[0] ^= 1;
        fs::write(&archive, damaged)?;
        assert!(verify_archive(&asset, &archive).is_err());
        Ok(())
    }

    #[test]
    fn release_selection_binds_platform_version_and_digest() {
        let config = json!({"version":"0.8.14","archives":{"test":"node-{version}.zip"}});
        let asset = json!({"name":"node-1.0.0.zip","size":1024,"digest":format!("sha256:{}", "0".repeat(64))});
        let mut release = json!({"tag_name":"v1.0.0","assets":[asset]});
        assert!(selected(&release, &config, "test", None).unwrap().1.is_some());
        assert!(selected(&release, &config, "other-platform", None).is_err());
        release["assets"][0]["size"] = json!(MAX_DOWNLOAD + 1);
        assert!(selected(&release, &config, "test", None).is_err());
        release["assets"][0]["size"] = json!(1024);
        release["assets"][0]["digest"] = json!("invalid");
        assert!(selected(&release, &config, "test", None).is_err());
        assert!(valid_slot(&format!("v1.0.0-{}", "a".repeat(32)), "1.0.0"));
        assert!(!valid_slot("../v1.0.0", "1.0.0"));
    }

    #[test]
    fn alpha_requires_an_exact_public_prerelease_and_orders_before_stable() -> Result<()> {
        let mut release = json!({"tag_name":"v0.9.7-alpha.10","draft":false,"prerelease":true});
        let alpha = "0.9.7-alpha.10";
        assert!(release_version(&release, None).is_err());
        assert!(release_version(&release, Some("0.9.7-alpha.2")).is_err());
        assert_eq!(release_version(&release, Some(alpha))?, alpha);
        release["draft"] = json!(true);
        assert!(release_version(&release, Some(alpha)).is_err());
        release["draft"] = json!(false);
        release["prerelease"] = json!(false);
        assert!(release_version(&release, Some(alpha)).is_err());
        assert!(version_key("0.9.6")? < version_key("0.9.7-alpha.2")?);
        assert!(version_key("0.9.7-alpha.2")? < version_key(alpha)?);
        assert!(version_key(alpha)? < version_key("0.9.7")?);
        for invalid in ["0.9.7-alpha.0", "0.9.7-alpha.01", "0.9.7-alpha.1/../2", "0.9.7-alpha."] {
            assert!(version_key(invalid).is_err(), "{invalid}");
        }
        Ok(())
    }
}

// Keep the actual double-click entry separate from the currently executing slot.
// Existing installs can learn the original root from their launcher parent,
// or register it explicitly if they were already upgraded before this feature.
fn root_app(program: &Path, state: &Path) -> Result<PathBuf> {
    let program = dunce::canonicalize(program)?;
    let app = program.parent().context("启动器缺少安装目录。")?.join("app");
    let app = dunce::canonicalize(app)?;
    ensure!(!app.starts_with(state.join("updates/versions")), "请选择原安装目录的启动器，而不是更新槽。");
    ensure!(super::launcher(&app)? == program && program.is_file(), "不是织域顶层启动器。");
    let manifest = json_file(&app.join("wevia-release.json"))?;
    ensure!(manifest["repository"] == REPOSITORY && manifest["node_runtime"] == "rust",
        "启动器不属于 Weviar 原生安装包。");
    version_key(&version(&app)?)?;
    Ok(app)
}

pub fn register_launcher(state: &Path, program: &Path, current: Option<&Path>) -> Result<()> {
    ensure!(!LAUNCHER_RUNNING.load(std::sync::atomic::Ordering::Acquire), "启动器更新正在进行。");
    let app = root_app(program, state)?;
    if let Some(current) = current {
        ensure!(dunce::canonicalize(super::active_app(&app,state))? == dunce::canonicalize(current)?,
            "该启动器不属于当前安装版本，请选择原安装目录。");
    }
    let folder = state.join("updates");
    private_directory(&folder)?;
    write_json(&folder.join("launcher.json"), &json!({"app":app}))?;
    // An explicit re-registration may choose a different install directory.
    write_json(&folder.join("launcher-status.json"), &json!({"phase":"registered"}))
}

#[cfg(target_os="linux")]
fn parent_executable() -> Option<PathBuf> {
    fs::read_link(format!("/proc/{}/exe",unsafe {libc::getppid()})).ok()
}
#[cfg(target_os="macos")]
fn parent_executable() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    extern "C" {
        fn proc_pidpath(pid:i32, buffer:*mut std::ffi::c_void, size:u32) -> i32;
    }
    let mut buffer=[0u8;4096];
    let count=unsafe {proc_pidpath(libc::getppid(),buffer.as_mut_ptr().cast(),buffer.len() as u32)};
    if count <= 0 {return None;}
    let n=buffer.iter().position(|b|*b==0).unwrap_or(buffer.len());
    Some(std::ffi::OsString::from_vec(buffer[..n].to_vec()).into())
}
#[cfg(windows)]
fn parent_executable() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::{Diagnostics::ToolHelp::{CreateToolhelp32Snapshot,Process32FirstW,Process32NextW,PROCESSENTRY32W,TH32CS_SNAPPROCESS},
            Threading::{GetCurrentProcessId,OpenProcess,QueryFullProcessImageNameW,PROCESS_QUERY_LIMITED_INFORMATION}},
    };
    unsafe {
        let snapshot=CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS,0);
        if snapshot==INVALID_HANDLE_VALUE || snapshot.is_null(){return None;}
        let mut entry:PROCESSENTRY32W=std::mem::zeroed();
        entry.dwSize=std::mem::size_of_val(&entry) as u32;
        let mut found=Process32FirstW(snapshot,&mut entry)!=0;
        let mut parent=0;
        while found {
            if entry.th32ProcessID==GetCurrentProcessId(){parent=entry.th32ParentProcessID;break;}
            found=Process32NextW(snapshot,&mut entry)!=0;
        }
        CloseHandle(snapshot);
        if parent==0{return None;}
        let handle=OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION,0,parent);
        if handle.is_null(){return None;}
        let mut buffer=vec![0u16;32768];
        let mut size=buffer.len() as u32;
        let ok=QueryFullProcessImageNameW(handle,0,buffer.as_mut_ptr(),&mut size)!=0;
        CloseHandle(handle);
        ok.then(||std::ffi::OsString::from_wide(&buffer[..size as usize]).into())
    }
}

/// Called from start/serve; an internal slot must not replace a recorded root.
pub fn remember_launcher(app: &Path, state: &Path) {
    if !app.starts_with(state.join("updates/versions")) {
        if let Ok(program)=super::launcher(app) {
            if registered_app(state).is_none() {
                if let Err(e)=register_launcher(state,&program,None){eprintln!("Launcher registration: {e}");}
            }
        }
    } else if registered_app(state).is_none() {
        if let Some(program)=parent_executable() {
            if root_app(&program,state).is_ok() {
                let _=register_launcher(state,&program,None);
            }
        }
    }
}

fn registered_app(state: &Path) -> Option<PathBuf> {
    let record=json_file(&state.join("updates/launcher.json")).ok()?;
    let app=PathBuf::from(record["app"].as_str()?);
    root_app(&super::launcher(&app).ok()?,state).ok()
}

pub(super) fn check_registered_launcher(state: &Path, app: &Path) -> Result<PathBuf> {
    let root=registered_app(state).context("请在织域更新设置中登记原安装目录的启动器。")?;
    ensure!(dunce::canonicalize(super::active_app(&root,state))? == dunce::canonicalize(app)?,
        "当前安装槽不是此启动器所选的正式版本。");
    Ok(root)
}

fn sync_launcher(app: &Path, state: &Path) -> Result<()> {
    let root=check_registered_launcher(state,app)?;
    let source=super::launcher(app)?;
    let target=super::launcher(&root)?;
    if source==target {return Ok(());}
    let bytes=fs::read(&source)?;
    ensure!(!bytes.is_empty(), "新版启动器为空。");
    let previous = fs::read(&target)?;
    if previous != bytes {
        let backup = super::base_launcher(&root)?;
        if !backup.exists() {
            super::transport::atomic(&backup, &previous, true)?;
        }
        ensure!(backup.is_file(), "原始安装版本的启动器不可用。");
        super::transport::atomic(&target, &bytes, true)?;
    }
    Ok(())
}

static LAUNCHER_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn launcher_file_stamp(path: &Path) -> Option<Value> {
    let meta = fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(json!({"size":meta.len(),"modified":modified.as_secs(),"nanos":modified.subsec_nanos()}))
}

pub fn launcher_status(state: &Path, app: &Path) -> Value {
    let Some(root)=registered_app(state) else {return json!({"phase":"unregistered"});};
    let mut result=json_file(&state.join("updates/launcher-status.json")).unwrap_or_else(|_|json!({"phase":"registered"}));
    let path = super::launcher(&root).expect("registered installation");
    if result["version"].as_str() != version(app).ok().as_deref() || result["path"] != json!(&path)
        || result["app"] != json!(app) {
        result = json!({"phase":"registered"});
    } else if result["phase"] == "complete" && launcher_file_stamp(&path).as_ref() != result.get("file") {
        result = json!({"phase":"error","message":"实际启动器文件已变化，请重试更新。"});
    } else if result["phase"] == "pending" && !LAUNCHER_RUNNING.load(std::sync::atomic::Ordering::Acquire) {
        result = json!({"phase":"error","message":"上次启动器更新已中断，请重试。"});
    }
    result["path"] = json!(path);
    result
}

/// The new node owns the replacement, not the old updater whose image may
/// still be locked on Windows. Retry the file replacement independently.
pub fn refresh_launcher(app: &Path, state: &Path) -> Result<()> {
    use std::sync::atomic::Ordering;
    let Some(root) = registered_app(state) else { return Ok(()); };
    if !app.starts_with(state.join("updates/versions")) { return Ok(()); }
    let path = super::launcher(&root)?;
    let (app,state) = (app.to_owned(),state.to_owned());
    let report = state.join("updates/launcher-status.json");
    let v = version(&app)?;
    ensure!(LAUNCHER_RUNNING.compare_exchange(false,true,Ordering::AcqRel,Ordering::Acquire).is_ok(),
        "启动器更新正在进行。");
    let record = json!({"phase":"pending","version":v,"app":app,"path":path});
    if let Err(e) = write_json(&report,&record) {
        LAUNCHER_RUNNING.store(false,Ordering::Release);
        return Err(e);
    }
    let retry_report = report.clone();
    let retry_record = record.clone();
    let spawned = thread::Builder::new().name("wevia-launcher-update".into()).spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(35);
        let mut result = record;
        loop {
            let attempt = (|| -> Result<()> {
                // The candidate is already committed. A locked old image on
                // Windows is handled by atomic replacement's retry, not by
                // taking the update lock and blocking subsequent checks.
                sync_launcher(&app,&state)?;
                result["phase"] = "complete".into();
                result["file"] = launcher_file_stamp(&path).context("无法确认已更新启动器。")?;
                write_json(&report,&result)
            })();
            match attempt {
                Ok(()) => break,
                Err(e) if Instant::now() >= deadline => {
                    result["phase"] = "error".into();
                    result["message"] = e.to_string().into();
                    let _ = write_json(&report,&result);
                    break;
                }
                Err(_) => thread::sleep(Duration::from_millis(500)),
            }
        }
        LAUNCHER_RUNNING.store(false,Ordering::Release);
    });
    if let Err(e) = spawned {
        LAUNCHER_RUNNING.store(false,Ordering::Release);
        let mut result = retry_record;
        result["phase"] = "error".into();
        result["message"] = e.to_string().into();
        let _ = write_json(&retry_report,&result);
        return Err(e.into());
    }
    Ok(())
}

pub fn status(state: &Path) -> Value {
    let path = state.join("updates/status.json");
    let read = || json_file(&path).unwrap_or_else(|_| json!({"phase":"idle"}));
    let active = |v: &Value| {
        matches!(
            v["phase"].as_str(),
            Some("checking" | "downloading" | "switching")
        )
    };
    let current = read();
    if active(&current) {
        if let Ok(file) = operation_lock(&state.join("updates")) {
            if file.try_lock().is_ok() {
                let mut value = read();
                if active(&value) {
                    value["phase"] = "error".into();
                    value["message"] = "上次更新已中断，可以重新检查。".into();
                }
                return value;
            }
        }
    }
    current
}

pub fn spawn(
    app: &Path,
    state: &Path,
    action: &str,
    expected: &str,
    workbench: bool,
) -> Result<Child> {
    if action == "install" {
        version_key(expected)?;
    } else if action=="install-staged" {
        ensure!(staged::valid_id(expected),"安装包暂存编号无效。");
    }
    let folder = state.join("updates");
    private_directory(&folder)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(folder.join("update.log"))?;
    let mut cmd = Command::new(super::runtime_launcher(app)?);
    cmd.arg("__update")
        .arg(action)
        .arg(state)
        .arg(std::process::id().to_string())
        .arg(expected)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    if workbench {
        cmd.arg("--workbench");
    }
    super::detached(&mut cmd);
    Ok(cmd.spawn()?)
}

#[cfg(test)]
mod launcher_tests {
    use super::*;
    #[test]
    fn replaces_only_the_committed_installation_launcher() {
        let temp=tempfile::tempdir().unwrap();
        let root=dunce::canonicalize(temp.path()).unwrap();
        let base=root.join("original/app");
        let state=root.join("state");
        let slot="v9.9.1-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let candidate=state.join("updates/versions").join(slot).join("app");
        for (app,v,image) in [(&base,"9.9.0",&b"old launcher"[..]),(&candidate,"9.9.1",&b"new launcher"[..])] {
            fs::create_dir_all(app).unwrap();
            write_json(&app.join("wevia-release.json"),&json!({"repository":REPOSITORY,"node_runtime":"rust","version":v})).unwrap();
            fs::write(super::super::launcher(app).unwrap(),image).unwrap();
        }
        let original=super::super::launcher(&base).unwrap();
        register_launcher(&state,&original,None).unwrap();
        assert!(register_launcher(&state,&super::super::launcher(&candidate).unwrap(),None).is_err());
        assert!(sync_launcher(&candidate,&state).is_err());
        assert_eq!(fs::read(&original).unwrap(),b"old launcher");
        write_json(&state.join("updates/current.json"),&json!({"version":"9.9.1","slot":slot})).unwrap();
        sync_launcher(&candidate,&state).unwrap();
        assert_eq!(fs::read(&original).unwrap(),b"new launcher");
        let fallback = super::super::runtime_launcher(&base).unwrap();
        assert_ne!(fallback,original);
        assert_eq!(fs::read(&fallback).unwrap(),b"old launcher");
        fs::remove_file(state.join("updates/current.json")).unwrap();
        assert_eq!(super::super::active_app(&base,&state),base);
        assert_eq!(super::super::runtime_launcher(&base).unwrap(),fallback);
    }
}
