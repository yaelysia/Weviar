use std::time::{Duration, Instant};

use portable_pty::CommandBuilder;
use workbench_terminal_prototype::{Attachment, Frame, Session, Size};

const WAIT: Duration = Duration::from_secs(12);

fn wait_for(viewer: &mut Attachment, needle: &str) -> Frame {
    let deadline = Instant::now() + WAIT;
    let mut last_screen = String::new();
    while let Some(frame) = viewer.next_frame(deadline.saturating_duration_since(Instant::now())) {
        last_screen = frame.screen.contents();
        if last_screen.contains(needle) {
            return frame;
        }
        if frame.output_closed || Instant::now() >= deadline {
            break;
        }
    }
    panic!("did not see {needle:?}; last screen: {last_screen:?}");
}

fn assert_redraw(frame: &Frame) {
    let (rows, cols) = frame.screen.size();
    let mut restored = vt100::Parser::new(rows, cols, 0);
    restored.process(frame.screen.state_formatted().as_bytes());
    assert_eq!(restored.screen().contents(), frame.screen.contents());
    assert_eq!(
        restored.screen().cursor_position(),
        frame.screen.cursor_position()
    );
    assert_eq!(restored.screen().hide_cursor(), frame.screen.hide_cursor());
    assert_eq!(
        restored.screen().bracketed_paste(),
        frame.screen.bracketed_paste()
    );
    assert_eq!(
        restored.screen().application_cursor(),
        frame.screen.application_cursor()
    );
}

#[cfg(windows)]
fn shell() -> CommandBuilder {
    let mut command = CommandBuilder::new("powershell.exe");
    command.args(["-NoLogo", "-NoProfile", "-NoExit", "-Command"]);
    command
        .arg("Remove-Module PSReadLine -ErrorAction SilentlyContinue; function prompt { 'PTY> ' }");
    command
}

#[cfg(unix)]
fn shell() -> CommandBuilder {
    let mut command = CommandBuilder::new("bash");
    command.args(["--noprofile", "--norc", "-i"]);
    command.env("PS1", "PTY> ");
    command.env("TERM", "xterm-256color");
    command
}

fn send_shell(session: &Session, windows: &str, unix: &str) {
    let line = if cfg!(windows) { windows } else { unix };
    session.write(format!("{line}\r").as_bytes()).unwrap();
}

fn wait_for_exit(session: &mut Session, viewer: &mut Attachment) {
    let deadline = Instant::now() + WAIT;
    let mut exited = false;
    let mut output_closed = false;
    while Instant::now() < deadline {
        if let Some(status) = session.try_wait().unwrap() {
            assert!(status.success(), "child exited with {status}");
            exited = true;
        }
        if let Some(frame) = viewer.next_frame(Duration::from_millis(25)) {
            output_closed = frame.output_closed;
        }
        if exited && output_closed {
            return;
        }
    }
    panic!("PTY did not close: child exited={exited}, output closed={output_closed}");
}

#[test]
fn shell_can_reattach_to_same_process_after_output_without_viewer() {
    let mut session = Session::start(shell(), Size::new(24, 100).unwrap()).unwrap();
    let pid = session.process_id().expect("shell PID");
    let mut first_viewer = session.attach();
    wait_for(&mut first_viewer, "PTY> ");
    send_shell(
        &session,
        "Write-Output ('PTY_PID_' + $PID)",
        "printf '%s%s\\n' PTY_PID_ $$",
    );
    let before = wait_for(&mut first_viewer, &format!("PTY_PID_{pid}"));
    drop(first_viewer);

    send_shell(
        &session,
        "Write-Output ('DETACHED_' + 'OUTPUT')",
        "printf '%s%s\\n' DETACHED_ OUTPUT",
    );
    // Give the shell time to emit output with no viewer attached.
    std::thread::sleep(Duration::from_millis(500));
    let mut second_viewer = session.attach();
    let snapshot = second_viewer.next_frame(Duration::ZERO).unwrap();
    assert!(snapshot.screen.contents().contains("DETACHED_OUTPUT"));
    assert!(snapshot.revision > before.revision);
    assert_redraw(&snapshot);

    session.resize(Size::new(31, 73).unwrap()).unwrap();
    send_shell(
        &session,
        "Write-Output ('PTY_SIZE_' + $Host.UI.RawUI.WindowSize.Width)",
        "printf '%s%s\\n' PTY_SIZE_ \"$(tput cols)\"",
    );
    let after = wait_for(&mut second_viewer, "PTY_SIZE_73");
    assert_eq!(after.screen.size().1.get(), 73);
    send_shell(
        &session,
        "Write-Output ('PTY_AFTER_' + $PID)",
        "printf '%s%s\\n' PTY_AFTER_ $$",
    );
    let latest = wait_for(&mut second_viewer, &format!("PTY_AFTER_{pid}"));
    assert_eq!(session.process_id(), Some(pid));
    assert_redraw(&latest);
    session.write(b"exit\r").unwrap();
    wait_for_exit(&mut session, &mut second_viewer);
}

#[test]
#[cfg_attr(
    windows,
    ignore = "requires native vim.exe; set WORKBENCH_TEST_VIM to its path"
)]
fn vim_redraws_and_accepts_input_after_reattaching_at_a_different_size() {
    let vim = std::env::var_os("WORKBENCH_TEST_VIM").unwrap_or_else(|| "vim".into());
    let mut command = CommandBuilder::new(vim);
    command.args(["-Nu", "NONE", "-i", "NONE", "-n", "-c"]);
    command.arg("set encoding=utf-8 | call setline(1, 'VIM-初始画面')");
    command.args([
        "-c",
        "autocmd VimResized * call setline(1, 'VIM_SIZE_' . &columns . 'x' . &lines)",
    ]);
    command.env("TERM", "xterm-256color");
    command.env("LANG", "C.UTF-8");
    let mut session = Session::start(command, Size::new(24, 80).unwrap()).unwrap();
    let pid = session.process_id();
    let mut first_viewer = session.attach();
    let before = wait_for(&mut first_viewer, "VIM-初始画面");
    assert!(before.screen.alternate_screen());
    drop(first_viewer);

    let mut second_viewer = session.attach();
    let snapshot = second_viewer.next_frame(Duration::ZERO).unwrap();
    assert!(snapshot.screen.alternate_screen());
    assert!(snapshot.screen.contents().contains("VIM-初始画面"));
    assert_redraw(&snapshot);
    session.resize(Size::new(32, 101).unwrap()).unwrap();
    wait_for(&mut second_viewer, "VIM_SIZE_101x32");
    session.write(b":call setline(1, 'VIM_INPUT_OK')\r").unwrap();
    let after = wait_for(&mut second_viewer, "VIM_INPUT_OK");
    assert_eq!(session.process_id(), pid);
    assert!(after.screen.alternate_screen());
    assert_redraw(&after);
    session.write(b":qa!\r").unwrap();
    wait_for_exit(&mut session, &mut second_viewer);
}

#[test]
#[ignore = "requires an existing Claude Code login; run in a trusted scratch directory"]
fn claude_code_restores_the_terminal_and_accepts_draft_input() {
    let cli = std::env::var_os("WORKBENCH_TEST_CLAUDE").unwrap_or_else(|| "claude".into());
    let mut command = CommandBuilder::new(cli);
    command.args(["--model", "haiku", "--setting-sources", ""]);
    command.cwd(std::env::current_dir().unwrap());
    command.env("TERM", "xterm-256color");
    command.env("DISABLE_AUTOUPDATER", "1");
    let session = Session::start(command, Size::new(30, 110).unwrap()).unwrap();
    let pid = session.process_id();
    let mut first_viewer = session.attach();
    let before = wait_for(&mut first_viewer, "❯");
    let screen = before.screen.contents();
    assert!(
        !screen.contains("Quick safety check"),
        "Claude Code requires workspace trust for this directory"
    );
    assert!(screen.contains("Claude Code"));
    // Type into the prompt without submitting anything to the model.
    session.write(b"terminal-draft-probe").unwrap();
    wait_for(&mut first_viewer, "terminal-draft-probe");
    drop(first_viewer);

    let mut second_viewer = session.attach();
    let snapshot = second_viewer.next_frame(Duration::ZERO).unwrap();
    assert!(snapshot.screen.contents().contains("terminal-draft-probe"));
    assert_redraw(&snapshot);
    session.resize(Size::new(35, 96).unwrap()).unwrap();
    session.write(b"-resumed").unwrap();
    let after = wait_for(&mut second_viewer, "terminal-draft-probe-resumed");
    assert_eq!(after.screen.size().1.get(), 96);
    assert_eq!(session.process_id(), pid);
    assert_redraw(&after);
    session.write(b"\x03").unwrap();
}
