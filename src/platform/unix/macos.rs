//! Process sampling through `libproc`.

use std::ffi::{c_char, c_int, c_void};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::mem::{size_of, MaybeUninit};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::parse::parse_procargs2;
use super::tree::{Description, ProcessSource, Sample};
use crate::model::CaptureMethod;

pub(super) const CAPTURE_METHOD: CaptureMethod = CaptureMethod::MacosLibprocPoll;

/// `PROC_FLAG_EXEC` in `sys/proc_info.h`: the process called exec since it was forked.
const PROC_FLAG_EXEC: u32 = 0x4000;
/// More PIDs than macOS allows to exist.
const MAX_PIDS: usize = 128 * 1024;

pub(super) struct System {
    /// Process group of the command if it has one of its own.
    group: Option<libc::pid_t>,
    ms_per_tick: f64,
    /// Start of the run in microseconds since the epoch.
    start_us: f64,
    pids: Vec<libc::pid_t>,
    args: Vec<u8>,
}

impl System {
    /// Call before the command is spawned.
    pub fn prepare() -> Self {
        Self {
            group: None,
            ms_per_tick: ms_per_mach_tick(),
            start_us: 0.0,
            pids: vec![0; 256],
            args: vec![0; max_args_size()],
        }
    }

    /// Call once the command runs. `start` is the moment the run began.
    pub fn set_root(&mut self, root_pid: u32, start: Instant, own_session: bool) {
        self.group = libc::pid_t::try_from(root_pid).ok().filter(|_| own_session);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        self.start_us = now.saturating_sub(start.elapsed()).as_secs_f64() * 1e6;
    }

    /// Run a `proc_list*pids` call and append the PIDs it delivers.
    fn list(&mut self, out: &mut Vec<u32>, query: impl Fn(*mut c_void, c_int)) {
        loop {
            self.pids.fill(0);
            let size = self.pids.len() * size_of::<libc::pid_t>();
            query(self.pids.as_mut_ptr().cast(), size as c_int);
            if self.pids.last() == Some(&0) || self.pids.len() >= MAX_PIDS {
                break;
            }
            let more = self.pids.len() * 4;
            self.pids.resize(more, 0);
        }
        // Whether these calls return a number of bytes or of PIDs has changed between
        // versions. Unused entries stay 0, so the buffer alone is enough.
        out.extend(self.pids.iter().filter_map(|&pid| u32::try_from(pid).ok()).filter(|&p| p > 0));
    }

    fn arguments(&mut self, pid: c_int) -> Option<Vec<String>> {
        let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size = self.args.len();
        // SAFETY: the kernel writes at most `size` bytes and stores how many it wrote.
        let result = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                name.len() as libc::c_uint,
                self.args.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 {
            return None;
        }
        parse_procargs2(self.args.get(..size)?)
    }
}

/// # Safety
///
/// `T` must be the plain C struct that belongs to `flavor`.
unsafe fn pid_info<T: Copy>(pid: c_int, flavor: c_int) -> io::Result<T> {
    let mut info = MaybeUninit::<T>::zeroed();
    let size = size_of::<T>() as c_int;
    // SAFETY: the buffer is writable for `size` bytes.
    let written = unsafe { libc::proc_pidinfo(pid, flavor, 0, info.as_mut_ptr().cast(), size) };
    if written != size {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: completely written, and zeroed before that.
    Ok(unsafe { info.assume_init() })
}

fn resource_usage(pid: c_int) -> Option<libc::rusage_info_v2> {
    let mut info = MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: the buffer is the struct that belongs to this flavor.
    let result =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast()) };
    // SAFETY: plain numbers, valid even if only zeroed.
    (result == 0).then(|| unsafe { info.assume_init() })
}

fn executable_path(pid: c_int) -> Option<String> {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is writable for the given length.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let path = buf.get(..usize::try_from(len).ok()?)?;
    Some(String::from_utf8_lossy(path).into_owned())
}

/// A value that changes when a process starts another program.
fn image(program: [u8; 16], comm: &str, flags: u32) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    (program, comm, flags & PROC_FLAG_EXEC).hash(&mut hasher);
    Some(hasher.finish())
}

fn c_string(chars: &[c_char]) -> String {
    let bytes: Vec<u8> = chars.iter().map(|&c| c as u8).take_while(|&b| b != 0).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

impl ProcessSource for System {
    const IO_INCLUDES_REAPED: bool = false;
    const KNOWS_PEAK_RSS: bool = false;

    fn sample(&mut self, pid: u32, last: Option<&Sample>) -> Option<Sample> {
        let pid = c_int::try_from(pid).ok()?;
        // SAFETY: struct and flavor belong together. Zombies are not found.
        let info = unsafe { pid_info::<libc::proc_taskallinfo>(pid, libc::PROC_PIDTASKALLINFO) };
        let libc::proc_taskallinfo { pbsd, ptinfo } = match info {
            Ok(info) => info,
            Err(e) => return sample_without_counters(pid, last, is_refusal(&e)),
        };
        let usage = resource_usage(pid);
        let comm = c_string(&pbsd.pbi_comm);
        let start_us = pbsd.pbi_start_tvsec * 1_000_000 + pbsd.pbi_start_tvusec;
        // A process that gave up other privileges: its start was unknown until now.
        let unverified = last.is_some_and(|l| l.start_token == 0);
        Some(Sample {
            ppid: pbsd.pbi_ppid,
            start_token: if unverified { 0 } else { start_us },
            start_ms: Some((start_us as f64 - self.start_us) / 1000.0),
            image: usage.and_then(|u| image(u.ri_uuid, &comm, pbsd.pbi_flags)),
            comm,
            exited: pbsd.pbi_status == libc::SZOMB,
            exit_code: None,
            cpu_user_ms: ptinfo.pti_total_user as f64 * self.ms_per_tick,
            cpu_kernel_ms: ptinfo.pti_total_system as f64 * self.ms_per_tick,
            rss_bytes: ptinfo.pti_resident_size,
            io_bytes: usage.map(|u| u.ri_diskio_bytesread.saturating_add(u.ri_diskio_byteswritten)),
            faults: 0,
            threads: 1,
            refused: false,
        })
    }

    fn describe(&mut self, pid: u32) -> Description {
        let Ok(pid) = c_int::try_from(pid) else { return Description::default() };
        Description {
            exe_path: executable_path(pid).unwrap_or_default(),
            args: self.arguments(pid).unwrap_or_default(),
        }
    }

    fn children(&mut self, pid: u32, _threads: u32, out: &mut Vec<u32>) {
        let Ok(pid) = libc::pid_t::try_from(pid) else { return };
        // SAFETY: the buffer is writable for `size` bytes.
        self.list(out, |buf, size| unsafe {
            libc::proc_listchildpids(pid, buf, size);
        });
    }

    fn orphans(&mut self, out: &mut Vec<u32>) {
        // Orphans go to launchd. Only the process group still gives away where they came
        // from, and in pipe mode the command shares that with lagtree and its neighbours.
        let Some(group) = self.group else { return };
        // SAFETY: the buffer is writable for `size` bytes.
        self.list(out, |buf, size| unsafe {
            libc::proc_listpgrppids(group, buf, size);
        });
    }
}

/// Only processes of other users are kept secret. Anything else is wrong with our own ones,
/// above all that they exit.
fn is_refusal(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::EPERM)
}

/// What is known about processes of other users, such as `sudo`: no counters, and no start
/// time either, so for these a recycled PID would go unnoticed. Our own processes end up
/// here as well while they exit, but then the counters were not `refused`.
fn sample_without_counters(pid: c_int, last: Option<&Sample>, refused: bool) -> Option<Sample> {
    // SAFETY: struct and flavor belong together.
    let info = unsafe { pid_info::<libc::proc_bsdshortinfo>(pid, libc::PROC_PIDT_SHORTBSDINFO) };
    let info = info.ok()?;
    let comm = c_string(&info.pbsi_comm);
    let image = match last {
        Some(last) if last.comm == comm => last.image,
        _ => image([0; 16], &comm, info.pbsi_flags),
    };
    Some(Sample {
        ppid: info.pbsi_ppid,
        start_token: last.map_or(0, |l| l.start_token),
        image,
        comm,
        exited: info.pbsi_status == libc::SZOMB,
        threads: 1,
        refused,
        ..Sample::default()
    })
}

/// CPU times of other processes are reported in units of the Mach clock: 1 ns on Intel,
/// 125/3 ns on Apple Silicon.
#[allow(deprecated)] // libc points to another crate for two numbers
fn ms_per_mach_tick() -> f64 {
    let mut translated: c_int = 0;
    let mut size = size_of::<c_int>();
    // SAFETY: writes at most one int. The name does not exist on Intel.
    unsafe {
        libc::sysctlbyname(
            c"sysctl.proc_translated".as_ptr(),
            (&raw mut translated).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        );
    }
    let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: fills in the struct.
    let result = unsafe { libc::mach_timebase_info(&mut info) };
    let ns = if translated == 1 {
        // Rosetta tells Intel programs 1/1, but the kernel's numbers stay native.
        125.0 / 3.0
    } else if result == 0 && info.denom != 0 {
        f64::from(info.numer) / f64::from(info.denom)
    } else {
        1.0
    };
    ns / 1e6
}

/// Size of the largest possible argument area (`kern.argmax`).
fn max_args_size() -> usize {
    let mut name = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let mut value: c_int = 0;
    let mut size = size_of::<c_int>();
    // SAFETY: writes at most one int.
    let result = unsafe {
        libc::sysctl(
            name.as_mut_ptr(),
            name.len() as libc::c_uint,
            (&raw mut value).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    usize::try_from(value).ok().filter(|&v| result == 0 && v > 0).unwrap_or(1024 * 1024)
}
