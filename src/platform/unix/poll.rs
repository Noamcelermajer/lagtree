//! Waiting for file descriptors in a way that can be interrupted.

use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Ends all waits on the matching [`StopSignal`] when it is dropped.
pub(super) struct Stopper {
    _closes_on_drop: UnixStream,
}

#[derive(Clone)]
pub(super) struct StopSignal(Arc<UnixStream>);

pub(super) fn stop_pair() -> io::Result<(Stopper, StopSignal)> {
    let (ours, theirs) = UnixStream::pair()?;
    Ok((Stopper { _closes_on_drop: ours }, StopSignal(Arc::new(theirs))))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Interest {
    Read,
    Write,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    /// The descriptor can be used without blocking, or reports an error when used.
    Ready,
    Stopped,
    TimedOut,
}

/// Block until `fd` is ready, the stop signal fires or the time is up. Stopping wins.
fn wait(
    fd: BorrowedFd<'_>,
    interest: Interest,
    stop: &StopSignal,
    deadline: Option<Instant>,
) -> io::Result<Wake> {
    loop {
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        match system_wait(fd.as_raw_fd(), interest, stop.0.as_raw_fd(), left) {
            Ok((_, true)) => return Ok(Wake::Stopped),
            Ok((true, _)) => return Ok(Wake::Ready),
            Ok(_) if left.is_some_and(|l| l.is_zero()) => return Ok(Wake::TimedOut),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

/// One wait for `fd` and `stop`, returning which of them is ready.
fn system_wait(
    fd: RawFd,
    interest: Interest,
    stop: RawFd,
    timeout: Option<Duration>,
) -> io::Result<(bool, bool)> {
    // `poll` on macOS does not work with terminals. `select` does, but is limited to small
    // descriptor numbers.
    #[cfg(target_os = "macos")]
    if (0..libc::FD_SETSIZE as RawFd).contains(&fd)
        && (0..libc::FD_SETSIZE as RawFd).contains(&stop)
    {
        return with_select(fd, interest, stop, timeout);
    }
    with_poll(fd, interest, stop, timeout)
}

fn with_poll(
    fd: RawFd,
    interest: Interest,
    stop: RawFd,
    timeout: Option<Duration>,
) -> io::Result<(bool, bool)> {
    let events = match interest {
        Interest::Read => libc::POLLIN,
        Interest::Write => libc::POLLOUT,
    };
    let mut fds = [
        libc::pollfd { fd, events, revents: 0 },
        libc::pollfd { fd: stop, events: libc::POLLIN, revents: 0 },
    ];
    // Rounded up, so that a short rest does not turn into a busy loop.
    let timeout = timeout.map_or(-1, |t| {
        libc::c_int::try_from(t.as_nanos().div_ceil(1_000_000)).unwrap_or(libc::c_int::MAX)
    });
    // SAFETY: the array is valid for its length.
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // Errors and hangups count as ready: using the descriptor reports them.
    Ok((fds[0].revents != 0, fds[1].revents != 0))
}

#[cfg(target_os = "macos")]
fn with_select(
    fd: RawFd,
    interest: Interest,
    stop: RawFd,
    timeout: Option<Duration>,
) -> io::Result<(bool, bool)> {
    let mut time = timeout.map(|t| {
        let t = t.min(Duration::from_secs(3600));
        libc::timeval {
            tv_sec: t.as_secs() as libc::time_t,
            tv_usec: t.subsec_nanos().div_ceil(1000).min(999_999) as libc::suseconds_t,
        }
    });
    // SAFETY: an all-zero set is empty, the caller checked both numbers against
    // FD_SETSIZE, and all pointers refer to live locals.
    unsafe {
        let mut reads: libc::fd_set = std::mem::zeroed();
        let mut writes: libc::fd_set = std::mem::zeroed();
        libc::FD_SET(stop, &mut reads);
        match interest {
            Interest::Read => libc::FD_SET(fd, &mut reads),
            Interest::Write => libc::FD_SET(fd, &mut writes),
        }
        let result = libc::select(
            fd.max(stop) + 1,
            &mut reads,
            &mut writes,
            std::ptr::null_mut(),
            time.as_mut().map_or(std::ptr::null_mut(), |t| t),
        );
        if result < 0 {
            return Err(io::Error::last_os_error());
        }
        let ready =
            libc::FD_ISSET(fd, &reads) && interest == Interest::Read || libc::FD_ISSET(fd, &writes);
        Ok((ready, libc::FD_ISSET(stop, &reads)))
    }
}

/// Read what is available. `None` at the end of the stream or when asked to stop.
pub(super) fn read_some(mut from: &File, buf: &mut [u8], stop: &StopSignal) -> Option<usize> {
    loop {
        match wait(from.as_fd(), Interest::Read, stop, None) {
            Ok(Wake::Ready) => {}
            _ => return None,
        }
        match from.read(buf) {
            Ok(0) => return None,
            Ok(n) => return Some(n),
            Err(e) if is_transient(&e) => {}
            // Linux reports EIO once the other side of a PTY is closed.
            Err(_) => return None,
        }
    }
}

/// Read without waiting. `None` if there is nothing (left) to read.
pub(super) fn read_available(mut from: &File, buf: &mut [u8], stop: &StopSignal) -> Option<usize> {
    loop {
        let (fd, stop) = (from.as_raw_fd(), stop.0.as_raw_fd());
        match system_wait(fd, Interest::Read, stop, Some(Duration::ZERO)) {
            Ok((true, _)) => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            _ => return None,
        }
        match from.read(buf) {
            Ok(0) => return None,
            Ok(n) => return Some(n),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// Write everything to a non-blocking descriptor. Gives up when asked to stop, or if the
/// other side accepts nothing for the time of `patience`.
pub(super) fn write_all(
    mut to: &File,
    mut bytes: &[u8],
    stop: &StopSignal,
    patience: Option<Duration>,
) -> io::Result<()> {
    while !bytes.is_empty() {
        match to.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let deadline = patience.map(|p| Instant::now() + p);
                match wait(to.as_fd(), Interest::Write, stop, deadline)? {
                    Wake::Ready => {}
                    Wake::Stopped => return Err(io::ErrorKind::Interrupted.into()),
                    Wake::TimedOut => return Err(io::ErrorKind::TimedOut.into()),
                }
            }
            Err(e) if is_transient(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn is_transient(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock)
}

#[cfg(test)]
mod tests {
    use super::super::tests::no_other_run;
    use super::*;
    use std::os::fd::OwnedFd;

    fn socket_files() -> (File, File) {
        let (a, b) = UnixStream::pair().unwrap();
        a.set_nonblocking(true).unwrap();
        (File::from(OwnedFd::from(a)), File::from(OwnedFd::from(b)))
    }

    #[test]
    fn reads_until_the_end() {
        let _quiet = no_other_run();
        let (a, mut b) = socket_files();
        let (_stopper, stop) = stop_pair().unwrap();
        let mut buf = [0u8; 16];
        b.write_all(b"hello").unwrap();
        assert_eq!(read_some(&a, &mut buf, &stop), Some(5));
        drop(b);
        assert_eq!(read_some(&a, &mut buf, &stop), None);
    }

    #[test]
    fn stopping_ends_a_blocked_read() {
        let _quiet = no_other_run();
        let (a, _b) = socket_files();
        let (stopper, stop) = stop_pair().unwrap();
        let reader = std::thread::spawn(move || read_some(&a, &mut [0u8; 16], &stop));
        std::thread::sleep(Duration::from_millis(20));
        drop(stopper);
        assert_eq!(reader.join().unwrap(), None);
    }

    #[test]
    fn stopping_wins_over_available_data() {
        let _quiet = no_other_run();
        let (a, mut b) = socket_files();
        let (stopper, stop) = stop_pair().unwrap();
        b.write_all(b"more").unwrap();
        drop(stopper);
        let mut buf = [0u8; 16];
        assert_eq!(read_some(&a, &mut buf, &stop), None);
        assert_eq!(read_available(&a, &mut buf, &stop), Some(4), "but nothing is lost");
        assert_eq!(read_available(&a, &mut buf, &stop), None);
    }

    #[test]
    fn writes_give_up_when_nobody_reads() {
        let _quiet = no_other_run();
        let (a, _b) = socket_files();
        let (stopper, stop) = stop_pair().unwrap();
        let lots = vec![b'x'; 16 * 1024 * 1024];
        let patience = Some(Duration::from_millis(20));
        let error = write_all(&a, &lots, &stop, patience).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        drop(stopper);
        let error = write_all(&a, &lots, &stop, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    }
}
