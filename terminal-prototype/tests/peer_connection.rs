use std::env;
use std::time::{Duration, Instant};

use portable_pty::CommandBuilder;
use workbench_terminal_prototype::{Attachment, Session, Size};

fn connect() -> Session {
    if let Some(workbench) = env::var_os("WORKBENCH_TEST_CLI") {
        let mut command = CommandBuilder::new(workbench);
        command.arg("attach");
        command.arg(env::var_os("WORKBENCH_TEST_PEER_DEVICE").expect("device name"));
        command.arg(env::var_os("WORKBENCH_TEST_PEER_SESSION_ID").expect("session ID"));
        command.env("TERM", "xterm-256color");
        return Session::start(command, Size::new(28, 100).unwrap()).unwrap();
    }
    let mut ssh =
        CommandBuilder::new(env::var_os("WORKBENCH_TEST_SSH").unwrap_or_else(|| "ssh".into()));
    ssh.arg("-F");
    ssh.arg(env::var_os("WORKBENCH_TEST_PEER_CONFIG").expect("SSH config"));
    ssh.args(["-tt", "peer"]);
    ssh.arg(env::var_os("WORKBENCH_TEST_PEER_COMMAND").expect("remote attach command"));
    ssh.env("TERM", "xterm-256color");
    Session::start(ssh, Size::new(28, 100).unwrap()).unwrap()
}

fn await_text(viewer: &mut Attachment, text: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    while Instant::now() < deadline {
        if let Some(frame) = viewer.next_frame(deadline.saturating_duration_since(Instant::now())) {
            last = frame.screen.contents();
            if last.contains(text) {
                return;
            }
            if frame.output_closed {
                break;
            }
        }
    }
    panic!("Missing {text:?}; terminal: {last:?}");
}

#[test]
#[ignore = "requires a disposable session on a paired test node"]
fn disconnect_and_reattach_through_real_ssh() {
    let pid = env::var("WORKBENCH_TEST_PEER_PID").expect("remote session PID");
    let windows = env::var("WORKBENCH_TEST_PEER_PLATFORM").as_deref() == Ok("windows");
    let wait = Duration::from_secs(25);
    let mut first = connect();
    let mut viewer = first.attach();
    let commands = if windows {
        (
            "Write-Output ('PEER_'+'FIRST_'+$PID)",
            "Write-Output ('PEER_'+'SECOND_'+$PID)",
            "Write-Output ('PEER_SIZE_'+$Host.UI.RawUI.WindowSize.Width)",
        )
    } else {
        (
            "printf '%s%s\\n' PEER_FIRST_ $$",
            "printf '%s%s\\n' PEER_SECOND_ $$",
            "printf '%s%s\\n' PEER_SIZE_ \"$(tput cols)\"",
        )
    };
    // Wait for SSH's remote alternate screen rather than sending a command to a login prompt.
    let deadline = Instant::now() + wait;
    loop {
        let frame = viewer
            .next_frame(deadline.saturating_duration_since(Instant::now()))
            .expect("SSH attach timed out");
        if frame.screen.alternate_screen() {
            break;
        }
        assert!(
            !frame.output_closed && Instant::now() < deadline,
            "{}",
            frame.screen.contents()
        );
    }
    first.write(format!("{}\r", commands.0).as_bytes()).unwrap();
    await_text(&mut viewer, &format!("PEER_FIRST_{pid}"), wait);
    first.terminate().unwrap();
    drop(first);
    thread_wait_for_peer_release();

    let mut second = connect();
    let mut viewer = second.attach();
    await_text(&mut viewer, &format!("PEER_FIRST_{pid}"), wait);
    second.resize(Size::new(31, 87).unwrap()).unwrap();
    std::thread::sleep(Duration::from_millis(650));
    second
        .write(format!("{}\r{}\r", commands.1, commands.2).as_bytes())
        .unwrap();
    await_text(&mut viewer, &format!("PEER_SECOND_{pid}"), wait);
    await_text(&mut second.attach(), "PEER_SIZE_87", wait);
    second.write(b"\x1d").unwrap();
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if let Some(status) = second.try_wait().unwrap() {
            assert!(status.success(), "SSH exited with {status}");
            return;
        }
        viewer.next_frame(Duration::from_millis(100));
    }
    panic!("Ctrl+] did not detach SSH");
}

fn thread_wait_for_peer_release() {
    // Allow the peer to observe the SSH stream closing before creating the next client.
    std::thread::sleep(Duration::from_millis(700));
}
