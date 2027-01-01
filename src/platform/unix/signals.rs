//! Requests to stop: signals sent to lagtree and Ctrl+C typed into the PTY.
//!
//! lagtree outlives all of them, because the command may want to clean up and the report
//! about what happened until then is still useful.

use std::ffi::{c_int, c_void};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Instant;

use crate::platform::interrupts::Insistence;

/// Signals that ask for termination.
const WATCHED: [c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// How often the user asked to stop.
static INTERRUPTS: AtomicU32 = AtomicU32::new(0);

/// Signals received since the last call of [`take_received`], by index in `WATCHED`.
struct Received {
    /// Sent by the kernel, which means by the terminal.
    terminal: [AtomicU32; 3],
    /// Sent by another process, or unknown.
    process: [AtomicU32; 3],
}

static RECEIVED: Received = Received {
    terminal: [const { AtomicU32::new(0) }; 3],
    process: [const { AtomicU32::new(0) }; 3],
};

/// A signal that arrived at lagtree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Arrival {
    pub signal: c_int,
    /// The terminal sent it to the whole foreground job, including a command that shares
    /// lagtree's process group.
    pub from_terminal: bool,
}

pub(super) fn count_interrupt() {
    INTERRUPTS.fetch_add(1, Ordering::SeqCst);
}

pub(super) fn interrupts() -> u32 {
    INTERRUPTS.load(Ordering::SeqCst)
}

/// Counts the interrupts since a certain moment.
#[derive(Default)]
pub(super) struct Interrupts {
    before: u32,
    insistence: Insistence,
}

impl Interrupts {
    pub fn from_now_on() -> Self {
        Self { before: interrupts(), insistence: Insistence::default() }
    }

    /// The user wants an end, no matter what is lost.
    pub fn insisting(&mut self) -> bool {
        self.insistence.update(interrupts() - self.before, Instant::now())
    }
}

extern "C" fn on_signal(signal: c_int, info: *mut libc::siginfo_t, _context: *mut c_void) {
    // Only atomics are touched in here, which is safe at any point of the program.
    let Some(index) = WATCHED.iter().position(|&s| s == signal) else { return };
    // SAFETY: with SA_SIGINFO the kernel passes a valid pointer.
    let code = unsafe { (*info).si_code };
    // On Linux, positive codes are reserved for the kernel. macOS does not tell.
    let by_kernel = cfg!(target_os = "linux") && code > 0;
    let counters = if by_kernel { &RECEIVED.terminal } else { &RECEIVED.process };
    counters[index].fetch_add(1, Ordering::SeqCst);
    count_interrupt();
}

/// Signals that arrived since the last call. Several of the same kind count once.
pub(super) fn take_received() -> Vec<Arrival> {
    let mut arrivals = Vec::new();
    for (index, signal) in WATCHED.into_iter().enumerate() {
        let take = |counters: &[AtomicU32; 3]| counters[index].swap(0, Ordering::SeqCst) > 0;
        if take(&RECEIVED.terminal) {
            arrivals.push(Arrival { signal, from_terminal: true });
        }
        if take(&RECEIVED.process) {
            arrivals.push(Arrival { signal, from_terminal: probably_typed(signal) });
        }
    }
    arrivals
}

/// On macOS, a SIGINT that reaches a foreground job is taken for a Ctrl+C.
fn probably_typed(signal: c_int) -> bool {
    #[cfg(target_os = "macos")]
    return signal == libc::SIGINT && super::pty::is_foreground_job();
    #[cfg(not(target_os = "macos"))]
    {
        let _ = signal;
        false
    }
}

/// Keeps lagtree itself alive while the command runs. Restores the previous handling of
/// all signals on drop.
pub(super) struct SignalGuard {
    previous: Vec<(c_int, libc::sigaction)>,
}

impl SignalGuard {
    pub fn install() -> Self {
        INTERRUPTS.store(0, Ordering::SeqCst);
        for counter in RECEIVED.terminal.iter().chain(&RECEIVED.process) {
            counter.store(0, Ordering::SeqCst);
        }
        let mut guard = Self { previous: Vec::new() };
        for signal in WATCHED {
            // Ignored signals stay ignored for the command as well. That is how `nohup`
            // and background jobs of scripts work.
            let ignored = current(signal).is_some_and(|a| a.sa_sigaction == libc::SIG_IGN);
            if !ignored {
                let handler = on_signal as extern "C" fn(_, _, _);
                let flags = libc::SA_SIGINFO | libc::SA_RESTART;
                guard.set(signal, handler as *const () as libc::sighandler_t, flags);
            }
        }
        // If whoever started lagtree ignores SIGCHLD, so does lagtree, and the kernel
        // would throw the exit code of the command away.
        guard.set(libc::SIGCHLD, libc::SIG_DFL, 0);
        guard
    }

    fn set(&mut self, signal: c_int, handler: libc::sighandler_t, flags: c_int) {
        let mut previous = MaybeUninit::<libc::sigaction>::zeroed();
        // SAFETY: an all-zero action is valid and has an empty mask. The handler matches
        // the signature that SA_SIGINFO asks for.
        unsafe {
            let mut action = MaybeUninit::<libc::sigaction>::zeroed().assume_init();
            action.sa_sigaction = handler;
            action.sa_flags = flags;
            libc::sigemptyset(&mut action.sa_mask);
            if libc::sigaction(signal, &action, previous.as_mut_ptr()) == 0 {
                self.previous.push((signal, previous.assume_init()));
            }
        }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (signal, action) in &self.previous {
            // SAFETY: puts back what `sigaction` returned.
            unsafe { libc::sigaction(*signal, action, std::ptr::null_mut()) };
        }
    }
}

/// How a signal is handled at the moment.
fn current(signal: c_int) -> Option<libc::sigaction> {
    let mut action = MaybeUninit::<libc::sigaction>::zeroed();
    // SAFETY: only queries, and the result is used only on success.
    unsafe {
        (libc::sigaction(signal, std::ptr::null(), action.as_mut_ptr()) == 0)
            .then(|| action.assume_init())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_are_counted_and_handlers_restored() {
        let _serial = super::super::tests::no_other_run();
        let before = WATCHED.map(|s| current(s).unwrap().sa_sigaction);
        let guard = SignalGuard::install();
        // SAFETY: the signal is handled by the guard above.
        unsafe { libc::raise(libc::SIGTERM) };
        assert_eq!(interrupts(), 1);
        let arrival = Arrival { signal: libc::SIGTERM, from_terminal: false };
        assert_eq!(take_received(), [arrival]);
        assert_eq!(take_received(), []);
        drop(guard);
        assert_eq!(WATCHED.map(|s| current(s).unwrap().sa_sigaction), before);
    }
}
