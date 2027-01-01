//! The process tree as seen by repeated polling.
//!
//! [`Tree`] decides which processes belong to the command and what is known about them.
//! What the operating system says comes from a [`ProcessSource`], so the bookkeeping can
//! be tested without one.

use std::collections::HashMap;

use super::parse::{join_command_line, process_name};
use crate::model::ProcessSpan;
use crate::platform::cpu_history::CpuHistory;

/// Index of the command itself in `Tree::spans`.
const ROOT: usize = 0;
/// A command line can be unreadable for a moment while a process starts a program.
const DESCRIBE_RETRIES: u8 = 20;
/// A program seen less often than this may still have been loading every time. Its memory
/// use at that point says nothing about its peak.
const SAMPLES_TO_TRUST: u32 = 3;
/// How often the CPU time of a process is noted down.
const CPU_PERIOD_MS: f64 = 50.0;

/// The state of one process at one moment.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Sample {
    pub ppid: u32,
    /// Start time in the unit of the system. Tells apart processes that had the same PID
    /// one after the other.
    pub start_token: u64,
    /// Latest moment the process can have started, in ms since the run began.
    pub start_ms: Option<f64>,
    /// Changes when the process replaces its program (exec). `None` while unknown.
    pub image: Option<u64>,
    /// Short name kept by the kernel.
    pub comm: String,
    /// Dead, but possibly not collected by its parent yet.
    pub exited: bool,
    pub exit_code: Option<i32>,
    pub cpu_user_ms: f64,
    pub cpu_kernel_ms: f64,
    /// See [`ProcessSource::KNOWS_PEAK_RSS`].
    pub rss_bytes: u64,
    /// `None` if we are not allowed to know.
    pub io_bytes: Option<u64>,
    /// Page faults so far. Memory use cannot have grown if this did not.
    pub faults: u64,
    pub threads: u32,
    /// The system keeps the counters secret, so they are 0 here.
    pub refused: bool,
}

/// What a process runs. Expensive to read, so only done when it can have changed.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct Description {
    pub exe_path: String,
    pub args: Vec<String>,
}

/// Access to the processes of the operating system.
pub(super) trait ProcessSource: Send {
    /// Whether the I/O counter of a process also contains what its children transferred,
    /// added at the moment it collects their exit status.
    const IO_INCLUDES_REAPED: bool;
    /// Whether `Sample::rss_bytes` is the true peak rather than the size at that moment.
    const KNOWS_PEAK_RSS: bool;

    /// Called before each pass over the tree.
    fn begin_scan(&mut self) {}

    /// State of a process, or `None` if it does not exist (anymore). `last` is the
    /// previous sample of the same process.
    fn sample(&mut self, pid: u32, last: Option<&Sample>) -> Option<Sample>;

    fn describe(&mut self, pid: u32) -> Description;

    /// Append the children of a process that has `threads` threads.
    fn children(&mut self, pid: u32, threads: u32, out: &mut Vec<u32>);

    /// Append processes that belong to the command although their parent is gone. May
    /// include known ones.
    fn orphans(&mut self, out: &mut Vec<u32>);

    /// Collect the exit code of a dead process if that became our duty.
    fn reap(&mut self, _pid: u32, _sample: &Sample) -> Option<i32> {
        None
    }
}

/// How the command itself ended, as reported by `wait4`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RootExit {
    pub code: i32,
    pub cpu_user_ms: f64,
    pub cpu_kernel_ms: f64,
    pub peak_rss_bytes: u64,
}

/// A process that still exists, possibly only as a zombie.
struct Entry {
    index: usize,
    last: Option<Sample>,
    image: Option<u64>,
    /// How often the current program was seen running.
    samples: u32,
    retries: u8,
    /// Last I/O counter as reported, including that of reaped children.
    io_raw: u64,
    /// The part of `io_raw` that belongs to reaped children.
    io_reaped: u64,
    /// I/O of children that disappeared since this process was last sampled.
    io_unconfirmed: u64,
}

impl Entry {
    fn new(index: usize) -> Self {
        Self {
            index,
            last: None,
            image: None,
            samples: 0,
            retries: DESCRIBE_RETRIES,
            io_raw: 0,
            io_reaped: 0,
            io_unconfirmed: 0,
        }
    }

    fn is_successor(&self, sample: &Sample) -> bool {
        self.last.as_ref().is_some_and(|last| last.start_token != sample.start_token)
    }
}

/// How the CPU time of a process grew.
struct Growth {
    history: CpuHistory,
    noted_ms: f64,
}

impl Growth {
    fn new(start_ms: f64) -> Self {
        Self { history: CpuHistory::new(start_ms), noted_ms: start_ms }
    }

    fn note(&mut self, now_ms: f64, cpu_ms: f64) {
        if now_ms - self.noted_ms >= CPU_PERIOD_MS {
            self.noted_ms = now_ms;
            self.history.record(now_ms, cpu_ms);
        }
    }

    fn finish(self, end_ms: f64, cpu_ms: f64) -> Vec<(f64, f64)> {
        self.history.finish(end_ms, cpu_ms)
    }
}

pub(super) struct Tree<S> {
    source: S,
    /// In order of discovery, so parents come before their children.
    spans: Vec<ProcessSpan>,
    /// One for each span.
    growth: Vec<Growth>,
    /// Number of spans when the command exited. Later ones are only followed.
    counted: Option<usize>,
    live: HashMap<u32, Entry>,
    root_sampled: bool,
}

impl<S: ProcessSource> Tree<S> {
    /// Start with the command itself, which was just spawned. It is part of the tree even
    /// if it exits before the first scan.
    pub fn new(source: S, root_pid: u32, own_pid: u32, exe_path: &str, args: &[String]) -> Self {
        let root = ProcessSpan {
            id: 1,
            pid: root_pid,
            ppid: own_pid,
            parent_id: None,
            name: process_name(exe_path, None, ""),
            exe_path: exe_path.to_string(),
            command_line: join_command_line(args),
            start_ms: 0.0,
            end_ms: 0.0,
            cpu_user_ms: 0.0,
            cpu_kernel_ms: 0.0,
            cpu_samples: Vec::new(),
            peak_rss_bytes: 0,
            io_bytes: 0,
            exit_code: None,
            exited: false,
            measured: true,
        };
        let live = HashMap::from([(root_pid, Entry::new(ROOT))]);
        Self {
            source,
            spans: vec![root],
            growth: vec![Growth::new(0.0)],
            counted: None,
            live,
            root_sampled: false,
        }
    }

    /// Bring the tree up to date.
    pub fn scan(&mut self, now_ms: f64) {
        self.source.begin_scan();
        // Children first: once a child is gone, the next sample of its parent is certain
        // to contain the I/O that the parent inherited.
        for pid in self.live_pids().into_iter().rev() {
            self.refresh(pid, now_ms);
        }
        self.discover(now_ms);
    }

    /// PIDs of all entries, parents before children.
    fn live_pids(&self) -> Vec<u32> {
        let mut pids: Vec<(usize, u32)> = self.live.iter().map(|(p, e)| (e.index, *p)).collect();
        pids.sort_unstable();
        pids.into_iter().map(|(_, pid)| pid).collect()
    }

    fn refresh(&mut self, pid: u32, now_ms: f64) {
        let Some(mut entry) = self.live.remove(&pid) else { return };
        match self.source.sample(pid, entry.last.as_ref()) {
            Some(sample) if !entry.is_successor(&sample) => {
                if self.update(pid, &mut entry, sample, now_ms) {
                    self.live.insert(pid, entry);
                }
            }
            // The caller did not collect the command yet, so the PID still belongs to it.
            // macOS hides processes that are dead, and its children are needed until then.
            _ if entry.index == ROOT => {
                self.live.insert(pid, entry);
            }
            _ => self.vanished(&entry, now_ms),
        }
    }

    /// The process was collected by its parent.
    fn vanished(&mut self, entry: &Entry, now_ms: f64) {
        mark_exited(&mut self.spans[entry.index], now_ms);
        if S::IO_INCLUDES_REAPED {
            let parent = entry.last.as_ref().and_then(|last| self.live.get_mut(&last.ppid));
            if let Some(parent) = parent {
                let inherited = entry.io_raw.saturating_add(entry.io_unconfirmed);
                parent.io_unconfirmed = parent.io_unconfirmed.saturating_add(inherited);
            }
        }
    }

    /// Apply a new sample. Returns whether the process still exists afterwards.
    fn update(&mut self, pid: u32, entry: &mut Entry, sample: Sample, now_ms: f64) -> bool {
        if self.counted.is_none() {
            self.measure(pid, entry, &sample, now_ms);
        }
        if sample.exited {
            let span = &mut self.spans[entry.index];
            mark_exited(span, now_ms);
            span.exit_code = span.exit_code.or(sample.exit_code);
            // The root is collected by the caller, who needs its status.
            if entry.index != ROOT {
                if let Some(code) = self.source.reap(pid, &sample) {
                    span.exit_code = Some(code);
                    return false;
                }
            }
        }
        entry.last = Some(sample);
        true
    }

    fn measure(&mut self, pid: u32, entry: &mut Entry, sample: &Sample, now_ms: f64) {
        let span = &mut self.spans[entry.index];
        self.root_sampled |= entry.index == ROOT;
        // Not only if all samples were refused: until its exec, `sudo` is a process like any
        // other. Whether that was seen is a matter of luck, and what came later is unknown.
        span.measured = !sample.refused;

        if !sample.exited {
            let new_image = sample.image.is_some() && sample.image != entry.image;
            if new_image && entry.image.is_some() {
                // Until its exec, a forked process looks like a copy of its parent,
                // including the size of the parent's memory.
                span.peak_rss_bytes = 0;
                span.exe_path.clear();
                span.command_line = None;
                entry.samples = 0;
                entry.retries = DESCRIBE_RETRIES;
            }
            if new_image || (span.command_line.is_none() && entry.retries > 0) {
                entry.retries = entry.retries.saturating_sub(1);
                describe(span, self.source.describe(pid), &sample.comm);
            }
            entry.image = sample.image.or(entry.image);
            entry.samples = entry.samples.saturating_add(u32::from(sample.image.is_some()));
        }

        // Counters of a process that is going away can read as zero.
        span.cpu_user_ms = span.cpu_user_ms.max(sample.cpu_user_ms);
        span.cpu_kernel_ms = span.cpu_kernel_ms.max(sample.cpu_kernel_ms);
        span.peak_rss_bytes = span.peak_rss_bytes.max(sample.rss_bytes);
        if let Some(raw) = sample.io_bytes {
            entry.io_raw = raw;
            entry.io_reaped += std::mem::take(&mut entry.io_unconfirmed);
            span.io_bytes = raw.saturating_sub(entry.io_reaped);
        }
        if !sample.exited {
            self.growth[entry.index].note(now_ms, span.cpu_total_ms());
        }
    }

    /// Look for new processes below every known one.
    fn discover(&mut self, now_ms: f64) {
        let mut queue = self.live_pids();
        let mut found = Vec::new();
        self.source.orphans(&mut found);
        for pid in found.drain(..) {
            if self.add(pid, None, now_ms) {
                queue.push(pid);
            }
        }
        let mut next = 0;
        while let Some(&parent) = queue.get(next) {
            next += 1;
            let Some(sample) = self.live.get(&parent).and_then(|e| e.last.as_ref()) else {
                continue;
            };
            if sample.exited {
                continue;
            }
            self.source.children(parent, sample.threads, &mut found);
            for pid in found.drain(..) {
                if self.add(pid, Some(parent), now_ms) {
                    queue.push(pid);
                }
            }
        }
    }

    /// Start following a process. Returns false if it is known already or gone again.
    fn add(&mut self, pid: u32, expected_parent: Option<u32>, now_ms: f64) -> bool {
        if self.live.contains_key(&pid) {
            return false;
        }
        let Some(sample) = self.source.sample(pid, None) else { return false };
        if expected_parent.is_some_and(|parent| parent != sample.ppid) {
            // Reparented in this very moment, or another process with a recycled PID. If
            // it belongs to the tree, the next scan finds it.
            return false;
        }
        let index = self.spans.len();
        let parent_id = self.live.get(&sample.ppid).map(|p| self.spans[p.index].id);
        let start_ms = sample.start_ms.map_or(now_ms, |start| start.clamp(0.0, now_ms));
        self.spans.push(ProcessSpan {
            id: index as u64 + 1,
            pid,
            ppid: sample.ppid,
            parent_id,
            name: sample.comm.clone(),
            exe_path: String::new(),
            command_line: None,
            start_ms,
            end_ms: start_ms,
            cpu_user_ms: 0.0,
            cpu_kernel_ms: 0.0,
            cpu_samples: Vec::new(),
            peak_rss_bytes: 0,
            io_bytes: 0,
            exit_code: None,
            exited: false,
            measured: true,
        });
        self.growth.push(Growth::new(start_ms));
        let mut entry = Entry::new(index);
        if self.update(pid, &mut entry, sample, now_ms) {
            self.live.insert(pid, entry);
            return true;
        }
        false
    }

    /// Spans of all processes that are running.
    pub fn active(&self) -> impl Iterator<Item = &ProcessSpan> {
        self.spans.iter().filter(|s| !s.exited)
    }

    /// Whether the system showed the command itself at least once.
    pub fn root_sampled(&self) -> bool {
        self.root_sampled
    }

    /// Number of running processes besides the command itself.
    pub fn left_running(&self) -> usize {
        self.spans[ROOT + 1..].iter().filter(|s| !s.exited).count()
    }

    /// PIDs of the running processes, each verified to still be the same process.
    pub fn running_pids(&mut self) -> Vec<u32> {
        let mut pids = self.live_pids();
        pids.retain(|pid| {
            let Some(entry) = self.live.get(pid) else { return false };
            let sample = self.source.sample(*pid, entry.last.as_ref());
            sample.is_some_and(|s| !s.exited && !entry.is_successor(&s))
        });
        pids
    }

    /// The command has exited. The rest of the tree is still followed, but what it uses
    /// or starts from now on does not count.
    pub fn end_run(&mut self) {
        self.counted = Some(self.spans.len());
    }

    /// Close and return the spans of all processes that were started until the command
    /// exited. Those that are still running keep `exited == false`.
    pub fn finish(&mut self, wall_ms: f64, exit: &RootExit) -> Vec<ProcessSpan> {
        self.spans.truncate(self.counted.unwrap_or(usize::MAX));
        for span in &mut self.spans {
            // The exit is noticed a little later than it happened, and processes may end
            // while the rest of the output is collected.
            span.start_ms = span.start_ms.min(wall_ms);
            if !span.exited || span.end_ms > wall_ms {
                span.end_ms = wall_ms;
            }
        }
        let alone = self.spans.len() == 1;
        let samples = self.live.values().find(|e| e.index == ROOT).map_or(0, |e| e.samples);
        let knows_peak = S::KNOWS_PEAK_RSS && samples >= SAMPLES_TO_TRUST;
        let root = &mut self.spans[ROOT];
        root.end_ms = wall_ms;
        root.exited = true;
        root.exit_code = Some(exit.code);
        // The kernel is more precise than the samples, but its numbers include children
        // that were waited for. Use them for a command that was over before anyone could
        // look at it, and if no children were seen.
        if !self.root_sampled || alone {
            root.cpu_user_ms = exit.cpu_user_ms;
            root.cpu_kernel_ms = exit.cpu_kernel_ms;
            root.measured = true;
        }
        if root.peak_rss_bytes == 0 || (alone && !knows_peak) {
            root.peak_rss_bytes = root.peak_rss_bytes.max(exit.peak_rss_bytes);
        }
        for (span, growth) in self.spans.iter_mut().zip(self.growth.drain(..)) {
            span.cpu_samples = growth.finish(span.end_ms, span.cpu_total_ms());
        }
        self.live.clear();
        std::mem::take(&mut self.spans)
    }
}

fn mark_exited(span: &mut ProcessSpan, now_ms: f64) {
    if !span.exited {
        span.exited = true;
        span.end_ms = now_ms.max(span.start_ms);
    }
}

/// Fill in what is known, keep the rest.
fn describe(span: &mut ProcessSpan, what: Description, comm: &str) {
    if what.args.is_empty() && span.command_line.is_some() {
        // The command ended while it was looked at. How it was started says more than half
        // of a description: for multi-call binaries the path alone is misleading.
        return;
    }
    if !what.exe_path.is_empty() {
        span.exe_path = what.exe_path;
    }
    if let Some(line) = join_command_line(&what.args) {
        span.command_line = Some(line);
    }
    span.name = process_name(&span.exe_path, what.args.first().map(String::as_str), comm);
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 1;
    const ROOT_PID: u32 = 100;

    #[derive(Clone)]
    struct Fake {
        sample: Sample,
        exe: &'static str,
    }

    /// A tiny operating system.
    #[derive(Default)]
    struct FakeSystem {
        processes: HashMap<u32, Fake>,
        reaped: Vec<u32>,
        described: usize,
    }

    impl ProcessSource for FakeSystem {
        const IO_INCLUDES_REAPED: bool = true;
        const KNOWS_PEAK_RSS: bool = true;

        fn sample(&mut self, pid: u32, _last: Option<&Sample>) -> Option<Sample> {
            self.processes.get(&pid).map(|p| p.sample.clone())
        }

        fn describe(&mut self, pid: u32) -> Description {
            self.described += 1;
            self.processes.get(&pid).map_or_else(Description::default, |p| Description {
                exe_path: p.exe.to_string(),
                args: vec![p.exe.to_string(), pid.to_string()],
            })
        }

        fn children(&mut self, pid: u32, _threads: u32, out: &mut Vec<u32>) {
            let mut pids: Vec<u32> = self
                .processes
                .iter()
                .filter(|(_, p)| p.sample.ppid == pid)
                .map(|(pid, _)| *pid)
                .collect();
            pids.sort_unstable();
            out.extend(pids);
        }

        fn orphans(&mut self, out: &mut Vec<u32>) {
            self.children(ME, 1, out);
        }

        fn reap(&mut self, pid: u32, sample: &Sample) -> Option<i32> {
            (sample.ppid == ME).then(|| {
                self.processes.remove(&pid);
                self.reaped.push(pid);
                7
            })
        }
    }

    impl FakeSystem {
        fn start(&mut self, pid: u32, ppid: u32, exe: &'static str, token: u64) {
            let sample = Sample {
                ppid,
                start_token: token,
                image: Some(token),
                comm: exe.rsplit('/').next().unwrap().to_string(),
                rss_bytes: 10,
                io_bytes: Some(0),
                threads: 1,
                ..Sample::default()
            };
            self.processes.insert(pid, Fake { sample, exe });
        }

        fn get(&mut self, pid: u32) -> &mut Sample {
            &mut self.processes.get_mut(&pid).unwrap().sample
        }
    }

    fn tree() -> Tree<FakeSystem> {
        let mut source = FakeSystem::default();
        source.start(ROOT_PID, ME, "/bin/sh", 1);
        let args = ["sh".to_string(), "-c".to_string(), "make all".to_string()];
        Tree::new(source, ROOT_PID, ME, "/bin/sh", &args)
    }

    fn exit() -> RootExit {
        RootExit { code: 3, cpu_user_ms: 8.0, cpu_kernel_ms: 2.0, peak_rss_bytes: 99 }
    }

    #[test]
    fn root_is_recorded_without_any_scan() {
        let spans = tree().finish(4.0, &exit());
        let root = &spans[0];
        assert_eq!(spans.len(), 1);
        assert_eq!((root.id, root.pid, root.ppid, root.parent_id), (1, ROOT_PID, ME, None));
        assert_eq!(root.name, "sh");
        assert_eq!(root.command_line.as_deref(), Some("sh -c \"make all\""));
        assert_eq!((root.start_ms, root.end_ms, root.exited), (0.0, 4.0, true));
        assert_eq!((root.exit_code, root.peak_rss_bytes), (Some(3), 99));
        assert_eq!(root.cpu_total_ms(), 10.0);
    }

    #[test]
    fn sampled_root_keeps_its_own_counters() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/cc", 2);
        t.source.get(ROOT_PID).cpu_user_ms = 1.0;
        t.scan(1.0);
        let spans = t.finish(4.0, &exit());
        assert_eq!((spans[0].cpu_total_ms(), spans[0].peak_rss_bytes), (1.0, 10));
    }

    #[test]
    fn root_without_children_gets_the_numbers_of_the_kernel() {
        // The kernel's peak includes the moment before the exec, so samples are better if
        // there are enough of them.
        for (scans, peak) in [(1, 99), (2, 99), (3, 10), (9, 10)] {
            let mut t = tree();
            t.source.get(ROOT_PID).cpu_user_ms = 1.0;
            (0..scans).for_each(|i| t.scan(f64::from(i)));
            let spans = t.finish(10.0, &exit());
            assert_eq!((spans[0].cpu_total_ms(), spans[0].peak_rss_bytes), (10.0, peak));
        }
    }

    #[test]
    fn follows_a_nested_tree() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/make", 2);
        t.source.start(300, 200, "/bin/cc", 3);
        t.source.start(999, 50, "/bin/unrelated", 4);
        t.scan(5.0);
        t.source.processes.remove(&300);
        t.scan(10.0);
        assert_eq!((t.active().count(), t.left_running()), (2, 1));
        let spans = t.finish(20.0, &exit());
        let summary: Vec<_> =
            spans.iter().map(|s| (s.name.as_str(), s.parent_id, s.end_ms, s.exited)).collect();
        assert_eq!(
            summary,
            [("sh", None, 20.0, true), ("make", Some(1), 20.0, false), ("cc", Some(2), 10.0, true)]
        );
        assert_eq!(spans[2].start_ms, 5.0);
    }

    #[test]
    fn secret_counters_are_not_taken_for_zero() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/sh", 2);
        t.source.start(300, 200, "/bin/cc", 3);
        t.source.start(301, 200, "/bin/cc", 4);
        t.source.get(200).cpu_user_ms = 1.0;
        t.scan(1.0);
        // The shell runs `sudo`, which starts another program, and a process of our own
        // exits: nothing is known about that one any more, but it was measured.
        let s = t.source.get(200);
        (s.image, s.cpu_user_ms, s.refused) = (Some(77), 0.0, true);
        t.source.start(400, 200, "/bin/make", 5);
        t.source.get(400).refused = true;
        (t.source.get(301).cpu_user_ms, t.source.get(301).rss_bytes) = (0.0, 0);
        t.source.get(301).io_bytes = None;
        t.scan(2.0);
        let spans = t.finish(9.0, &exit());
        let measured: Vec<_> = spans.iter().map(|s| (s.pid, s.measured)).collect();
        assert_eq!(
            measured,
            [(ROOT_PID, true), (200, false), (300, true), (301, true), (400, false)]
        );
    }

    #[test]
    fn a_process_can_get_rid_of_its_secrets() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/su", 2);
        t.source.get(200).refused = true;
        t.scan(1.0);
        assert!(!t.spans[1].measured);
        t.source.get(200).refused = false;
        t.source.get(200).cpu_user_ms = 50.0;
        t.scan(2.0);
        assert!(t.spans[1].measured && t.spans[1].cpu_user_ms == 50.0);
    }

    #[test]
    fn the_exit_status_tells_what_a_secretive_command_used() {
        for children in [0, 1] {
            let mut t = tree();
            t.source.get(ROOT_PID).refused = true;
            (0..children).for_each(|i| t.source.start(200 + i, ROOT_PID, "/bin/cc", 2));
            t.scan(1.0);
            let root = t.finish(4.0, &exit()).remove(0);
            // With children the status is about all of them together.
            let expected = if children == 0 { (true, 10.0) } else { (false, 0.0) };
            assert_eq!((root.measured, root.cpu_total_ms()), expected);
        }
    }

    #[test]
    fn root_is_never_given_up() {
        let mut t = tree();
        assert!(!t.root_sampled());
        t.scan(1.0);
        assert!(t.root_sampled());
        let root = t.source.processes.remove(&ROOT_PID).unwrap();
        t.scan(2.0);
        t.source.processes.insert(ROOT_PID, root);
        t.source.start(200, ROOT_PID, "/bin/cc", 2);
        t.scan(3.0);
        assert_eq!(t.active().map(|s| s.pid).collect::<Vec<_>>(), [ROOT_PID, 200]);
    }

    #[test]
    fn start_time_of_the_system_only_moves_the_start_back() {
        let mut t = tree();
        for (pid, start) in [(200, 3.0), (201, 90.0), (202, -4.0)] {
            t.source.start(pid, ROOT_PID, "/bin/cc", u64::from(pid));
            t.source.get(pid).start_ms = Some(start);
        }
        t.scan(50.0);
        let starts: Vec<f64> = t.spans[1..].iter().map(|s| s.start_ms).collect();
        assert_eq!(starts, [3.0, 50.0, 0.0]);
    }

    #[test]
    fn nothing_lasts_longer_than_the_measurement() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/a", 2);
        t.scan(5.0);
        t.source.start(201, ROOT_PID, "/bin/b", 3);
        t.source.processes.remove(&200);
        t.scan(12.0);
        let spans = t.finish(10.0, &exit());
        let times: Vec<_> = spans.iter().map(|s| (s.start_ms, s.end_ms, s.exited)).collect();
        assert_eq!(times, [(0.0, 10.0, true), (5.0, 10.0, true), (10.0, 10.0, false)]);
    }

    #[test]
    fn nothing_counts_after_the_command_exited() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/server", 2);
        t.source.start(201, ROOT_PID, "/bin/tail", 3);
        t.source.get(200).cpu_user_ms = 40.0;
        t.scan(100.0);
        t.end_run();
        let before = t.spans.clone();

        let s = t.source.get(200);
        (s.cpu_user_ms, s.cpu_kernel_ms, s.rss_bytes, s.io_bytes) = (900.0, 9.0, 999, Some(70));
        s.image = Some(77);
        t.source.start(300, 200, "/bin/worker", 4);
        t.source.get(201).exited = true;
        t.scan(3_000.0);
        // Still followed, because insisting has to end them too.
        assert_eq!(t.left_running(), 2);
        assert!(t.running_pids().contains(&300));

        let spans = t.finish(99.0, &exit());
        assert_eq!(spans.len(), 3);
        assert_eq!((spans[1].exited, spans[1].end_ms), (false, 99.0));
        assert_eq!((spans[2].exited, spans[2].end_ms), (true, 99.0));
        let counters = |s: &ProcessSpan| {
            (s.command_line.clone(), s.cpu_total_ms(), s.peak_rss_bytes, s.io_bytes)
        };
        assert_eq!(counters(&spans[1]), counters(&before[1]));
        assert!(spans[1].cpu_samples.iter().all(|s| s.0 <= 99.0 && s.1 <= 40.0));
    }

    #[test]
    fn cpu_time_is_sampled_now_and_then() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/cc", 2);
        t.source.get(200).start_ms = Some(0.0);
        // A second of work, then two of sleep.
        for i in 1..=600 {
            let now_ms = f64::from(i) * 5.0;
            t.source.get(200).cpu_user_ms = now_ms.min(1_000.0);
            t.scan(now_ms);
        }
        t.source.get(200).exited = true;
        t.scan(3_005.0);
        let spans = t.finish(4_000.0, &exit());
        assert_eq!(spans[1].cpu_samples, [(1_000.0, 1_000.0), (3_005.0, 1_000.0)]);
        assert!(spans[0].cpu_samples.is_empty(), "no CPU time used");
    }

    #[test]
    fn cpu_samples_end_with_the_measurement() {
        let mut growth = Growth::new(0.0);
        for (ms, cpu) in [(60.0, 60.0), (70.0, 65.0), (120.0, 60.0), (400.0, 60.0), (452.0, 110.0)]
        {
            growth.note(ms, cpu);
        }
        // The command exited at 450, which was noticed at 452.
        assert_eq!(growth.finish(450.0, 110.0), [(60.0, 60.0), (400.0, 60.0), (450.0, 110.0)]);
    }

    #[test]
    fn exec_replaces_name_and_memory() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/sh", 2);
        t.source.get(200).rss_bytes = 5000;
        t.scan(1.0);
        assert_eq!(t.spans[1].name, "sh");
        let described = t.source.described;
        t.scan(2.0);
        assert_eq!(t.source.described, described, "nothing changed");

        // Half way through the exec nothing is known about the new program.
        t.source.get(200).image = None;
        t.source.get(200).comm = "rustc".into();
        t.scan(3.0);
        t.source.processes.get_mut(&200).unwrap().exe = "/opt/rustc";
        t.source.get(200).image = Some(77);
        t.source.get(200).rss_bytes = 300;
        t.scan(4.0);
        let span = &t.spans[1];
        assert_eq!((span.name.as_str(), span.peak_rss_bytes), ("rustc", 300));
        assert_eq!(span.command_line.as_deref(), Some("/opt/rustc 200"));
        assert_eq!(t.spans.len(), 2);
    }

    #[test]
    fn half_a_description_does_not_replace_a_whole_one() {
        let mut span = tree().spans.remove(ROOT);
        let before = span.clone();
        let half = Description { exe_path: "/bin/busybox".into(), args: Vec::new() };
        describe(&mut span, half.clone(), "sh");
        assert_eq!(span, before);
        span.command_line = None;
        describe(&mut span, half, "sh");
        assert_eq!((span.name.as_str(), span.exe_path.as_str()), ("busybox", "/bin/busybox"));
    }

    #[test]
    fn recycled_pid_is_a_new_process() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/a", 2);
        t.scan(1.0);
        t.source.start(200, ROOT_PID, "/bin/b", 3);
        t.scan(2.0);
        let spans = t.finish(9.0, &exit());
        assert_eq!(spans.len(), 3);
        assert_eq!((spans[1].name.as_str(), spans[1].exited, spans[1].end_ms), ("a", true, 2.0));
        assert_eq!((spans[2].name.as_str(), spans[2].exited), ("b", false));
    }

    #[test]
    fn recycled_pid_is_never_killed() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/a", 2);
        t.source.start(201, ROOT_PID, "/bin/b", 3);
        t.scan(1.0);
        t.source.start(200, 50, "/bin/innocent", 9);
        t.source.get(201).exited = true;
        t.source.start(202, ROOT_PID, "/bin/c", 4);
        assert_eq!(t.running_pids(), [ROOT_PID], "202 was not seen yet");
        t.scan(2.0);
        assert_eq!(t.running_pids(), [ROOT_PID, 202]);
    }

    #[test]
    fn known_process_is_followed_after_its_parent_died() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/sh", 2);
        t.source.start(300, 200, "/bin/daemon", 3);
        t.scan(1.0);
        t.source.processes.remove(&200);
        t.source.get(300).ppid = ME;
        t.scan(2.0);
        assert_eq!(t.spans.len(), 3, "not added a second time");
        assert_eq!(t.spans[2].parent_id, Some(2));
        t.source.get(300).exited = true;
        t.scan(3.0);
        assert_eq!(t.source.reaped, [300]);
        assert_eq!((t.spans[2].exit_code, t.spans[2].end_ms), (Some(7), 3.0));
        assert!(!t.live.contains_key(&300));
    }

    #[test]
    fn unseen_orphans_and_zombies_are_recorded() {
        let mut t = tree();
        t.source.start(300, ME, "/bin/daemon", 3);
        t.source.start(301, ME, "/bin/short", 4);
        t.source.get(301).exited = true;
        t.source.get(301).cpu_user_ms = 2.0;
        t.source.start(302, 300, "/bin/worker", 5);
        t.scan(1.0);
        assert_eq!(t.source.reaped, [301]);
        let spans = t.finish(5.0, &exit());
        let found: Vec<_> =
            spans[1..].iter().map(|s| (s.name.as_str(), s.parent_id, s.exited)).collect();
        assert_eq!(
            found,
            [("daemon", None, false), ("short", None, true), ("worker", Some(2), false)]
        );
        assert_eq!(spans[2].cpu_user_ms, 2.0);
    }

    #[test]
    fn root_zombie_is_left_to_the_caller() {
        let mut t = tree();
        t.scan(1.0);
        t.source.get(ROOT_PID).exited = true;
        t.scan(2.0);
        t.scan(3.0);
        assert!(t.source.reaped.is_empty());
        assert_eq!(t.active().count(), 0);
        assert_eq!(t.finish(1.5, &exit())[0].end_ms, 1.5);
    }

    #[test]
    fn counters_never_go_back() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/cc", 2);
        let s = t.source.get(200);
        (s.cpu_user_ms, s.cpu_kernel_ms, s.rss_bytes, s.io_bytes) = (50.0, 5.0, 900, Some(70));
        t.scan(1.0);
        let s = t.source.get(200);
        (s.cpu_user_ms, s.cpu_kernel_ms, s.rss_bytes, s.io_bytes) = (0.0, 0.0, 0, None);
        s.exited = true;
        s.exit_code = Some(1);
        t.scan(2.0);
        let span = &t.spans[1];
        assert_eq!((span.cpu_user_ms, span.cpu_kernel_ms), (50.0, 5.0));
        assert_eq!((span.peak_rss_bytes, span.io_bytes, span.exit_code), (900, 70, Some(1)));
    }

    #[test]
    fn inherited_io_is_not_counted_twice() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/make", 2);
        t.source.start(300, 200, "/bin/cc", 3);
        t.source.get(300).io_bytes = Some(1000);
        t.source.get(200).io_bytes = Some(5);
        t.scan(1.0);
        // make collects cc, and its counter jumps.
        t.source.processes.remove(&300);
        t.source.get(200).io_bytes = Some(1008);
        t.scan(2.0);
        // The shell collects make, including everything make had collected.
        t.source.processes.remove(&200);
        t.source.get(ROOT_PID).io_bytes = Some(1012);
        t.scan(3.0);
        let io: Vec<u64> = t.spans.iter().map(|s| s.io_bytes).collect();
        assert_eq!(io, [4, 8, 1000]);
    }

    #[test]
    fn io_of_a_parent_that_died_along_with_its_child_is_kept() {
        let mut t = tree();
        t.source.start(200, ROOT_PID, "/bin/make", 2);
        t.source.start(300, 200, "/bin/cc", 3);
        t.source.get(300).io_bytes = Some(1000);
        t.source.get(200).io_bytes = Some(5);
        t.scan(1.0);
        t.source.processes.remove(&300);
        t.source.processes.remove(&200);
        t.source.get(ROOT_PID).io_bytes = Some(1010);
        t.scan(2.0);
        let io: Vec<u64> = t.spans.iter().map(|s| s.io_bytes).collect();
        // The 1000 bytes reached the shell through make without being seen there.
        assert_eq!(io, [5, 5, 1000]);
    }
}
