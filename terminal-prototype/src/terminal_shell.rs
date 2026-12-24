//! WSL discovery and launch run under the selected Windows execution account.
use std::{ffi::OsStr, io, path::{Path, PathBuf}};

pub const WSL_CAPABILITY: &str = "terminal.wsl.v1";

pub(crate) fn check_distribution(name: &str) -> io::Result<()> {
    if name.trim().is_empty() || name.len() > 1024 || name.chars().any(char::is_control) {
        return Err(io::Error::other("WSL 发行版名称无效。"));
    }
    Ok(())
}

pub fn wsl_launch<'a>(name: &'a str, cwd: Option<&'a Path>) -> io::Result<(PathBuf, [&'a OsStr; 4])> {
    check_distribution(name)?;
    let program = wsl_program().ok_or_else(|| io::Error::other("当前执行账户的 WSL 不可用。"))?;
    if !list(&program).iter().any(|installed| installed == name) {
        return Err(io::Error::other("当前执行账户找不到所选 WSL 发行版。"));
    }
    Ok((program, [OsStr::new("--distribution"), OsStr::new(name), OsStr::new("--cd"),
        cwd.map_or_else(|| OsStr::new("~"), Path::as_os_str)]))
}

/// Run a script in a distribution. The launcher reads it from its own stdin,
/// so neither PowerShell nor wsl.exe ever parses the user's quoting.
pub(crate) fn wsl_script(name: &str, shell: &str, cwd: Option<&str>, script: &str) -> io::Result<(std::process::Command, String)> {
    check_distribution(name)?;
    let program = wsl_program().ok_or_else(|| io::Error::other("当前执行账户的 WSL 不可用。"))?;
    let linux = cwd.filter(|dir| dir.starts_with('/'));
    let windows = cwd.filter(|_| linux.is_none());
    if windows.is_some_and(|dir| !Path::new(dir).is_absolute() || !Path::new(dir).is_dir()) {
        return Err(io::Error::other("WSL 工作目录须为 Linux 绝对路径，或执行账户可访问的 Windows 绝对目录。"));
    }
    let mut command = std::process::Command::new(program);
    command.args(["--distribution", name, "--cd", windows.unwrap_or("~"), "--exec", "/bin/sh"])
        .env("WSL_UTF8", "1");
    Ok((command, launcher(shell, linux, script)?))
}

/// A login shell supplies the PATH that an interactive user of the
/// distribution has. It hands over to a plain shell, because `~/.bash_logout`
/// would otherwise run last and could replace the exit code of the script.
/// The script itself gets an empty stdin.
fn launcher(shell: &str, cwd: Option<&str>, script: &str) -> io::Result<String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let run = match shell {
        "native" => "command -v bash >/dev/null 2>&1 && exec bash -lc 'exec bash -c \"$0\"' \"$s\" </dev/null\nexec /bin/sh -lc 'exec /bin/sh -c \"$0\"' \"$s\" </dev/null\n",
        "bash" => "exec bash -lc 'exec bash -c \"$0\"' \"$s\" </dev/null\n",
        "sh" => "exec /bin/sh -lc 'exec /bin/sh -c \"$0\"' \"$s\" </dev/null\n",
        _ => return Err(io::Error::other("WSL 命令的 Shell 须为 native、bash 或 sh。")),
    };
    let enter = cwd.map_or_else(String::new, |dir|
        format!("d=$(printf %s {} | base64 -d) && cd -- \"$d\" || exit 1\n", STANDARD.encode(dir)));
    Ok(format!("{enter}s=$(base64 -d <<'WEVIAR'\n{}\nWEVIAR\n)\n[ -n \"$s\" ] || {{ echo '所选发行版缺少 base64，无法接收命令。' >&2; exit 127; }}\n{run}",
        STANDARD.encode(script)))
}

pub(crate) fn ssh_command(name: &str) -> io::Result<String> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    check_distribution(name)?;
    let name = STANDARD.encode(name);
    let script = format!(r#"& (Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'ClaudeWorkbench\bin\workbench.exe') terminal-wsl '{name}'; exit $LASTEXITCODE"#);
    let script: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    Ok(format!("powershell.exe -NoLogo -NoProfile -NonInteractive -EncodedCommand {}", STANDARD.encode(script)))
}

#[cfg(windows)]
fn wsl_program() -> Option<PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    let mut directory = [0u16; 260];
    let len = unsafe { GetSystemDirectoryW(directory.as_mut_ptr(), directory.len() as u32) } as usize;
    if len == 0 || len >= directory.len() {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(&directory[..len])).join("wsl.exe"))
}

#[cfg(not(windows))]
fn wsl_program() -> Option<PathBuf> { None }

pub(crate) fn distributions() -> Vec<String> {
    let Some(program) = wsl_program() else { return Vec::new() };
    list(&program)
}

fn list(program: &Path) -> Vec<String> {
    crate::node::update::output(std::process::Command::new(program).args(["--list", "--quiet"]), 3, 65536)
        .map(|output| parse_distributions(&output)).unwrap_or_default()
}

fn parse_distributions(output: &[u8]) -> Vec<String> {
    // Redirected WSL output can be UTF-16LE.
    let content = if output.starts_with(&[0xff, 0xfe]) || output.contains(&0) {
        let words: Vec<_> = output.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
        String::from_utf16_lossy(&words).into()
    } else {
        String::from_utf8_lossy(output)
    };
    content.trim_start_matches('\u{feff}').lines().filter(|line| check_distribution(line).is_ok())
        .map(str::to_owned).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssh_encodes_distribution_as_data() {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let distro = "发行版 with ' spaces";
        let command = ssh_command(distro).unwrap();
        let bytes = STANDARD.decode(command.split_whitespace().last().unwrap()).unwrap();
        let words: Vec<_> = bytes.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect();
        let script = String::from_utf16(&words).unwrap();
        assert!(script.contains(&format!("terminal-wsl '{}'", STANDARD.encode(distro))));
        assert!(ssh_command("Ubuntu\nDebian").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn launcher_runs_a_multiline_script_exactly_as_written() {
        use std::{io::{Read, Seek, Write}, process::Command};
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("项目 it's $HOME");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(temp.path().join(".bash_logout"), "false\n").unwrap();
        std::fs::write(temp.path().join(".profile"), "export FROM_PROFILE=yes\n").unwrap();
        let script = "set -e\n[ \"$FROM_PROFILE\" = yes ]\ncat # stdin is empty, not the launcher\nprintf '%s|' \"双 引号\" '$HOME `id` \\'\npwd\nexit 7\n";
        for shell in ["native", "bash", "sh"] {
            let text = launcher(shell, directory.to_str(), script).unwrap();
            let mut input = tempfile::tempfile().unwrap();
            input.write_all(text.as_bytes()).unwrap();
            input.rewind().unwrap();
            let result = Command::new("/bin/sh").env("HOME", temp.path()).stdin(input).output().unwrap();
            assert_eq!(result.status.code(), Some(7), "{shell}");
            assert_eq!(String::from_utf8(result.stdout).unwrap(),
                format!("双 引号|$HOME `id` \\|{}\n", directory.display()), "{shell}");
        }
        // A missing directory must not run the script somewhere else.
        let text = launcher("sh", Some("/nonexistent/wevia"), "echo ran").unwrap();
        let mut child = Command::new("/bin/sh").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
        let mut output = String::new();
        child.stdout.take().unwrap().read_to_string(&mut output).unwrap();
        assert_eq!((child.wait().unwrap().code(), output.as_str()), (Some(1), ""));
        assert!(launcher("powershell", None, "exit 0").is_err());
    }

    #[test]
    fn recognizes_wsl_distribution_lists_in_both_console_encodings() {
        assert_eq!(parse_distributions(b"Ubuntu\r\n"), ["Ubuntu"]);
        let utf16 = |s: &str| s.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>();
        assert_eq!(parse_distributions(&utf16("\u{feff}Ubuntu\r\n工作 发行版\r\n")), ["Ubuntu", "工作 发行版"]);
        assert!(parse_distributions(&utf16("\u{feff}\r\n")).is_empty());
        assert!(parse_distributions(b"\r\n").is_empty());
    }
}
