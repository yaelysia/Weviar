mod console;
mod terminal_rpc;
mod terminal_service;
use terminal_service::Service;
use workbench_terminal_prototype::terminal_client as terminal;

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::CommandBuilder;
use weviar_core::identity::random_hex as nonce;
use workbench_terminal_prototype::{Session, Size};
use workbench_terminal_prototype::terminal_client::{home,read_bounded_frame,read_frame,request,write_frame,MAX_FRAME,PROCESS_START_REJECTED,PROTOCOL};
#[cfg(unix)]
use workbench_terminal_prototype::terminal_client::check_directory;

const MAX_REQUEST_HEADER: usize = 128;
const VIEW_INTERVAL: Duration = Duration::from_millis(40);
const RESET_VIEW: &str =
    "\x1b[?1l\x1b>\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?25h";

struct Entry {
    session: Mutex<Session>,
    pid: u32,
    claude_key: Option<String>,
    wsl_distribution: Option<String>,
    viewer: Mutex<Option<Arc<AtomicBool>>>,
    agent_input: Mutex<Option<std::sync::mpsc::SyncSender<Vec<u8>>>>,
}

type Registry = Mutex<BTreeMap<String, Arc<Entry>>>;
type Processes = Mutex<BTreeMap<String, Child>>;

fn error(message: &str) -> io::Error {
    io::Error::other(message)
}

fn prepare_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(path)?;
        check_directory(path)?;
    }
    #[cfg(windows)]
    fs::create_dir_all(path)?;
    Ok(())
}

fn valid_id(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn ensure(directory: &Path) -> io::Result<()> {
    match terminal::current(directory) {
        Ok(_) => return Ok(()),
        Err(problem) if problem.kind() == io::ErrorKind::Unsupported => return Err(problem),
        Err(_) => {}
    }
    prepare_directory(directory)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("server.log"))?;
    // Keep a concurrent cleanup from unlinking the new image before spawn.
    #[cfg(windows)]
    let launch = terminal_service::switch_lock(directory)?;
    #[cfg(windows)]
    launch.lock()?;
    let mut command = Command::new(terminal_service::program(directory)?);
    command
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x00000008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn()?;
    #[cfg(windows)]
    drop(launch);
    for _ in 0..25 {
        if terminal::current(directory).is_ok() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(80));
    }
    Err(error("Terminal service did not start; see server.log"))
}

fn shell() -> CommandBuilder {
    #[cfg(unix)]
    let mut command = CommandBuilder::new(env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into()));
    #[cfg(windows)]
    let mut command = CommandBuilder::new("powershell.exe");
    #[cfg(unix)]
    command.arg("-l");
    #[cfg(windows)]
    command.args(["-NoLogo"]);
    command.env("TERM", "xterm-256color");
    command
}

fn serve(directory: &Path) -> io::Result<()> {
    prepare_directory(directory)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let token = nonce::<32>()?;
    let Some(service) = Service::activate(directory, listener.local_addr()?.port(), &token)? else {
        return Ok(());
    };
    let entries = Arc::new(Registry::default());
    let processes = Arc::new(Processes::default());
    let reap = entries.clone();
    let reap_processes = processes.clone();
    let generation = service.clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(400));
        reap_processes
            .lock()
            .unwrap()
            .retain(|_, child| !matches!(child.try_wait(), Ok(Some(_))));
        let current = reap.lock().unwrap().clone();
        for (id, entry) in current {
            // cc-open takes registry then session. Never hold a session
            // lock while acquiring the registry, or remove a replacement.
            let exited = entry.session.try_lock().is_ok_and(|mut s| matches!(s.try_wait(), Ok(Some(_))));
            if exited {
                let mut registry = reap.lock().unwrap();
                if registry.get(&id).is_some_and(|current| Arc::ptr_eq(current, &entry)) {
                    registry.remove(&id);
                }
            }
        }
        // In addition to PTYs and workers, a viewer may still be attached
        // through this generation to a terminal two upgrades back.
        if Arc::strong_count(&generation) == 2 && generation.retired()
            && reap.lock().unwrap().is_empty() && reap_processes.lock().unwrap().is_empty()
        {
            std::process::exit(0);
        }
    });
    for connection in listener.incoming() {
        let mut stream = match connection {
            Ok(stream) => stream,
            Err(problem) => {
                // A failed accept must not tear down unrelated terminals and managed workers.
                eprintln!("Terminal connection: {problem}");
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let entries = entries.clone();
        let processes = processes.clone();
        let token = token.clone();
        let service = service.clone();
        thread::spawn(move || {
            if let Err(problem) = handle(&mut stream, &token, &entries, &processes, Some(&service)) {
                let _ = write_frame(&mut stream, format!("-{problem}").as_bytes());
            }
        });
    }
    Ok(())
}

fn handle(
    stream: &mut TcpStream,
    token: &str,
    entries: &Registry,
    processes: &Processes,
    service: Option<&Service>,
) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    stream.set_nodelay(true)?;
    let request = read_bounded_frame(stream, MAX_REQUEST_HEADER)?;
    let request = std::str::from_utf8(&request).map_err(io::Error::other)?;
    let mut fields = request.split(' ');
    if fields.next() != Some(token) {
        return Err(error("Invalid terminal credential"));
    }
    let operation = fields.next().unwrap_or("");
    let id = fields.next().unwrap_or("");
    let protocol = fields.next();
    if protocol.is_some_and(|version| version != PROTOCOL) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "Incompatible terminal service protocol"));
    }
    let _guard = if terminal::starts_work(operation) {
        match service.map(Service::start_guard).transpose() {
            Err(e) if operation == "process-start" => {
                // Consume the second frame so the client receives the definite
                // rejection instead of a reset and an ambiguous submission.
                read_frame(stream)?;
                return Err(error(&format!("{PROCESS_START_REJECTED}{e}")));
            }
            result => result?,
        }
    } else { None };
    let active = service.filter(|s| s.has_previous() && !s.retired());
    if let Some(s) = active {
        if valid_id(id) {
            // Drop local registry locks before any remote I/O. An attachment
            // to an older PTY can outlive every local session.
            let local = if operation.starts_with("process-") {
                processes.lock().unwrap().contains_key(id)
            } else {
                operation != "cc-open" && entries.lock().unwrap().contains_key(id)
            };
            if !local && s.forward(operation, id, stream)? { return Ok(()); }
        }
    }
    let response = match operation {
        "service-info" => terminal::service_info().to_string(),
        "ping" if protocol.is_some() => PROTOCOL.to_owned(),
        "ping" => String::new(),
        "agent-features" => "1".into(),
        "wsl-features" if cfg!(windows) => "1".into(),
        "agent-new" | "agent-new-wsl" | "agent-read" | "agent-write" | "agent-resize"
        | "cc-open" | "cc-screen" | "cc-write" | "cc-size" | "cc-stop" => {
            terminal_rpc::handle(operation,id,stream,entries)?
        }
        "process-start" | "process-status" | "process-stop" if valid_id(id) => {
            managed_process(operation, id, stream, processes)?
        }
        "list" => {
            let mut records = entries
                .lock()
                .unwrap()
                .iter()
                .map(|(id, entry)| {
                    let mut row = serde_json::json!({"id":id,"pid":entry.pid,"attached":entry.viewer.lock().unwrap().is_some()});
                    if let Some(key) = &entry.claude_key { row["claude_key"] = serde_json::json!(key); }
                    if let Some(name) = &entry.wsl_distribution { row["wsl_distribution"] = serde_json::json!(name); }
                    row
                })
                .collect::<Vec<_>>();
            if let Some(s) = active { s.append_sessions(&mut records)?; }
            serde_json::to_string(&records).map_err(io::Error::other)?
        }
        "new" => {
            let id = nonce::<8>()?;
            let session = Session::start(shell(), Size::new(30, 100).unwrap())
                .map_err(|e| error(&e.to_string()))?;
            let pid = session.process_id().unwrap_or(0);
            entries.lock().unwrap().insert(
                id.clone(),
                Arc::new(Entry {
                    session: Mutex::new(session),
                    pid,
                    claude_key: None,
                    wsl_distribution: None,
                    viewer: Mutex::new(None),
                    agent_input: Mutex::new(None),
                }),
            );
            format!("{{\"id\":\"{id}\",\"pid\":{pid},\"attached\":false}}")
        }
        "close" if valid_id(id) => {
            let entry = entries
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or_else(|| error("Session already ended"))?;
            entry.session.lock().unwrap().terminate()?;
            entries.lock().unwrap().remove(id);
            String::new()
        }
        "attach" if valid_id(id) => {
            let entry = entries
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .ok_or_else(|| error("Session already ended"))?;
            let closed = Arc::new(AtomicBool::new(false));
            if let Some(previous) = entry.viewer.lock().unwrap().replace(closed.clone()) {
                previous.store(true, Ordering::Release);
            }
            let result = view(stream, &entry, closed.clone(), protocol.is_some());
            let mut viewer = entry.viewer.lock().unwrap();
            if viewer
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &closed))
            {
                *viewer = None;
            }
            return result;
        }
        _ => return Err(error("Unknown terminal command")),
    };
    write_frame(stream, format!("+{response}").as_bytes())
}

fn managed_process(
    operation: &str,
    id: &str,
    stream: &mut TcpStream,
    processes: &Processes,
) -> io::Result<String> {
    let body = if operation == "process-start" {
        read_frame(stream)?
    } else {
        Vec::new()
    };
    let mut entries = processes.lock().unwrap();
    if let Some(child) = entries.get_mut(id) {
        if operation == "process-stop" {
            if child.try_wait()?.is_none() {
                child.kill()?;
                child.wait()?;
            }
        } else if child.try_wait()?.is_none() {
            return Ok(format!(
                "{{\"running\":true,\"started\":false,\"pid\":{}}}",
                child.id()
            ));
        }
        entries.remove(id);
    }
    if operation != "process-start" {
        return Ok("{\"running\":false,\"started\":false}".into());
    }

    let child = spawn_managed_worker(&body)
        .map_err(|problem| error(&format!("{PROCESS_START_REJECTED}{problem}")))?;
    let pid = child.id();
    entries.insert(id.to_owned(), child);
    Ok(format!(
        "{{\"running\":true,\"started\":true,\"pid\":{pid}}}"
    ))
}

fn spawn_managed_worker(body: &[u8]) -> io::Result<Child> {
    let body = std::str::from_utf8(body).map_err(io::Error::other)?;
    let mut fields = body.split('\0');
    let cwd = fields
        .next()
        .filter(|value| Path::new(value).is_absolute())
        .ok_or_else(|| error("Expected absolute working directory"))?;
    let log = fields
        .next()
        .filter(|value| Path::new(value).is_absolute())
        .ok_or_else(|| error("Expected absolute log path"))?;
    let executable = fields
        .next()
        .filter(|value| Path::new(value).is_absolute())
        .ok_or_else(|| error("Expected absolute executable"))?;
    let count: usize = fields
        .next()
        .and_then(|value| value.parse().ok())
        .filter(|count| *count <= 512)
        .ok_or_else(|| error("Invalid process environment"))?;
    let mut command = Command::new(executable);
    command.env_clear();
    for _ in 0..count {
        let key = fields
            .next()
            .filter(|key| !key.is_empty() && !key.contains('='))
            .ok_or_else(|| error("Invalid process environment key"))?;
        let value = fields
            .next()
            .ok_or_else(|| error("Missing process environment value"))?;
        command.env(key, value);
    }
    let log = OpenOptions::new().create(true).append(true).open(log)?;
    // The detached server has no console to inherit. Redirecting logs alone
    // still lets Windows open one for each process-start worker. PTY sessions
    // and explicit terminal attachments use separate launch paths.
    workbench_terminal_prototype::node::transport::quiet(&mut command)
        .args(fields)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()
}

fn view(stream: &mut TcpStream, entry: &Arc<Entry>, closed: Arc<AtomicBool>, negotiated: bool) -> io::Result<()> {
    write_frame(stream, if negotiated { b"+1" } else { b"+" })?;
    stream.set_read_timeout(None)?;
    let mut input = stream.try_clone()?;
    let entry_for_input = Arc::downgrade(entry);
    let writer = entry.session.lock().unwrap().input_writer();
    let input_closed = Arc::clone(&closed);
    thread::spawn(move || {
        while let Ok(message) = read_bounded_frame(&mut input, 8193) {
            if input_closed.load(Ordering::Acquire) {
                break;
            }
            let result = match message.as_slice() {
                [b'I', rest @ ..] => {
                    let mut output = loop {
                        if input_closed.load(Ordering::Acquire) {
                            return;
                        }
                        match writer.try_lock() {
                            Ok(value) => break value,
                            Err(std::sync::TryLockError::WouldBlock) => thread::sleep(VIEW_INTERVAL),
                            Err(_) => return,
                        }
                    };
                    output.write_all(rest).and_then(|()| output.flush())
                }
                [b'S', a, b, c, d] => {
                    let rows = u16::from_be_bytes([*a, *b]);
                    let cols = u16::from_be_bytes([*c, *d]);
                    if !(1..=300).contains(&rows) || !(1..=500).contains(&cols) {
                        continue;
                    }
                    let Some(entry) = entry_for_input.upgrade() else { break };
                    let session = entry.session.lock().unwrap();
                    session
                        .resize(Size::new(rows, cols).unwrap())
                        .map_err(|e| error(&e.to_string()))
                }
                _ => break,
            };
            if result.is_err() {
                break;
            }
        }
        input_closed.store(true, Ordering::Release);
    });
    let mut attachment = entry.session.lock().unwrap().attach();
    let mut previous: Option<vt100::Screen> = None;
    let mut last_write = Instant::now();
    while !closed.load(Ordering::Acquire) {
        let Some(frame) = attachment.next_frame(VIEW_INTERVAL) else {
            // Exercise the SSH output pipe even when the terminal display is idle.
            if last_write.elapsed() >= Duration::from_secs(1) {
                if write_frame(stream, b"\0").is_err() {
                    break;
                }
                last_write = Instant::now();
            }
            continue;
        };
        let data = match previous.as_ref() {
            Some(old) if old.size() == frame.screen.size() => frame.screen.state_diff(old),
            _ => format!("{RESET_VIEW}{}", frame.screen.state_formatted()),
        };
        if !data.is_empty() {
            if write_frame(stream, data.as_bytes()).is_err() {
                break;
            }
            last_write = Instant::now();
        }
        if frame.output_closed {
            if let Some(problem) = frame.output_error {
                eprintln!("Terminal output: {problem}");
                if negotiated {
                    let _ = write_frame(stream, format!("\0error:{problem}").as_bytes());
                }
            }
            break;
        }
        previous = Some(frame.screen);
        thread::sleep(VIEW_INTERVAL);
    }
    closed.store(true, Ordering::Release);
    if negotiated {
        let _ = write_frame(stream, b"\0end");
    }
    // A writer under PTY backpressure may only wake once the shell reads or exits.
    // It holds neither the entry nor its management lock.
    let _ = stream.shutdown(Shutdown::Both);
    Ok(())
}

fn send_size(stream: &mut TcpStream, (rows, cols): (u16, u16)) -> io::Result<()> {
    let [a, b] = rows.to_be_bytes();
    let [c, d] = cols.to_be_bytes();
    write_frame(stream, &[b'S', a, b, c, d])
}

fn attach(mut stream: TcpStream, negotiated: bool) -> io::Result<()> {
    let _mode = console::Mode::enter()?;
    let mut output = io::stdout().lock();
    output.write_all(b"\x1b[?1049h")?;
    output.flush()?;
    let result = run_view(&mut stream, &mut output, negotiated);
    let _ = write!(output, "{RESET_VIEW}\x1b[?1049l");
    let _ = output.flush();
    result
}

fn run_view(stream: &mut TcpStream, output: &mut impl Write, negotiated: bool) -> io::Result<()> {
    if let Some(size) = console::size() {
        send_size(stream, size)?;
    }
    stream.set_read_timeout(None)?;
    let writer = Arc::new(Mutex::new(stream.try_clone()?));
    let size_writer = writer.clone();
    let input_done = Arc::new(AtomicBool::new(false));
    let closing = Arc::clone(&input_done);
    let resize_done = Arc::clone(&input_done);
    thread::spawn(move || {
        let mut last = console::size();
        while !resize_done.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(150));
            let size = console::size();
            if size != last {
                last = size;
                if let Some(size) = size {
                    if send_size(&mut size_writer.lock().unwrap(), size).is_err() {
                        break;
                    }
                }
            }
        }
    });
    thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        let mut data = [0; 4097];
        data[0] = b'I';
        while let Ok(count @ 1..) = stdin.read(&mut data[1..]) {
            let detach = data[1..=count].iter().position(|&byte| byte == 0x1d);
            let end = detach.map_or(count + 1, |index| index + 1);
            let mut stream = writer.lock().unwrap();
            if end > 1 && write_frame(&mut *stream, &data[..end]).is_err() {
                break;
            }
            if detach.is_some() {
                break;
            }
        }
        closing.store(true, Ordering::Release);
        let _ = writer.lock().unwrap().shutdown(Shutdown::Both);
    });
    let result = loop {
        match read_frame(stream) {
            Ok(data) if negotiated && data == b"\0end" => break Ok(()),
            Ok(data) if negotiated && data.starts_with(b"\0error:") => {
                break Err(error(&String::from_utf8_lossy(&data[7..])));
            }
            Ok(data) => {
                if let Err(problem) = output.write_all(&data).and_then(|_| output.flush()) {
                    break Err(problem);
                }
            }
            Err(problem)
                if input_done.load(Ordering::Acquire)
                    || (!negotiated && problem.kind() == io::ErrorKind::UnexpectedEof) =>
            {
                break Ok(());
            }
            Err(problem) => break Err(problem),
        }
    };
    input_done.store(true, Ordering::Release);
    let _ = stream.shutdown(Shutdown::Both);
    result
}

fn main() -> io::Result<()> {
    #[cfg(windows)]
    workbench_terminal_prototype::node::isolate_standard_handles();
    let directory = home()?;
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("version") => { println!("{}", terminal::service_info()); Ok(()) }
        Some("serve") => serve(&directory),
        Some("ensure") => ensure(&directory),
        Some(
            operation @ ("ping" | "service-info" | "list" | "new" | "close" | "attach" | "process-start"
            | "process-status" | "process-stop" | "cc-open" | "cc-screen" | "cc-write" | "cc-size" | "cc-stop"),
        ) => {
            let mut body = Vec::new();
            let has_body = matches!(operation, "process-start" | "cc-open" | "cc-write" | "cc-size" | "cc-screen");
            if has_body {
                io::stdin()
                    .take(MAX_FRAME as u64 + 1)
                    .read_to_end(&mut body)?;
                if body.len() > MAX_FRAME {
                    return Err(error("Process request is too large"));
                }
            }
            let (stream, response) = request(
                &directory,
                operation,
                args.get(1).map(String::as_str).unwrap_or(""),
                has_body.then_some(&body),
            )?;
            if operation == "attach" {
                return attach(stream, response == PROTOCOL.as_bytes());
            }
            if operation != "ping" && !response.is_empty() {
                io::stdout().write_all(&response)?;
                println!();
            }
            Ok(())
        }
        _ => Err(error(
            "Usage: workbench-terminal ensure | list | new | attach ID | close ID",
        )),
    }
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn managed_worker_runs_without_a_visible_console_and_keeps_its_log() {
        const ROLE: &str = "WEVIAR_TEST_WORKER_CONSOLE";
        const TEST: &str = "protocol_tests::managed_worker_runs_without_a_visible_console_and_keeps_its_log";
        if env::var_os(ROLE).is_some() {
            use windows_sys::Win32::{System::Console::GetConsoleWindow, UI::WindowsAndMessaging::IsWindowVisible};
            let window = unsafe { GetConsoleWindow() };
            assert!(window.is_null() || unsafe { IsWindowVisible(window) } == 0);
            println!("worker-stdout");
            eprintln!("worker-stderr");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("worker.log");
        let exe = env::current_exe().unwrap();
        let system = env::var("SystemRoot").unwrap();
        let body = [
            dir.path().to_str().unwrap(), log.to_str().unwrap(), exe.to_str().unwrap(),
            "2", "SystemRoot", &system, ROLE, "1", "--exact", TEST, "--nocapture",
        ].join("\0");
        let status = spawn_managed_worker(body.as_bytes()).unwrap().wait().unwrap();
        let output = fs::read_to_string(log).unwrap();
        assert!(status.success() && output.contains("worker-stdout") && output.contains("worker-stderr"), "{output}");
    }

    #[test]
    fn ended_cc_screen_consumes_its_request_body() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        write_frame(&mut client, b"{}").unwrap();
        write_frame(&mut client, b"next").unwrap();
        let reply = terminal_rpc::handle("cc-screen", "0123456789abcdef", &mut server, &Registry::default()).unwrap();
        assert_eq!(reply, r#"{"ended":true}"#);
        assert_eq!(read_frame(&mut server).unwrap(), b"next");
    }

    #[test]
    fn ping_negotiates_a_protocol_and_accepts_legacy_clients() {
        for (header, expected) in [("token ping ", "+"), ("token ping  1", "+1")] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                handle(&mut stream, "token", &Registry::default(), &Processes::default(), None).unwrap();
            });
            let mut client = TcpStream::connect(address).unwrap();
            write_frame(&mut client, header.as_bytes()).unwrap();
            assert_eq!(read_frame(&mut client).unwrap(), expected.as_bytes());
            server.join().unwrap();
        }
    }
}
