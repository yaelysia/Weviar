//! Install the independent terminal and CLI. Python is used only to discover
//! and start the optional Claude SDK dashboard when a Claude CLI is present.
use super::{arch, data_home, private_directory, transport::atomic, write_json};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};
#[cfg(unix)]
use std::process::Stdio;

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
#[inline]
pub(crate) fn executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|st| st.is_file() && st.permissions().mode() & 0o111 != 0)
    }
    #[cfg(windows)]
    path.is_file()
}

pub fn executable(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    let check = |path: PathBuf| executable_file(&path).then_some(path);
    let locate = |path: PathBuf| {
        // npm installs a Unix shell shim alongside the Windows launcher.
        #[cfg(windows)]
        if path.extension().is_none() {
            for ext in ["com", "exe", "bat", "cmd"] {
                if let Some(found) = check(path.with_extension(ext)) {
                    return Some(found);
                }
            }
        }
        check(path)
    };
    if p.components().nth(1).is_some() {
        return locate(p.to_owned());
    }
    env::split_paths(&env::var_os("PATH").unwrap_or_default()).find_map(|mut folder| {
        folder.push(p);
        locate(folder)
    })
}

pub fn user_executable(name: &str) -> Option<PathBuf> {
    executable(name).or_else(|| {
        let path = home().ok()?
            .join(".local/bin")
            .join(format!("{name}{}", env::consts::EXE_SUFFIX));
        executable(path.to_str()?)
    })
}

pub fn install_binary(source: &Path, to: &Path) -> Result<()> {
    // Launch paths recheck installed components. Compare in bounded chunks so
    // an unchanged transport does not allocate two full executable images.
    if executable(to.to_str().unwrap_or_default()).is_some()
        && binary_matches(source, to).unwrap_or(false) {
        return Ok(());
    }
    let data = fs::read(source)?;
    private_directory(to.parent().context("安装目录缺失。")?)?;
    atomic(to, &data, true)?;
    Ok(())
}

fn binary_matches(source: &Path, target: &Path) -> std::io::Result<bool> {
    let mut source = fs::File::open(source)?;
    let mut target = fs::File::open(target)?;
    if source.metadata()?.len() != target.metadata()?.len() { return Ok(false); }
    let mut left = [0u8; 64 * 1024];
    let mut right = [0u8; 64 * 1024];
    loop {
        let count = source.read(&mut left)?;
        if count == 0 { return Ok(target.read(&mut right[..1])? == 0); }
        target.read_exact(&mut right[..count])?;
        if left[..count] != right[..count] { return Ok(false); }
    }
}
/// Stage the release's connectivity component before state-only workers run.
/// Older packages and source checkouts without a bundle retain the official fallback.
pub fn install_transport(app: &Path, state: &Path) -> Result<()> {
    let manifest = match fs::read(app.join("build.json")) {
        Ok(data) => Some(serde_json::from_slice::<Value>(&data).context("节点包构建记录无效。")?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let required = manifest.as_ref()
        .and_then(|value| value.get("components"))
        .and_then(|value| value.get("pigeons"));
    if let Some(component) = required {
        ensure!(component["revision"] == super::transport::BUNDLED_VERSION,
            "节点包声明的 Pigeons 修订与启动器不一致。");
    }
    let name = super::transport::bundled_filename();
    let packaged = app.join("tool-bin").join(arch()).join(&name);
    let source = if packaged.is_file() {
        Some(packaged)
    } else if required.is_none() {
        let built = app.join("output/terminal").join(arch()).join(&name);
        built.is_file().then_some(built)
    } else {
        None
    };
    match source {
        Some(source) => install_binary(&source, &state.join(name))?,
        None => ensure!(required.is_none(), "节点包缺少声明的 Pigeons 修订组件。"),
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
const SKILL_NAME: &str = "weviar";
const LEGACY_SKILL_NAME: &str = "workbench-remote";
const MARKER: &str = "<!-- Managed by Claude Workbench -->";

fn skill(agent: &str) -> Result<PathBuf> {
    Ok(home()?
        .join(match agent {
            "codex" => ".agents",
            "claude-code" => ".claude",
            _ => bail!("请选择 Claude Code 或 Codex。"),
        })
        .join("skills")
        .join(SKILL_NAME)
        .join("SKILL.md"))
}

pub fn managed_skills(state: &Path) -> Vec<String> {
    registered_skills(state, false)
}

fn registered_skills(state: &Path, include_legacy: bool) -> Vec<String> {
    let prefix = format!("{} ", invocation(state));
    ["claude-code", "codex"]
        .into_iter()
        .filter(|a| skill(a).is_ok_and(|path| registered_skill(&path, &prefix, include_legacy)))
        .map(str::to_owned)
        .collect()
}

fn registered_skill(path: &Path, prefix: &str, include_legacy: bool) -> bool {
    let content = fs::read_to_string(path).or_else(|error| {
        if include_legacy && error.kind() == std::io::ErrorKind::NotFound {
            fs::read_to_string(path.parent().unwrap().with_file_name(LEGACY_SKILL_NAME).join("SKILL.md"))
        } else {
            Err(error)
        }
    });
    content.is_ok_and(|text| text.contains(MARKER) && text.lines().any(|line| line.starts_with(prefix)))
}

pub fn install_skill(app: &Path, state: &Path, agent: &str) -> Result<Value> {
    let path = skill(agent)?;
    let destination = path.parent().unwrap();
    let command = invocation(state);
    install_skill_files(&app.join("skills").join(SKILL_NAME), destination, &command)?;
    retire_legacy_skill(destination, &data_home()?.join("retired-skills"), &command)?;
    Ok(json!({"accepted":true,"skill":path}))
}

pub fn install_agent(app: &Path, state: &Path, agent: &str, port: u16) -> Result<Value> {
    if agent == "claude-code" {
        discovery::ensure_mcp(port)?;
    }
    install_skill(app,state,agent)
}

fn retire_legacy_skill(destination: &Path, archive: &Path, command: &str) -> Result<()> {
    let legacy = destination.with_file_name(LEGACY_SKILL_NAME);
    let entry = legacy.join("SKILL.md");
    if !fs::symlink_metadata(&legacy).is_ok_and(|m| m.is_dir() && crate::storage::batch::ordinary(&m))
        || !fs::symlink_metadata(&entry).is_ok_and(|m| m.is_file() && crate::storage::batch::ordinary(&m))
        || !registered_skill(&entry, &format!("{command} "), false)
    {
        return Ok(());
    }
    // Preserve user additions while removing this installation from discovery.
    private_directory(archive)?;
    ensure!(crate::storage::batch::ordinary(&fs::symlink_metadata(archive)?),
        "旧 Skill 的存放目录不能是链接。");
    let retired = tempfile::Builder::new().prefix("skill-").tempdir_in(archive)?;
    fs::rename(legacy, retired.path().join("previous"))
        .context("新版 Skill 已安装，无法移出旧托管 Skill，请检查目录权限。")?;
    let _ = retired.keep();
    Ok(())
}

fn install_skill_files(source:&Path,destination:&Path,command:&str)->Result<()> {
    let mut files=Vec::new();
    for entry in fs::read_dir(source.join("references"))? {
        let entry=entry?;
        if entry.file_type()?.is_file() && entry.path().extension().is_some_and(|ext|ext=="md") {
            files.push(PathBuf::from("references").join(entry.file_name()));
        }
    }
    files.sort();
    ensure!(!files.is_empty(),"节点包缺少 Skill 参考文件");
    let entry = fs::read_to_string(source.join("SKILL.md"))?;
    for link in entry.split("](references/").skip(1) {
        let (name, _) = link.split_once(')').context("无效的 Skill 参考链接")?;
        ensure!(files.contains(&PathBuf::from("references").join(name)),
            "节点包缺少 Skill 参考文件 references/{name}");
    }
    // Publish the entry only after all referenced files are present.
    files.push(PathBuf::from("SKILL.md"));
    // A personal references directory may itself point outside the skill.
    for relative in [Path::new(""), Path::new("references")].into_iter().chain(files.iter().map(PathBuf::as_path)) {
        let target = destination.join(relative);
        match fs::symlink_metadata(&target) {
            Ok(meta) => ensure!(crate::storage::batch::ordinary(&meta),
                "已存在用户链接，请保留或重命名后再接入：{}", target.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut pending=Vec::new();
    for relative in files {
        let path=destination.join(&relative);
        let template=fs::read_to_string(source.join(relative))?;
        ensure!(template.contains(MARKER),"Skill 模板缺少托管标识");
        let previous=match fs::read_to_string(&path) {
            Ok(s)=>Some(s),
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>None,
            Err(e)=>return Err(e.into()),
        };
        ensure!(previous.as_ref().is_none_or(|s|s.contains(MARKER)),
            "已存在用户文件，请保留或重命名后再接入：{}",path.display());
        let text=template.replace("__WORKBENCH_COMMAND__",command);
        if previous.as_deref().map(|s|s.trim_start_matches('\u{feff}'))!=Some(&text) {
            pending.push((path,text));
        }
    }
    for (path,text) in pending {
        let parent = path.parent().unwrap();
        private_directory(parent).with_context(|| {
            format!("无法创建 Weviar Skill 目录 {}，请核对节点运行账户的写权限。", parent.display())
        })?;
        atomic(&path,text.as_bytes(),false).with_context(|| {
            format!("无法写入 Weviar Skill 文件 {}，请核对节点运行账户的写权限。", path.display())
        })?;
    }
    Ok(())
}

pub fn restore_claude_mcp(state: &Path, port: u16) -> Result<()> {
    if managed_skills(state).iter().any(|agent| agent == "claude-code") {
        discovery::ensure_mcp(port)?;
    }
    Ok(())
}

#[cfg(windows)]
fn worker_access(app: &Path, program: &Path) -> Result<()> {
    let root = data_home()?;
    let versions = root.join("pigeons/updates/versions");
    // Never propagate permissions into a developer checkout or a state directory.
    let packaged = app.file_name().is_some_and(|n| n == "app")
        && app.parent().is_some_and(|p| p.parent() == Some(versions.as_path())
            && p.file_name().and_then(|n| n.to_str()).is_some_and(|slot|
                super::version(app).is_ok_and(|v| super::update::valid_slot(slot, &v))));
    let powershell = PathBuf::from(env::var_os("WINDIR").context("找不到系统目录")?)
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut command = Command::new(powershell);
    command.args(["-NoProfile", "-NonInteractive", "-Command", include_str!("components/worker-access.ps1")])
        .env("WEVIAR_PROGRAM_ROOT", root).env("WEVIAR_PROGRAM_FILE", program)
        .env_remove("WEVIAR_PROGRAM_APP");
    if packaged { command.env("WEVIAR_PROGRAM_APP", app); }
    super::update::output(&mut command, 12, 4096).context("检查普通会话的程序读取和执行权限失败")?;
    Ok(())
}

pub fn install_cli(app: &Path, state: &Path, port: u16) -> Result<()> {
    install_transport(app, state)?;
    let source = bin(app, "workbench")?;
    let target = cli(state);
    install_binary(&source, &target)?;
    let program = data_home()?.join("bin").join(source.file_name().unwrap());
    install_binary(&source, &program)?;
    #[cfg(windows)]
    if let Err(error) = worker_access(app, &program) {
        eprintln!("Worker access: {error:#}");
    }
    let binding = data_home()?.join(format!("node-cli-{port}.json"));
    let value = json!({"command":dunce::canonicalize(target)?});
    if super::json_file(&binding).ok().as_ref() != Some(&value) {
        write_json(&binding, &value)?;
    }
    for agent in registered_skills(state, true) {
        if let Err(error)=install_skill(app,state,&agent) {
            // A custom reference must not prevent the node CLI from updating.
            eprintln!("Agent Skill ({agent}): {error}");
        }
    }
    Ok(())
}
// A pre-upgrade Windows server may hold the old CLI open. Use the bundled
// launcher in that case, never the stale executable at the destination.
fn install_terminal(app: &Path, cmd: PathBuf) -> Result<PathBuf> {
    let source = bin(app, "workbench-terminal")?;
    if let Err(err) = install_binary(&source, &cmd) {
        if !cfg!(windows)
            || !cmd.is_file()
            || !err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(32 | 33)))
        {
            return Err(err);
        }
        return Ok(source);
    }
    Ok(cmd)
}
pub fn ensure_terminal(app: &Path) -> Result<()> {
    let launcher = install_terminal(app, terminal_program()?)?;
    super::update::output(Command::new(launcher).arg("ensure"), 6, 65536)?;
    crate::terminal_client::current(&crate::terminal_client::home()?)?;
    Ok(())
}
pub fn terminal_ready() -> bool {
    terminal_program().is_ok_and(|program| program.is_file())
        && crate::terminal_client::home()
            .and_then(|dir| crate::terminal_client::current(&dir))
            .is_ok()
}
pub fn terminal_agent_ready() -> bool {
    crate::terminal_client::home()
        .and_then(|dir| crate::terminal_client::client(&dir,"agent-features",""))
        .is_ok_and(|(_,body)|body==b"1")
}
/// Peers repeat a command only when the installed helper recognizes it. That
/// file can lag behind this node while Windows keeps it in use, so ask the
/// file itself, once per version of it.
pub fn command_protocol() -> bool {
    type Seen = (Option<std::time::SystemTime>, u64, bool);
    static SEEN: std::sync::Mutex<Option<Seen>> = std::sync::Mutex::new(None);
    let Ok(program) = data_home().map(|p| p.join("bin").join(format!("workbench{}", env::consts::EXE_SUFFIX))) else { return false };
    let Ok(file) = fs::metadata(&program) else { return false };
    let modified = file.modified().ok();
    let mut seen = SEEN.lock().unwrap();
    if let Some((at, size, supported)) = *seen {
        if (at, size) == (modified, file.len()) { return supported; }
    }
    let supported = super::update::output(Command::new(&program).args(["terminal-rpc", "version"]), 5, 64)
        .is_ok_and(|text| text.trim_ascii() == crate::terminal_agent::PROTOCOL.to_string().as_bytes());
    *seen = Some((modified, file.len(), supported));
    supported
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
#[cfg(unix)]
static TERMINAL_LAUNCHERS: std::sync::Mutex<Vec<std::process::Child>> = std::sync::Mutex::new(Vec::new());

#[cfg(unix)]
fn launch_terminal(cmd: &mut Command) -> Result<()> {
    super::detached(cmd);
    let child = cmd.stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()?;
    TERMINAL_LAUNCHERS.lock().unwrap().push(child);
    Ok(())
}

#[cfg(unix)]
pub(super) fn reap_terminal_launchers() {
    TERMINAL_LAUNCHERS
        .lock()
        .unwrap()
        .retain_mut(|child| matches!(child.try_wait(), Ok(None)));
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
                .env("WEVIAR_TRAFFIC","interactive")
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
        launch_terminal(&mut cmd)?;
        launched = true;
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if ["DISPLAY", "WAYLAND_DISPLAY"].iter().any(|name| {
        env::var_os(name).is_some_and(|display| !display.is_empty())
    }) {
        for (name, flag) in [
            ("x-terminal-emulator", "-e"),
            ("gnome-terminal", "--"),
            ("konsole", "-e"),
            ("xterm", "-e"),
        ] {
            if let Some(bin) = executable(name) {
                let mut cmd = Command::new(bin);
                cmd.env("WEVIAR_TRAFFIC","interactive").arg(flag).args(command);
                launch_terminal(&mut cmd)?;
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
    let data = super::update::output(Command::new(&command[0]).env("WEVIAR_TRAFFIC","interactive").args(&command[1..]), 30, 4 << 20)?;
    terminal_reply(op, &data)
}

pub fn local_terminal(op: &str, id: &str) -> Result<Value> {
    ensure!(matches!(op, "list" | "new" | "close"), "终端操作无效。");
    let dir = crate::terminal_client::home()?;
    let (_, data) = crate::terminal_client::client(&dir, op, id)?;
    terminal_reply(op, &data)
}

fn terminal_reply(op: &str, data: &[u8]) -> Result<Value> {
    if op == "close" {
        return Ok(json!({"accepted":true}));
    }
    let value: Value = serde_json::from_slice(data)?;
    Ok(if op == "list" {
        json!({"sessions":value})
    } else {
        json!({"session":value})
    })
}

mod discovery;
pub use discovery::{claude, claude_cli, claude_state};
pub(crate) use discovery::{sdk_command, sdk_status};

#[cfg(all(test, unix))]
mod launcher_tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn reaps_finished_terminal_launchers() {
        launch_terminal(Command::new("/bin/sh").args(["-c", "exit 0"])).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !TERMINAL_LAUNCHERS.lock().unwrap().is_empty() {
            reap_terminal_launchers();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}


#[cfg(test)]
mod skill_tests {
    use super::*;

    #[test]
    fn binary_install_reuses_identical_files_and_checks_content_beyond_first_chunk() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let target = temp.path().join("installed");
        let mut bytes = vec![7u8; 70_000];
        fs::write(&source, &bytes).unwrap();
        install_binary(&source, &target).unwrap();
        let existing = same_file::Handle::from_path(&target).unwrap();
        install_binary(&source, &target).unwrap();
        assert_eq!(existing, same_file::Handle::from_path(&target).unwrap(),
            "unchanged executable must keep its original file");
        drop(existing);
        bytes[69_999] = 8;
        fs::write(&source, &bytes).unwrap();
        install_binary(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), bytes);
        fs::write(&source, b"shorter").unwrap();
        install_binary(&source, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"shorter");
    }

    #[test]
    fn legacy_skill_triggers_install_only_when_bound_to_this_node() {
        let temp = tempfile::tempdir().unwrap();
        let old = temp.path().join(LEGACY_SKILL_NAME);
        fs::create_dir(&old).unwrap();
        fs::write(old.join("SKILL.md"), format!("{MARKER}\nfixture devices\n")).unwrap();
        let target = temp.path().join(SKILL_NAME).join("SKILL.md");

        assert!(!registered_skill(&target, "fixture ", false));
        assert!(!registered_skill(&target, "other-node ", true));
        assert!(registered_skill(&target, "fixture ", true));

        fs::create_dir(target.parent().unwrap()).unwrap();
        fs::write(&target, "Personal skill").unwrap();
        assert!(!registered_skill(&target, "fixture ", true));
    }

    #[test]
    fn retired_skill_preserves_files_and_requires_the_current_binding() {
        let temp = tempfile::tempdir().unwrap();
        let skills = temp.path().join("skills");
        let legacy = skills.join(LEGACY_SKILL_NAME);
        let destination = skills.join(SKILL_NAME);
        let archive = temp.path().join("retired-skills");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("SKILL.md"), format!("{MARKER}\nfixture devices\n")).unwrap();
        fs::write(legacy.join("personal.md"), "user notes").unwrap();
        retire_legacy_skill(&destination, &archive, "other-node").unwrap();
        assert!(legacy.is_dir());
        assert!(!archive.exists());

        retire_legacy_skill(&destination, &archive, "fixture").unwrap();
        retire_legacy_skill(&destination, &archive, "fixture").unwrap();
        assert!(!legacy.exists());
        let retired: Vec<_> = fs::read_dir(archive).unwrap().collect::<std::io::Result<_>>().unwrap();
        assert_eq!(retired.len(), 1);
        assert_eq!(fs::read_to_string(retired[0].path().join("previous/personal.md")).unwrap(), "user notes");
    }

    #[test]
    fn reference_install_preserves_personal_files_and_preflights_conflicts() {
        let temp=tempfile::tempdir().unwrap();
        let source=temp.path().join("template");
        let target=temp.path().join("installed");
        fs::create_dir_all(source.join("references")).unwrap();
        fs::create_dir_all(target.join("references")).unwrap();
        let old=format!("{MARKER}\nold-command devices\n");
        let template=format!("{MARKER}\n__WORKBENCH_COMMAND__ devices\n[Reference](references/devices.md)\n");
        let reference=format!("{MARKER}\nGuide");
        fs::write(source.join("SKILL.md"),&template).unwrap();
        fs::write(source.join("references/other.md"),&reference).unwrap();
        assert!(install_skill_files(&source,&target,"new-command").is_err());
        assert!(!target.join("SKILL.md").exists());
        fs::write(source.join("references/devices.md"),&reference).unwrap();
        fs::write(target.join("SKILL.md"),&old).unwrap();
        fs::write(target.join("references/custom.md"),"personal").unwrap();
        fs::write(target.join("references/devices.md"),"personal conflict").unwrap();
        assert!(install_skill_files(&source,&target,"new-command").is_err());
        assert_eq!(fs::read_to_string(target.join("SKILL.md")).unwrap(),old);
        assert_eq!(fs::read_to_string(target.join("references/devices.md")).unwrap(),"personal conflict");
        fs::remove_file(target.join("references/devices.md")).unwrap();
        install_skill_files(&source,&target,"new-command").unwrap();
        assert_eq!(fs::read_to_string(target.join("SKILL.md")).unwrap(),template.replace("__WORKBENCH_COMMAND__","new-command"));
        assert_eq!(fs::read_to_string(target.join("references/devices.md")).unwrap(),reference);
        assert_eq!(fs::read_to_string(target.join("references/custom.md")).unwrap(),"personal");
        install_skill_files(&source,&target,"new-command").unwrap();
        #[cfg(unix)]
        {
            let outside = temp.path().join("personal-guides");
            fs::rename(target.join("references"), &outside).unwrap();
            std::os::unix::fs::symlink(&outside, target.join("references")).unwrap();
            assert!(install_skill_files(&source,&target,"newer-command").is_err());
        }
    }
}
