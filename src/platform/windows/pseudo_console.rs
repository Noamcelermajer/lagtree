//! The pseudo console the command runs in.

use std::io;
use std::sync::{Mutex, MutexGuard};

use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::Globalization::GetOEMCP;
use windows_sys::Win32::System::Console::{
    ClosePseudoConsole, CreatePseudoConsole, GetConsoleOutputCP, ResizePseudoConsole, COORD, HPCON,
};
use windows_sys::Win32::System::Threading::{TerminateProcess, WaitForSingleObject};

use super::cmdline::system_directory;
use super::handle::{pipe, OwnedHandle};
use super::process::{exit_code, AttributeList, Suspended, Target};

/// Setting the code page takes about 50 ms. A virus scanner can make it much slower.
const CODE_PAGE_MAX_MS: u32 = 3_000;

/// Dropping it closes the console and everything attached to it.
pub(super) struct PseudoConsole {
    /// `None` once it is closed.
    hpc: Mutex<Option<HPCON>>,
}

impl PseudoConsole {
    /// Returns the console, the write end of its input and the read end of its output.
    pub fn open(cols: u16, rows: u16) -> io::Result<(Self, OwnedHandle, OwnedHandle)> {
        let (in_read, in_write) = pipe()?;
        let (out_read, out_write) = pipe()?;
        let mut hpc: HPCON = 0;
        // SAFETY: both handles are valid; the console duplicates them.
        let hr = unsafe {
            CreatePseudoConsole(coord(cols, rows), in_read.raw(), out_write.raw(), 0, &mut hpc)
        };
        if hr < 0 {
            return Err(io::Error::from_raw_os_error(hr));
        }
        Ok((Self { hpc: Mutex::new(Some(hpc)) }, in_write, out_read))
    }

    fn hpc(&self) -> MutexGuard<'_, Option<HPCON>> {
        self.hpc.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Makes a new process belong to this console.
    pub fn attributes(&self) -> io::Result<AttributeList<'static>> {
        let hpc = *self.hpc();
        AttributeList::with_console(hpc.ok_or_else(|| io::Error::other("the console is closed"))?)
    }

    /// Close without waiting. Depending on the Windows version closing blocks until
    /// everything that still runs in the console is gone.
    pub fn close_in_background(&self) {
        if let Some(hpc) = self.hpc().take() {
            // SAFETY: nobody else can use or close it after it was taken out.
            std::thread::spawn(move || unsafe { ClosePseudoConsole(hpc) });
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let hpc = self.hpc();
        if let Some(hpc) = *hpc {
            // SAFETY: the console is open, and the lock keeps it so.
            unsafe { ResizePseudoConsole(hpc, coord(cols, rows)) };
        }
    }

    /// Use the code page of the user's console, which may have been changed with
    /// `chcp 65001`. Programs that write bytes instead of characters depend on it.
    pub fn adopt_code_page(&self) -> io::Result<()> {
        // SAFETY: plain calls without arguments. The first one returns 0 without a console,
        // the second one is what new consoles start with.
        let (users, default) = unsafe { (GetConsoleOutputCP(), GetOEMCP()) };
        if users == 0 || users == default {
            return Ok(());
        }
        self.set_code_page(users, CODE_PAGE_MAX_MS)
    }

    /// Only a process inside of the console can do this, so it takes a short-lived one.
    pub fn set_code_page(&self, page: u32, max_ms: u32) -> io::Result<()> {
        let system = system_directory();
        let chcp = system.join("chcp.com");
        let target = Target {
            exe: system.join("cmd.exe"),
            command_line: format!("cmd.exe /d /c {} {page} >nul 2>&1", chcp.display()),
        };
        let process = Suspended::create(&target, self.attributes()?, None)?.launch(None)?;
        // SAFETY: the process handle is valid, and the process is ours to end.
        unsafe {
            if WaitForSingleObject(process.raw(), max_ms) != WAIT_OBJECT_0 {
                TerminateProcess(process.raw(), 1);
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        match exit_code(&process)? {
            0 => Ok(()),
            code => Err(io::Error::other(format!("chcp failed with exit code {code}"))),
        }
    }
}

impl Drop for PseudoConsole {
    fn drop(&mut self) {
        self.close_in_background();
    }
}

fn coord(cols: u16, rows: u16) -> COORD {
    let clamp = |v: u16| i16::try_from(v).unwrap_or(i16::MAX).max(1);
    COORD { X: clamp(cols), Y: clamp(rows) }
}
