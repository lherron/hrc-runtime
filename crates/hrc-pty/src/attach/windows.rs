use std::sync::OnceLock;
use windows_sys::Win32::{
    Foundation::{GENERIC_READ, GENERIC_WRITE, HANDLE},
    Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
    System::Console::*,
};

#[derive(Default, PartialEq, Eq)]
pub(crate) struct Size {
    pub ws_col: u16,
    pub ws_row: u16,
    pub ws_xpixel: u16,
    pub ws_ypixel: u16,
}
pub(crate) fn winsize() -> Size {
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: a failed query leaves `info` unread. Stdout may be a pipe: a
    // host that needs APC sequences intact hands attach raw pipes and keeps
    // its pseudo-console attached only for size, so read that console's
    // screen buffer. With no console either, omit the dimensions and keep the
    // supervisor's current size.
    if unsafe {
        GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &mut info) == 0
            && GetConsoleScreenBufferInfo(conout(), &mut info) == 0
    } {
        return Size::default();
    }
    let w = info.srWindow;
    Size {
        ws_col: (w.Right - w.Left + 1) as u16,
        ws_row: (w.Bottom - w.Top + 1) as u16,
        ..Size::default()
    }
}

/// The attached console's active screen buffer, opened once; invalid when the
/// process has no console.
fn conout() -> HANDLE {
    static CONOUT: OnceLock<usize> = OnceLock::new();
    *CONOUT.get_or_init(|| {
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        // SAFETY: NUL-terminated name; the handle lives for the process.
        unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            ) as usize
        }
    }) as HANDLE
}

pub(crate) fn watch(mut previous: Size, mut resize: impl FnMut(&Size) + Send + 'static) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(100));
            let current = winsize();
            if current != previous && current.ws_col > 0 {
                resize(&current);
                previous = current;
            }
        }
    });
}

pub(crate) struct RawMode(Vec<(u32, u32)>);
impl RawMode {
    pub(crate) fn enter() -> Self {
        let mut modes = Vec::new();
        for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE] {
            let mut original = 0;
            // SAFETY: only console handles have modes. Leave pipes untouched.
            unsafe {
                let handle = GetStdHandle(id);
                if GetConsoleMode(handle, &mut original) == 0 {
                    continue;
                }
                let mode = if id == STD_INPUT_HANDLE {
                    ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_EXTENDED_FLAGS
                } else {
                    // A seat's stream moves down with a bare LF and keeps its
                    // column; without the last flag the console adds a CR.
                    original
                        | ENABLE_PROCESSED_OUTPUT
                        | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                        | DISABLE_NEWLINE_AUTO_RETURN
                };
                if SetConsoleMode(handle, mode) != 0 {
                    modes.push((id, original));
                }
            }
        }
        Self(modes)
    }
    pub(crate) fn restore(&self) {
        for &(id, mode) in &self.0 {
            // SAFETY: restore only handles changed by enter.
            unsafe {
                SetConsoleMode(GetStdHandle(id), mode);
            }
        }
    }
}
impl Drop for RawMode {
    fn drop(&mut self) {
        self.restore();
    }
}
