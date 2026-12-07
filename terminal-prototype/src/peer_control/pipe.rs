//! Cancel blocked pipe I/O even when a child process inherited an SSH pipe.
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;

struct Signal {
    closed: AtomicBool,
    #[cfg(unix)]
    wake: UnixStream,
}

pub(super) struct Cancellation {
    shared: Arc<Signal>,
    #[cfg(unix)]
    notify: Option<UnixStream>,
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "control connection closed")
}

impl Cancellation {
    pub(super) fn new() -> io::Result<Self> {
        #[cfg(unix)]
        let (wake, notify) = UnixStream::pair()?;
        Ok(Self {
            shared: Arc::new(Signal {
                closed: AtomicBool::new(false),
                #[cfg(unix)]
                wake,
            }),
            #[cfg(unix)]
            notify: Some(notify),
        })
    }

    pub(super) fn stop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        #[cfg(unix)]
        drop(self.notify.take());
    }

    #[cfg(unix)]
    pub(super) fn pipe<T: AsRawFd>(&self, pipe: T) -> io::Result<Pipe<T>> {
        let flags = unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_GETFL) };
        if flags == -1
            || unsafe { libc::fcntl(pipe.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) }
                == -1
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Pipe {
            fd: pipe.as_raw_fd(),
            inner: pipe,
            signal: self.shared.clone(),
        })
    }

    #[cfg(windows)]
    pub(super) fn pipe<T>(&self, pipe: T) -> io::Result<Pipe<T>> {
        Ok(Pipe {
            inner: pipe,
            signal: self.shared.clone(),
        })
    }
}

pub(super) fn join(worker: JoinHandle<()>) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        // A worker may be entering a synchronous read while stop is set.
        // Its next operation checks the flag, and cancellation interrupts one
        // already in the kernel. The thread handle stays owned until join.
        while !worker.is_finished() {
            unsafe { windows_sys::Win32::System::IO::CancelSynchronousIo(worker.as_raw_handle()) };
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    let _ = worker.join();
}

pub(super) struct Pipe<T> {
    inner: T,
    signal: Arc<Signal>,
    #[cfg(unix)]
    fd: libc::c_int,
}

impl<T> Pipe<T> {
    fn perform(
        &mut self,
        write: bool,
        mut op: impl FnMut(&mut T) -> io::Result<usize>,
    ) -> io::Result<usize> {
        loop {
            if self.signal.closed.load(Ordering::Acquire) {
                return Err(stopped());
            }
            let result = op(&mut self.inner);
            #[cfg(unix)]
            if result
                .as_ref()
                .is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock)
            {
                let mut fds = [
                    libc::pollfd {
                        fd: self.fd,
                        events: if write { libc::POLLOUT } else { libc::POLLIN },
                        revents: 0,
                    },
                    libc::pollfd {
                        fd: self.signal.wake.as_raw_fd(),
                        events: libc::POLLIN,
                        revents: 0,
                    },
                ];
                let count = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
                if count == -1 {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                continue;
            }
            #[cfg(windows)]
            let _ = write;
            return result;
        }
    }
}

impl<T: Read> Read for Pipe<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.perform(false, |r| r.read(buf))
    }
}

impl<T: Write> Write for Pipe<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.perform(true, |w| w.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
