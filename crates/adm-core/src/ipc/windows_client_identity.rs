//! Connection-token inspection bound to a live Core ownership capability.
use super::windows_identity::Identity;
use std::{
    io,
    marker::PhantomData,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    rc::Rc,
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::{GetLastError, ERROR_NO_TOKEN, HANDLE};
use windows_sys::Win32::Security::{RevertToSelf, TOKEN_QUERY};
use windows_sys::Win32::System::Pipes::ImpersonateNamedPipeClient;
use windows_sys::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};

/// Borrowing the actual Core owner ties authority to its storage, pipe and
/// generation lifetime. No public constructor, Clone or serialization exists.
pub(super) struct CoreExecutionContext<'owner> {
    _owner: &'owner super::CoreIpcOwnership,
}

impl<'owner> CoreExecutionContext<'owner> {
    pub(super) fn from_live_owner(owner: &'owner super::CoreIpcOwnership) -> io::Result<Self> {
        if !owner.discovery_prerequisites() {
            return Err(io::Error::other("Core ownership unavailable"));
        }
        Ok(Self { _owner: owner })
    }

    pub(super) fn owns_pipe(&self, pipe: &super::windows_pipe_owner::PipeOwner) -> bool {
        self._owner.discovery_prerequisites()
            && self
                ._owner
                .pipe
                .as_ref()
                .is_some_and(|owned| std::ptr::eq(owned, pipe))
    }
}

struct Restore {
    active: bool,
    // A restoration guard must remain on the same thread.
    _not_send_or_sync: PhantomData<Rc<()>>,
}

fn must_fail_fast(revert_result: i32) -> bool {
    revert_result == 0
}

impl Restore {
    fn restore(&mut self) {
        if self.active {
            // SAFETY: this guard exists only after successful impersonation.
            if must_fail_fast(unsafe { RevertToSelf() }) {
                // WO58 authorizes this non-returning action solely for failure
                // to restore after this process's own pipe impersonation. The
                // capability is derived from the live Core owner.
                std::process::abort();
            }
            self.active = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_restoration_selects_terminal_branch() {
        assert!(must_fail_fast(0));
        assert!(!must_fail_fast(1));
    }
}

impl Drop for Restore {
    fn drop(&mut self) {
        self.restore();
    }
}

fn ensure_no_thread_token() -> io::Result<()> {
    let mut raw: HANDLE = ptr::null_mut();
    // SAFETY: current-thread pseudo-handle and output pointer are valid.
    if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut raw) } != 0 {
        if !raw.is_null() {
            // SAFETY: a successful call returned an owned token handle.
            drop(unsafe { OwnedHandle::from_raw_handle(raw) });
        }
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected thread token",
        ));
    }
    if unsafe { GetLastError() } != ERROR_NO_TOKEN {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "thread context unavailable",
        ));
    }
    Ok(())
}

/// Inspect the actual last-read pipe context. The caller must exclusively hold
/// the slot across the relevant read and this synchronous call.
pub(super) fn inspect(
    _core: &CoreExecutionContext<'_>,
    pipe: &OwnedHandle,
    deadline: Instant,
) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() || remaining > Duration::from_secs(super::AUTH_TIMEOUT_SECS) {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "identity deadline"));
    }
    let expected = Identity::current()?;
    ensure_no_thread_token()?;
    if Instant::now() >= deadline {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "identity deadline"));
    }
    // SAFETY: caller provides the actual accepted, exclusively borrowed pipe.
    if unsafe { ImpersonateNamedPipeClient(pipe.as_raw_handle()) } == 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "impersonation failed",
        ));
    }
    let mut restore = Restore {
        active: true,
        _not_send_or_sync: PhantomData,
    };
    let result = (|| {
        let mut raw: HANDLE = ptr::null_mut();
        // SAFETY: query only the current thread token, using process context for access checks.
        if unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, 1, &mut raw) } == 0
            || raw.is_null()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "client token unavailable",
            ));
        }
        // SAFETY: a successful call returned an owned token handle.
        let token = unsafe { OwnedHandle::from_raw_handle(raw) };
        let observed = Identity::from_identification_token(&token)?;
        if !expected.matches(&observed) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "client identity mismatch",
            ));
        }
        Ok(())
    })();
    // No verification result can escape until this succeeds; Drop covers unwinding.
    restore.restore();
    if Instant::now() >= deadline {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "identity deadline"));
    }
    #[cfg(test)]
    if result.is_ok() && std::env::var_os("ADM_WO123_F21_FAIL_SECOND_RECHECK").is_some() {
        static CHECKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        if CHECKS.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            eprintln!("WO123-F2.1 stage=simulated_client_recheck_failure");
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "simulated client recheck failure",
            ));
        }
    }
    result
}
