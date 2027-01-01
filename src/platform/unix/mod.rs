//! Unix backend: PTY or pipes for I/O, a 5 ms poll for the process tree.

mod command;
mod parse;
mod poll;
mod poller;
mod pty;
mod signals;
#[cfg(test)]
mod tests;
mod tree;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as system;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos as system;

use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use self::command::Target;
use self::poll::{StopSignal, Stopper};
use self::poller::Poller;
use self::pty::{InputForwarder, Pty};
use self::signals::SignalGuard;
use self::system::System;
use self::tree::{RootExit, Tree};
use super::interrupts::Insistence;
use crate::label;
use crate::model::{IoMode, ProcessSpan, RawRunOutcome, RunOptions, StreamKind};
use crate::stream::{inner_cols, make_handler, OutputHandler};

/// How often the live status, the terminal size and signals are looked after.
const TICK: Duration = Duration::from_millis(50);
/// After the command exited, wait this long for more output from what it left behind.
const DRAIN_QUIET: Duration = Duration::from_millis(250);
const DRAIN_MAX: Duration = Duration::from_secs(3);
/// Pipes and terminals hold less than this, unless an administrator allows more.
const MAX_IN_FLIGHT: usize = 1024 * 1024;
/// A command that ran this long was sampled, unless the system forbids it.
const SURELY_SAMPLED_MS: f64 = 500.0;

/// Signal handlers, the subreaper flag and the search for orphans concern the whole
/// process, so there can only be one run at a time.
static ONE_RUN: Mutex<()> = Mutex::new(());

/// Size of the user's terminal as `(cols, rows)`.
pub(crate) fn terminal_size() -> Option<(u16, u16)> {
    pty::terminal_size()
}

pub(crate) fn run(opts: &RunOptions) -> io::Result<RawRunOutcome> {
    let _one_run = ONE_RUN.lock().unwrap_or_else(|e| e.into_inner());
    let mut target = Target::resolve(&opts.command)?;
    let mut warnings = Vec::new();
    let mut pty = open_pty(opts, &mut warnings);
    let io_mode = if pty.is_some() { IoMode::Pty } else { IoMode::Pipe };
    let handler = Mutex::new(make_handler(opts, io_mode));
    let mut readers = Readers::prepare()?;
    let mut system = System::prepare();
    let _signals = SignalGuard::install();

    let start = Instant::now();
    let started = target.start(pty.as_mut(), opts.null_stdin)?;
    system.set_root(started.pid, start, pty.is_some());
    let program = target.program.to_string_lossy();
    let tree = Tree::new(system, started.pid, std::process::id(), &program, &target.args);
    let shared = Arc::new(Shared {
        handler,
        start,
        open_readers: AtomicUsize::new(started.outputs.len()),
        last_output: AtomicU64::new(0),
    });
    let mut run = Running {
        opts,
        pid: started.pid as libc::pid_t,
        pty,
        shared: Arc::clone(&shared),
        poller: Poller::start(tree, start),
    };
    let exit = watch_exit(run.pid);
    for (stream, from) in started.outputs {
        readers.start(&shared, from, stream, run.pty.as_ref().map(Pty::input));
    }
    let input = match &run.pty {
        Some(pty) if !opts.null_stdin => InputForwarder::start(pty, opts),
        _ => None,
    };

    let (exited_at, killed) = run.wait_for_exit(&exit);
    let wall_ms = exited_at.duration_since(start).as_secs_f64() * 1000.0;
    let interrupts = signals::interrupts();
    if let Some(pty) = &mut run.pty {
        pty.close_slave();
    }
    run.drain(killed);

    drop(input);
    readers.stop();
    let output = {
        let mut handler = shared.handler();
        handler.finish(shared.now_ms());
        handler.take_output()
    };

    if let Some(interval) = run.poller.stop() {
        warnings.push(format!(
            "the process tree was sampled every {} ms on average, short processes may be missing",
            interval.as_millis()
        ));
    }
    run.poller.scan();
    if wall_ms > SURELY_SAMPLED_MS && !run.poller.root_sampled() {
        warnings.push(
            "the system does not show its processes to lagtree, the process tree is incomplete"
                .to_string(),
        );
    }
    let left_running = run.poller.left_running();
    if left_running > 0 {
        // Behave as if lagtree was not there: daemons survive the command.
        warnings.push(format!(
            "{left_running} background {} still running when the command finished",
            if left_running == 1 { "process was" } else { "processes were" }
        ));
    }
    // Only now, because until it is collected nobody else can get its PID.
    let exit = collect_exit(run.pid)?;
    let processes = run.poller.finish(wall_ms, &exit);

    Ok(RawRunOutcome {
        capture_method: system::CAPTURE_METHOD,
        io_mode,
        wall_ms,
        exit_code: exit.code,
        interrupted: interrupts > 0,
        total_cpu_ms: total_cpu_ms(&exit, &processes),
        processes,
        lines: output.lines,
        dropped_lines: output.dropped_lines,
        warnings,
    })
}

fn open_pty(opts: &RunOptions, warnings: &mut Vec<String>) -> Option<Pty> {
    if opts.mode == IoMode::Pipe {
        return None;
    }
    Pty::open(inner_cols(opts, opts.term_cols), opts.term_rows.max(5))
        .map_err(|e| {
            warnings.push(format!("no pseudo terminal available ({e}), used pipes instead"));
        })
        .ok()
}

/// CPU time of the tree if the kernel knows more than the samples.
///
/// What `wait4` reports for the command includes all descendants that were waited for,
/// even those that lived too briefly to be sampled. It misses background processes, so
/// the sum of the samples can also be the larger and better number.
fn total_cpu_ms(exit: &RootExit, processes: &[ProcessSpan]) -> Option<f64> {
    let accounted = exit.cpu_user_ms + exit.cpu_kernel_ms;
    let sampled: f64 = processes.iter().map(ProcessSpan::cpu_total_ms).sum();
    (accounted > sampled).then_some(accounted)
}

/// State shared between the reader threads and the main loop.
struct Shared {
    handler: Mutex<Box<dyn OutputHandler>>,
    start: Instant,
    open_readers: AtomicUsize,
    /// Milliseconds since `start` of the last output.
    last_output: AtomicU64,
}

impl Shared {
    fn now_ms(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }

    fn handler(&self) -> MutexGuard<'_, Box<dyn OutputHandler>> {
        self.handler.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The handler, unless a reader is using it. That can take as long as nobody accepts
    /// lagtree's own output.
    fn idle_handler(&self) -> Option<MutexGuard<'_, Box<dyn OutputHandler>>> {
        match self.handler.try_lock() {
            Ok(handler) => Some(handler),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    fn readers_done(&self) -> bool {
        self.open_readers.load(Ordering::SeqCst) == 0
    }

    fn silent_ms(&self) -> f64 {
        self.now_ms() - self.last_output.load(Ordering::SeqCst) as f64
    }
}

/// Threads that hand the command's output to the handler.
struct Readers {
    stopper: Stopper,
    stop: StopSignal,
    threads: Vec<JoinHandle<()>>,
}

impl Readers {
    fn prepare() -> io::Result<Self> {
        let (stopper, stop) = poll::stop_pair()?;
        Ok(Self { stopper, stop, threads: Vec::new() })
    }

    fn start(
        &mut self,
        shared: &Arc<Shared>,
        from: File,
        stream: StreamKind,
        replies_to: Option<Arc<File>>,
    ) {
        let (shared, stop) = (Arc::clone(shared), self.stop.clone());
        self.threads.push(std::thread::spawn(move || {
            let deliver = |bytes: &[u8]| {
                let now = shared.now_ms();
                shared.last_output.store(now as u64, Ordering::SeqCst);
                let mut handler = shared.handler();
                handler.on_bytes(stream, now, bytes);
                let replies = handler.take_replies();
                drop(handler);
                if let Some(master) = &replies_to {
                    pty::send_replies(master, &replies, &stop);
                }
            };
            let mut buf = vec![0u8; 64 * 1024];
            while let Some(len) = poll::read_some(&from, &mut buf, &stop) {
                deliver(&buf[..len]);
            }
            // If showing the output takes long, its end is still waiting here when the
            // command is gone. A process left running may add to it forever.
            let mut in_flight = MAX_IN_FLIGHT;
            while in_flight > 0 {
                let Some(len) = poll::read_available(&from, &mut buf, &stop) else { break };
                deliver(&buf[..len]);
                in_flight = in_flight.saturating_sub(len);
            }
            shared.open_readers.fetch_sub(1, Ordering::SeqCst);
        }));
    }

    /// End the wait for more output. Nothing reaches the handler after this.
    fn stop(self) {
        drop(self.stopper);
        for thread in self.threads {
            let _ = thread.join();
        }
    }
}

/// The command while it runs, and until its exit status is collected.
struct Running<'a> {
    opts: &'a RunOptions,
    pid: libc::pid_t,
    pty: Option<Pty>,
    shared: Arc<Shared>,
    poller: Poller<System>,
}

impl Running<'_> {
    /// Wait for the command while driving the live status, resizes and interrupts.
    /// Returns when it exited and whether the user insisted on that.
    fn wait_for_exit(&self, exit: &Receiver<Instant>) -> (Instant, bool) {
        let mut size = terminal_size();
        let mut insistence = Insistence::default();
        let mut killed = false;
        loop {
            match exit.recv_timeout(TICK) {
                Ok(exited_at) => return (exited_at, killed),
                // Waiting failed. Collecting the exit status will tell why.
                Err(RecvTimeoutError::Disconnected) => return (Instant::now(), killed),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.forward_signals();
            killed = insistence.update(signals::interrupts(), Instant::now());
            if killed {
                self.kill_tree();
            }
            // Signals have to get through even if the output is stuck, so never wait here.
            let Some(mut handler) = self.shared.idle_handler() else { continue };
            handler.on_tick(self.shared.now_ms(), &|| {
                self.poller.with_active(|active| label::waiting_on(active))
            });
            if let Some(now) = terminal_size().filter(|now| Some(*now) != size) {
                size = Some(now);
                self.resize(&mut **handler, now);
            }
        }
    }

    fn resize(&self, handler: &mut dyn OutputHandler, (cols, rows): (u16, u16)) {
        handler.resize(cols, rows);
        if let Some(pty) = &self.pty {
            pty.resize(inner_cols(self.opts, cols), rows.max(5));
        }
    }

    /// Pass on signals that lagtree received and the command did not.
    fn forward_signals(&self) {
        for arrival in signals::take_received() {
            if self.pty.is_some() {
                // The command leads a session and process group of its own.
                send_signal(-self.pid, arrival.signal);
            } else if !arrival.from_terminal {
                send_signal(self.pid, arrival.signal);
            }
        }
    }

    /// The command may take its time to shut down. Insisting ends it.
    fn kill_tree(&self) {
        send_signal(self.pid, libc::SIGKILL);
        if self.pty.is_some() {
            // Also reaches what was never sampled. The command is not collected yet, so
            // the group cannot be somebody else's.
            send_signal(-self.pid, libc::SIGKILL);
        }
        for pid in self.poller.running_pids() {
            send_signal(pid as libc::pid_t, libc::SIGKILL);
        }
    }

    /// Collect what is still in flight after the command exited. Something it left
    /// running may hold the output open for as long as it lives, so this is bounded.
    fn drain(&self, killing: bool) {
        let exited_at = Instant::now();
        let interrupts = signals::interrupts();
        loop {
            if killing {
                self.kill_tree();
            }
            if self.shared.readers_done() {
                self.poller.scan();
                if self.poller.left_running() == 0 {
                    return;
                }
            }
            let waited = exited_at.elapsed();
            let quiet = !killing
                && waited > DRAIN_QUIET
                && self.shared.silent_ms() > DRAIN_QUIET.as_secs_f64() * 1000.0;
            if quiet || waited > DRAIN_MAX || signals::interrupts() > interrupts {
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// Send a signal to a process, or to a process group if `target` is negative.
fn send_signal(target: libc::pid_t, signal: libc::c_int) {
    // 0 and -1 would address lagtree's own group and every process of the user.
    if !(-1..=1).contains(&target) {
        // SAFETY: plain call. It fails harmlessly if the target is gone.
        unsafe { libc::kill(target, signal) };
    }
}

/// Report the moment the command exits. Its exit status is left for [`collect_exit`].
fn watch_exit(pid: libc::pid_t) -> Receiver<Instant> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || loop {
        let mut info = MaybeUninit::<libc::siginfo_t>::zeroed();
        let options = libc::WEXITED | libc::WNOWAIT;
        // SAFETY: `info` is writable, its content is not used.
        let result =
            unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, info.as_mut_ptr(), options) };
        if result == 0 {
            let _ = sender.send(Instant::now());
            return;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return;
        }
    });
    receiver
}

fn collect_exit(pid: libc::pid_t) -> io::Result<RootExit> {
    let mut status = 0;
    let mut usage = MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: both pointers are valid. Nobody else waits for this child.
    while unsafe { libc::wait4(pid, &mut status, 0, usage.as_mut_ptr()) } != pid {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    // SAFETY: filled in by the successful call above.
    let usage = unsafe { usage.assume_init() };
    let ms = |t: libc::timeval| t.tv_sec as f64 * 1000.0 + t.tv_usec as f64 / 1000.0;
    // Linux counts in KiB, macOS in bytes. On Linux the value also covers the moment
    // before the exec, when the command was still a copy of lagtree, so a few MiB are the
    // smallest number to expect here.
    let rss_unit = if cfg!(target_os = "linux") { 1024 } else { 1 };
    Ok(RootExit {
        code: parse::exit_code(status),
        cpu_user_ms: ms(usage.ru_utime),
        cpu_kernel_ms: ms(usage.ru_stime),
        peak_rss_bytes: u64::try_from(usage.ru_maxrss).unwrap_or(0) * rss_unit,
    })
}

fn read_clock(id: libc::clockid_t) -> Option<Duration> {
    let mut time = MaybeUninit::<libc::timespec>::zeroed();
    // SAFETY: the struct is only used if the call filled it in.
    let time = unsafe {
        if libc::clock_gettime(id, time.as_mut_ptr()) != 0 {
            return None;
        }
        time.assume_init()
    };
    Some(Duration::new(u64::try_from(time.tv_sec).ok()?, u32::try_from(time.tv_nsec).ok()?))
}
