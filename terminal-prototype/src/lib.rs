use std::error::Error;
#[path = "console_security.rs"]
pub mod console;
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use portable_pty::{native_pty_system, Child, CommandBuilder, ExitStatus, MasterPty, PtySize};

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Copy)]
pub struct Size {
    rows: NonZeroU16,
    cols: NonZeroU16,
}

impl Size {
    pub fn new(rows: u16, cols: u16) -> Option<Self> {
        Some(Self {
            rows: NonZeroU16::new(rows)?,
            cols: NonZeroU16::new(cols)?,
        })
    }

    fn pty_size(self) -> PtySize {
        PtySize {
            rows: self.rows.get(),
            cols: self.cols.get(),
            pixel_width: 0,
            pixel_height: 0,
        }
    }
}

struct Display {
    parser: vt100::Parser<TerminalReplies>,
    revision: u64,
    output_closed: bool,
    output_error: Option<String>,
}

#[derive(Default)]
struct TerminalReplies(Vec<u8>);

impl vt100::Callbacks for TerminalReplies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        prefix: Option<u8>,
        intermediate: Option<u8>,
        params: &[&[u16]],
        action: char,
    ) {
        // portable-pty enables cursor inheritance on ConPTY. It waits for a
        // cursor report even when there is no viewer attached yet.
        if (prefix, intermediate, params, action) == (None, None, &[&[6][..]], 'n') {
            let (row, col) = screen.cursor_position();
            self.0
                .extend_from_slice(format!("\x1b[{};{}R", row + 1, col + 1).as_bytes());
        }
    }
}

struct SharedDisplay {
    display: Mutex<Display>,
    updated: Condvar,
}

pub struct Frame {
    pub revision: u64,
    pub screen: vt100::Screen,
    pub output_closed: bool,
    pub output_error: Option<String>,
}

pub struct Attachment {
    shared: Arc<SharedDisplay>,
    last_revision: Option<u64>,
}

impl Attachment {
    /// The first read gives a complete screen. Slow viewers catch up to the
    /// latest state without blocking the shell or queuing terminal output.
    pub fn next_frame(&mut self, timeout: Duration) -> Option<Frame> {
        let display = self.shared.display.lock().unwrap();
        let (display, _) = self
            .shared
            .updated
            .wait_timeout_while(display, timeout, |display| {
                self.last_revision == Some(display.revision) && !display.output_closed
            })
            .unwrap();
        if self.last_revision == Some(display.revision) {
            return None;
        }
        self.last_revision = Some(display.revision);
        Some(Frame {
            revision: display.revision,
            screen: display.parser.screen().clone(),
            output_closed: display.output_closed,
            output_error: display.output_error.clone(),
        })
    }
}

pub struct Session {
    master: Option<Box<dyn MasterPty + Send>>,
    input: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Box<dyn Child + Send + Sync>,
    shared: Arc<SharedDisplay>,
}

impl Session {
    pub fn start(command: CommandBuilder, size: Size) -> Result<Self> {
        let pair = native_pty_system().openpty(size.pty_size())?;
        let mut output = pair.master.try_clone_reader()?;
        let input = Arc::new(Mutex::new(pair.master.take_writer()?));
        let child = pair.slave.spawn_command(command)?;
        drop(pair.slave);

        let shared = Arc::new(SharedDisplay {
            display: Mutex::new(Display {
                parser: vt100::Parser::new_with_callbacks(
                    size.rows,
                    size.cols,
                    500,
                    TerminalReplies::default(),
                ),
                revision: 0,
                output_closed: false,
                output_error: None,
            }),
            updated: Condvar::new(),
        });
        let session = Self {
            master: Some(pair.master),
            input: Arc::clone(&input),
            child,
            shared: Arc::clone(&shared),
        };
        thread::Builder::new()
            .name("terminal-output".into())
            .spawn(move || {
                let mut buffer = [0; 8192];
                loop {
                    let (bytes_read, failure) = match output.read(&mut buffer) {
                        Ok(count) => (count, None),
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        // Linux PTY masters report EIO when the last slave closes.
                        #[cfg(target_os = "linux")]
                        Err(error) if error.raw_os_error() == Some(libc::EIO) => (0, None),
                        Err(error) => (0, Some(error.to_string())),
                    };
                    let mut display = shared.display.lock().unwrap();
                    display.parser.process(&buffer[..bytes_read]);
                    display.output_closed = bytes_read == 0;
                    display.output_error = failure;
                    display.revision += 1;
                    shared.updated.notify_all();
                    if display.output_closed {
                        break;
                    }
                    let replies = std::mem::take(&mut display.parser.callbacks_mut().0);
                    drop(display);
                    if !replies.is_empty() {
                        if let Err(problem) = input.lock().unwrap().write_all(&replies) {
                            eprintln!("Terminal protocol reply: {problem}");
                        }
                    }
                }
            })?;
        Ok(session)
    }

    pub fn attach(&self) -> Attachment {
        Attachment {
            shared: Arc::clone(&self.shared),
            last_revision: None,
        }
    }

    pub fn process_id(&self) -> Option<u32> {
        self.child.process_id()
    }

    pub fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            // ConPTY keeps its output pipe open until the host closes the PTY.
            drop(self.master.take());
        }
        Ok(status)
    }

    pub fn terminate(&mut self) -> std::io::Result<()> {
        if self.try_wait()?.is_none() {
            self.child.kill()?;
            self.child.wait()?;
        }
        drop(self.master.take());
        Ok(())
    }

    pub fn input_writer(&self) -> Arc<Mutex<Box<dyn Write + Send>>> {
        Arc::clone(&self.input)
    }

    pub fn write(&self, bytes: &[u8]) -> std::io::Result<()> {
        let mut input = self.input.lock().unwrap();
        input.write_all(bytes)?;
        input.flush()
    }

    pub fn resize(&self, size: Size) -> Result<()> {
        self.master
            .as_ref()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "PTY closed"))?
            .resize(size.pty_size())?;
        let mut display = self.shared.display.lock().unwrap();
        display.parser.set_size(size.rows, size.cols);
        display.revision += 1;
        self.shared.updated.notify_all();
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) && self.child.kill().is_ok() {
            let _ = self.child.wait();
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod system;

mod panel;

pub mod agent;
pub mod peer_control;
pub mod storage;
pub mod node;
pub mod peer_directory;
pub mod capabilities;

pub mod terminal_client;
pub mod terminal_shell;

pub mod terminal_agent;

#[doc(hidden)]
pub mod codex_provider;
