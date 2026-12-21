use crate::node::transport::quiet;
use std::env;
use std::io::{self, BufRead, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

const APP_SERVER: &[&str] = &[
    "app-server",
    "--stdio",
    "--enable",
    "default_mode_request_user_input",
];

fn error(message: &str) -> io::Error {
    io::Error::other(message)
}

pub(crate) fn executable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(windows)]
    metadata.is_file()
}

#[cfg(windows)]
fn desktop_codex() -> Option<PathBuf> {
    // Resolving the AppX installation starts PowerShell. Keep the result for
    // the short interval in which a user opens and pages through a thread.
    // PATH and WORKBENCH_CODEX still take precedence on every call.
    static CACHE: std::sync::Mutex<Option<(std::time::Instant, PathBuf)>> = std::sync::Mutex::new(None);
    let mut cached=CACHE.lock().unwrap_or_else(|e|e.into_inner());
    if let Some((at,path))=cached.as_ref() {
        if at.elapsed()<std::time::Duration::from_secs(60) && executable(path) {
            return Some(path.clone());
        }
    }
    *cached=None;
    let powershell = PathBuf::from(env::var_os("WINDIR")?)
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let result = quiet(&mut Command::new(powershell))
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            r#"[Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)
Get-AppxPackage -Name OpenAI.Codex -ErrorAction SilentlyContinue |
    Select-Object -First 1 -ExpandProperty InstallLocation"#,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let installed = std::str::from_utf8(&result.stdout).ok()?.trim();
    if installed.is_empty() {
        return None;
    }
    let path = Path::new(installed).join(r"app\resources\codex.exe");
    if !executable(&path) {return None;}
    *cached=Some((std::time::Instant::now(),path.clone()));
    Some(path)
}

pub fn codex() -> io::Result<Command> {
    // Provider operations use pipes or log files, including the version
    // and login probes that run without a ChildGroup.
    let mut command = resolve_codex()?;
    if let Some(path) = proxy_file() {
        configure_proxy(&mut command, &path)?;
    }
    quiet(&mut command);
    Ok(command)
}

// Only an executing account can opt its CLI into a local HTTP proxy.
// This is never a remote task argument or an ambient change to the node.
pub(crate) fn proxy_file() -> Option<PathBuf> {
    crate::node::data_home().ok().map(|home| home.join("codex-proxy-port"))
}

fn configure_proxy(command: &mut Command, path: &Path) -> io::Result<()> {
    let invalid = || error("codex-proxy-port 必须是本机 HTTP 代理端口 (1–65535)");
    let mut value = String::new();
    match std::fs::File::open(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
        Ok(file) => file.take(32).read_to_string(&mut value)?,
    };
    if value.len() >= 32 { return Err(invalid()); }
    let port = value.trim().parse::<std::num::NonZeroU16>().map_err(|_| invalid())?;
    let url = format!("http://127.0.0.1:{port}");
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
        command.env(key, &url);
    }
    let mut skip = vec!["127.0.0.1".to_owned(),"localhost".to_owned(),"::1".to_owned()];
    for key in ["NO_PROXY","no_proxy"] {
        if let Ok(prior) = env::var(key) {
            for name in prior.split(',').map(str::trim).filter(|v| !v.is_empty()) {
                if !skip.iter().any(|s| s == name) { skip.push(name.to_owned()); }
            }
        }
    }
    let bypass = skip.join(",");
    command.env("NO_PROXY",&bypass).env("no_proxy",bypass);
    Ok(())
}

#[test]
fn codex_proxy_is_opt_in_loopback_only_and_preserves_local_mcp() {
    let dir=tempfile::tempdir().unwrap();
    let path=dir.path().join("port");
    let mut cmd=Command::new("codex");
    configure_proxy(&mut cmd,&path).unwrap();
    assert_eq!(cmd.get_envs().count(),0);
    for invalid in ["0","65536","8080\nother","http://somewhere:80"] {
        std::fs::write(&path,invalid).unwrap();
        assert!(configure_proxy(&mut cmd,&path).is_err());
    }
    std::fs::write(&path,"17890\n").unwrap();
    configure_proxy(&mut cmd,&path).unwrap();
    let vars:std::collections::HashMap<_,_>=cmd.get_envs().map(|(k,v)|
        (k.to_str().unwrap().to_ascii_uppercase(),v.unwrap().to_str().unwrap())).collect();
    for name in ["HTTP_PROXY","HTTPS_PROXY","ALL_PROXY"] {
        assert_eq!(vars[name],"http://127.0.0.1:17890");
    }
    assert!(vars["NO_PROXY"].starts_with("127.0.0.1,localhost,::1"));
}

fn resolve_codex() -> io::Result<Command> {
    if let Some(path) = env::var_os("WORKBENCH_CODEX").filter(|p| !p.is_empty()) {
        if let Some(found) = path
            .to_str()
            .and_then(crate::node::components::executable)
        {
            return Ok(Command::new(found));
        }
        return Err(error("WORKBENCH_CODEX does not point to an executable"));
    }
    let path = env::var_os("PATH").unwrap_or_default();
    #[cfg(unix)]
    let home = env::var_os("HOME").map(PathBuf::from);
    #[cfg(windows)]
    let home = env::var_os("USERPROFILE").map(PathBuf::from);
    let locations = env::split_paths(&path)
        .chain(home.iter().map(|p| p.join(".local/bin")))
        .chain(env::var_os("APPDATA").map(|p| PathBuf::from(p).join("npm")));
    #[cfg(windows)]
    let names = ["codex.exe", "codex.cmd"];
    #[cfg(unix)]
    let names = ["codex"];
    for directory in locations.filter(|dir| dir.is_absolute()) {
        for name in names {
            let file = directory.join(name);
            if executable(&file) {
                return Ok(Command::new(file));
            }
        }
    }
    #[cfg(windows)]
    if let Some(path) = desktop_codex() {
        return Ok(Command::new(path));
    }
    #[cfg(unix)]
    if let Some(nvm) = env::var_os("NVM_DIR")
        .map(PathBuf::from)
        .or_else(|| home.map(|p| p.join(".nvm")))
    {
        if nvm.join("nvm.sh").is_file() {
            let found = Command::new("bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "-c",
                    r#". "$NVM_DIR/nvm.sh" --no-use && nvm which default"#,
                ])
                .env("NVM_DIR", nvm)
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output();
            if let Ok(result) = found {
                if result.status.success() {
                    let node = String::from_utf8_lossy(&result.stdout);
                    if let Some(directory) =
                        Path::new(node.trim()).parent().filter(|p| p.is_absolute())
                    {
                        let file = directory.join("codex");
                        if executable(&file) {
                            let mut command = Command::new(file);
                            command.env(
                                "PATH",
                                env::join_paths(
                                    std::iter::once(directory.to_owned())
                                        .chain(env::split_paths(&path)),
                                )
                                .map_err(io::Error::other)?,
                            );
                            return Ok(command);
                        }
                    }
                }
            }
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(exe) = crate::node::components::executable("codex.exe") {
            return Ok(Command::new(exe));
        }
        let powershell = Path::new("/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe");
        if powershell.is_file() {
            let found = Command::new(powershell).args(["-NoProfile", "-NonInteractive", "-Command",
                "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $cli=Get-Command codex.exe -CommandType Application -ErrorAction SilentlyContinue; if ($cli) { $cli.Source; exit }; $p=Get-AppxPackage -Name OpenAI.Codex | Select-Object -First 1; if ($p) { Join-Path $p.InstallLocation 'app\\resources\\codex.exe' }"])
                .stdin(Stdio::null()).output()?;
            let windows = String::from_utf8_lossy(&found.stdout);
            if found.status.success() && !windows.trim().is_empty() {
                let translated = Command::new("wslpath")
                    .args(["-u", windows.trim()])
                    .stdin(Stdio::null())
                    .output()?;
                if translated.status.success() {
                    let path = PathBuf::from(String::from_utf8_lossy(&translated.stdout).trim());
                    if executable(&path) {
                        return Ok(Command::new(path));
                    }
                }
            }
        }
    }
    Err(error(
        "Codex CLI was not found in this account's environment",
    ))
}

pub(crate) fn canonical(path: &Path) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    #[cfg(windows)]
    {
        // Codex and Git consume ordinary drive-letter or UNC paths.
        let text = path.to_str().ok_or_else(|| error("Invalid Windows path"))?;
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            return Ok(PathBuf::from(format!(r"\\{unc}")));
        }
        if let Some(normal) = text.strip_prefix(r"\\?\") {
            return Ok(PathBuf::from(normal));
        }
    }
    Ok(path)
}

fn git(path: &Path, args: &[&str]) -> io::Result<String> {
    let result = quiet(&mut Command::new("git"))
        .arg("-C")
        .arg(path)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if !result.status.success() {
        return Err(error("Git could not verify the selected workspace"));
    }
    let output = String::from_utf8(result.stdout).map_err(io::Error::other)?;
    let line = output.strip_suffix('\n').unwrap_or(&output);
    #[cfg(windows)]
    let line = line.strip_suffix('\r').unwrap_or(line);
    Ok(line.to_owned())
}

pub(crate) fn resolve_worktree(workspace: &Path, hint: &str) -> io::Result<PathBuf> {
    if hint.is_empty() {
        return Ok(workspace.to_owned());
    }
    let candidate = canonical(&workspace.join(hint))?;
    if candidate == workspace {
        return Ok(candidate);
    }
    let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    let root = canonical(Path::new(&git(workspace, &common)?))?;
    let other = canonical(Path::new(&git(&candidate, &common)?))?;
    let top = canonical(Path::new(&git(
        &candidate,
        &["rev-parse", "--show-toplevel"],
    )?))?;
    if root != other || top != candidate {
        return Err(error(
            "The selected worktree does not belong to the target workspace",
        ));
    }
    let git_dir = canonical(Path::new(&git(
        &candidate,
        &["rev-parse", "--absolute-git-dir"],
    )?))?;
    let marker = candidate.join(".git");
    if git_dir == root && git_dir == marker {
        return Ok(candidate);
    }
    if git_dir.parent() == Some(root.join("worktrees").as_path()) {
        let backlink = std::fs::read_to_string(git_dir.join("gitdir"))?;
        if canonical(&git_dir.join(backlink.trim_end_matches(['\r', '\n'])))? == marker {
            return Ok(candidate);
        }
    }
    Err(error(
        "The selected worktree is not registered for the target workspace",
    ))
}

pub(crate) fn inside(root: &Path, value: &str, file: bool) -> io::Result<PathBuf> {
    let path = Path::new(value);
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(error("Use a path inside the selected worktree"));
    }
    let path = canonical(&root.join(path))?;
    if !path.starts_with(root) || (file && !path.is_file()) || (!file && !path.is_dir()) {
        return Err(error(
            "The requested path is unavailable inside the selected worktree",
        ));
    }
    Ok(path)
}

pub(crate) fn read_value(reader: &mut impl BufRead) -> io::Result<String> {
    let mut length = String::new();
    let count = reader.by_ref().take(10).read_line(&mut length)?;
    let length: usize = length
        .strip_suffix('\n')
        .and_then(|n| n.parse().ok())
        .filter(|&n| n <= 1_048_576 && count > 1)
        .ok_or_else(|| error("Invalid Workbench Codex field length"))?;
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(io::Error::other)
}

fn write_value(writer: &mut impl Write, value: &str) -> io::Result<()> {
    writeln!(writer, "{}", value.len())?;
    writer.write_all(value.as_bytes())
}

fn serve() -> io::Result<i32> {
    let mut input = io::stdin().lock();
    let version = read_value(&mut input)?;
    if version != "workbench-codex-1" {
        return Err(error("Incompatible Workbench Codex protocol"));
    }
    let workspace = read_value(&mut input)?;
    let worktree = read_value(&mut input)?;
    let cwd = read_value(&mut input)?;
    let head = read_value(&mut input)?;
    let skip_git = read_value(&mut input)? == "1";
    let count: usize = read_value(&mut input)?.parse().map_err(io::Error::other)?;
    let images: Vec<_> = (0..count)
        .map(|_| read_value(&mut input))
        .collect::<io::Result<_>>()?;
    drop(input);
    let workspace = Path::new(&workspace);
    if !workspace.is_absolute() || !workspace.is_dir() {
        return Err(error(
            "Provide an existing absolute workspace path on the execution device",
        ));
    }
    let root = resolve_worktree(&canonical(workspace)?, &worktree)?;
    // Repeated remote requests carry the cwd returned by the previous handshake.
    #[cfg(target_os = "linux")]
    let cwd = if cwd.starts_with(r"\\")
        || (cwd.as_bytes().get(1) == Some(&b':')
            && matches!(cwd.as_bytes().get(2), Some(b'/' | b'\\')))
    {
        crate::agent::worker::wsl_path("-u", &cwd)?
    } else {
        cwd
    };
    let cwd = inside(&root, &cwd, false)?;
    let images: Vec<_> = images
        .iter()
        .map(|path| inside(&root, path, true))
        .collect::<io::Result<_>>()?;
    if !skip_git && git(&cwd, &["rev-parse", "--is-inside-work-tree"])? != "true" {
        return Err(error(
            "Codex requires a Git worktree unless skip_git_repo_check is set",
        ));
    }
    if !head.is_empty()
        && !git(&root, &["rev-parse", "--verify", "HEAD"])?.starts_with(&head.to_ascii_lowercase())
    {
        return Err(error(
            "Target Git HEAD does not match the requested revision",
        ));
    }
    let mut header = Vec::new();
    write_value(&mut header, "workbench-codex-1")?;
    let mut command = codex()?;
    let utf8 = |p: &Path| {
        p.to_str()
            .ok_or_else(|| error("Codex paths must be UTF-8"))
            .map(str::to_owned)
    };
    write_value(&mut header, &utf8(&root)?)?;
    for path in std::iter::once(&cwd).chain(&images) {
        let cli_path =
            crate::agent::worker::cli_path(&command, &utf8(path)?)?;
        write_value(&mut header, &cli_path)?;
    }
    crate::agent::relay(command.args(APP_SERVER).current_dir(&cwd), &header)
}

fn code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

pub fn run(operation: &str) -> io::Result<i32> {
    match operation {
        "cli-info" => {
            let mut command = codex()?;
            let path = command.get_program().to_owned();
            let version = command.arg("--version").stdin(Stdio::null()).output();
            let mut out = io::stdout().lock();
            out.write_all(path.to_string_lossy().as_bytes())?;
            out.write_all(&[0])?;
            if let Ok(result) = version {
                if result.status.success() {
                    out.write_all(&result.stdout)?;
                }
            }
            Ok(0)
        }
        "probe" => {
            let status = codex()?
                .args(["login", "status"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()?;
            Ok(code(status))
        }
        "probe-stdio" => {
            let mut command = codex()?;
            command.args(APP_SERVER);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                Err(command.exec())
            }
            #[cfg(windows)]
            {
                command.status().map(code)
            }
        }
        "serve" => serve(),
        "models" => {
            for (args, source) in [
                (vec!["debug", "models"], "cli_catalog"),
                (vec!["debug", "models", "--bundled"], "bundled_catalog"),
            ] {
                let result = codex()?.args(args).stdin(Stdio::null()).output()?;
                if result.status.success() {
                    let mut output = io::stdout().lock();
                    writeln!(output, "{source}")?;
                    output.write_all(&result.stdout)?;
                    return Ok(0);
                }
                io::stderr().write_all(&result.stderr)?;
            }
            Ok(1)
        }
        "archive" => {
            let id = read_value(&mut io::stdin().lock())?;
            if id.len() != 36 || id.bytes().any(|b| !b.is_ascii_hexdigit() && b != b'-') {
                return Err(error("Invalid Codex session identity"));
            }
            codex()?
                .args(["archive", &id])
                .stdin(Stdio::null())
                .status()
                .map(code)
        }
        _ => Err(error("Unknown Workbench Codex provider operation")),
    }
}
