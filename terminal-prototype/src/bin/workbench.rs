use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};

#[path = "../codex_provider.rs"]
mod codex_provider;

const USAGE: &str = "workbench devices | workbench ssh DEVICE [-- REMOTE_COMMAND] | workbench attach DEVICE SESSION_ID";

struct Device<'a> {
    id: &'a str,
    account: &'a str,
    name: &'a str,
    platform: &'a str,
    capabilities: &'a str,
}

fn fail(message: impl Into<String>) -> io::Error {
    io::Error::other(message.into())
}

fn state_directory() -> io::Result<PathBuf> {
    let program = env::current_exe()?;
    program
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .ok_or_else(|| fail("Enable Workbench Agent access from the device panel"))
}

fn devices(index: &str) -> io::Result<Vec<Device<'_>>> {
    index
        .lines()
        .map(|line| {
            let cols: Vec<_> = line.split('\t').collect();
            let [id, account, name, platform, capabilities] = cols.as_slice() else {
                return Err(fail("Invalid Workbench device listing"));
            };
            if id.len() != 64
                || !id.bytes().all(|c| c.is_ascii_hexdigit())
                || account.is_empty()
                || !account
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
            {
                return Err(fail("Invalid Workbench device identity"));
            }
            Ok(Device {
                id,
                account,
                name,
                platform,
                capabilities,
            })
        })
        .collect()
}

fn current_devices<'a>(directory: &Path, index: &'a str) -> io::Result<Vec<Device<'a>>> {
    let mut rows = devices(index)?;
    let registry = match workbench_terminal_prototype::node::json_file(&directory.join("nodes.json")) {
        Ok(registry) => registry,
        Err(error) if error.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => return Ok(rows),
        Err(error) => return Err(io::Error::other(error)),
    };
    let pairs = registry.as_array().ok_or_else(|| fail("Invalid Workbench pairing registry"))?;
    let active: std::collections::HashSet<_> = pairs.iter().filter_map(|row| {
        Some((row["endpoint"].as_str()?, row["ssh_user"].as_str()?))
    }).collect();
    rows.retain(|row| active.contains(&(row.id, row.account)));
    Ok(rows)
}

fn device<'a>(devices: &'a [Device<'a>], name: &str) -> io::Result<&'a Device<'a>> {
    if let Some(peer) = devices.iter().find(|row| row.id.eq_ignore_ascii_case(name)) {
        return Ok(peer);
    }
    let prefix = name.to_ascii_lowercase();
    let mut matches = devices.iter().filter(|row| {
        row.name.eq_ignore_ascii_case(name) || (name.len() >= 8 && row.id.starts_with(&prefix))
    });
    let first = matches.next().ok_or_else(|| {
        fail(format!(
            "Device {name:?} is not paired. Run workbench devices."
        ))
    })?;
    if matches.next().is_some() {
        return Err(fail(format!(
            "Device name {name:?} is ambiguous. Use its device ID."
        )));
    }
    Ok(first)
}

fn terminal_command(peer: &Device<'_>, id: &str) -> io::Result<String> {
    if id.len() != 16 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(fail("Invalid Workbench terminal session ID"));
    }
    if !peer
        .capabilities
        .split(',')
        .any(|item| item == "terminal.sessions")
    {
        return Err(fail("This device has not advertised persistent terminals"));
    }
    match peer.platform {
        "windows" => Ok(format!(
            r#"powershell.exe -NoLogo -NoProfile -NonInteractive -Command "& (Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'ClaudeWorkbench\terminal\workbench-terminal.exe') attach {id}""#
        )),
        "linux" | "darwin" => Ok(format!(
            r#"exec "$HOME/.local/share/claude-workbench/terminal/workbench-terminal" attach {id}"#
        )),
        _ => Err(fail(
            "Unknown device platform. Probe the device in Workbench first.",
        )),
    }
}

fn ssh(
    directory: &Path,
    peer: &Device<'_>,
    interactive: bool,
    remote: &[String],
) -> io::Result<ExitStatus> {
    let config = directory.join(format!("peer-{}-{}.conf", peer.id, peer.account));
    if !config.is_file() {
        return Err(fail(
            "No SSH configuration for this device. Probe it in Workbench first.",
        ));
    }
    #[cfg(windows)]
    let program = PathBuf::from(env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into()))
        .join(r"System32\OpenSSH\ssh.exe");
    #[cfg(unix)]
    let program = PathBuf::from("ssh");
    let mut command = Command::new(program);
    command
        .arg("-F")
        .arg(config)
        .arg(if interactive { "-tt" } else { "-T" })
        .arg("peer");
    command.args(remote);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Let the agent's original process handle own the SSH process and signals.
        Err(command.exec())
    }
    #[cfg(windows)]
    command.status()
}

fn offers_codex(peer: &Device<'_>) -> bool {
    matches!(peer.platform, "windows" | "linux" | "darwin")
        && peer
            .capabilities
            .split(',')
            .any(|item| item == "agent.codex.delegate")
}

fn codex_command(peer: &Device<'_>, operation: &str) -> io::Result<String> {
    if !matches!(operation, "serve" | "archive" | "models" | "probe") {
        return Err(fail("Unknown Workbench Codex operation"));
    }
    if !offers_codex(peer) {
        return Err(fail(
            "This device has not advertised Codex delegation. Refresh the paired device.",
        ));
    }
    provider_command(peer, &format!("codex-provider {operation}"))
}

fn provider_command(peer: &Device<'_>, operation: &str) -> io::Result<String> {
    match peer.platform {
        "windows" => Ok(format!(
            r#"powershell.exe -NoLogo -NoProfile -NonInteractive -Command "& (Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) 'ClaudeWorkbench\bin\workbench.exe') {operation}""#
        )),
        "linux" | "darwin" => Ok(format!(
            r#"exec "$HOME/.local/share/claude-workbench/bin/workbench" {operation}"#
        )),
        _ => Err(fail(
            "Unknown device platform. Probe the device in Workbench first.",
        )),
    }
}

fn run(args: &[String]) -> io::Result<i32> {
    if args.is_empty() || matches!(args, [op] if op == "--help" || op == "help") {
        println!("{USAGE}");
        return Ok(0);
    }
    if let [op] = args {
        if op == "terminal-rpc" {
            workbench_terminal_prototype::terminal_agent::cli().map_err(io::Error::other)?;
            return Ok(0);
        }
    }
    if let [op, path] = args {
        if op == "command-worker" {
            workbench_terminal_prototype::terminal_agent::worker(Path::new(path)).map_err(io::Error::other)?;
            return Ok(0);
        }
    }
    if let [op, operation] = args {
        if op == "codex-provider" {
            return codex_provider::run(operation);
        }
    }
    if let [op, app, state, kind, id, action] = args {
        if op == "manage-job" {
            workbench_terminal_prototype::node::manage::run_job(Path::new(app), Path::new(state), kind, id, action)
                .map_err(io::Error::other)?;
            return Ok(0);
        }
    }
    if let [op, target, mode, tail @ ..] = args {
        if op == "codex-task" && matches!(mode.as_str(), "managed" | "inherited") && tail.len() <= 1 {
            workbench_terminal_prototype::agent::worker::run(
                Path::new(target), mode == "inherited", tail.first().map(Path::new), codex_provider::codex,
            )?;
            return Ok(0);
        }
    }
    let directory = state_directory()?;
    let index = fs::read_to_string(directory.join("agent-devices.tsv"))?;
    let devices = current_devices(&directory, &index)?;
    match args {
        [op] if op == "devices" => {
            println!("DEVICE\tPLATFORM\tSSH ACCOUNT\tCAPABILITIES\tDEVICE ID");
            for peer in devices {
                println!(
                    "{}\t{}\t{}\t{}\t{}",
                    peer.name, peer.platform, peer.account, peer.capabilities, peer.id
                );
            }
            Ok(0)
        }
        [op, name] if op == "ssh" => Ok(ssh(&directory, device(&devices, name)?, true, &[])?
            .code()
            .unwrap_or(1)),
        [op, name, separator, remote @ ..]
            if op == "ssh" && separator == "--" && !remote.is_empty() =>
        {
            Ok(ssh(&directory, device(&devices, name)?, false, remote)?
                .code()
                .unwrap_or(1))
        }
        [op, name, id] if op == "attach" => {
            let peer = device(&devices, name)?;
            Ok(ssh(&directory, peer, true, &[terminal_command(peer, id)?])?
                .code()
                .unwrap_or(1))
        }
        [op, name, account, operation] if op == "codex-relay" => {
            let peer = device(&devices, name)?;
            if peer.account != account {
                return Err(fail(
                    "The paired SSH account changed. Use the original account for this task.",
                ));
            }
            Ok(
                ssh(&directory, peer, false, &[codex_command(peer, operation)?])?
                    .code()
                    .unwrap_or(1),
            )
        }
        [op, name] if op == "codex-target" => {
            let peer = device(&devices, name)?;
            codex_command(peer, "probe")?;
            println!("{}\t{}\t{}", peer.id, peer.account, peer.name);
            Ok(0)
        }
        [op] if op == "codex-devices" => {
            for peer in devices.iter().filter(|peer| offers_codex(peer)) {
                println!("{}\t{}\t{}", peer.id, peer.name, peer.platform);
            }
            Ok(0)
        }
        _ => Err(fail(USAGE)),
    }
}

fn main() -> ExitCode {
    #[cfg(windows)]
    workbench_terminal_prototype::node::isolate_standard_handles();
    match run(&env::args().skip(1).collect::<Vec<_>>()) {
        Ok(code) => ExitCode::from(code as u8),
        Err(error) => {
            eprintln!("workbench: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stale_device_index_cannot_restore_a_retired_pairing() {
        let state = tempfile::tempdir().unwrap();
        let retired = "a".repeat(64);
        let active = "b".repeat(64);
        let index = format!("{retired}\towner\tOld\tlinux\tterminal.ssh\n{active}\towner\tActive\tlinux\tterminal.ssh");
        assert_eq!(current_devices(state.path(), &index).unwrap().len(), 2);
        workbench_terminal_prototype::node::write_json(&state.path().join("nodes.json"), &json!([
            {"endpoint":active,"ssh_user":"owner"},
            {"local_retirements":[retired]}
        ])).unwrap();
        let rows = current_devices(state.path(), &index).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, active);
    }
}
