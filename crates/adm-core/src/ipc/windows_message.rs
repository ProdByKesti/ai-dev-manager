//! One owned overlapped framed transfer. Its owner must retain the pipe and
//! this allocation until `pending` becomes false, including after cancellation.
use super::{frame_length, MAX_FRAME, MESSAGE_TIMEOUT_SECS};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr,
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::{
    GetLastError, ERROR_BROKEN_PIPE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NOT_FOUND,
    ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PIPE_NOT_CONNECTED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Read,
    Write,
}

pub(super) struct MessageIo {
    pub(super) overlapped: OVERLAPPED,
    pub(super) event: OwnedHandle,
    buffer: Vec<u8>,
    offset: usize,
    target: usize,
    direction: Direction,
    deadline: Instant,
    pub(super) pending: bool,
    #[cfg(test)]
    pub(super) native_pending_observed: bool,
    cancelled: bool,
    server_admission: bool,
}

impl MessageIo {
    pub(super) fn read_deadline(&self) -> Option<Instant> {
        (self.direction == Direction::Read).then_some(self.deadline)
    }
    fn new(direction: Direction, body: &[u8], deadline: Instant) -> io::Result<Box<Self>> {
        if direction == Direction::Write && (body.is_empty() || body.len() > MAX_FRAME) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid frame length",
            ));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || left > Duration::from_secs(MESSAGE_TIMEOUT_SECS) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid message deadline",
            ));
        }
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateEventW returned a new non-inheritable owned handle.
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut buffer = vec![
            0;
            if direction == Direction::Read {
                4
            } else {
                body.len() + 4
            }
        ];
        let target = if direction == Direction::Read {
            4
        } else {
            buffer[..4].copy_from_slice(&(body.len() as u32).to_be_bytes());
            buffer[4..].copy_from_slice(body);
            buffer.len()
        };
        let mut op = Box::new(Self {
            overlapped: OVERLAPPED::default(),
            event,
            buffer,
            offset: 0,
            target,
            direction,
            deadline,
            pending: false,
            #[cfg(test)]
            native_pending_observed: false,
            cancelled: false,
            server_admission: false,
        });
        op.overlapped.hEvent = op.event.as_raw_handle();
        Ok(op)
    }

    pub(super) fn read(deadline: Instant) -> io::Result<Box<Self>> {
        Self::new(Direction::Read, &[], deadline)
    }
    pub(super) fn write(body: &[u8], deadline: Instant) -> io::Result<Box<Self>> {
        Self::new(Direction::Write, body, deadline)
    }

    /// Test-only raw wire fragments for negative framing against a real server.
    #[cfg(test)]
    pub(super) fn test_raw_write(bytes: &[u8], deadline: Instant) -> io::Result<Box<Self>> {
        if bytes.is_empty() || bytes.len() > MAX_FRAME + 4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid test fragment",
            ));
        }
        let mut operation = Self::write(&[0], deadline)?;
        operation.buffer = bytes.to_vec();
        operation.target = bytes.len();
        operation.server_admission = true;
        Ok(operation)
    }

    /// Server reads acquire the terminal gate for each overlapped submission.
    pub(super) fn read_with_server_admission(deadline: Instant) -> io::Result<Box<Self>> {
        let mut operation = Self::read(deadline)?;
        operation.server_admission = true;
        Ok(operation)
    }

    /// Server writes acquire the terminal gate only across each overlapped
    /// submission, never while waiting for completion.
    pub(super) fn write_with_server_admission(
        body: &[u8],
        deadline: Instant,
    ) -> io::Result<Box<Self>> {
        let mut operation = Self::write(body, deadline)?;
        operation.server_admission = true;
        Ok(operation)
    }

    /// Cancellation is not completion; caller must retain this operation and handle.
    /// # Safety
    /// The handle must be the one used to start the operation and must stay live
    /// together with this allocation until completion is established.
    pub(super) unsafe fn cancel(&mut self, handle: &OwnedHandle) -> io::Result<()> {
        self.cancelled = true;
        if self.pending && unsafe { CancelIoEx(handle.as_raw_handle(), &self.overlapped) } == 0 {
            let error = unsafe { GetLastError() };
            if error != ERROR_NOT_FOUND {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
        }
        #[cfg(test)]
        if self.pending && self.server_admission {
            eprintln!("WO123-F3 cancel=requested-io");
        }
        Ok(())
    }

    /// Drive one frame using one absolute deadline. An error with pending=true
    /// requires the caller to retain and drain this operation, never reuse it.
    /// # Safety
    /// The caller must retain this allocation and the same handle while pending.
    pub(super) unsafe fn drive(&mut self, handle: &OwnedHandle) -> io::Result<Option<Vec<u8>>> {
        loop {
            if self.server_admission && super::windows_pipe_owner::admission_guard().is_err() {
                unsafe { self.cancel(handle) }?;
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "terminal admission closed",
                ));
            }
            if self.cancelled || Instant::now() >= self.deadline {
                unsafe { self.cancel(handle) }?;
                return Err(io::Error::new(io::ErrorKind::TimedOut, "message deadline"));
            }
            if !self.pending {
                // Do not admit fresh server I/O once terminal closure wins.
                let _admission = if self.server_admission {
                    Some(super::windows_pipe_owner::admission_guard()?)
                } else {
                    None
                };
                // SAFETY: no I/O refers to this OVERLAPPED or buffer at this point.
                if unsafe { ResetEvent(self.event.as_raw_handle()) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                self.overlapped = OVERLAPPED::default();
                self.overlapped.hEvent = self.event.as_raw_handle();
                let count = (self.target - self.offset) as u32;
                // SAFETY: buffer and OVERLAPPED remain in the owned allocation until completion.
                let ok = unsafe {
                    match self.direction {
                        Direction::Read => ReadFile(
                            handle.as_raw_handle(),
                            self.buffer.as_mut_ptr().add(self.offset),
                            count,
                            ptr::null_mut(),
                            &mut self.overlapped,
                        ),
                        Direction::Write => WriteFile(
                            handle.as_raw_handle(),
                            self.buffer.as_ptr().add(self.offset),
                            count,
                            ptr::null_mut(),
                            &mut self.overlapped,
                        ),
                    }
                };
                if ok == 0 {
                    let error = unsafe { GetLastError() };
                    if error != ERROR_IO_PENDING {
                        return Err(io::Error::from_raw_os_error(error as i32));
                    }
                    #[cfg(test)]
                    {
                        self.native_pending_observed = true;
                    }
                }
                self.pending = true;
                #[cfg(test)]
                if self.server_admission {
                    eprintln!("WO123-F31 io=submitted");
                }
                #[cfg(test)]
                if ok == 0 && self.server_admission {
                    eprintln!(
                        "WO123-F3 pending={}",
                        match self.direction {
                            Direction::Read => "read",
                            Direction::Write => "write",
                        }
                    );
                }
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                continue;
            }
            let ms = left
                .as_nanos()
                .div_ceil(1_000_000)
                .min(u128::from(u32::MAX - 1)) as u32;
            // The shutdown reader can revoke admission while this operation is pending.
            // Wake periodically to request cancellation; retain the operation until completion.
            let wait_ms = if self.server_admission {
                ms.min(50)
            } else {
                ms
            };
            let wait = unsafe { WaitForSingleObject(self.event.as_raw_handle(), wait_ms) };
            if Instant::now() >= self.deadline || wait == WAIT_TIMEOUT {
                continue;
            }
            if wait != WAIT_OBJECT_0 {
                let error = io::Error::last_os_error();
                let _ = unsafe { self.cancel(handle) };
                return Err(error);
            }
            let transferred = match unsafe { self.completion(handle) }? {
                Some(n) => n,
                None => continue,
            };
            if transferred == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pipe closed"));
            }
            if transferred > self.target - self.offset {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid transfer count",
                ));
            }
            self.offset += transferred;
            if self.offset == self.target {
                if self.direction == Direction::Read && self.target == 4 {
                    let len =
                        frame_length(self.buffer[..4].try_into().unwrap()).ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidData, "invalid frame length")
                        })?;
                    self.target = 4 + len;
                    // The preceding header I/O has completed, so resizing cannot move a live kernel buffer.
                    self.buffer.resize(self.target, 0);
                } else {
                    return Ok(Some(if self.direction == Direction::Read {
                        self.buffer[4..self.target].to_vec()
                    } else {
                        Vec::new()
                    }));
                }
            }
        }
    }

    /// Only known terminal results release buffer ownership. Unknown results stay pending.
    /// # Safety
    /// The handle and operation must be the pair used to initiate the I/O.
    pub(super) unsafe fn completion(&mut self, handle: &OwnedHandle) -> io::Result<Option<usize>> {
        if !self.pending {
            return Err(io::Error::other("no pending message I/O"));
        }
        let mut count = 0u32;
        let ok =
            unsafe { GetOverlappedResult(handle.as_raw_handle(), &self.overlapped, &mut count, 0) };
        if ok != 0 {
            self.pending = false;
            #[cfg(test)]
            if self.server_admission {
                eprintln!("WO123-F3 io=completed");
            }
            return Ok(Some(count as usize));
        }
        let error = unsafe { GetLastError() };
        if error == ERROR_IO_INCOMPLETE {
            return Ok(None);
        }
        if matches!(
            error,
            ERROR_OPERATION_ABORTED | ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED
        ) {
            self.pending = false;
            #[cfg(test)]
            if self.server_admission {
                eprintln!("WO123-F3 io=completed error={error}");
            }
        }
        Err(io::Error::from_raw_os_error(error as i32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_lengths_and_expired_deadlines_are_rejected() {
        assert!(MessageIo::write(&[], Instant::now() + Duration::from_secs(1)).is_err());
        assert!(MessageIo::write(
            &vec![0; MAX_FRAME + 1],
            Instant::now() + Duration::from_secs(1)
        )
        .is_err());
        assert!(MessageIo::read(Instant::now()).is_err());
        assert!(MessageIo::write(
            b"a",
            Instant::now() + Duration::from_secs(MESSAGE_TIMEOUT_SECS + 2)
        )
        .is_err());
    }
}
