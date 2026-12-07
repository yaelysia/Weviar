use std::io;

pub fn random(bytes: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")?.read_exact(bytes)
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Security::Cryptography::{
            BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        };
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return Err(io::Error::other(format!("BCryptGenRandom: {status:#x}")));
        }
        Ok(())
    }
}

#[cfg(unix)]
mod native {
    use std::io;

    pub struct Mode(libc::termios);

    impl Mode {
        pub fn enter() -> io::Result<Self> {
            let mut original = unsafe { std::mem::zeroed() };
            if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut original) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut raw = original;
            unsafe { libc::cfmakeraw(&mut raw) };
            if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(original))
        }
    }

    impl Drop for Mode {
        fn drop(&mut self) {
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &self.0) };
        }
    }

    pub fn size() -> Option<(u16, u16)> {
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) };
        (rc == 0 && size.ws_row != 0 && size.ws_col != 0).then_some((size.ws_row, size.ws_col))
    }
}

#[cfg(windows)]
mod native {
    use std::io;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Console::*;

    pub struct Mode {
        input: HANDLE,
        input_mode: u32,
        output: HANDLE,
        output_mode: u32,
        input_cp: u32,
        output_cp: u32,
    }

    impl Mode {
        pub fn enter() -> io::Result<Self> {
            unsafe {
                let input = GetStdHandle(STD_INPUT_HANDLE);
                let output = GetStdHandle(STD_OUTPUT_HANDLE);
                let (mut input_mode, mut output_mode) = (0, 0);
                if GetConsoleMode(input, &mut input_mode) == 0
                    || GetConsoleMode(output, &mut output_mode) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                let guard = Self {
                    input,
                    input_mode,
                    output,
                    output_mode,
                    input_cp: GetConsoleCP(),
                    output_cp: GetConsoleOutputCP(),
                };
                let raw = (input_mode
                    & !(ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT))
                    | ENABLE_VIRTUAL_TERMINAL_INPUT;
                if SetConsoleMode(input, raw) == 0
                    || SetConsoleMode(
                        output,
                        output_mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING | ENABLE_PROCESSED_OUTPUT,
                    ) == 0
                {
                    return Err(io::Error::last_os_error());
                }
                SetConsoleCP(65001);
                SetConsoleOutputCP(65001);
                Ok(guard)
            }
        }
    }

    impl Drop for Mode {
        fn drop(&mut self) {
            unsafe {
                SetConsoleMode(self.input, self.input_mode);
                SetConsoleMode(self.output, self.output_mode);
                SetConsoleCP(self.input_cp);
                SetConsoleOutputCP(self.output_cp);
            }
        }
    }

    pub fn size() -> Option<(u16, u16)> {
        let mut info: CONSOLE_SCREEN_BUFFER_INFO = unsafe { std::mem::zeroed() };
        if unsafe { GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) } == 0 {
            return None;
        }
        Some((
            (info.srWindow.Bottom - info.srWindow.Top + 1) as u16,
            (info.srWindow.Right - info.srWindow.Left + 1) as u16,
        ))
    }
}

pub use native::{size, Mode};
