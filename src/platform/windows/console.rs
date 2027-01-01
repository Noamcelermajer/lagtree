//! The user's own console: size, modes and keyboard input.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileType, ReadFile, WriteFile, FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE,
};
use windows_sys::Win32::System::Console::{
    GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, ReadConsoleInputW, SetConsoleMode,
    CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
    ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, INPUT_RECORD, KEY_EVENT,
    STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

use super::handle::OwnedHandle;

const VK_MENU: u16 = 0x12;
const CTRL_C: char = '\x03';

fn std_handle(id: u32) -> Option<HANDLE> {
    // SAFETY: no preconditions; the returned handle is borrowed, not owned.
    let h = unsafe { GetStdHandle(id) };
    (!h.is_null() && h != INVALID_HANDLE_VALUE).then_some(h)
}

fn console_mode(h: HANDLE) -> Option<u32> {
    let mut mode = 0;
    // SAFETY: fails cleanly if `h` is not a console.
    (unsafe { GetConsoleMode(h, &mut mode) } != 0).then_some(mode)
}

/// Let stdout and stderr understand escape sequences.
pub(crate) fn enable_vt_output() {
    for id in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        if let Some(h) = std_handle(id) {
            if let Some(mode) = console_mode(h) {
                // SAFETY: `h` is a console output handle.
                unsafe { SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) };
            }
        }
    }
}

/// Size of the visible console window as `(cols, rows)`.
pub(crate) fn terminal_size() -> Option<(u16, u16)> {
    [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].into_iter().filter_map(std_handle).find_map(|h| {
        // SAFETY: plain-old-data struct, only used if the call succeeds.
        unsafe {
            let mut info: CONSOLE_SCREEN_BUFFER_INFO = std::mem::zeroed();
            if GetConsoleScreenBufferInfo(h, &mut info) == 0 {
                return None;
            }
            let w = info.srWindow;
            let size = |a: i16, b: i16| u16::try_from(i32::from(b) - i32::from(a) + 1).ok();
            Some((size(w.Left, w.Right)?, size(w.Top, w.Bottom)?))
        }
    })
}

/// Write everything to a pipe. Fails if the other side is gone.
pub(super) fn write_all(pipe: &OwnedHandle, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let mut written = 0u32;
        // SAFETY: the buffer is valid for the given length.
        let ok = unsafe {
            WriteFile(
                pipe.raw(),
                bytes.as_ptr(),
                bytes.len().min(1 << 20) as u32,
                &mut written,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        bytes = &bytes[written as usize..];
    }
    Ok(())
}

/// Forwards the user's input to the child's pseudo console and restores the console
/// mode when dropped.
pub(super) struct InputForwarder {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    restore: Option<(usize, u32)>,
}

impl InputForwarder {
    /// `on_ctrl_c` runs for every Ctrl+C; the key itself is forwarded as well, so the
    /// child reacts to it like in any other terminal.
    pub fn start(pty: Arc<OwnedHandle>, on_ctrl_c: fn()) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut this = Self { stop: Arc::clone(&stop), thread: None, restore: None };
        let Some(stdin) = std_handle(STD_INPUT_HANDLE) else { return this };
        let raw = stdin as usize;

        if let Some(mode) = console_mode(stdin) {
            let wanted = (mode & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT))
                | ENABLE_VIRTUAL_TERMINAL_INPUT;
            // SAFETY: `stdin` is a console input handle.
            if unsafe { SetConsoleMode(stdin, wanted) } != 0 {
                this.restore = Some((raw, mode));
                this.thread = Some(std::thread::spawn(move || {
                    forward_keys(raw as HANDLE, &pty, &stop, on_ctrl_c)
                }));
            }
        } else {
            // SAFETY: plain query on a borrowed handle.
            let kind = unsafe { GetFileType(stdin) };
            if matches!(kind, FILE_TYPE_DISK | FILE_TYPE_PIPE | FILE_TYPE_CHAR) {
                // Blocks until the other side closes, so it is never joined.
                std::thread::spawn(move || forward_bytes(raw as HANDLE, &pty, &stop));
            }
        }
        this
    }
}

impl Drop for InputForwarder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some((h, mode)) = self.restore.take() {
            // SAFETY: same console handle the mode was read from.
            unsafe { SetConsoleMode(h as HANDLE, mode) };
        }
    }
}

fn forward_keys(stdin: HANDLE, pty: &OwnedHandle, stop: &AtomicBool, on_ctrl_c: fn()) {
    let mut high: Option<u16> = None;
    // SAFETY: INPUT_RECORD is plain old data.
    let mut records: [INPUT_RECORD; 128] = unsafe { std::mem::zeroed() };
    while !stop.load(Ordering::SeqCst) {
        // SAFETY: waiting on a console input handle is allowed.
        match unsafe { WaitForSingleObject(stdin, 50) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => continue,
            _ => return,
        }
        let mut count = 0u32;
        // SAFETY: the array holds `records.len()` entries.
        let ok = unsafe {
            ReadConsoleInputW(stdin, records.as_mut_ptr(), records.len() as u32, &mut count)
        };
        if ok == 0 {
            return;
        }
        let mut text = String::new();
        for record in &records[..count as usize] {
            if u32::from(record.EventType) != KEY_EVENT {
                continue;
            }
            // SAFETY: the event type says that the key variant is active; both union
            // members of `uChar` are valid for any bit pattern.
            let (key, unit) = unsafe {
                let key = record.Event.KeyEvent;
                (key, key.uChar.UnicodeChar)
            };
            // Alt+numpad delivers its character when Alt is released.
            let alt_code = key.bKeyDown == 0 && key.wVirtualKeyCode == VK_MENU;
            if unit == 0 || (key.bKeyDown == 0 && !alt_code) {
                continue;
            }
            let ch = match (high.take(), unit) {
                (_, 0xD800..=0xDBFF) => {
                    high = Some(unit);
                    continue;
                }
                (Some(h), 0xDC00..=0xDFFF) => char::decode_utf16([h, unit]).next(),
                _ => char::decode_utf16([unit]).next(),
            };
            let Some(Ok(ch)) = ch else { continue };
            for _ in 0..key.wRepeatCount.max(1) {
                text.push(ch);
            }
            if ch == CTRL_C {
                on_ctrl_c();
            }
        }
        if write_all(pty, text.as_bytes()).is_err() {
            return;
        }
    }
}

/// Redirected input: a console program sees it as if it had been typed.
fn forward_bytes(stdin: HANDLE, pty: &OwnedHandle, stop: &AtomicBool) {
    let mut buf = [0u8; 4096];
    let mut any = false;
    loop {
        let mut read = 0u32;
        // SAFETY: the buffer is valid for the given length.
        let ok = unsafe {
            ReadFile(stdin, buf.as_mut_ptr(), buf.len() as u32, &mut read, std::ptr::null_mut())
        };
        if ok == 0 || read == 0 || stop.load(Ordering::SeqCst) {
            break;
        }
        any = true;
        let typed: Vec<u8> = buf[..read as usize]
            .iter()
            .filter(|b| **b != b'\r')
            .map(|b| if *b == b'\n' { b'\r' } else { *b })
            .collect();
        if write_all(pty, &typed).is_err() {
            return;
        }
    }
    if any && !stop.load(Ordering::SeqCst) {
        // Ctrl+Z on its own line is how consoles signal end of input.
        let _ = write_all(pty, b"\x1a\r");
    }
}
