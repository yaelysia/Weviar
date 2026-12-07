// Local release metadata, download, old worker and incompatible node fixture.
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::Path,
    process,
    time::{Duration, Instant},
};

fn failed_candidate(root: &Path, state: &Path) -> io::Result<()> {
    let port = env::var("WEVIA_LOOPBACK_PORT").unwrap();
    let listener = TcpListener::bind(format!("127.0.0.1:{port}"))?;
    listener.set_nonblocking(true)?;
    let pid_file = state.join("node.pid");
    if env::var("WEVIA_TEST_TRIAL_FAILURE").as_deref() == Ok("pid") {
        fs::write(&pid_file, "truncated")?;
        fs::write(root.join("checked-pid"), b"started")?;
        std::thread::sleep(Duration::from_millis(750));
        return Ok(());
    }
    fs::write(&pid_file, process::id().to_string())?;
    let marker = state.join(format!("node-stop-{}", process::id()));
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut responses = 0;
    while !marker.exists() && Instant::now() < deadline {
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream.set_read_timeout(Some(Duration::from_secs(2)))?;
                for line in BufReader::new(&stream).lines() {
                    if line?.is_empty() {
                        break;
                    }
                }
                let body = r#"{"protocol":1,"version":"9.0.1","state_id":"other-fixture"}"#;
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
                // Let the client release its connection first, just as the node
                // does when handing its exclusive Windows port to another slot.
                let mut tail = [0; 1];
                let _ = stream.read(&mut tail);
                fs::write(root.join("checked-identity"), b"observed")?;
                responses += 1;
                // A second health check proves the updater rejected the first
                // reply. Exit so the failed trial can complete without a timeout.
                if responses == 2 {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    }
    fs::remove_file(pid_file)
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    let root = env::var_os("WEVIA_TEST_FIXTURES").unwrap();
    let root = Path::new(&root);
    match args[0].as_str() {
        "api" => print!("{}", fs::read_to_string(root.join("release.json")).unwrap()),
        "release" => {
            fs::copy(root.join("fixture.zip"), args.last().unwrap()).unwrap();
        }
        "hold" => {
            io::stdin().read_to_end(&mut Vec::new()).unwrap();
        }
        "agent-install" => {
            println!("{}", args.join("\n"));
            process::exit(23);
        }
        "ensure" => (),
        "serve" => failed_candidate(root, Path::new(&args[2])).unwrap(),
        _ => process::exit(2),
    }
}
