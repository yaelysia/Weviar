use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus};

use workbench_terminal_prototype::{codex_provider, node, terminal_shell};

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
        // Older panels also wrote phones into this SSH-only index.
        .filter(|line| !matches!(line.split('\t').collect::<Vec<_>>().as_slice(),
            [id,"",_,_,_] if id.len()==64 && id.bytes().all(|b| b.is_ascii_hexdigit())))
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
    let mesh = node::peers::cli_members(directory).map_err(io::Error::other)?;
    let registry = match node::json_file(&directory.join("nodes.json")) {
        Ok(registry) => registry,
        Err(error) if error.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == io::ErrorKind::NotFound) => {
            if mesh.is_none() { return Ok(rows); }
            serde_json::json!([])
        }
        Err(error) => return Err(io::Error::other(error)),
    };
    let pairs = registry.as_array().ok_or_else(|| fail("Invalid Workbench device registry"))?;
    let saved: std::collections::HashSet<_> = pairs.iter().filter_map(|row| {
        Some((row["endpoint"].as_str()?, row["ssh_user"].as_str()?))
    }).collect();
    if let Some((members, pending)) = mesh {
        let active: std::collections::HashSet<_> = members.iter()
            .filter_map(|m| m.ssh_access.as_ref().map(|ssh| (m.endpoint.as_str(), ssh.user.as_str()))).collect();
        rows.retain(|row| active.contains(&(row.id, row.account))
            || (pending.contains(row.id) && saved.contains(&(row.id, row.account))));
    } else {
        rows.retain(|row| saved.contains(&(row.id, row.account)));
    }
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
            "Device {name:?} is unavailable. Run workbench devices."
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
    let mut command = if node::mesh::domain(directory).map_err(io::Error::other)?.is_some() {
        // Generate fresh, pinned configuration even before a background probe.
        let argv = node::transport::Transport::new(directory).ssh(peer.id, peer.account).map_err(io::Error::other)?;
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..argv.len()-2]);
        cmd
    } else {
        let config = directory.join(format!("peer-{}-{}.conf", peer.id, peer.account));
        if !config.is_file() {
            return Err(fail("No SSH configuration for this device. Probe it in Workbench first."));
        }
        let mut cmd = Command::new(node::transport::ssh_program("ssh"));
        cmd.arg("-F").arg(config);
        cmd
    };
    command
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
    {
        use std::io::IsTerminal;
        // Keep attach, interactive SSH and CLI users on their own console.
        // A relay connected exclusively to pipes needs no local terminal.
        if !interactive && !io::stdin().is_terminal() && !io::stdout().is_terminal() && !io::stderr().is_terminal() {
            node::transport::quiet(&mut command);
        }
        command.status()
    }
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
            "This device has not advertised Codex delegation. Refresh the device.",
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
    if let [op, name] = args {
        if op == "terminal-wsl" {
            use base64::{engine::general_purpose::STANDARD, Engine};
            let name = String::from_utf8(STANDARD.decode(name).map_err(io::Error::other)?).map_err(io::Error::other)?;
            let (program, args) = terminal_shell::wsl_launch(&name, None)?;
            return Ok(Command::new(program).args(args).status()?.code().unwrap_or(1));
        }
    }
    if let [action]=args {
        use workbench_terminal_prototype::console;
        match action.as_str() {
            "__console-certificate"=>{println!("{}",console::certificate().map_err(io::Error::other)?);return Ok(0);}
            "__console-runtime"=>{println!("{}",serde_json::json!({"path":console::runtime().map_err(io::Error::other)?}));return Ok(0);}
            "__console-proxy"=>{console::proxy_stdio().map_err(io::Error::other)?;return Ok(0);}
            _=>{}
        }
    }
    if args.is_empty() || matches!(args, [op] if op == "--help" || op == "help") {
        println!("{USAGE}");
        return Ok(0);
    }
    if let [op, query] = args {
        if op == "terminal-rpc" && query == "version" {
            println!("{}", workbench_terminal_prototype::terminal_agent::PROTOCOL);
            return Ok(0);
        }
    }
    if let [op] = args {
        if op == "storage-helper" {
            return workbench_terminal_prototype::storage::helper::run_installed();
        }
        if op == "terminal-rpc" {
            workbench_terminal_prototype::terminal_agent::cli().map_err(io::Error::other)?;
            return Ok(0);
        }
    }
    if let [op, proxy, destination] = args {
        if op == "__route-connect" {
            node::mesh_gateway::http_connect(proxy,destination).map_err(io::Error::other)?;
            return Ok(0);
        }
    }
    if let [op, state, from, to] = args {
        if op == "__legacy-proxy" {
            node::mesh_gateway::legacy_proxy(Path::new(state), from, to).map_err(io::Error::other)?;
            return Ok(0);
        }
    }
    if let [op, state, endpoint, incarnation, tail @ ..] = args {
        if op == "__mesh-proxy" && tail.len() <= 1 {
            node::mesh_gateway::proxy(Path::new(state), endpoint, incarnation, tail.first().map(String::as_str))
                .map_err(io::Error::other)?;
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
                    "The device SSH account changed. Use the original account for this task.",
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
    fn native_only_rows_never_disable_other_ssh_targets() {
        let phone="a".repeat(64);
        let machine="b".repeat(64);
        let rows=format!("{phone}\t\tPhone\t\tterminal.ssh\n{machine}\towner\tMachine\tlinux\tterminal.ssh");
        let parsed=devices(&rows).unwrap();
        assert_eq!(parsed.len(),1);
        assert_eq!(parsed[0].id,machine);
        assert!(devices(&rows.replace("owner","bad/user")).is_err());
    }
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
