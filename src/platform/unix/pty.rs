//! The pseudo terminal the command runs in, and the user's own terminal.

use std::fs::File;
use std::io::{self, IsTerminal};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use super::poll::{self, StopSignal, Stopper};
use super::signals;
use crate::model::RunOptions;

/// How long an answer to a terminal query may wait for the command to read its input.
const REPLY_PATIENCE: Duration = Duration::from_millis(100);

/// Turn a C return value into an `io::Result`.
fn check(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn window(cols: u16, rows: u16) -> libc::winsize {
    libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
}

/// Size of the user's terminal as `(cols, rows)`.
pub(super) fn terminal_size() -> Option<(u16, u16)> {
    [libc::STDOUT_FILENO, libc::STDERR_FILENO, libc::STDIN_FILENO].into_iter().find_map(|fd| {
        let mut size = window(0, 0);
        // SAFETY: fills in the struct, or fails if `fd` is not a terminal.
        let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut size) } == 0;
        (ok && size.ws_col > 0 && size.ws_row > 0).then_some((size.ws_col, size.ws_row))
    })
}

fn settings(terminal: BorrowedFd<'_>) -> io::Result<libc::termios> {
    let mut settings = MaybeUninit::<libc::termios>::zeroed();
    // SAFETY: the struct is only used if the call filled it in.
    unsafe {
        check(libc::tcgetattr(terminal.as_raw_fd(), settings.as_mut_ptr()))?;
        Ok(settings.assume_init())
    }
}

fn apply(terminal: BorrowedFd<'_>, settings: &libc::termios) -> io::Result<()> {
    // SAFETY: the struct came from `tcgetattr`.
    check(unsafe { libc::tcsetattr(terminal.as_raw_fd(), libc::TCSANOW, settings) })
}

/// Both ends of a pseudo terminal. lagtree keeps the master, the command gets the slave.
///
/// The command leads the session of this terminal, as a shell does in a terminal window.
/// When it exits, the kernel therefore sends SIGHUP to whatever it left running in its
/// process group. Daemons that detach properly are not affected, and neither is anything
/// in pipe mode.
pub(super) struct Pty {
    master: Master,
    slave: Option<OwnedFd>,
    takes_keys: bool,
    /// The size it was opened with.
    size: (u16, u16),
}

impl Pty {
    pub fn open(cols: u16, rows: u16) -> io::Result<Self> {
        let (mut master, mut slave) = (-1, -1);
        let mut size = window(cols, rows);
        // SAFETY: all pointers are valid or null, and both descriptors are new and ours.
        let (master, slave) = unsafe {
            check(libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &raw mut size,
            ))?;
            (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave))
        };
        // If the command inherited the master, its terminal would never be closed.
        set_close_on_exec(master.as_fd())?;
        set_close_on_exec(slave.as_fd())?;
        set_nonblocking(master.as_fd())?;

        let stdin = io::stdin();
        let takes_keys = stdin.is_terminal();
        // The command finds the terminal set up like the one the user types into.
        let mut modes = match settings(stdin.as_fd()) {
            Ok(modes) if takes_keys => modes,
            _ => settings(slave.as_fd())?,
        };
        // Ctrl+Z would stop the command, and there is no shell in here to resume it.
        modes.c_cc[libc::VSUSP] = libc::_POSIX_VDISABLE;
        #[cfg(target_os = "macos")]
        {
            modes.c_cc[libc::VDSUSP] = libc::_POSIX_VDISABLE;
        }
        apply(slave.as_fd(), &modes)?;
        let master = Master(Arc::new(Mutex::new(Some(Arc::new(master.into())))));
        Ok(Self { master, slave: Some(slave), takes_keys, size: (cols, rows) })
    }

    /// Replace a terminal that a command failed to start in. That command already led its
    /// session, and macOS revokes a terminal as soon as the leader of its session exits.
    pub fn renew(&mut self) -> io::Result<()> {
        *self = Self::open(self.size.0, self.size.1)?;
        Ok(())
    }

    /// The command reads its input from the PTY because lagtree's own stdin is a terminal.
    /// Otherwise it gets lagtree's stdin directly, so that pipes work as usual.
    pub fn takes_keys(&self) -> bool {
        self.takes_keys
    }

    pub fn child_stdio(&self) -> io::Result<Stdio> {
        let slave = self.slave.as_ref().ok_or(io::ErrorKind::NotConnected)?;
        Ok(slave.try_clone()?.into())
    }

    /// A descriptor of its own for the thread that reads the output.
    pub fn reader(&self) -> io::Result<File> {
        self.master.file().ok_or(io::ErrorKind::NotConnected)?.try_clone()
    }

    /// What the command reads from the terminal, and the size it has.
    pub fn master(&self) -> Master {
        self.master.clone()
    }

    /// Let go of the terminal. Its output ends once nothing the command started holds it
    /// anymore. Without a reader, the command loses it now, as if its window was closed.
    ///
    /// Otherwise not before the command has exited: it may close all its descriptors and
    /// come back through `/dev/tty` later. Not before the output is being read either,
    /// because the last close on macOS throws away what nobody reads within a moment.
    pub fn close(&mut self) {
        *self.master.lock() = None;
        if let Some(slave) = self.slave.take() {
            // macOS waits for the reader in here, which may be waiting for the user.
            std::thread::spawn(move || drop(slave));
        }
    }
}

/// The side of the terminal that lagtree keeps, for use by several threads. There is
/// nothing behind it anymore once the terminal was closed.
#[derive(Clone)]
pub(super) struct Master(Arc<Mutex<Option<Arc<File>>>>);

impl Master {
    fn lock(&self) -> MutexGuard<'_, Option<Arc<File>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn file(&self) -> Option<Arc<File>> {
        self.lock().clone()
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let Some(master) = self.file() else { return };
        let size = window(cols, rows);
        // SAFETY: reads the struct. The kernel notifies the command with SIGWINCH.
        unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &raw const size) };
    }

    /// Deliver answers to terminal queries. A command that does not read its input must
    /// not keep its own output from being shown, so they are dropped after a moment.
    pub fn reply(&self, bytes: &[u8], stop: &StopSignal) {
        if let Some(master) = self.file() {
            let _ = poll::write_all(&master, bytes, stop, Some(REPLY_PATIENCE));
        }
    }
}

fn set_close_on_exec(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: FD_CLOEXEC is the only descriptor flag there is.
    check(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: plain calls on a valid descriptor.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        check(flags)?;
        check(libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK))
    }
}

/// Whether live output goes to a terminal.
fn shows_on_terminal(opts: &RunOptions) -> bool {
    !opts.summary_only
        && if opts.output_to_stderr {
            io::stderr().is_terminal()
        } else {
            io::stdout().is_terminal()
        }
}

/// Whether the system would stop lagtree for reading from this terminal or changing it.
/// That only happens to background jobs of the controlling terminal. For any other
/// terminal `tcgetpgrp` fails.
fn in_background(terminal: BorrowedFd<'_>) -> bool {
    // SAFETY: plain calls without side effects.
    let (foreground, own) = unsafe { (libc::tcgetpgrp(terminal.as_raw_fd()), libc::getpgrp()) };
    foreground != -1 && foreground != own
}

/// Whether lagtree belongs to the foreground job of its controlling terminal.
#[cfg(target_os = "macos")]
pub(super) fn is_foreground_job() -> bool {
    File::open("/dev/tty").is_ok_and(|tty| !in_background(tty.as_fd()))
}

/// The user's terminal without line editing, echo and signal keys: all of that happens in
/// the PTY instead. Restored on drop.
struct RawMode {
    terminal: File,
    previous: libc::termios,
}

impl RawMode {
    /// Returns `None` if stdin is not a terminal that lagtree may use.
    fn enable(opts: &RunOptions) -> Option<Self> {
        let terminal = File::from(io::stdin().as_fd().try_clone_to_owned().ok()?);
        if !terminal.is_terminal() || in_background(terminal.as_fd()) {
            return None;
        }
        let previous = settings(terminal.as_fd()).ok()?;
        let mut raw = previous;
        // SAFETY: modifies the struct only.
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_cc[libc::VMIN] = 1;
        raw.c_cc[libc::VTIME] = 0;
        if !shows_on_terminal(opts) {
            // In `lagtree ... | tee log` somebody else writes to this terminal and still
            // relies on its newline translation.
            raw.c_oflag = previous.c_oflag;
        }
        apply(terminal.as_fd(), &raw).ok()?;
        Some(Self { terminal, previous })
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // If lagtree was moved to the background meanwhile, SIGTTOU would stop it here.
        // SAFETY: the signal sets are initialised by the calls before they are used.
        unsafe {
            let mut blocked = MaybeUninit::<libc::sigset_t>::zeroed();
            let mut before = MaybeUninit::<libc::sigset_t>::zeroed();
            libc::sigemptyset(blocked.as_mut_ptr());
            libc::sigaddset(blocked.as_mut_ptr(), libc::SIGTTOU);
            let changed =
                libc::pthread_sigmask(libc::SIG_BLOCK, blocked.as_ptr(), before.as_mut_ptr()) == 0;
            let _ = apply(self.terminal.as_fd(), &self.previous);
            if changed {
                libc::pthread_sigmask(libc::SIG_SETMASK, before.as_ptr(), std::ptr::null_mut());
            }
        }
    }
}

/// Passes what the user types on to the command until it is dropped.
pub(super) struct InputForwarder {
    stopper: Option<Stopper>,
    thread: Option<JoinHandle<()>>,
    _raw_mode: RawMode,
}

impl InputForwarder {
    /// Returns `None` if there is no terminal to read from.
    pub fn start(pty: &Pty, opts: &RunOptions) -> Option<Self> {
        if !pty.takes_keys() {
            return None;
        }
        let (stopper, stop) = poll::stop_pair().ok()?;
        let raw_mode = RawMode::enable(opts)?;
        let keys = raw_mode.terminal.try_clone().ok()?;
        let usual = interrupt_key(&raw_mode.previous);
        let master = pty.master();
        let thread = std::thread::spawn(move || forward_keys(&keys, &master, usual, &stop));
        Some(Self { stopper: Some(stopper), thread: Some(thread), _raw_mode: raw_mode })
    }
}

impl Drop for InputForwarder {
    fn drop(&mut self) {
        self.stopper = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `usual` is the key that interrupts when there is no command to decide about that.
fn forward_keys(keys: &File, master: &Master, usual: Option<u8>, stop: &StopSignal) {
    let mut buf = [0u8; 4096];
    while let Some(len) = poll::read_some(keys, &mut buf, stop) {
        let typed = &buf[..len];
        let master = master.file();
        let key = match &master {
            Some(master) => settings(master.as_fd()).ok().as_ref().and_then(interrupt_key),
            None => usual,
        };
        for _ in typed.iter().filter(|&&b| Some(b) == key) {
            signals::count_interrupt();
        }
        if let Some(master) = master {
            // Keys still have to be counted if the command does not take them anymore.
            let _ = poll::write_all(&master, typed, stop, None);
        }
    }
}

/// The key that currently interrupts the command, normally Ctrl+C. Editors and the like
/// turn this off and treat it as any other key.
fn interrupt_key(modes: &libc::termios) -> Option<u8> {
    let key = modes.c_cc[libc::VINTR];
    (modes.c_lflag & libc::ISIG != 0 && key != libc::_POSIX_VDISABLE).then_some(key)
}

#[cfg(test)]
mod tests {
    use super::super::tests::no_other_run;
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    #[test]
    fn size_and_modes() {
        let _quiet = no_other_run();
        let pty = Pty::open(91, 17).unwrap();
        let slave = pty.slave.as_ref().unwrap();
        let size_of = |fd: BorrowedFd<'_>| {
            let mut size = window(0, 0);
            // SAFETY: fills in the struct.
            check(unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ, &raw mut size) }).unwrap();
            (size.ws_col, size.ws_row)
        };
        assert_eq!(size_of(slave.as_fd()), (91, 17));
        pty.master.resize(120, 40);
        assert_eq!(size_of(slave.as_fd()), (120, 40));
        assert_eq!(settings(slave.as_fd()).unwrap().c_cc[libc::VSUSP], libc::_POSIX_VDISABLE);
    }

    #[test]
    fn descriptors_are_not_inherited() {
        let _quiet = no_other_run();
        let pty = Pty::open(80, 24).unwrap();
        for fd in [pty.master.file().unwrap().as_raw_fd(), pty.slave.as_ref().unwrap().as_raw_fd()]
        {
            // SAFETY: plain query.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        }
    }

    #[test]
    fn output_ends_when_the_slave_is_closed() {
        let _quiet = no_other_run();
        let mut pty = Pty::open(80, 24).unwrap();
        let (_stopper, stop) = poll::stop_pair().unwrap();
        let reader = pty.reader().unwrap();
        let output = std::thread::spawn(move || {
            let (mut all, mut buf) = (Vec::new(), [0u8; 64]);
            while let Some(n) = poll::read_some(&reader, &mut buf, &stop) {
                all.extend_from_slice(&buf[..n]);
            }
            all
        });
        let mut slave = File::from(pty.slave.as_ref().unwrap().try_clone().unwrap());
        slave.write_all(b"one\ntwo\n").unwrap();
        drop(slave);
        pty.close();
        assert_eq!(output.join().unwrap(), b"one\r\ntwo\r\n");
    }

    /// Returns how often Ctrl+C was counted after it was typed `times` times.
    fn count_typed(master: &Master, usual: Option<u8>, times: usize) -> u32 {
        let before = signals::interrupts();
        let (_stopper, stop) = poll::stop_pair().unwrap();
        let (mut user, keys) = UnixStream::pair().unwrap();
        user.write_all(&vec![3; times]).unwrap();
        drop(user);
        forward_keys(&File::from(OwnedFd::from(keys)), master, usual, &stop);
        signals::interrupts() - before
    }

    #[test]
    fn interrupt_key_follows_the_modes() {
        let _quiet = no_other_run();
        let mut pty = Pty::open(80, 24).unwrap();
        let slave = pty.slave.as_ref().unwrap();
        let mut modes = settings(slave.as_fd()).unwrap();
        modes.c_lflag |= libc::ISIG;
        modes.c_cc[libc::VINTR] = 3;
        apply(slave.as_fd(), &modes).unwrap();
        assert_eq!(count_typed(&pty.master, Some(3), 2), 2);
        modes.c_lflag &= !libc::ISIG;
        apply(slave.as_fd(), &modes).unwrap();
        assert_eq!(count_typed(&pty.master, Some(3), 2), 0);
        // The command is gone, so its modes do not matter anymore.
        pty.close();
        assert_eq!(count_typed(&pty.master, Some(3), 2), 2);
    }
}
