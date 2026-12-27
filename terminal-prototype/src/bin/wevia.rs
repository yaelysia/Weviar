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
    #[arg(value_parser=["start","stop","serve","terminal","agent-install","join-request"])]
    action: String,
    #[arg(long)]
    state: Option<PathBuf>,
    #[arg(long)]
    workbench: bool,
    #[arg(long)]
    open: bool,
    #[cfg(windows)]
    #[arg(long, value_parser=clap::value_parser!(u16).range(1..))]
    loopback_port: Option<u16>,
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

#[cfg(windows)]
#[derive(Parser)]
#[command(about = "用当前 Windows 节点账户安装或更新 SSH 公钥授权助手。需要已获管理员权限的终端。")]
struct SshGrantsInstall {
    #[arg(long)]
    state: Option<PathBuf>,
    #[arg(long)]
    workbench: bool,
}

#[derive(Parser)]
struct Update {
    #[arg(value_parser=["check","install","restart","install-staged"])]
    action: String,
    state: PathBuf,
    pid: u32,
    expected: String,
    #[arg(long)]
    workbench: bool,
}

fn state_path(app: &Path, state: Option<&Path>, workbench: bool) -> Result<PathBuf> {
    Ok(match state {
        Some(path) => match path.strip_prefix("~") {
            Ok(rest) => env::home_dir().context("无法确定节点账户的主目录。")?.join(rest),
            Err(_) => path.to_owned(),
        },
        None if workbench => app.join(".state/pigeons"),
        None => node::data_home()?.join("pigeons"),
    })
}

fn launch() -> Result<()> {
    let program = dunce::canonicalize(env::current_exe()?)?;
    let app = program.parent().context("安装目录不存在。")?.join("app");
    let mut args: Vec<OsString> = env::args_os().skip(1).collect();
    if let Some(action)=args.first().and_then(|v|v.to_str()) {
        use workbench_terminal_prototype::console;
        match action {
            "__route-connect"=>{
                ensure!(args.len()==3,"公网连接参数无效。");
                return node::mesh_gateway::http_connect(args[1].to_str().unwrap_or(""),args[2].to_str().unwrap_or(""));
            }
            "__console-certificate"=>{ensure!(args.len()==1,"控制台证书参数无效。");println!("{}",console::certificate()?);return Ok(());}
            "__console-runtime"=>{ensure!(args.len()==1,"控制台目录参数无效。");println!("{}",serde_json::json!({"path":console::runtime()?}));return Ok(());}
            "__console-proxy"=>{ensure!(args.len()==1,"控制台代理参数无效。");return console::proxy_stdio();}
            "__console-descriptor"=>{
                ensure!(args.len()==2,"控制台定位参数无效。");
                println!("{}",console::node_descriptor(args[1].to_str().context("端口无效。")?.parse()?)?);return Ok(());
            }
            _=>{}
        }
    }
    if args.first().is_some_and(|v| v == "__state-id") {
        ensure!(args.len() == 2, "状态目录参数无效。");
        println!("{}", node::state_id(Path::new(&args[1]))?);
        return Ok(());
    }
    #[cfg(unix)]
    if args.first().is_some_and(|v| v == "__owner-relay") {
        ensure!(args.len()==2,"管理中继参数无效。");
        return node::relay_owner(args[1].to_str().context("管理端口无效。")?.parse()?);
    }
    if args.iter().any(|v| v == "--version") {
        // A direct slot invocation (including trials) reports its own version.
        let mut explicit = None;
        let mut i = 0;
        while i < args.len() {
            if args[i] == "--state" {
                i += 1;
                explicit = Some(PathBuf::from(args.get(i).context("--state 缺少目录。")?));
            } else if let Some(path) = args[i].to_str().and_then(|v| v.strip_prefix("--state=")) {
                explicit = Some(PathBuf::from(path));
            }
            i += 1;
        }
        let selected = if node::is_slot_app(&app) { app.clone() } else {
            let state = state_path(&app, explicit.as_deref(), args.iter().any(|v| v == "--workbench"))?;
            node::active_app(&app, &state)
        };
        println!("{}", node::version(&selected)?);
        return Ok(());
    }
    #[cfg(windows)]
    if args.first().is_some_and(|v| v == "__owner-pipe-info") {
        ensure!(args.len() == 2, "管理转发需要一个端口。");
        let port = args[1].to_str().context("管理端口无效。")?.parse()?;
        println!("{}", node::owner_pipe_forward_info(port)?);
        return Ok(());
    }
    #[cfg(windows)]
    if args.first().is_some_and(|v| v == "__owner-pipe-relay") {
        ensure!(args.len() == 2, "管理中继需要一个端口。");
        let port = args[1].to_str().context("管理端口无效。")?.parse()?;
        return node::relay_owner_pipe(port);
    }
    if args.first().is_some_and(|v| v == "__legacy-proxy") {
        ensure!(args.len() == 4, "旧连接代理参数无效。");
        return node::mesh_gateway::legacy_proxy(Path::new(&args[1]), args[2].to_str().context("设备 ID 无效。")?,
            args[3].to_str().context("设备 ID 无效。")?);
    }
    if args.first().is_some_and(|v| v == "__mesh-proxy") {
        ensure!(matches!(args.len(),4|5), "织域 SSH 代理参数无效。");
        return node::mesh_gateway::proxy(
            Path::new(&args[1]), args[2].to_str().context("设备 ID 无效。")?,
            args[3].to_str().context("入域标识无效。")?,
            args.get(4).map(|id|id.to_str().context("本机入域标识无效。")).transpose()?,
        );
    }
    if args.first().is_some_and(|v| v == "__storage-helper") {
        if args.len()==3 && args[1]=="--resource-session" {
            return workbench_terminal_prototype::storage::reservation::serve_ticket(args[2].to_str().context("资源会话凭证无效。")?);
        }
        if args.len()==3 && args[1]=="--resource-archive"{
            std::process::exit(workbench_terminal_prototype::storage::helper::receive_bound(&app,args[2].to_str().context("归档占用凭证无效。")?)?);
        }
        ensure!(args.len()==1,"无效的存储接收参数。");
        std::process::exit(workbench_terminal_prototype::storage::helper::receive(&app)?);
    }
    if args.first().is_some_and(|v| v == "__storage-archive-ssh"){
        ensure!(args.len()==2,"归档连接参数无效。");
        return workbench_terminal_prototype::storage::reservation::archive_ssh(args[1].to_str().context("归档连接参数无效。")?);
    }
    if args.first().is_some_and(|v| v == "__storage-ssh") {
        ensure!(args.len()==4,"无效的受管 SFTP 参数。");
        return workbench_terminal_prototype::storage::reservation::external_ssh(args[1].to_str().context("受管 SFTP 配置无效。")?, &args[2..]);
    }
    if args.first().is_some_and(|v| v == "__storage-transfer") {
        ensure!(args.len() == 2, "复制工作进程缺少任务目录。");
        return workbench_terminal_prototype::storage::transfer::worker(
            Path::new(&args[1]),
            std::io::stdin().lock(),
        );
    }
    if args.first().is_some_and(|v| v == "__storage-exec") {
        return workbench_terminal_prototype::storage::lifetime::launch(&args[1..]);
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
    #[cfg(windows)]
    {
        match args.first().and_then(|value| value.to_str()) {
            Some("ssh-grants-install") => {
                let options = SshGrantsInstall::parse_from(
                    std::iter::once(OsString::from("Wevia.exe ssh-grants-install")).chain(args.into_iter().skip(1)));
                let state = state_path(&app, options.state.as_deref(), options.workbench)?;
                node::install_ssh_grants_from_terminal(&state)?;
                println!("织域 SSH 公钥授权助手已就绪。节点会自动应用成员公钥。");
                return Ok(());
            }
            Some("__ssh-grants-offer") => {
                ensure!(args.len() == 1, "授权提示参数无效。");
                return node::offer_upgraded_ssh_grants(&app);
            }
            Some("__ssh-grants-install") => {
                ensure!(args.len() == 3, "授权助手安装参数无效。");
                return node::install_ssh_grants(Path::new(&args[1]), args[2].to_str().context("账户标识无效。")?);
            }
            Some("__ssh-grants-service") => {
                ensure!(args.len() == 1, "授权助手服务参数无效。");
                return node::serve_ssh_grants();
            }
            _ => {}
        }
    }
    #[cfg(windows)]
    let first_launch = args.is_empty();
    if args.is_empty() {
        args.extend(["start".into(), "--open".into()]);
    }
    let opts = Options::parse_from(std::iter::once(program.clone().into_os_string()).chain(args));
    #[cfg(windows)]
    if let Some(port) = opts.loopback_port {
        ensure!(opts.action == "start", "--loopback-port 仅用于启动节点。");
        // Keep the login launcher's port in the environment inherited by
        // the node and its existing update/restart path.
        env::set_var("WEVIA_LOOPBACK_PORT", port.to_string());
    }
    ensure!(
        !opts.claude || matches!(opts.action.as_str(), "start" | "serve"),
        "--claude 仅用于启动节点。"
    );
    let state = state_path(&app, opts.state.as_deref(), opts.workbench)?;
    if opts.action == "join-request" {
        ensure!(opts.ssh_port.is_none(), "请用 start --ssh-port 配置节点的 SSH 端口。");
        let code = node::LocalNode::new()?.join_request(&state)?;
        println!("{code}");
        return Ok(());
    }
    node::private_directory(&state)?;
    let state = dunce::canonicalize(state)?;
    node::configure(&state, opts.ssh_port, &opts.offer)?;
    #[cfg(windows)]
    if opts.action == "start" && opts.open {
        let ssh_ready = node::prepare_windows_ssh(&state);
        if first_launch && ssh_ready {
            if let Err(error) = node::offer_ssh_grants(&state) {
                show_error(&format!("SSH 授权助手尚未安装。{error}"));
            }
        }
    }
    match opts.action.as_str() {
        "start" => node::start(&app, &state, opts.workbench, opts.open),
        "stop" => node::stop(&state),
        "agent-install" => {
            let agent = opts
                .agent
                .as_deref()
                .context("agent-install requires --agent")?;
            let selected = node::active_app(&app, &state);
            if dunce::canonicalize(node::runtime_launcher(&selected)?)? != program {
                let mut command = node::node_command(&selected, "agent-install");
                command.arg("--state").arg(&state).args(["--agent", agent]);
                if opts.workbench {
                    command.arg("--workbench");
                }
                std::process::exit(command.status()?.code().unwrap_or(1));
            }
            node::components::install_cli(&selected, &state, node::LocalNode::new()?.port)?;
            let peers = node::peers::Peers::open(
                state.clone(),
                node::LocalNode::new()?.port,
                std::sync::Arc::new(|_, _| bail!("仅安装节点 CLI。")),
            )?;
            peers.install_cli_devices()?;
            println!(
                "{}",
                node::components::install_agent(&selected, &state, agent, node::LocalNode::new()?.port)?
            );
            Ok(())
        }
        "terminal" => {
            let selected = node::active_app(&app, &state);
            node::components::install_transport(&selected, &state)?;
            let transport = node::transport::Transport::new(&state);
            let args = transport.ssh(
                opts.peer.as_deref().context("缺少节点 ID。")?,
                opts.ssh_user.as_deref().context("缺少 SSH 用户名。")?,
            )?;
            let mut cmd = std::process::Command::new(&args[0]);
            cmd.args(&args[1..]);
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                Err(cmd.exec().into())
            }
            #[cfg(windows)]
            {
                let code = cmd.status()?;
                std::process::exit(code.code().unwrap_or(1))
            }
        }
        "serve" => {
            if !node::is_slot_app(&app) {
                let selected = node::active_app(&app, &state);
                if dunce::canonicalize(node::runtime_launcher(&selected)?)? != program {
                    let mut command = node::node_command(&selected, "serve");
                    command.arg("--state").arg(&state);
                    if opts.workbench { command.arg("--workbench"); }
                    #[cfg(unix)]
                    {
                        use std::os::unix::process::CommandExt;
                        return Err(command.exec().into());
                    }
                    #[cfg(windows)]
                    std::process::exit(command.status()?.code().unwrap_or(1));
                }
            }
            node::update::remember_launcher(&app, &state);
            node::http::serve(&app, &state, node::LocalNode::new()?.port, opts.workbench)
        },
        _ => bail!("未知节点操作。"),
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
    #[cfg(windows)]
    workbench_terminal_prototype::node::isolate_standard_handles();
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
