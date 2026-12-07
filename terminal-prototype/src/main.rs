mod console;

use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::CommandBuilder;
use workbench_terminal_prototype::{Session, Size};

const PROTOCOL: &str = "1";
const MAX_FRAME: usize = 2 * 1024 * 1024;
const MAX_REQUEST_HEADER: usize = 128;
const VIEW_INTERVAL: Duration = Duration::from_millis(40);
const RESET_VIEW: &str =
    "\x1b[?1l\x1b>\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?25h";

struct Entry {
    session: Mutex<Session>,
    pid: u32,
    viewer: Mutex<Option<Arc<AtomicBool>>>,
}

type Registry = Mutex<BTreeMap<String, Arc<Entry>>>;
type Processes = Mutex<BTreeMap<String, Child>>;

fn error(message: &str) -> io::Error {
    io::Error::other(message)
}

fn home() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("WORKBENCH_TERMINAL_HOME") {
        return Ok(path.into());
    }
    #[cfg(unix)]
    let path = env::var_os("HOME")
        .map(|path| PathBuf::from(path).join(".local/share/claude-workbench/terminal"));
    #[cfg(windows)]
    let path = env::var_os("LOCALAPPDATA")
        .map(|path| PathBuf::from(path).join("ClaudeWorkbench/terminal"));
    path.ok_or_else(|| error("Terminal service directory unavailable"))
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

#[cfg(unix)]
fn check_directory(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let stat = fs::symlink_metadata(path)?;
    if !stat.is_dir() || stat.uid() != unsafe { libc::geteuid() } || stat.mode() & 0o077 != 0 {
        return Err(error("Terminal service directory must be private (0700)"));
    }
    Ok(())
}

fn lock_server(directory: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let file = options.open(directory.join("server.lock"))?;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(file)
}

fn nonce<const N: usize>() -> io::Result<String> {
    let mut bytes = [0; N];
    console::random(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn read_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    read_bounded_frame(reader, MAX_FRAME)
}

fn read_bounded_frame(reader: &mut impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut length = [0; 4];
    reader.read_exact(&mut length)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > limit {
        return Err(error("Invalid terminal frame length"));
    }
    let mut data = vec![0; length];
    reader.read_exact(&mut data)?;
    Ok(data)
}

fn write_frame(writer: &mut impl Write, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(error("Terminal frame too large"));
    }
    writer.write_all(&(data.len() as u32).to_be_bytes())?;
    writer.write_all(data)
}

fn valid_id(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn client(directory: &Path, operation: &str, id: &str) -> io::Result<(TcpStream, Vec<u8>)> {
    request(directory, operation, id, None)
}

fn request(
    directory: &Path,
    operation: &str,
    id: &str,
    body: Option<&[u8]>,
) -> io::Result<(TcpStream, Vec<u8>)> {
    #[cfg(unix)]
    check_directory(directory).map_err(|problem| {
        if problem.kind() == io::ErrorKind::NotFound {
            error("Terminal service is offline")
        } else {
            problem
        }
    })?;
    let info = fs::read_to_string(directory.join("server.info"))
        .map_err(|_| error("Terminal service is offline"))?;
    let (port, token) = info
        .trim()
        .split_once(' ')
        .ok_or_else(|| error("Invalid terminal service state"))?;
    let port = port
        .parse()
        .map_err(|_| error("Invalid terminal service port"))?;
    let mut stream =
        TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), Duration::from_secs(2))
            .map_err(|_| error("Terminal service is offline"))?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    write_frame(&mut stream, format!("{token} {operation} {id} {PROTOCOL}").as_bytes())?;
    if let Some(body) = body {
        write_frame(&mut stream, body)?;
    }
    let response = read_frame(&mut stream)?;
    match response.split_first() {
        Some((b'+', body)) if operation == "ping" && !body.is_empty() && body != PROTOCOL.as_bytes() => {
            Err(io::Error::new(io::ErrorKind::Unsupported, "Incompatible terminal service protocol"))
        }
        Some((b'+', body)) => Ok((stream, body.to_vec())),
        Some((b'-', body)) if body == b"Incompatible terminal service protocol" => Err(io::Error::new(
            io::ErrorKind::Unsupported, "Incompatible terminal service protocol",
        )),
        Some((b'-', body)) => Err(error(&String::from_utf8_lossy(body))),
        _ => Err(error("Invalid terminal service response")),
    }
}

fn ensure(directory: &Path) -> io::Result<()> {
    match client(directory, "ping", "") {
        Ok(_) => return Ok(()),
        Err(problem) if problem.kind() == io::ErrorKind::Unsupported => return Err(problem),
        Err(_) => {}
    }
    prepare_directory(directory)?;
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("server.log"))?;
    let mut command = Command::new(env::current_exe()?);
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
    for _ in 0..25 {
        if client(directory, "ping", "").is_ok() {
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
    let _lock = lock_server(directory)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let token = nonce::<32>()?;
    let temporary = directory.join(format!("server.{}.tmp", std::process::id()));
    fs::write(&temporary, format!("{}\n", std::process::id()))?;
    fs::rename(&temporary, directory.join("server.pid"))?;
    fs::write(
        &temporary,
        format!("{} {token}\n", listener.local_addr()?.port()),
    )?;
    fs::rename(&temporary, directory.join("server.info"))?;
    let entries = Arc::new(Registry::default());
    let processes = Arc::new(Processes::default());
    let reap = entries.clone();
    let reap_processes = processes.clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(400));
        reap_processes
            .lock()
            .unwrap()
            .retain(|_, child| !matches!(child.try_wait(), Ok(Some(_))));
        let current = reap.lock().unwrap().clone();
        for (id, entry) in current {
            if let Ok(mut session) = entry.session.try_lock() {
                if matches!(session.try_wait(), Ok(Some(_))) {
                    reap.lock().unwrap().remove(&id);
                }
            }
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
        thread::spawn(move || {
            if let Err(problem) = handle(&mut stream, &token, &entries, &processes) {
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
    let response = match operation {
        "ping" if protocol.is_some() => PROTOCOL.to_owned(),
        "ping" => String::new(),
        "process-start" | "process-status" | "process-stop" if valid_id(id) => {
            managed_process(operation, id, stream, processes)?
        }
        "list" => {
            let records = entries
                .lock()
                .unwrap()
                .iter()
                .map(|(id, entry)| {
                    format!(
                        "{{\"id\":\"{id}\",\"pid\":{},\"attached\":{}}}",
                        entry.pid,
                        entry.viewer.lock().unwrap().is_some()
                    )
                })
                .collect::<Vec<_>>();
            format!("[{}]", records.join(","))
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
                    viewer: Mutex::new(None),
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

    let body = std::str::from_utf8(&body).map_err(io::Error::other)?;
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
    let child = command
        .args(fields)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .spawn()?;
    let pid = child.id();
    entries.insert(id.to_owned(), child);
    Ok(format!(
        "{{\"running\":true,\"started\":true,\"pid\":{pid}}}"
    ))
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
    let directory = home()?;
    let args: Vec<String> = env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => serve(&directory),
        Some("ensure") => ensure(&directory),
        Some(
            operation @ ("ping" | "list" | "new" | "close" | "attach" | "process-start"
            | "process-status" | "process-stop"),
        ) => {
            let mut body = Vec::new();
            if operation == "process-start" {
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
                (operation == "process-start").then_some(&body),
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

    #[test]
    fn ping_negotiates_a_protocol_and_accepts_legacy_clients() {
        for (header, expected) in [("token ping ", "+"), ("token ping  1", "+1")] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let address = listener.local_addr().unwrap();
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                handle(&mut stream, "token", &Registry::default(), &Processes::default()).unwrap();
            });
            let mut client = TcpStream::connect(address).unwrap();
            write_frame(&mut client, header.as_bytes()).unwrap();
            assert_eq!(read_frame(&mut client).unwrap(), expected.as_bytes());
            server.join().unwrap();
        }
    }
}
