//! Process sampling through `/proc`.

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Read;
use std::path::Path;
use std::time::{Duration, Instant};

use super::parse::{
    exit_code, parse_children, parse_io, parse_peak_rss, parse_stat, split_cmdline, Stat,
    MAX_COMMAND_LINE,
};
use super::tree::{Description, ProcessSource, Sample};
use crate::model::CaptureMethod;

pub(super) const CAPTURE_METHOD: CaptureMethod = CaptureMethod::LinuxProcfsPoll;

/// Everything else in `/proc` that is read here is far smaller.
const MAX_FILE: usize = 1024 * 1024;

pub(super) struct System {
    own_pid: u32,
    root_pid: u32,
    /// Children that lagtree already had before the run, e.g. left over from an earlier one.
    unrelated: HashSet<u32>,
    ms_per_tick: f64,
    /// Start of the run in ms since boot.
    start_boot_ms: f64,
    /// Children by parent, rebuilt for every scan if the kernel cannot list them.
    by_parent: Option<HashMap<u32, Vec<u32>>>,
    buf: Vec<u8>,
    path: String,
    _subreaper: Subreaper,
}

impl System {
    /// Call before the command is spawned.
    pub fn prepare() -> Self {
        let own_pid = std::process::id();
        // The kernel only has these files with CONFIG_PROC_CHILDREN.
        let lists_children =
            Path::new(&format!("/proc/{own_pid}/task/{own_pid}/children")).exists();
        // SAFETY: plain query.
        let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        let mut this = Self {
            own_pid,
            root_pid: 0,
            unrelated: HashSet::new(),
            ms_per_tick: 1000.0
                / if ticks_per_second > 0 { ticks_per_second as f64 } else { 100.0 },
            start_boot_ms: 0.0,
            by_parent: (!lists_children).then(HashMap::new),
            buf: Vec::with_capacity(8 * 1024),
            path: String::new(),
            _subreaper: Subreaper::enable(),
        };
        let mut children = Vec::new();
        this.begin_scan();
        this.orphans(&mut children);
        this.unrelated.extend(children);
        this
    }

    /// Call once the command runs. `start` is the moment the run began.
    pub fn set_root(&mut self, root_pid: u32, start: Instant, _own_session: bool) {
        self.root_pid = root_pid;
        let since_boot = clock(libc::CLOCK_BOOTTIME).saturating_sub(start.elapsed());
        self.start_boot_ms = since_boot.as_secs_f64() * 1000.0;
    }

    /// Read `/proc/<pid>/<name>` into `self.buf`.
    fn read(&mut self, pid: u32, name: &str, max: usize) -> Option<()> {
        self.path.clear();
        write!(self.path, "/proc/{pid}/{name}").ok()?;
        self.buf.clear();
        let mut file = File::open(&self.path).ok()?;
        // These files have no size, so plain reads until the end are the cheapest way.
        let mut chunk = [0u8; 4096];
        while self.buf.len() < max {
            match file.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // The process is gone.
                Err(_) => return None,
            }
        }
        Some(())
    }

    fn read_stat(&mut self, pid: u32) -> Option<Stat> {
        self.read(pid, "stat", MAX_FILE)?;
        parse_stat(&self.buf)
    }

    fn list_children(&mut self, pid: u32, threads: u32, out: &mut Vec<u32>) {
        if let Some(by_parent) = &self.by_parent {
            out.extend(by_parent.get(&pid).into_iter().flatten());
            return;
        }
        // Each thread has its own list of the children it started.
        if threads <= 1 {
            if self.read(pid, &format!("task/{pid}/children"), MAX_FILE).is_some() {
                parse_children(&self.buf, out);
            }
            return;
        }
        for tid in numeric_entries(&format!("/proc/{pid}/task")) {
            if self.read(pid, &format!("task/{tid}/children"), MAX_FILE).is_some() {
                parse_children(&self.buf, out);
            }
        }
    }
}

fn numeric_entries(dir: &str) -> Vec<u32> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    entries.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
}

/// A value that changes when a process starts another program.
fn image(stat: &Stat) -> Option<u64> {
    match stat.start_code {
        // No address space: in the middle of an exec, or exiting.
        0 => None,
        // Hidden because the process belongs to someone else.
        1 => {
            let mut hasher = DefaultHasher::new();
            stat.comm.hash(&mut hasher);
            Some(hasher.finish())
        }
        // Both addresses are randomised by every exec and copied by a fork.
        code => Some(code.rotate_left(17) ^ stat.start_stack),
    }
}

impl ProcessSource for System {
    /// `wait_task_zombie` in the kernel adds the counters of the child to the parent.
    const IO_INCLUDES_REAPED: bool = true;
    const KNOWS_PEAK_RSS: bool = true;

    fn begin_scan(&mut self) {
        if self.by_parent.is_none() {
            return;
        }
        let mut by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
        for pid in numeric_entries("/proc") {
            if let Some(stat) = self.read_stat(pid) {
                by_parent.entry(stat.ppid).or_default().push(pid);
            }
        }
        self.by_parent = Some(by_parent);
    }

    fn sample(&mut self, pid: u32, last: Option<&Sample>) -> Option<Sample> {
        let stat = self.read_stat(pid)?;
        let image = image(&stat);
        // The first thread may end before the others; the process then looks like a
        // zombie that still has threads.
        let exited = matches!(stat.state, b'Z' | b'X' | b'x') && stat.threads <= 1;

        let io_bytes = self.read(pid, "io", MAX_FILE).and_then(|()| parse_io(&self.buf));
        // `status` is the most expensive file, and the peak only moves with page faults.
        let unchanged = last.filter(|l| l.faults == stat.faults && l.image == image);
        let rss_bytes = match unchanged {
            _ if exited => 0,
            Some(last) => last.rss_bytes,
            None => {
                let status = self.read(pid, "status", MAX_FILE);
                status.and_then(|()| parse_peak_rss(&self.buf)).unwrap_or(0)
            }
        };
        // Processes of other users always show an exit status of 0. The same permission
        // is needed to read `io`.
        let exit_code = stat.exit_status.filter(|_| exited && io_bytes.is_some()).map(exit_code);
        // The start time is rounded down to a clock tick.
        let latest_start = (stat.start_ticks + 1) as f64 * self.ms_per_tick;
        Some(Sample {
            ppid: stat.ppid,
            start_token: stat.start_ticks,
            start_ms: Some(latest_start - self.start_boot_ms),
            image,
            comm: stat.comm,
            exited,
            exit_code,
            cpu_user_ms: stat.user_ticks as f64 * self.ms_per_tick,
            cpu_kernel_ms: stat.kernel_ticks as f64 * self.ms_per_tick,
            rss_bytes,
            io_bytes,
            faults: stat.faults,
            threads: stat.threads,
            refused: false,
        })
    }

    fn describe(&mut self, pid: u32) -> Description {
        let exe = fs::read_link(format!("/proc/{pid}/exe"))
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let args = match self.read(pid, "cmdline", MAX_COMMAND_LINE + 1) {
            Some(()) => split_cmdline(&self.buf),
            None => Vec::new(),
        };
        // Added by the kernel when the file was replaced, e.g. by a package upgrade.
        let exe_path = exe.strip_suffix(" (deleted)").unwrap_or(&exe).to_string();
        Description { exe_path, args }
    }

    fn children(&mut self, pid: u32, threads: u32, out: &mut Vec<u32>) {
        self.list_children(pid, threads, out);
    }

    fn orphans(&mut self, out: &mut Vec<u32>) {
        // As the subreaper, lagtree becomes the parent of every orphan in the tree. It
        // starts no other processes during a run.
        let first = out.len();
        self.list_children(self.own_pid, u32::MAX, out);
        let (root, unrelated) = (self.root_pid, &self.unrelated);
        let mut index = 0;
        out.retain(|pid| {
            index += 1;
            index <= first || (*pid != root && !unrelated.contains(pid))
        });
    }

    fn reap(&mut self, pid: u32, sample: &Sample) -> Option<i32> {
        if sample.ppid != self.own_pid || pid == self.root_pid {
            return None;
        }
        let pid = libc::pid_t::try_from(pid).ok()?;
        let mut status = 0;
        // SAFETY: waits for exactly this child, which nobody else waits for.
        let done = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        (done == pid).then(|| exit_code(status))
    }
}

/// Lets orphaned descendants become children of lagtree instead of init. Otherwise a
/// daemon that detaches within milliseconds would never be seen.
struct Subreaper {
    previous: libc::c_int,
}

impl Subreaper {
    fn enable() -> Self {
        let mut previous: libc::c_int = 1;
        // SAFETY: the option writes one int to the given address.
        let known = unsafe { libc::prctl(libc::PR_GET_CHILD_SUBREAPER, &raw mut previous) } == 0;
        set_subreaper(1);
        // If the query failed there is nothing to restore.
        Self { previous: if known { previous } else { 1 } }
    }
}

impl Drop for Subreaper {
    fn drop(&mut self) {
        set_subreaper(self.previous);
    }
}

fn set_subreaper(value: libc::c_int) {
    let value = libc::c_ulong::from(value != 0);
    // SAFETY: takes plain numbers. It fails harmlessly on kernels before 3.4.
    unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, value) };
}

fn clock(id: libc::clockid_t) -> Duration {
    super::read_clock(id).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::tests::no_other_run;
    use super::*;

    /// Few kernels are built without the lists of children, so this path is rarely used.
    #[test]
    fn children_are_found_with_and_without_lists_of_the_kernel() {
        let _quiet = no_other_run();
        // SAFETY: plain query.
        let parent = unsafe { libc::getppid() } as u32;
        let mut system = System::prepare();
        // The parent is not visible if it lives outside of the container.
        let has_lists = system.by_parent.is_none() && parent != 0;
        for by_parent in has_lists.then_some(None).into_iter().chain([Some(HashMap::new())]) {
            system.by_parent = by_parent;
            system.begin_scan();
            let mut found = Vec::new();
            system.children(parent, u32::MAX, &mut found);
            assert!(found.contains(&system.own_pid), "{found:?}");
        }
    }
}
