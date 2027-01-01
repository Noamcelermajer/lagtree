//! Owned Win32 handles.

use std::io;

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, SetHandleInformation, DUPLICATE_SAME_ACCESS, HANDLE,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, TRUE,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// Closes the handle on drop. Never holds a null or invalid handle.
pub(super) struct OwnedHandle(HANDLE);

// SAFETY: kernel handles are process-wide and may be used from any thread.
unsafe impl Send for OwnedHandle {}
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    /// Take ownership of a handle returned by a Win32 call. On failure the thread's
    /// last error is returned, so call this right after the API call.
    pub fn new(h: HANDLE) -> io::Result<Self> {
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(h))
        }
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }

    pub fn set_inheritable(&self, yes: bool) -> io::Result<()> {
        let flags = if yes { HANDLE_FLAG_INHERIT } else { 0 };
        // SAFETY: `self.0` is a valid handle owned by this object.
        check(unsafe { SetHandleInformation(self.0, HANDLE_FLAG_INHERIT, flags) })
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is owned and closed exactly once.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Turn a Win32 `BOOL` result into an `io::Result`.
pub(super) fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Another handle for the same object, which a child can inherit.
pub(super) fn inheritable_copy(of: HANDLE) -> io::Result<OwnedHandle> {
    let mut copy: HANDLE = std::ptr::null_mut();
    // SAFETY: the out-pointer is valid, and a bad handle only makes the call fail.
    check(unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(me, of, me, &mut copy, 0, TRUE, DUPLICATE_SAME_ACCESS)
    })?;
    OwnedHandle::new(copy)
}

/// An anonymous pipe as `(read, write)`. Neither end is inheritable.
pub(super) fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();
    // SAFETY: both out-pointers are valid; null attributes mean "not inheritable".
    check(unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 64 * 1024) })?;
    Ok((OwnedHandle::new(read)?, OwnedHandle::new(write)?))
}
