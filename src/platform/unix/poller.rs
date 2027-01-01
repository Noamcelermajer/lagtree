//! Scans the process tree in the background.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::tree::{ProcessSource, RootExit, Tree};
use crate::model::ProcessSpan;

/// Time between two scans, as promised by `CaptureMethod::label`.
pub(super) const PERIOD: Duration = Duration::from_millis(5);
/// Fewer scans than this say nothing about the average.
const MIN_SCANS: u32 = 20;

pub(super) struct Poller<S> {
    tree: Arc<Mutex<Tree<S>>>,
    start: Instant,
    /// Ends the thread when it is dropped.
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<Option<Duration>>>,
}

fn lock<S>(tree: &Mutex<Tree<S>>) -> MutexGuard<'_, Tree<S>> {
    tree.lock().unwrap_or_else(|e| e.into_inner())
}

fn scan<S: ProcessSource>(tree: &Mutex<Tree<S>>, start: Instant) {
    let mut tree = lock(tree);
    // Taken after waiting for the lock, so that time never goes backwards in the tree.
    let now_ms = now_ms(start);
    tree.scan(now_ms);
}

fn now_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

/// The processes that the scans have found so far. Does not keep the tree alive: what
/// comes with it, such as the subreaper flag, has to go before the next run begins.
pub(super) struct Scanned<S>(Weak<Mutex<Tree<S>>>);

impl<S: ProcessSource> Scanned<S> {
    /// Returns `None` after the end of the run.
    pub fn with_active<R>(
        &self,
        f: impl FnOnce(&mut dyn Iterator<Item = &ProcessSpan>) -> R,
    ) -> Option<R> {
        let tree = self.0.upgrade()?;
        let result = f(&mut lock(&tree).active());
        Some(result)
    }
}

impl<S: ProcessSource + 'static> Poller<S> {
    pub fn start(tree: Tree<S>, start: Instant) -> Self {
        let tree = Arc::new(Mutex::new(tree));
        let (stop, stopped) = mpsc::channel();
        let shared = Arc::clone(&tree);
        let thread = std::thread::spawn(move || poll(&shared, start, &stopped));
        Self { tree, start, stop: Some(stop), thread: Some(thread) }
    }

    /// Shares what the scans find with another thread.
    pub fn scanned(&self) -> Scanned<S> {
        Scanned(Arc::downgrade(&self.tree))
    }

    /// The command has exited: look once more, and count nothing that happens later.
    pub fn end_run(&self) {
        let mut tree = lock(&self.tree);
        let now_ms = now_ms(self.start);
        tree.scan(now_ms);
        tree.end_run();
    }

    /// Scan right now.
    pub fn scan(&self) {
        scan(&self.tree, self.start);
    }

    /// Number of running processes besides the command itself.
    pub fn left_running(&self) -> usize {
        lock(&self.tree).left_running()
    }

    /// Whether the system showed the command itself at least once.
    pub fn root_sampled(&self) -> bool {
        lock(&self.tree).root_sampled()
    }

    pub fn running_pids(&self) -> Vec<u32> {
        lock(&self.tree).running_pids()
    }

    pub fn finish(mut self, wall_ms: f64, exit: &RootExit) -> Vec<ProcessSpan> {
        self.stop();
        lock(&self.tree).finish(wall_ms, exit)
    }
}

impl<S> Poller<S> {
    /// End the background scans. Returns the average time between two of them if it was
    /// much longer than intended.
    pub fn stop(&mut self) -> Option<Duration> {
        self.stop = None;
        self.thread.take()?.join().ok()?
    }
}

impl<S> Drop for Poller<S> {
    fn drop(&mut self) {
        self.stop();
    }
}

fn poll<S: ProcessSource>(
    tree: &Mutex<Tree<S>>,
    start: Instant,
    stopped: &Receiver<()>,
) -> Option<Duration> {
    let first = Instant::now();
    let mut scans = 0u32;
    loop {
        let began = Instant::now();
        let cpu_before = thread_cpu_time();
        scan(tree, start);
        scans = scans.saturating_add(1);
        let cpu = thread_cpu_time().saturating_sub(cpu_before);
        // Resting three times as long as the scan took keeps the poller below a quarter
        // of a core, however large the tree gets.
        let pause = PERIOD.saturating_sub(began.elapsed()).max(cpu * 3);
        if stopped.recv_timeout(pause) != Err(RecvTimeoutError::Timeout) {
            break;
        }
    }
    let average = first.elapsed() / scans;
    (scans >= MIN_SCANS && average > PERIOD * 2).then_some(average)
}

fn thread_cpu_time() -> Duration {
    super::read_clock(libc::CLOCK_THREAD_CPUTIME_ID).unwrap_or_default()
}
