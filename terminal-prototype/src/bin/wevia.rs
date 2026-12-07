#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use std::env;
use std::ffi::OsString;
use std::io;
#[cfg(not(windows))]
use std::path::PathBuf;
use std::process::Command;

fn launch() -> io::Result<()> {
    let program = env::current_exe()?;
    let application = program
        .parent()
        .ok_or_else(|| io::Error::other("Wevia installation directory is missing"))?
        .join("app");
    let entry = application.join("workbench_node.py");
    if !entry.is_file() {
        return Err(io::Error::other("请完整解压织域安装包，再启动 Wevia。"));
    }
    let mut args: Vec<OsString> = env::args_os().skip(1).collect();
    if args.is_empty() {
        args.extend(["start".into(), "--open".into()]);
    }
    #[cfg(windows)]
    let interpreter = application.join("runtime").join("python.exe");
    #[cfg(not(windows))]
    let interpreter = PathBuf::from("python3");

    let mut command = Command::new(interpreter);
    command.args(["-B", "-X", "utf8"]).arg(entry).args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(command.exec())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
        if command.status()?.success() {
            Ok(())
        } else {
            Err(io::Error::other(
                "织域节点操作未完成。详情请查看节点状态目录中的 nodes.log。",
            ))
        }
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
