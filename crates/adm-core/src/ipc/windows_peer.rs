//! A bounded best-effort process-token observation, not verified peer identity.
//! Pipe PID queries and OpenProcess are not an atomic connection binding.
use super::windows_identity::Identity;
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::{CompareObjectHandles, HANDLE, WAIT_TIMEOUT};
use windows_sys::Win32::Security::TOKEN_QUERY;
use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
use windows_sys::Win32::System::Threading::{
    OpenProcess, OpenProcessToken, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// Keeps the observed process object and the connection handle alive. It conveys
/// no peer-verification, authentication, or application-dispatch capability.
pub(super) struct ServerObservation<'a> {
    _pipe: &'a OwnedHandle,
    _process: OwnedHandle,
    pid: u32,
}

/// A process observation retained by a connection-borrowing exchange; not a
/// proof that the original PID-to-process lookup was atomic.
pub(super) struct RetainedServer {
    process: OwnedHandle,
    pid: u32,
}

impl ServerObservation<'_> {
    pub(super) fn retain(self) -> RetainedServer {
        RetainedServer {
            process: self._process,
            pid: self.pid,
        }
    }
}

impl RetainedServer {
    pub(super) fn recheck(
        &self,
        pipe: &OwnedHandle,
        supervisor_child: Option<&OwnedHandle>,
        deadline: Instant,
    ) -> io::Result<()> {
        deadline_check(deadline)?;
        alive(&self.process)?;
        if server_pid(pipe)? != self.pid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "server process changed",
            ));
        }
        if let Some(expected) = supervisor_child {
            // SAFETY: both process handles are retained for the call.
            if unsafe {
                CompareObjectHandles(self.process.as_raw_handle(), expected.as_raw_handle())
            } == 0
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "supervisor child mismatch",
                ));
            }
        }
        let expected = Identity::current()?;
        let mut raw_token: HANDLE = ptr::null_mut();
        // SAFETY: retained process and token output pointer are valid.
        if unsafe { OpenProcessToken(self.process.as_raw_handle(), TOKEN_QUERY, &mut raw_token) }
            == 0
            || raw_token.is_null()
        {
            return Err(io::Error::other("server token unavailable"));
        }
        // SAFETY: successful OpenProcessToken returned an owned handle.
        let token = unsafe { OwnedHandle::from_raw_handle(raw_token) };
        if !expected.matches(&Identity::from_primary_token(&token)?) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "server identity mismatch",
            ));
        }
        alive(&self.process)?;
        if server_pid(pipe)? != self.pid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "server process changed",
            ));
        }
        deadline_check(deadline)
    }
}

fn deadline_check(deadline: Instant) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "identity deadline"));
    }
    if remaining > Duration::from_secs(super::AUTH_TIMEOUT_SECS) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "identity deadline too long",
        ));
    }
    Ok(())
}

fn server_pid(pipe: &OwnedHandle) -> io::Result<u32> {
    let mut pid = 0;
    // SAFETY: pipe and output pointer are live for the call.
    if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 || pid == 0 {
        return Err(io::Error::other("server process unavailable"));
    }
    Ok(pid)
}

fn alive(process: &OwnedHandle) -> io::Result<()> {
    // SAFETY: process is an owned handle opened with SYNCHRONIZE.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } != WAIT_TIMEOUT {
        return Err(io::Error::other("server process unavailable"));
    }
    Ok(())
}

pub(super) fn observe_server(
    pipe: &OwnedHandle,
    deadline: Instant,
) -> io::Result<ServerObservation<'_>> {
    deadline_check(deadline)?;
    let expected = Identity::current()?;
    deadline_check(deadline)?;
    let pid = server_pid(pipe)?;
    // SAFETY: PID is OS-derived and the returned handle is non-inheritable.
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::other("server process unavailable"));
    }
    // SAFETY: successful OpenProcess returns an owned real handle.
    let process = unsafe { OwnedHandle::from_raw_handle(raw) };
    alive(&process)?;
    deadline_check(deadline)?;
    let mut raw_token: HANDLE = ptr::null_mut();
    // SAFETY: process handle is live and raw_token is a valid out parameter.
    if unsafe { OpenProcessToken(process.as_raw_handle(), TOKEN_QUERY, &mut raw_token) } == 0
        || raw_token.is_null()
    {
        return Err(io::Error::other("server token unavailable"));
    }
    // SAFETY: successful OpenProcessToken returns an owned handle.
    let token = unsafe { OwnedHandle::from_raw_handle(raw_token) };
    let observed = Identity::from_primary_token(&token)?;
    deadline_check(deadline)?;
    alive(&process)?;
    if !expected.matches(&observed) || server_pid(pipe)? != pid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "server identity mismatch",
        ));
    }
    alive(&process)?;
    deadline_check(deadline)?;
    // The checks cannot rule out exit/PID reuse before OpenProcess; keep this
    // result explicitly observational and never promote it to a verified peer.
    Ok(ServerObservation {
        _pipe: pipe,
        _process: process,
        pid,
    })
}
