#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use anyhow::{bail, ensure, Context, Result};
use clap::Parser;
use std::{
    env,
    ffi::OsString,
    path::{Path, PathBuf},
};
use workbench_terminal_prototype::node;

#[derive(Parser)]
#[command(name = "Wevia", disable_version_flag = true)]
struct Options {
    #[arg(value_parser=["start","stop","serve","terminal","agent-install"])]
    action: String,
    #[arg(long)]
    state: Option<PathBuf>,
    #[arg(long)]
    workbench: bool,
    #[arg(long)]
    open: bool,
    #[arg(long)]
    ssh_port: Option<u16>,
    #[arg(long, value_parser=["agent.claude-code","agent.codex"])]
    offer: Vec<String>,
    #[arg(long)]
    peer: Option<String>,
    #[arg(long)]
    ssh_user: Option<String>,
    #[arg(long, value_parser=["codex","claude-code"])]
    agent: Option<String>,
    #[arg(long)]
    claude: bool,
}

#[derive(Parser)]
struct Update {
    #[arg(value_parser=["check","install","restart"])]
    action: String,
    state: PathBuf,
    pid: u32,
    expected: String,
    #[arg(long)]
    workbench: bool,
}

fn forward(app: &Path, state: &Path, opts: &Options) -> Result<()> {
    let mut cmd = node::node_command(app, &opts.action);
    cmd.arg("--state").arg(state);
    if opts.workbench {
        cmd.arg("--workbench");
    }
    if let Some(peer) = &opts.peer {
        cmd.arg("--peer").arg(peer);
    }
    if let Some(user) = &opts.ssh_user {
        cmd.arg("--ssh-user").arg(user);
    }
    if let Some(agent) = &opts.agent {
        cmd.arg("--agent").arg(agent);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(cmd.exec().into())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
        ensure!(
            cmd.status()?.success(),
            "节点操作未完成，请查看 nodes.log。"
        );
        Ok(())
    }
}

fn launch() -> Result<()> {
    let program = env::current_exe()?;
    let app = program.parent().context("安装目录不存在。")?.join("app");
    let mut args: Vec<OsString> = env::args_os().skip(1).collect();
    if args.iter().any(|v| v == "--version") {
        println!("{}", node::version(&app)?);
        return Ok(());
    }
    if args.first().is_some_and(|v| v == "__update") {
        let opts = Update::try_parse_from(args)?;
        return node::update::run(
            &app,
            &opts.state,
            &opts.action,
            opts.pid,
            &opts.expected,
            opts.workbench,
        );
    }
    if args.is_empty() {
        args.extend(["start".into(), "--open".into()]);
    }
    let opts = Options::try_parse_from(std::iter::once(program.into_os_string()).chain(args))?;
    ensure!(
        !opts.claude || matches!(opts.action.as_str(), "start" | "serve"),
        "--claude 仅用于启动节点。"
    );
    let state = match opts.state.as_ref() {
        Some(path) => path.to_owned(),
        None if opts.workbench => app.join(".state/pigeons"),
        None => node::data_home()?.join("pigeons"),
    };
    node::private_directory(&state)?;
    let state = dunce::canonicalize(state)?;
    node::configure(&state, opts.ssh_port, &opts.offer)?;
    match opts.action.as_str() {
        "start" => node::start(&app, &state, opts.workbench, opts.open),
        "stop" => node::stop(&state),
        "agent-install" => {
            if opts.agent.is_none() {
                bail!("agent-install requires --agent");
            }
            forward(&node::active_app(&app, &state), &state, &opts)
        }
        _ => forward(&app, &state, &opts),
    }
}

#[cfg(windows)]
fn show_error(message: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(window: isize, text: *const u16, caption: *const u16, flags: u32) -> i32;
    }
    let caption: Vec<u16> = "Wevia 织域\0".encode_utf16().collect();
    let text: Vec<u16> = message.encode_utf16().chain([0]).collect();
    unsafe { MessageBoxW(0, text.as_ptr(), caption.as_ptr(), 0x10) };
}

#[cfg(not(windows))]
fn show_error(message: &str) {
    eprintln!("{message}");
}

fn main() {
    if let Err(error) = launch() {
        #[cfg(windows)]
        if env::args_os().len() == 1 {
            show_error(&error.to_string());
        } else {
            eprintln!("{error}");
        }
        #[cfg(not(windows))]
        show_error(&error.to_string());
        std::process::exit(1);
    }
}
