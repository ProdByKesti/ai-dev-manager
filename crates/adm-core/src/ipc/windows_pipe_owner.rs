//! Pipe-name anchor and bounded, unauthenticated connection-slot lifecycle.
//!
//! The anchor remains owned for the lifetime of every borrowed application slot.
//! This is not client authentication and does not isolate processes running with
//! the same unrestricted Windows identity.

use sha2::{Digest, Sha256};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr;
use std::time::{Duration, Instant};
use std::{
    cell::{Cell, RefCell},
    io,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};
use windows_sys::Win32::Foundation::{
    GetLastError, LocalFree, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NOT_FOUND,
    ERROR_OPERATION_ABORTED, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows_sys::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
    GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_WAIT,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, WaitForSingleObject,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

// Protected DACL: only the object owner receives access; no inherited ACEs.
// The owner is explicitly bound to the validated primary process TokenUser.
// This does not attest a logon session, executable identity or remote-client denial.
const OWNER_ONLY_SDDL: &str = "D:P(A;;GA;;;OW)";
const PIPE_PREFIX: &str = r"\\.\pipe\adm-core-";

struct Descriptor(PSECURITY_DESCRIPTOR);

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: The pointer came from the successful SDDL conversion, and is
        // owned exclusively by this value until LocalFree is called once.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(test)]
static TEST_SERIAL: Mutex<()> = Mutex::new(());
#[cfg(test)]
pub(super) fn test_serial() -> std::sync::MutexGuard<'static, ()> {
    TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

// Four owners bound anchors and at most sixteen server slots process-wide.
// A reservation stays charged while any of its kernel operations is unresolved.
const MAX_SERVER_OWNERS: usize = 4;
static SERVER_OWNERS: AtomicUsize = AtomicUsize::new(0);
static RETAINED_SERVERS: Mutex<Vec<RetainedServer>> = Mutex::new(Vec::new());

// Four client connections process-wide, including operations retained after owner drop.
const MAX_CLIENT_CONNECTIONS: usize = 4;
static CLIENT_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);
static RETAINED_CLIENTS: Mutex<Vec<RetainedClient>> = Mutex::new(Vec::new());

struct ClientReservation;
impl ClientReservation {
    fn acquire() -> io::Result<Self> {
        let closed = TERMINAL_ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(io::Error::other("terminal admission closed"));
        }
        CLIENT_CONNECTIONS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_CLIENT_CONNECTIONS).then_some(count + 1)
            })
            .map_err(|_| io::Error::new(io::ErrorKind::WouldBlock, "client capacity exhausted"))?;
        Ok(Self)
    }
}
impl Drop for ClientReservation {
    fn drop(&mut self) {
        CLIENT_CONNECTIONS.fetch_sub(1, Ordering::AcqRel);
    }
}
struct RetainedClient {
    entries: Vec<RetiredAccept>,
}
// SAFETY: the boxed OVERLAPPED and buffer allocations remain at stable addresses,
// handles stay live, and registry access is serialized by RETAINED_CLIENTS.
unsafe impl Send for RetainedClient {}

// This gate is terminal: production code has no reopen operation. Reservations
// are counted while holding it, so in-progress acquisitions remain visible.
static TERMINAL_ADMISSION: Mutex<bool> = Mutex::new(false);

/// Close process-wide admission and return outstanding owner/connection charges.
/// Call again to poll; retained operations are drained without assuming completion.
pub(super) fn close_admission() {
    {
        let mut closed = TERMINAL_ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
        *closed = true;
    }
    #[cfg(test)]
    eprintln!("WO123-F31 admission=closed");
}

pub(super) fn admission_closed() -> bool {
    *TERMINAL_ADMISSION.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn terminal_shutdown() -> usize {
    close_admission();
    drain_retained_servers();
    drain_retained_clients();
    SERVER_OWNERS.load(Ordering::Acquire) + global_client_count()
}

struct OwnerReservation;
impl OwnerReservation {
    fn acquire() -> io::Result<Self> {
        let closed = TERMINAL_ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(io::Error::other("terminal admission closed"));
        }
        SERVER_OWNERS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < MAX_SERVER_OWNERS).then_some(count + 1)
            })
            .map_err(|_| {
                io::Error::new(io::ErrorKind::WouldBlock, "server owner capacity exhausted")
            })?;
        Ok(Self)
    }
}
impl Drop for OwnerReservation {
    fn drop(&mut self) {
        SERVER_OWNERS.fetch_sub(1, Ordering::AcqRel);
    }
}

struct RetainedServer {
    entries: Vec<RetiredAccept>,
    _reservation: OwnerReservation,
}
// SAFETY: boxed OVERLAPPED storage and buffers never move, and all access after
// transfer is serialized by RETAINED_SERVERS. The original handles stay owned.
unsafe impl Send for RetainedServer {}

fn unresolved(entry: &RetiredAccept) -> bool {
    let wait = unsafe { WaitForSingleObject(entry.operation.event().as_raw_handle(), 0) };
    if wait != WAIT_OBJECT_0 {
        return true;
    }
    let mut count = 0;
    let ok = unsafe {
        GetOverlappedResult(
            entry.handle.as_raw_handle(),
            entry.operation.overlapped(),
            &mut count,
            0,
        )
    };
    let error = if ok == 0 {
        unsafe { GetLastError() }
    } else {
        0
    };
    let message_closed = matches!(&entry.operation, RetiredOperation::Message(_))
        && matches!(
            error,
            windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE
                | windows_sys::Win32::Foundation::ERROR_NO_DATA
                | windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED
        );
    !(ok != 0 || error == ERROR_OPERATION_ABORTED || message_closed)
}

/// Poll globally retained server operations; unknown completion remains owned.
/// The result is the number of owner batches that still prevent clean shutdown.
pub(super) fn drain_retained_servers() -> usize {
    let mut batches = RETAINED_SERVERS.lock().unwrap_or_else(|e| e.into_inner());
    batches.retain_mut(|batch| {
        batch.entries.retain(unresolved);
        !batch.entries.is_empty()
    });
    batches.len()
}

pub(super) fn drain_retained_clients() -> usize {
    let mut batches = RETAINED_CLIENTS.lock().unwrap_or_else(|e| e.into_inner());
    batches.retain_mut(|batch| {
        batch.entries.retain(unresolved);
        !batch.entries.is_empty()
    });
    batches.len()
}

fn global_client_count() -> usize {
    CLIENT_CONNECTIONS.load(Ordering::Acquire)
}

/// A separate anchor stays live while any borrowed instance exists.
pub(super) struct PipeOwner {
    _handle: OwnedHandle,
    _anchor_client: OwnedHandle,
    reservation: Option<OwnerReservation>,
    name: Vec<u16>,
    instances: Cell<usize>,
    stopping: Cell<bool>,
    retired: RefCell<Vec<RetiredAccept>>,
    generation: Option<([u8; 32], [u8; 32], [u8; 32])>,
}

struct RetiredAccept {
    handle: OwnedHandle,
    operation: RetiredOperation,
    cancel_error: Option<i32>,
    client_reservation: Option<ClientReservation>,
}

enum RetiredOperation {
    Accept(Box<PendingAccept>),
    Message(Box<super::windows_message::MessageIo>),
}
impl RetiredOperation {
    fn event(&self) -> &OwnedHandle {
        match self {
            Self::Accept(op) => &op.event,
            Self::Message(op) => &op.event,
        }
    }
    fn overlapped(&self) -> &OVERLAPPED {
        match self {
            Self::Accept(op) => &op.overlapped,
            Self::Message(op) => &op.overlapped,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct DrainStatus {
    pub(super) live_slots: usize,
    pub(super) pending: usize,
    pub(super) cancellation_errors: usize,
    pub(super) query_errors: usize,
    pub(super) global_unresolved: usize,
}

impl DrainStatus {
    pub(super) fn complete(&self) -> bool {
        self.live_slots == 0 && self.pending == 0 && self.global_unresolved == 0
    }
}

/// One unconnected instance; borrowing prevents the anchor from being dropped first.
pub(super) struct PipeInstance<'a> {
    handle: Option<OwnedHandle>,
    owner: &'a PipeOwner,
    state: SlotState,
    pending: Option<Box<PendingAccept>>,
    message: Option<Box<super::windows_message::MessageIo>>,
    identity_read_deadline: Option<Instant>,
    identity_read_digest: Option<[u8; 32]>,
}

/// A checked identity borrows the exact slot and cannot authorize dispatch.
pub(super) struct VerifiedClient<'slot, 'owner> {
    _slot: &'slot mut PipeInstance<'owner>,
    first_frame_digest: [u8; 32],
    deadline: Instant,
}

impl Drop for VerifiedClient<'_, '_> {
    fn drop(&mut self) {
        // A failed or abandoned exchange must not leave the connection reusable.
        self._slot.identity_read_deadline = None;
        self._slot.identity_read_digest = None;
        self._slot.state = SlotState::Retired;
    }
}

/// One connection-bound identity and completed mutual-authentication exchange.
pub(super) struct ServerKeyAuthenticated<'slot, 'owner, 'publication, 'resource> {
    _verified: VerifiedClient<'slot, 'owner>,
    _publication: &'publication super::windows_discovery::PublishedDiscovery<'resource>,
    _crypto: super::auth_exchange::CryptoComplete,
}

impl<'slot, 'owner> VerifiedClient<'slot, 'owner> {
    /// Only available with the actual slot verification guard and the exact
    /// test publication that holds this slot's pipe owner and generation.
    pub(super) fn authenticate<'publication, 'resource>(
        mut self,
        core: &super::windows_client_identity::CoreExecutionContext,
        published: &'publication super::windows_discovery::PublishedDiscovery<'resource>,
        hello: &[u8],
    ) -> io::Result<ServerKeyAuthenticated<'slot, 'owner, 'publication, 'resource>> {
        let digest: [u8; 32] = Sha256::digest(hello).into();
        if digest != self.first_frame_digest
            || !published.owns_pipe(self._slot.owner)
            || !core.owns_pipe(self._slot.owner)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "authentication binding mismatch",
            ));
        }
        #[cfg(test)]
        eprintln!("WO123-F2 stage=server_hello");
        let (challenge, pending) = super::auth_exchange::ServerAwaitClient::start(
            published.generation.key(),
            published.binding,
            hello,
            self.deadline,
        )?;
        self._slot.begin_write_frame(&challenge, self.deadline)?;
        self._slot
            .drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete challenge"))?;
        self._slot.begin_read_frame(self.deadline)?;
        let proof = self
            ._slot
            .drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete proof"))?;
        let read_deadline = self
            ._slot
            .identity_read_deadline
            .take()
            .ok_or_else(|| io::Error::other("missing proof read"))?;
        let read_digest = self
            ._slot
            .identity_read_digest
            .take()
            .ok_or_else(|| io::Error::other("missing proof binding"))?;
        let proof_digest: [u8; 32] = Sha256::digest(&proof).into();
        if read_digest != proof_digest {
            return Err(io::Error::other("proof binding mismatch"));
        }
        // The peer's thread context may differ from that of the initial read.
        super::windows_client_identity::inspect(
            core,
            self._slot.handle.as_ref().unwrap(),
            self.deadline.min(read_deadline),
        )?;
        #[cfg(test)]
        eprintln!("WO123-F2 stage=server_verify_proof");
        let (finish, complete) = with_open_admission(|| pending.receive(&proof))?;
        self._slot.begin_write_frame(&finish, self.deadline)?;
        self._slot
            .drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete finish"))?;
        Ok(ServerKeyAuthenticated {
            _verified: self,
            _publication: published,
            _crypto: complete,
        })
    }
}

/// Serialize the authorization decision with terminal admission closure. The
/// closure must not perform blocking I/O or call terminal_shutdown recursively.
pub(super) fn admission_guard() -> io::Result<std::sync::MutexGuard<'static, bool>> {
    let closed = TERMINAL_ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
    if *closed {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "terminal admission closed",
        ));
    }
    Ok(closed)
}

fn with_open_admission<T>(operation: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let _admission = admission_guard()?;
    operation()
}

impl ServerKeyAuthenticated<'_, '_, '_, '_> {
    /// A single-use authorization: only the bounded typed ping can be dispatched.
    fn respond_to_ping(
        mut self,
        core: &super::windows_client_identity::CoreExecutionContext<'_>,
    ) -> io::Result<()> {
        let deadline = self._verified.deadline;
        let slot = &mut self._verified._slot;
        with_open_admission(|| Ok(()))?;
        if !core.owns_pipe(slot.owner) || !self._publication.owns_pipe(slot.owner) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Core ownership mismatch",
            ));
        }
        slot.begin_read_frame(deadline)?;
        let frame = slot
            .drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete request"))?;
        let read_deadline = slot
            .identity_read_deadline
            .take()
            .ok_or_else(|| io::Error::other("missing request read"))?;
        let read_digest = slot
            .identity_read_digest
            .take()
            .ok_or_else(|| io::Error::other("missing request binding"))?;
        let actual_digest: [u8; 32] = Sha256::digest(&frame).into();
        if read_digest != actual_digest {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "request binding mismatch",
            ));
        }
        super::windows_client_identity::inspect(
            core,
            slot.handle.as_ref().unwrap(),
            deadline.min(read_deadline),
        )?;
        let response = with_open_admission(|| {
            if Instant::now() >= deadline
                || slot.owner.stopping.get()
                || !core.owns_pipe(slot.owner)
                || !self._publication.owns_pipe(slot.owner)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "authorization expired",
                ));
            }
            let request = super::authorize_ping(&frame)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "request rejected"))?;
            #[cfg(test)]
            eprintln!("WO123-F2 stage=application_dispatch_entry");
            let response = super::dispatch_authorized_ping(request);
            serde_json::to_vec(&response).map_err(|_| io::Error::other("response encoding failed"))
        })?;
        with_open_admission(|| Ok(()))?;
        slot.begin_write_frame(&response, deadline)?;
        slot.drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete response"))?;
        #[cfg(test)]
        eprintln!("WO126 stage=response_written");
        // The authenticated connection and publication stay borrowed until the
        // client confirms its response recheck, or this bounded read fails.
        slot.begin_read_frame(deadline)?;
        let completion = slot
            .drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete completion"))?;
        let completion_deadline = slot
            .identity_read_deadline
            .take()
            .ok_or_else(|| io::Error::other("missing completion read"))?;
        let completion_digest = slot
            .identity_read_digest
            .take()
            .ok_or_else(|| io::Error::other("missing completion binding"))?;
        let actual_digest: [u8; 32] = Sha256::digest(&completion).into();
        if completion_digest != actual_digest {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "completion binding mismatch",
            ));
        }
        super::windows_client_identity::inspect(
            core,
            slot.handle.as_ref().unwrap(),
            deadline.min(completion_deadline),
        )?;
        let ack = with_open_admission(|| {
            if Instant::now() >= deadline
                || slot.owner.stopping.get()
                || !core.owns_pipe(slot.owner)
                || !self._publication.owns_pipe(slot.owner)
                || completion != self._crypto.completion(&frame, &response)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "completion rejected",
                ));
            }
            Ok(self._crypto.completion_ack(&frame, &response))
        })?;
        slot.begin_write_frame(&ack, deadline)?;
        slot.drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete completion acknowledgement"))?;
        // Keep the connection alive until the client has had an opportunity to
        // consume the acknowledgement and closes, still within the same deadline.
        slot.begin_read_frame(deadline)?;
        match slot.drive_frame() {
            Err(error)
                if error.kind() == io::ErrorKind::UnexpectedEof
                    || matches!(error.raw_os_error(), Some(109 | 232 | 233)) => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected data after completion",
                ))
            }
        }
        with_open_admission(|| Ok(()))?;
        #[cfg(test)]
        eprintln!("WO126 stage=completion_accepted");
        Ok(())
    }
}

/// One bounded connection. All borrowed guards unwind before the Core owner can
/// finish, and a pending overlapped operation is retained by PipeInstance::drop.
pub(super) fn serve_accepted(
    core: &super::windows_client_identity::CoreExecutionContext<'_>,
    published: &super::windows_discovery::PublishedDiscovery<'_>,
    slot: &mut PipeInstance<'_>,
    deadline: Instant,
) -> io::Result<()> {
    with_open_admission(|| Ok(()))?;
    if !core.owns_pipe(slot.owner) || !published.owns_pipe(slot.owner) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Core ownership mismatch",
        ));
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() || remaining > Duration::from_secs(super::AUTH_TIMEOUT_SECS) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid connection deadline",
        ));
    }
    if slot.state != SlotState::Connected {
        return Err(io::Error::other("connection unavailable"));
    }
    #[cfg(test)]
    eprintln!("WO123-F2 stage=server_connection");
    slot.begin_read_frame(deadline)?;
    let hello = slot
        .drive_frame()?
        .ok_or_else(|| io::Error::other("incomplete hello"))?;
    let verified = slot.verify_client(core, deadline)?;
    let authenticated = verified.authenticate(core, published, &hello)?;
    authenticated.respond_to_ping(core)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotState {
    Available,
    Disconnected,
    Pending,
    Connected,
    Disconnecting,
    Retired,
}

struct PendingAccept {
    overlapped: OVERLAPPED,
    event: OwnedHandle,
    cancelled: bool,
}

impl PendingAccept {
    fn new() -> io::Result<Box<Self>> {
        // SAFETY: unnamed manual-reset, initially nonsignaled, non-inheritable event.
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful CreateEventW returns an owned handle.
        let event = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut operation = Box::new(Self {
            overlapped: OVERLAPPED::default(),
            event,
            cancelled: false,
        });
        operation.overlapped.hEvent = operation.event.as_raw_handle();
        Ok(operation)
    }
}

impl<'owner> PipeInstance<'owner> {
    /// Begin acceptance. A connected slot is not authenticated or authorized.
    pub(super) fn begin_accept(&mut self) -> io::Result<()> {
        self.identity_read_deadline = None;
        self.identity_read_digest = None;
        if self.owner.stopping.get() {
            return Err(io::Error::other("pipe stopping"));
        }
        if !matches!(self.state, SlotState::Available | SlotState::Disconnected) {
            return Err(io::Error::other("slot unavailable"));
        }
        // Hold the gate through the nonblocking overlapped submission; terminal
        // closure cannot pass between admission and ConnectNamedPipe.
        let closed = TERMINAL_ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(io::Error::other("terminal admission closed"));
        }
        let mut operation = PendingAccept::new()?;
        let handle = self.handle.as_ref().expect("live slot");
        // SAFETY: handle and heap-allocated OVERLAPPED/event remain alive until completion.
        let result = unsafe { ConnectNamedPipe(handle.as_raw_handle(), &mut operation.overlapped) };
        if result != 0 {
            self.state = SlotState::Connected;
            return Ok(());
        }
        let error = unsafe { GetLastError() };
        match error {
            ERROR_PIPE_CONNECTED => {
                self.state = SlotState::Connected;
                Ok(())
            }
            ERROR_IO_PENDING => {
                self.pending = Some(operation);
                self.state = SlotState::Pending;
                #[cfg(test)]
                eprintln!("WO123-F3 pending=accept");
                Ok(())
            }
            _ => {
                self.state = SlotState::Retired;
                Err(io::Error::from_raw_os_error(error as i32))
            }
        }
    }

    /// Nonblocking readiness poll for the already armed service listener.
    pub(super) fn poll_accept_ready(&mut self) -> io::Result<bool> {
        match self.state {
            SlotState::Connected => Ok(true),
            SlotState::Pending => self.poll_completion(),
            _ => Err(io::Error::other("listener unavailable")),
        }
    }

    /// Wait against one absolute deadline; timeout requests cancellation but does not
    /// imply that the kernel has finished with the operation or its memory.
    pub(super) fn wait_accept(&mut self, deadline: Instant) -> io::Result<bool> {
        if self.owner.stopping.get() {
            if self.state == SlotState::Pending {
                self.cancel_accept()?;
            }
            if self.state == SlotState::Connected {
                self.disconnect()?;
            }
            return Err(io::Error::other("pipe stopping"));
        }
        if self.state == SlotState::Connected {
            if Instant::now() >= deadline {
                self.disconnect()?;
                return Err(io::Error::new(io::ErrorKind::TimedOut, "accept deadline"));
            }
            return Ok(true);
        }
        if self.state != SlotState::Pending {
            return Err(io::Error::other("no pending accept"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining > Duration::from_secs(super::AUTH_TIMEOUT_SECS) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "accept deadline too long",
            ));
        }
        if remaining.is_zero() {
            return self.cancel_timeout();
        }
        let millis = remaining
            .as_nanos()
            .div_ceil(1_000_000)
            .min(u128::from(u32::MAX - 1)) as u32;
        let wait = unsafe {
            WaitForSingleObject(self.pending.as_ref().unwrap().event.as_raw_handle(), millis)
        };
        if Instant::now() >= deadline || wait == WAIT_TIMEOUT {
            return self.cancel_timeout();
        }
        if wait == WAIT_OBJECT_0 {
            return self.finish_pending();
        }
        let error = io::Error::last_os_error();
        let _ = self.cancel_accept();
        Err(error)
    }

    fn cancel_timeout(&mut self) -> io::Result<bool> {
        self.cancel_accept()?;
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "accept cancellation pending",
        ))
    }

    /// Cancellation is a request; the slot remains pending until polled complete.
    pub(super) fn cancel_accept(&mut self) -> io::Result<()> {
        if self.state != SlotState::Pending {
            return Err(io::Error::other("no pending accept"));
        }
        let op = self.pending.as_mut().expect("pending slot");
        op.cancelled = true;
        // SAFETY: handle and operation remain owned through completion.
        if unsafe {
            CancelIoEx(
                self.handle.as_ref().unwrap().as_raw_handle(),
                &op.overlapped,
            )
        } == 0
        {
            let error = unsafe { GetLastError() };
            if error != ERROR_NOT_FOUND {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
        }
        #[cfg(test)]
        eprintln!("WO123-F3 cancel=requested-accept");
        Ok(())
    }

    /// Poll completion after timeout; false means cancellation has not completed.
    pub(super) fn poll_completion(&mut self) -> io::Result<bool> {
        if self.state != SlotState::Pending {
            return Err(io::Error::other("no pending accept"));
        }
        let wait =
            unsafe { WaitForSingleObject(self.pending.as_ref().unwrap().event.as_raw_handle(), 0) };
        if wait == WAIT_TIMEOUT {
            return Ok(false);
        }
        if wait != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        self.finish_pending()
    }

    fn finish_pending(&mut self) -> io::Result<bool> {
        let op = self.pending.as_ref().expect("pending slot");
        let mut count = 0u32;
        // SAFETY: signaled event belongs to the live OVERLAPPED and pipe handle.
        let ok = unsafe {
            GetOverlappedResult(
                self.handle.as_ref().unwrap().as_raw_handle(),
                &op.overlapped,
                &mut count,
                0,
            )
        };
        let error = if ok == 0 {
            unsafe { GetLastError() }
        } else {
            0
        };
        if error == ERROR_IO_INCOMPLETE {
            return Ok(false);
        }
        // Unknown query outcomes do not prove completion. Retain all resources.
        if ok == 0 && error != ERROR_OPERATION_ABORTED {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        let cancelled = op.cancelled;
        self.pending.take();
        if ok != 0 && !cancelled && !self.owner.stopping.get() {
            self.state = SlotState::Connected;
            return Ok(true);
        }
        if ok != 0 && (cancelled || self.owner.stopping.get()) {
            self.state = SlotState::Disconnecting;
            // SAFETY: the acceptance is complete and this slot owns its pipe.
            if unsafe { DisconnectNamedPipe(self.handle.as_ref().unwrap().as_raw_handle()) } == 0 {
                self.state = SlotState::Retired;
                return Err(io::Error::last_os_error());
            }
            self.state = SlotState::Retired;
            return Ok(false);
        }
        if error == ERROR_OPERATION_ABORTED && cancelled {
            // A cancellation can race a client open; do not assume the pipe is reusable.
            self.state = SlotState::Retired;
            return Ok(false);
        }
        self.state = SlotState::Retired;
        Err(io::Error::from_raw_os_error(error as i32))
    }

    pub(super) fn disconnect(&mut self) -> io::Result<()> {
        self.identity_read_deadline = None;
        self.identity_read_digest = None;
        if self.state != SlotState::Connected || self.message.is_some() {
            return Err(io::Error::other("slot not connected"));
        }
        self.state = SlotState::Disconnecting;
        // SAFETY: no pending operation remains and the connection is owned by this slot.
        if unsafe { DisconnectNamedPipe(self.handle.as_ref().unwrap().as_raw_handle()) } == 0 {
            self.state = SlotState::Retired;
            return Err(io::Error::last_os_error());
        }
        self.state = SlotState::Disconnected;
        Ok(())
    }

    pub(super) fn begin_read_frame(&mut self, deadline: Instant) -> io::Result<()> {
        self.message_start(super::windows_message::MessageIo::read_with_server_admission(deadline)?)
    }

    pub(super) fn begin_write_frame(&mut self, body: &[u8], deadline: Instant) -> io::Result<()> {
        self.message_start(
            super::windows_message::MessageIo::write_with_server_admission(body, deadline)?,
        )
    }

    fn message_start(&mut self, message: Box<super::windows_message::MessageIo>) -> io::Result<()> {
        if self.owner.stopping.get() || self.state != SlotState::Connected || self.message.is_some()
        {
            return Err(io::Error::other("connection unavailable"));
        }
        self.message = Some(message);
        self.identity_read_deadline = None;
        self.identity_read_digest = None;
        Ok(())
    }

    /// Returns only untrusted frame bytes; it never invokes application dispatch.
    pub(super) fn drive_frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        let op = self
            .message
            .as_mut()
            .ok_or_else(|| io::Error::other("no message"))?;
        if self.owner.stopping.get() {
            unsafe { op.cancel(self.handle.as_ref().unwrap()) }?;
            self.state = SlotState::Retired;
            return Err(io::Error::other("pipe stopping"));
        }
        let read_deadline = op.read_deadline();
        let result = unsafe { op.drive(self.handle.as_ref().unwrap()) };
        match &result {
            Ok(Some(frame)) => {
                self.identity_read_deadline = read_deadline;
                self.identity_read_digest = read_deadline.map(|_| Sha256::digest(frame).into());
                self.message.take();
            }
            Err(_) => {
                self.identity_read_deadline = None;
                self.identity_read_digest = None;
                self.state = SlotState::Retired;
                if !op.pending {
                    self.message.take();
                }
            }
            Ok(None) => {}
        }
        result
    }

    /// Cancellation is not completion; a pending frame must be polled or drained.
    pub(super) fn cancel_frame(&mut self) -> io::Result<()> {
        self.identity_read_deadline = None;
        self.identity_read_digest = None;
        let op = self
            .message
            .as_mut()
            .ok_or_else(|| io::Error::other("no message"))?;
        self.state = SlotState::Retired;
        unsafe { op.cancel(self.handle.as_ref().unwrap()) }
    }

    pub(super) fn poll_frame_cleanup(&mut self) -> io::Result<bool> {
        self.identity_read_deadline = None;
        self.identity_read_digest = None;
        self.state = SlotState::Retired;
        let op = self
            .message
            .as_mut()
            .ok_or_else(|| io::Error::other("no message"))?;
        if !op.pending {
            self.message.take();
            return Ok(true);
        }
        let wait = unsafe { WaitForSingleObject(op.event.as_raw_handle(), 0) };
        if wait == WAIT_TIMEOUT {
            return Ok(false);
        }
        if wait != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        let result = unsafe { op.completion(self.handle.as_ref().unwrap()) };
        if !op.pending {
            self.message.take();
            return Ok(true);
        }
        match result {
            Ok(_) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Require authority derived from the owner of this exact live pipe.
    pub(super) fn verify_client<'slot>(
        &'slot mut self,
        core: &super::windows_client_identity::CoreExecutionContext,
        deadline: Instant,
    ) -> io::Result<VerifiedClient<'slot, 'owner>> {
        if !core.owns_pipe(self.owner) {
            self.identity_read_deadline = None;
            self.identity_read_digest = None;
            self.state = SlotState::Retired;
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "Core ownership mismatch",
            ));
        }
        self.verify_client_with(deadline, |handle, deadline| {
            super::windows_client_identity::inspect(core, handle, deadline)
        })
    }

    fn verify_client_with<'slot>(
        &'slot mut self,
        deadline: Instant,
        inspect: impl FnOnce(&OwnedHandle, Instant) -> io::Result<()>,
    ) -> io::Result<VerifiedClient<'slot, 'owner>> {
        if self.owner.stopping.get() || self.state != SlotState::Connected || self.message.is_some()
        {
            self.identity_read_deadline = None;
            self.identity_read_digest = None;
            return Err(io::Error::other("connection unavailable"));
        }
        let read_deadline = self
            .identity_read_deadline
            .take()
            .ok_or_else(|| io::Error::other("no eligible read"))?;
        let first_frame_digest = self
            .identity_read_digest
            .take()
            .ok_or_else(|| io::Error::other("no eligible frame"))?;
        let deadline = deadline.min(read_deadline);
        if let Err(error) = inspect(self.handle.as_ref().unwrap(), deadline) {
            self.state = SlotState::Retired;
            return Err(error);
        }
        Ok(VerifiedClient {
            _slot: self,
            first_frame_digest,
            deadline,
        })
    }
}

impl Drop for PipeInstance<'_> {
    fn drop(&mut self) {
        if let Some(op) = self.message.as_mut() {
            let error = unsafe { op.cancel(self.handle.as_ref().unwrap()) }
                .err()
                .and_then(|e| e.raw_os_error());
            if op.pending {
                let _ = self.poll_frame_cleanup();
            }
            if self.message.as_ref().is_some_and(|op| op.pending) {
                self.owner.retired.borrow_mut().push(RetiredAccept {
                    operation: RetiredOperation::Message(self.message.take().unwrap()),
                    handle: self.handle.take().unwrap(),
                    cancel_error: error,
                    client_reservation: None,
                });
                return;
            }
        }
        if self.state == SlotState::Pending {
            let op = self.pending.as_mut().unwrap();
            op.cancelled = true;
            // SAFETY: resources remain owned until completion or deliberately leaked.
            let cancelled = unsafe {
                CancelIoEx(
                    self.handle.as_ref().unwrap().as_raw_handle(),
                    &op.overlapped,
                )
            };
            #[cfg(test)]
            eprintln!("WO123-F3 cancel=requested-accept");
            let error = if cancelled == 0 {
                Some(unsafe { GetLastError() } as i32)
            } else {
                None
            };
            let _ = self.poll_completion();
            if self.state == SlotState::Pending {
                // Move both resources to the bounded owner; the slot remains counted.
                self.owner.retired.borrow_mut().push(RetiredAccept {
                    operation: RetiredOperation::Accept(self.pending.take().unwrap()),
                    handle: self.handle.take().unwrap(),
                    cancel_error: error.filter(|code| *code != ERROR_NOT_FOUND as i32),
                    client_reservation: None,
                });
                return;
            }
        }
        self.owner.instances.set(self.owner.instances.get() - 1);
    }
}

fn pipe_name(suffix: &str) -> io::Result<Vec<u16>> {
    if suffix.is_empty()
        || suffix.len() > 100
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid pipe name",
        ));
    }
    Ok(format!("{PIPE_PREFIX}{suffix}")
        .encode_utf16()
        .chain([0])
        .collect())
}

impl PipeOwner {
    pub(super) fn acquire(suffix: &str) -> io::Result<Self> {
        let reservation = OwnerReservation::acquire()?;
        let name = pipe_name(suffix)?;
        let handle = create_instance(&name, true)?;
        // The only existing instance is the anchor. A failed self-connection
        // (including a racing client taking it) closes the anchor and fails closed.
        let anchor_client = open_local(&name)?;
        verify_anchor(&handle, &anchor_client)?;
        Ok(Self {
            _handle: handle,
            _anchor_client: anchor_client,
            reservation: Some(reservation),
            name,
            instances: Cell::new(0),
            stopping: Cell::new(false),
            retired: RefCell::new(Vec::with_capacity(super::MAX_CLIENTS)),
            generation: None,
        })
    }

    /// Encode only a nonzero, fixed-size endpoint from the validated record.
    pub(super) fn acquire_endpoint(endpoint: &[u8; 32]) -> io::Result<Self> {
        if *endpoint == [0; 32] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid endpoint",
            ));
        }
        let suffix: String = endpoint.iter().map(|byte| format!("{byte:02x}")).collect();
        Self::acquire(&suffix)
    }

    pub(super) fn acquire_generation(
        generation: &super::generation::Generation,
    ) -> io::Result<Self> {
        let mut owner = Self::acquire_endpoint(&generation.endpoint)?;
        owner.generation = Some((
            generation.generation,
            generation.session,
            generation.endpoint,
        ));
        Ok(owner)
    }

    pub(super) fn owns_generation(&self, generation: &super::generation::Generation) -> bool {
        !self.stopping.get()
            && self.generation
                == Some((
                    generation.generation,
                    generation.session,
                    generation.endpoint,
                ))
    }

    /// Create an additional server instance without releasing the first instance.
    pub(super) fn instance(&self) -> io::Result<PipeInstance<'_>> {
        let closed = TERMINAL_ADMISSION.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return Err(io::Error::other("terminal admission closed"));
        }
        if self.stopping.get() {
            return Err(io::Error::other("pipe stopping"));
        }
        let count = self.instances.get();
        if count >= super::MAX_CLIENTS {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "pipe capacity reached",
            ));
        }
        let handle = create_instance(&self.name, false)?;
        self.instances.set(count + 1);
        Ok(PipeInstance {
            handle: Some(handle),
            owner: self,
            state: SlotState::Available,
            pending: None,
            message: None,
            identity_read_deadline: None,
            identity_read_digest: None,
        })
    }

    /// Begin terminal shutdown; live slots must be dropped or polled by their owners.
    pub(super) fn begin_shutdown(&self) -> DrainStatus {
        self.stopping.set(true);
        self.drain()
    }

    /// Return ownership to the caller if actual cleanup is incomplete.
    pub(super) fn finish_shutdown(self) -> Result<(), Self> {
        if self.begin_shutdown().complete() {
            Ok(())
        } else {
            Err(self)
        }
    }

    /// Explicitly retry failed cancellation requests. This does not imply completion.
    pub(super) fn retry_cancellations(&self) {
        for entry in self.retired.borrow_mut().iter_mut() {
            if entry.cancel_error.is_none() {
                continue;
            }
            // SAFETY: owner retains the original pipe and stable OVERLAPPED storage.
            if unsafe { CancelIoEx(entry.handle.as_raw_handle(), entry.operation.overlapped()) }
                != 0
            {
                entry.cancel_error = None;
            } else {
                let error = unsafe { GetLastError() };
                entry.cancel_error = if error == ERROR_NOT_FOUND {
                    None
                } else {
                    Some(error as i32)
                };
            }
        }
    }

    /// Poll retained operations without blocking. Unknown results remain owned.
    pub(super) fn drain(&self) -> DrainStatus {
        let mut retired = self.retired.borrow_mut();
        let mut query_errors = 0;
        let mut i = 0;
        while i < retired.len() {
            let entry = &retired[i];
            let wait = unsafe { WaitForSingleObject(entry.operation.event().as_raw_handle(), 0) };
            if wait == WAIT_TIMEOUT {
                i += 1;
                continue;
            }
            if wait != WAIT_OBJECT_0 {
                query_errors += 1;
                i += 1;
                continue;
            }
            let mut count = 0;
            // SAFETY: the owner retains the original handle and stable operation memory.
            let ok = unsafe {
                GetOverlappedResult(
                    entry.handle.as_raw_handle(),
                    entry.operation.overlapped(),
                    &mut count,
                    0,
                )
            };
            let error = if ok == 0 {
                unsafe { GetLastError() }
            } else {
                0
            };
            let message_closed = matches!(&entry.operation, RetiredOperation::Message(_))
                && matches!(
                    error,
                    windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE
                        | windows_sys::Win32::Foundation::ERROR_NO_DATA
                        | windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED
                );
            if ok != 0 || error == ERROR_OPERATION_ABORTED || message_closed {
                #[cfg(test)]
                if matches!(&entry.operation, RetiredOperation::Message(_)) {
                    eprintln!("WO123-F3 io=completed");
                }
                retired.swap_remove(i);
                self.instances.set(self.instances.get() - 1);
            } else {
                if error != ERROR_IO_INCOMPLETE {
                    query_errors += 1;
                }
                i += 1;
            }
        }
        DrainStatus {
            live_slots: self.instances.get() - retired.len(),
            pending: retired.len(),
            cancellation_errors: retired
                .iter()
                .filter(|entry| entry.cancel_error.is_some())
                .count(),
            query_errors,
            global_unresolved: {
                drain_retained_servers();
                drain_retained_clients();
                SERVER_OWNERS.load(Ordering::Acquire).saturating_sub(1) + global_client_count()
            },
        }
    }
}

impl Drop for PipeOwner {
    fn drop(&mut self) {
        self.stopping.set(true);
        let _ = self.drain();
        if !self.retired.get_mut().is_empty() {
            let batch = RetainedServer {
                entries: std::mem::take(self.retired.get_mut()),
                _reservation: self.reservation.take().expect("live reservation"),
            };
            RETAINED_SERVERS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(batch);
        }
    }
}

fn verify_anchor(server: &OwnedHandle, client: &OwnedHandle) -> io::Result<()> {
    let mut client_pid = 0;
    let mut server_pid = 0;
    // SAFETY: both handles are live and out pointers are valid.
    let ok = unsafe { GetNamedPipeClientProcessId(server.as_raw_handle(), &mut client_pid) } != 0
        && unsafe { GetNamedPipeServerProcessId(client.as_raw_handle(), &mut server_pid) } != 0;
    let current = unsafe { GetCurrentProcessId() };
    if !ok || !anchor_pids_match(client_pid, server_pid, current) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected anchor peer",
        ));
    }
    Ok(())
}

fn anchor_pids_match(client: u32, server: u32, current: u32) -> bool {
    current != 0 && client == current && server == current
}

/// Connected transport only: no peer identity, authentication, or dispatch.
pub(super) struct ClientOps {
    count: Cell<usize>,
    stopping: Cell<bool>,
    retired: RefCell<Vec<RetiredAccept>>,
}

impl ClientOps {
    pub(super) fn new() -> Self {
        Self {
            count: Cell::new(0),
            stopping: Cell::new(false),
            retired: RefCell::new(Vec::with_capacity(super::MAX_CLIENTS)),
        }
    }
    pub(super) fn begin_shutdown(&self) -> DrainStatus {
        self.stopping.set(true);
        self.drain()
    }
    pub(super) fn retry_cancellations(&self) {
        for entry in self.retired.borrow_mut().iter_mut() {
            if entry.cancel_error.is_none() {
                continue;
            }
            if unsafe { CancelIoEx(entry.handle.as_raw_handle(), entry.operation.overlapped()) }
                != 0
            {
                entry.cancel_error = None;
            } else {
                let error = unsafe { GetLastError() };
                entry.cancel_error = if error == ERROR_NOT_FOUND {
                    None
                } else {
                    Some(error as i32)
                };
            }
        }
    }
    pub(super) fn drain(&self) -> DrainStatus {
        let mut retired = self.retired.borrow_mut();
        let mut errors = 0;
        let mut i = 0;
        while i < retired.len() {
            let entry = &retired[i];
            let wait = unsafe { WaitForSingleObject(entry.operation.event().as_raw_handle(), 0) };
            if wait == WAIT_TIMEOUT {
                i += 1;
                continue;
            }
            if wait != WAIT_OBJECT_0 {
                errors += 1;
                i += 1;
                continue;
            }
            let mut count = 0;
            let ok = unsafe {
                GetOverlappedResult(
                    entry.handle.as_raw_handle(),
                    entry.operation.overlapped(),
                    &mut count,
                    0,
                )
            };
            let error = if ok == 0 {
                unsafe { GetLastError() }
            } else {
                0
            };
            if ok != 0
                || matches!(
                    error,
                    ERROR_OPERATION_ABORTED
                        | windows_sys::Win32::Foundation::ERROR_BROKEN_PIPE
                        | windows_sys::Win32::Foundation::ERROR_NO_DATA
                        | windows_sys::Win32::Foundation::ERROR_PIPE_NOT_CONNECTED
                )
            {
                retired.swap_remove(i);
                self.count.set(self.count.get() - 1);
            } else {
                if error != ERROR_IO_INCOMPLETE {
                    errors += 1;
                }
                i += 1;
            }
        }
        DrainStatus {
            live_slots: self.count.get() - retired.len(),
            pending: retired.len(),
            cancellation_errors: retired.iter().filter(|v| v.cancel_error.is_some()).count(),
            query_errors: errors,
            global_unresolved: {
                drain_retained_servers();
                drain_retained_clients();
                SERVER_OWNERS.load(Ordering::Acquire)
                    + global_client_count().saturating_sub(self.count.get())
            },
        }
    }
}

impl Drop for ClientOps {
    fn drop(&mut self) {
        self.stopping.set(true);
        let _ = self.drain();
        if !self.retired.get_mut().is_empty() {
            let batch = RetainedClient {
                entries: std::mem::take(self.retired.get_mut()),
            };
            RETAINED_CLIENTS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(batch);
        }
    }
}

pub(super) struct ConnectedPipe<'a> {
    handle: Option<OwnedHandle>,
    owner: &'a ClientOps,
    reservation: Option<ClientReservation>,
    pub(super) record: super::rendezvous::ActiveRecord,
    message: Option<Box<super::windows_message::MessageIo>>,
    retired: bool,
}

/// A checked server observation and completed key-possession exchange, bound
/// to the connection; it does not authorize application dispatch.
pub(super) struct ClientKeyAuthenticated<'connection, 'owner, 'supervisor> {
    _connection: &'connection mut ConnectedPipe<'owner>,
    _server: super::windows_peer::RetainedServer,
    _crypto: super::auth_exchange::CryptoComplete,
    supervisor_child: Option<&'supervisor OwnedHandle>,
}

impl Drop for ClientKeyAuthenticated<'_, '_, '_> {
    fn drop(&mut self) {
        self._connection.retired = true;
    }
}

impl ClientKeyAuthenticated<'_, '_, '_> {
    /// Test-only malformed-request driver; authentication remains the real path.
    #[cfg(test)]
    pub(super) fn send_test_frame(&mut self, frame: &[u8], deadline: Instant) -> io::Result<()> {
        self._connection.begin_write_frame(frame, deadline)?;
        self._connection
            .drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete request"))?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn receive_test_frame(&mut self, deadline: Instant) -> io::Result<Vec<u8>> {
        self._connection.begin_read_frame(deadline)?;
        self._connection
            .drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete response"))
    }

    fn recheck_response(&self, deadline: Instant) -> io::Result<()> {
        let handle = self
            ._connection
            .handle
            .as_ref()
            .ok_or_else(|| io::Error::other("connection unavailable"))?;
        self._server
            .recheck(handle, self.supervisor_child, deadline)?;
        let identity = super::windows_identity::Identity::current()?;
        super::windows_security::verify_pipe(handle, &identity)?;
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "request deadline"));
        }
        with_open_admission(|| Ok(()))?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn test_response_recheck(&self, deadline: Instant) -> io::Result<()> {
        self.recheck_response(deadline)
    }

    #[cfg(test)]
    pub(super) fn test_completion(&self, request: &[u8], response: &[u8]) -> (Vec<u8>, Vec<u8>) {
        (
            self._crypto.completion(request, response),
            self._crypto.completion_ack(request, response),
        )
    }

    /// A single bounded ping; the server observation is checked before and
    /// after the request and remains bound to the same optional supervisor handle.
    pub(super) fn ping(mut self, id: u64, deadline: Instant) -> io::Result<()> {
        let pipe = &mut self._connection;
        self._server.recheck(
            pipe.handle
                .as_ref()
                .ok_or_else(|| io::Error::other("connection unavailable"))?,
            self.supervisor_child,
            deadline,
        )?;
        let request = super::client_protocol::ping_request(id)
            .ok_or_else(|| io::Error::other("request encoding failed"))?;
        pipe.begin_write_frame(&request, deadline)?;
        pipe.drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete request"))?;
        pipe.begin_read_frame(deadline)?;
        let response = pipe
            .drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete response"))?;
        if !super::client_protocol::validate_ping_response(&response, id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "response rejected",
            ));
        }
        self.recheck_response(deadline)?;
        let completion = self._crypto.completion(&request, &response);
        let pipe = &mut self._connection;
        pipe.begin_write_frame(&completion, deadline)?;
        pipe.drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete completion"))?;
        pipe.begin_read_frame(deadline)?;
        let acknowledgement = pipe
            .drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete completion acknowledgement"))?;
        if acknowledgement != self._crypto.completion_ack(&request, &response) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "completion acknowledgement rejected",
            ));
        }
        with_open_admission(|| Ok(()))?;
        Ok(())
    }
}

struct ClientSecret([u8; 32]);
impl Drop for ClientSecret {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            unsafe { ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

impl<'owner> ConnectedPipe<'owner> {
    /// `supervisor_child`, if supplied, must be the actual trusted supervisor
    /// child process handle; absence is allowed for independent UI reconnect.
    pub(super) fn authenticate<'connection, 'supervisor>(
        &'connection mut self,
        discovery: &super::windows_discovery::DiscoveryClient,
        deadline: Instant,
        supervisor_child: Option<&'supervisor OwnedHandle>,
    ) -> io::Result<ClientKeyAuthenticated<'connection, 'owner, 'supervisor>> {
        let result = (|| -> io::Result<(super::windows_peer::RetainedServer, super::auth_exchange::CryptoComplete)> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || remaining > Duration::from_secs(super::AUTH_TIMEOUT_SECS) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "authentication deadline"));
        }
        if !discovery.owns_client(self.owner) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "discovery owner mismatch"));
        }
        let timeout_ms = remaining.as_millis().min(5000) as u32;
        if timeout_ms == 0 { return Err(io::Error::new(io::ErrorKind::TimedOut, "authentication deadline")); }
        let current = discovery.read(timeout_ms)?;
        if current.generation != self.record.generation || current.session != self.record.session
            || current.endpoint != self.record.endpoint || current.record_hash != self.record.record_hash
            || current.protected_key != self.record.protected_key {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "discovery record changed"));
        }
        let expected = super::windows_identity::Identity::current()?;
        super::windows_security::verify_pipe(self.handle.as_ref().unwrap(), &expected)?;
        let observed = self.observe_server(deadline)?.retain();
        observed.recheck(self.handle.as_ref().unwrap(), supervisor_child, deadline)?;
        let key = ClientSecret(super::windows_dpapi::unprotect(&self.record.protected_key, &self.record.session)?);
        let binding = super::handshake::Binding::from_record(&self.record);
        let (hello, client) = super::auth_exchange::ClientAwaitServer::start(&key.0, binding, deadline)?;
        self.begin_write_frame(&hello, deadline)?;
        self.drive_frame()?.ok_or_else(|| io::Error::other("incomplete hello"))?;
        self.begin_read_frame(deadline)?;
        let challenge = self.drive_frame()?.ok_or_else(|| io::Error::other("incomplete challenge"))?;
        let (proof, client) = client.receive(&challenge)?;
        self.begin_write_frame(&proof, deadline)?;
        self.drive_frame()?.ok_or_else(|| io::Error::other("incomplete proof"))?;
        self.begin_read_frame(deadline)?;
        let finish = self.drive_frame()?.ok_or_else(|| io::Error::other("incomplete finish"))?;
        let complete = client.receive(&finish)?;
        observed.recheck(self.handle.as_ref().unwrap(), supervisor_child, deadline)?;
        super::windows_security::verify_pipe(self.handle.as_ref().unwrap(), &expected)?;
        if Instant::now() >= deadline { return Err(io::Error::new(io::ErrorKind::TimedOut, "authentication deadline")); }
        Ok((observed, complete))
        })();
        match result {
            Ok((observed, complete)) => Ok(ClientKeyAuthenticated {
                _connection: self,
                _server: observed,
                _crypto: complete,
                supervisor_child,
            }),
            Err(error) => {
                self.retired = true;
                Err(error)
            }
        }
    }
    /// Process-token observation is explicitly weaker than verified identity.
    pub(super) fn observe_server(
        &self,
        deadline: Instant,
    ) -> io::Result<super::windows_peer::ServerObservation<'_>> {
        if self.owner.stopping.get() || self.retired || self.message.is_some() {
            return Err(io::Error::other("connection unavailable"));
        }
        super::windows_peer::observe_server(self.handle.as_ref().unwrap(), deadline)
    }
    /// Test-only raw fragments still use the real owned overlapped I/O engine.
    #[cfg(test)]
    pub(super) fn send_raw_test_fragment(
        &mut self,
        bytes: &[u8],
        deadline: Instant,
    ) -> io::Result<()> {
        self.message_start(super::windows_message::MessageIo::test_raw_write(
            bytes, deadline,
        )?)?;
        self.drive_frame()?
            .ok_or_else(|| io::Error::other("incomplete raw test write"))?;
        Ok(())
    }

    pub(super) fn begin_read_frame(&mut self, deadline: Instant) -> io::Result<()> {
        self.message_start(super::windows_message::MessageIo::read_with_server_admission(deadline)?)
    }
    pub(super) fn begin_write_frame(&mut self, body: &[u8], deadline: Instant) -> io::Result<()> {
        self.message_start(
            super::windows_message::MessageIo::write_with_server_admission(body, deadline)?,
        )
    }
    fn message_start(&mut self, message: Box<super::windows_message::MessageIo>) -> io::Result<()> {
        if self.owner.stopping.get() || self.retired || self.message.is_some() {
            return Err(io::Error::other("client unavailable"));
        }
        self.message = Some(message);
        Ok(())
    }
    pub(super) fn drive_frame(&mut self) -> io::Result<Option<Vec<u8>>> {
        let op = self
            .message
            .as_mut()
            .ok_or_else(|| io::Error::other("no message"))?;
        if self.owner.stopping.get() {
            self.retired = true;
            unsafe { op.cancel(self.handle.as_ref().unwrap()) }?;
            return Err(io::Error::other("client stopping"));
        }
        let result = unsafe { op.drive(self.handle.as_ref().unwrap()) };
        match &result {
            Ok(Some(_)) => {
                self.message.take();
            }
            Err(_) => {
                self.retired = true;
                if !op.pending {
                    self.message.take();
                }
            }
            Ok(None) => {}
        }
        result
    }
    pub(super) fn cancel_frame(&mut self) -> io::Result<()> {
        self.retired = true;
        unsafe {
            self.message
                .as_mut()
                .ok_or_else(|| io::Error::other("no message"))?
                .cancel(self.handle.as_ref().unwrap())
        }
    }
    pub(super) fn poll_frame_cleanup(&mut self) -> io::Result<bool> {
        self.retired = true;
        let op = self
            .message
            .as_mut()
            .ok_or_else(|| io::Error::other("no message"))?;
        if !op.pending {
            self.message.take();
            return Ok(true);
        }
        let wait = unsafe { WaitForSingleObject(op.event.as_raw_handle(), 0) };
        if wait == WAIT_TIMEOUT {
            return Ok(false);
        }
        if wait != WAIT_OBJECT_0 {
            return Err(io::Error::last_os_error());
        }
        let result = unsafe { op.completion(self.handle.as_ref().unwrap()) };
        if !op.pending {
            self.message.take();
            return Ok(true);
        }
        match result {
            Ok(_) => Ok(false),
            Err(error) => Err(error),
        }
    }
    pub(super) fn finish(self) -> Result<(), Self> {
        if self.message.as_ref().is_some_and(|op| op.pending) {
            Err(self)
        } else {
            Ok(())
        }
    }
}

impl Drop for ConnectedPipe<'_> {
    fn drop(&mut self) {
        if let Some(op) = self.message.as_mut() {
            let error = unsafe { op.cancel(self.handle.as_ref().unwrap()) }
                .err()
                .and_then(|e| e.raw_os_error());
            if op.pending {
                let _ = self.poll_frame_cleanup();
            }
            if self.message.as_ref().is_some_and(|op| op.pending) {
                self.owner.retired.borrow_mut().push(RetiredAccept {
                    operation: RetiredOperation::Message(self.message.take().unwrap()),
                    handle: self.handle.take().unwrap(),
                    cancel_error: error,
                    client_reservation: self.reservation.take(),
                });
                return;
            }
        }
        self.owner.count.set(self.owner.count.get() - 1);
    }
}

pub(super) fn connect_record<'a>(
    record: super::rendezvous::ActiveRecord,
    owner: &'a ClientOps,
) -> io::Result<ConnectedPipe<'a>> {
    if owner.stopping.get() || owner.count.get() >= super::MAX_CLIENTS {
        return Err(io::Error::other("client capacity unavailable"));
    }
    if record.endpoint == [0; 32] {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid endpoint",
        ));
    }
    let suffix: String = record
        .endpoint
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let name = pipe_name(&suffix)?;
    let reservation = ClientReservation::acquire()?;
    let handle = open_local(&name)?;
    owner.count.set(owner.count.get() + 1);
    Ok(ConnectedPipe {
        handle: Some(handle),
        owner,
        reservation: Some(reservation),
        record,
        message: None,
        retired: false,
    })
}

fn open_local(name: &[u16]) -> io::Result<OwnedHandle> {
    // SAFETY: name is a local, NUL-terminated pipe name; security attributes are
    // null (non-inheritable), and identification limits server impersonation.
    let raw = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful CreateFileW returned one owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn create_instance(name: &[u16], first: bool) -> io::Result<OwnedHandle> {
    let identity = super::windows_identity::Identity::current()?;
    let mut sid = ptr::null_mut();
    // SAFETY: Identity contains the validated token user SID; output is LocalFree-owned.
    if unsafe { ConvertSidToStringSidW(identity.user_sid.as_ptr().cast_mut().cast(), &mut sid) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    if sid.is_null() {
        return Err(io::Error::other("missing owner SID string"));
    }
    let mut length = 0usize;
    while length < 184 && unsafe { *sid.add(length) } != 0 {
        length += 1;
    }
    let owner = if length == 184 {
        Err(io::Error::other("owner SID string too long"))
    } else {
        String::from_utf16(unsafe { std::slice::from_raw_parts(sid, length) })
            .map_err(|_| io::Error::other("invalid owner SID string"))
    };
    unsafe { LocalFree(sid.cast()) };
    let sddl: Vec<u16> = format!("O:{}{}", owner?, OWNER_ONLY_SDDL)
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: Inputs are NUL-terminated, descriptor is a valid out pointer;
    // the allocated descriptor is released by Descriptor on every path.
    let converted = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        )
    };
    if converted == 0 {
        return Err(io::Error::last_os_error());
    }
    if descriptor.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing security descriptor",
        ));
    }
    let descriptor = Descriptor(descriptor);
    let attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    // SAFETY: The name and security descriptor remain alive for the call.
    // The extra anchor consumes one of the configured instances. Only the
    // anchor uses the first-instance flag and it remains held throughout.
    let raw = unsafe {
        CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX
                | FILE_FLAG_OVERLAPPED
                | if first {
                    FILE_FLAG_FIRST_PIPE_INSTANCE
                } else {
                    0
                },
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            (super::MAX_CLIENTS + 1) as u32,
            4096,
            4096,
            0,
            &attributes,
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreateNamedPipeW returned a new, valid, owned handle. No other
    // owner is created and the handle is never made inheritable.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connected_pipe_owner_matches_token_user_and_rejects_other_sid() {
        let _serial = test_serial();
        let identity = super::super::windows_identity::Identity::current().unwrap();
        assert_eq!(
            unsafe {
                windows_sys::Win32::Security::EqualSid(
                    identity.user_sid.as_ptr().cast_mut().cast(),
                    identity.logon_sid.as_ptr().cast_mut().cast(),
                )
            },
            0
        );
        let owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        let _peer = open_local(&owner.name).unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(2))
            .unwrap());
        let handle = slot.handle.as_ref().unwrap();
        super::super::windows_security::verify_pipe(handle, &identity).unwrap();
        let other = super::super::windows_identity::Identity {
            user_sid: identity.logon_sid.clone(),
            logon_sid: identity.logon_sid.clone(),
        };
        assert_eq!(
            super::super::windows_security::verify_pipe(handle, &other)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }

    fn name() -> String {
        format!("test-{}", uuid::Uuid::new_v4())
    }

    fn inspection_failure_retires_connection(kind: io::ErrorKind, message: &'static str) {
        let owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        let _client = open_local(&owner.name).unwrap();
        slot.begin_accept().unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(1))
            .unwrap());
        let deadline = Instant::now() + Duration::from_secs(1);
        slot.identity_read_deadline = Some(deadline);
        slot.identity_read_digest = Some([1; 32]);
        let error = slot
            .verify_client_with(deadline, |_, _| Err(io::Error::new(kind, message)))
            .err()
            .expect("inspection must fail");
        assert_eq!(error.kind(), kind);
        assert_eq!(slot.state, SlotState::Retired);
        assert!(slot.identity_read_deadline.is_none());
        assert!(slot.identity_read_digest.is_none());
        assert!(slot.begin_read_frame(deadline).is_err());
        assert!(slot.begin_write_frame(b"retry", deadline).is_err());
        let mut called = false;
        assert!(slot
            .verify_client_with(deadline, |_, _| {
                called = true;
                Ok(())
            })
            .is_err());
        assert!(!called);
        assert!(slot.disconnect().is_err());
    }

    #[test]
    fn identity_mismatch_prevents_reuse() {
        let _serial = test_serial();
        inspection_failure_retires_connection(
            io::ErrorKind::PermissionDenied,
            "client identity mismatch",
        );
    }

    #[test]
    fn token_query_failure_prevents_reuse() {
        let _serial = test_serial();
        inspection_failure_retires_connection(io::ErrorKind::Other, "client token unavailable");
    }

    #[test]
    fn client_reservations_remain_globally_bounded_across_owners() {
        let _serial = test_serial();
        let first = ClientOps::new();
        let second = ClientOps::new();
        let mut held = Vec::new();
        while let Ok(permit) = ClientReservation::acquire() {
            held.push(permit);
        }
        assert!(held.len() <= MAX_CLIENT_CONNECTIONS);
        assert_eq!(
            ClientReservation::acquire().err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(first);
        drop(second);
        assert!(ClientReservation::acquire().is_err());
        drop(held);
    }

    #[test]
    fn client_shutdown_reports_other_live_server_owner() {
        let _serial = test_serial();
        let server = PipeOwner::acquire(&name()).unwrap();
        let client = ClientOps::new();
        let status = client.begin_shutdown();
        assert!(status.global_unresolved > 0);
        assert!(!status.complete());
        drop(server);
    }

    #[test]
    fn server_shutdown_reports_outstanding_client_reservation() {
        let _serial = test_serial();
        let server = PipeOwner::acquire(&name()).unwrap();
        let permit = ClientReservation::acquire().unwrap();
        let status = server.begin_shutdown();
        assert!(status.global_unresolved > 0);
        assert!(!status.complete());
        drop(permit);
    }

    #[test]
    fn owner_reservations_fail_closed_before_pipe_acquisition() {
        let _serial = test_serial();
        let mut held = Vec::new();
        while let Ok(permit) = OwnerReservation::acquire() {
            held.push(permit);
        }
        assert!(held.len() <= MAX_SERVER_OWNERS);
        assert_eq!(
            PipeOwner::acquire(&name()).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(held);
    }

    #[test]
    fn dropped_pending_owner_is_counted_until_cleanup() {
        let _serial = test_serial();
        let owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        drop(slot);
        drop(owner);
        assert!(SERVER_OWNERS.load(Ordering::Acquire) <= MAX_SERVER_OWNERS);
        // Completion may race cancellation; no finite completion is assumed.
        let _remaining_batches = drain_retained_servers();
    }

    #[test]
    fn terminal_gate_subprocess() {
        let _serial = test_serial();
        const FLAG: &str = "ADM_TERMINAL_GATE_SUBPROCESS";
        if std::env::var_os(FLAG).is_none() {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ipc::windows_pipe_owner::tests::terminal_gate_subprocess",
                ])
                .env(FLAG, "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            // Drain both pipes concurrently even after the retained prefix fills.
            // Escaped, single-line output cannot impersonate an outer harness line.
            let capture = |mut stream: Box<dyn std::io::Read + Send>| {
                std::thread::spawn(move || {
                    const LIMIT: usize = 8192;
                    let mut retained = Vec::new();
                    let mut truncated = false;
                    let mut buffer = [0u8; 4096];
                    let error = loop {
                        match stream.read(&mut buffer) {
                            Ok(0) => break None,
                            Ok(count) => {
                                let keep = count.min(LIMIT - retained.len());
                                retained.extend_from_slice(&buffer[..keep]);
                                truncated |= keep != count;
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                            Err(error) => break Some(error.kind()),
                        }
                    };
                    (retained, truncated, error)
                })
            };
            let stdout = capture(Box::new(child.stdout.take().unwrap()));
            let stderr = capture(Box::new(child.stderr.take().unwrap()));
            let status = child.wait().unwrap();
            for (name, reader) in [("stdout", stdout), ("stderr", stderr)] {
                let (bytes, truncated, error) = reader.join().unwrap();
                eprintln!(
                    "WO147 nested {name}={:?} truncated={truncated} read_error={error:?}",
                    String::from_utf8_lossy(&bytes)
                );
            }
            assert!(status.success());
            return;
        }
        let (sender, receiver) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let permit = OwnerReservation::acquire().unwrap();
            sender.send(permit).unwrap();
        });
        let permit = receiver.recv().unwrap();
        worker.join().unwrap();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel();
        let accept_worker = std::thread::spawn(move || {
            let owner = PipeOwner::acquire(&name()).unwrap();
            let mut connected = owner.instance().unwrap();
            connected.begin_accept().unwrap();
            let peer = open_local(&owner.name).unwrap();
            assert!(connected
                .wait_accept(Instant::now() + Duration::from_secs(2))
                .unwrap());
            // No other application instance exists until this connection is confirmed.
            let mut slot = owner.instance().unwrap();
            ready_tx.send(()).unwrap();
            go_rx.recv().unwrap();
            assert!(slot.begin_accept().is_err());
            assert_eq!(slot.state, SlotState::Available);
            connected
                .begin_write_frame(b"denied", Instant::now() + Duration::from_secs(2))
                .unwrap();
            let error = connected
                .drive_frame()
                .expect_err("I/O admitted after closure");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(connected.state, SlotState::Retired);
            drop(peer);
        });
        ready_rx.recv().unwrap();
        assert!(terminal_shutdown() > 0);
        go_tx.send(()).unwrap();
        accept_worker.join().unwrap();
        assert!(OwnerReservation::acquire().is_err());
        assert!(ClientReservation::acquire().is_err());
        drop(permit);
        assert_eq!(terminal_shutdown(), 0);
        assert!(OwnerReservation::acquire().is_err());
    }

    #[test]
    fn retained_accept_keeps_reservation_until_real_completion() {
        let _serial = test_serial();
        let mut owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        assert_eq!(slot.state, SlotState::Pending);
        let operation = slot.pending.take().unwrap();
        let handle = slot.handle.take().unwrap();
        slot.state = SlotState::Retired;
        drop(slot);
        let reservation = owner.reservation.take().unwrap();
        let entry = RetiredAccept {
            handle,
            operation: RetiredOperation::Accept(operation),
            cancel_error: None,
            client_reservation: None,
        };
        RETAINED_SERVERS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RetainedServer {
                entries: vec![entry],
                _reservation: reservation,
            });
        assert!(drain_retained_servers() > 0);
        // Repeated monitoring must keep the same unresolved native accept charged.
        assert!(drain_retained_servers() > 0);
        let permits: Vec<_> = (0..MAX_SERVER_OWNERS - 1)
            .map(|_| OwnerReservation::acquire().unwrap())
            .collect();
        assert!(OwnerReservation::acquire().is_err());
        let client = open_local(&owner.name).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while drain_retained_servers() != 0 && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert_eq!(drain_retained_servers(), 0);
        assert!(OwnerReservation::acquire().is_ok());
        drop(permits);
        assert_eq!(SERVER_OWNERS.load(Ordering::Acquire), 0);
        drop(client);
        drop(owner);
    }

    #[test]
    fn owns_name_until_guard_is_dropped() {
        let _serial = test_serial();
        let name = name();
        let first = PipeOwner::acquire(&name).unwrap();
        assert!(PipeOwner::acquire(&name).is_err());
        drop(first);
        let second = PipeOwner::acquire(&name).unwrap();
        assert!(PipeOwner::acquire(&name).is_err());
        drop(second);
    }

    #[test]
    fn distinct_names_do_not_conflict() {
        let _serial = test_serial();
        let _first = PipeOwner::acquire(&name()).unwrap();
        let _second = PipeOwner::acquire(&name()).unwrap();
    }

    #[test]
    fn rejects_unsafe_names_before_creating_any_handle() {
        let _serial = test_serial();
        for name in [
            "",
            "foo\\bar",
            "foo/bar",
            "foo\0bar",
            "..",
            &"a".repeat(101),
        ] {
            assert_eq!(
                pipe_name(name).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn anchor_keeps_name_and_caps_instance_ownership() {
        let _serial = test_serial();
        let name = name();
        let owner = PipeOwner::acquire(&name).unwrap();
        let mut instances = Vec::new();
        for _ in 0..super::super::MAX_CLIENTS {
            instances.push(owner.instance().unwrap());
        }
        assert_eq!(
            owner.instance().err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(PipeOwner::acquire(&name).is_err());
        drop(instances.pop());
        let replacement = owner.instance().unwrap();
        assert!(PipeOwner::acquire(&name).is_err());
        drop(replacement);
        drop(instances);
        assert!(PipeOwner::acquire(&name).is_err());
        drop(owner);
        assert!(PipeOwner::acquire(&name).is_ok());
    }

    #[test]
    fn rejects_zero_endpoint_before_creating_pipe() {
        let _serial = test_serial();
        assert!(PipeOwner::acquire_endpoint(&[0; 32]).is_err());
    }

    #[test]
    fn client_does_not_fall_back_to_another_endpoint() {
        let _serial = test_serial();
        let generation = super::super::generation::Generation::new().unwrap();
        let record = super::super::rendezvous::Record::active(
            generation.generation,
            generation.session,
            generation.endpoint,
            vec![1],
        )
        .unwrap()
        .encode()
        .unwrap();
        let record = super::super::rendezvous::Record::decode_canonical_active(&record).unwrap();
        assert!(connect_record(record, &ClientOps::new()).is_err());
    }

    #[test]
    fn anchor_checks_both_peer_pids() {
        let _serial = test_serial();
        assert!(anchor_pids_match(10, 10, 10));
        assert!(!anchor_pids_match(11, 10, 10));
        assert!(!anchor_pids_match(10, 11, 10));
        assert!(!anchor_pids_match(0, 0, 0));
        let owner = PipeOwner::acquire(&name()).unwrap();
        verify_anchor(&owner._handle, &owner._anchor_client).unwrap();
    }

    #[test]
    fn wo112_reconnection_native_diagnostic() {
        let _serial = test_serial();
        fn diagnose(rearm: bool) -> bool {
            let label = if rearm { "rearmed" } else { "original" };
            let owner = match PipeOwner::acquire(&name()) {
                Ok(owner) => owner,
                Err(error) => {
                    eprintln!("WO112 {label} stage=owner error={:?}", error.raw_os_error());
                    return false;
                }
            };
            let mut slot = match owner.instance() {
                Ok(slot) => slot,
                Err(error) => {
                    eprintln!(
                        "WO112 {label} stage=instance error={:?}",
                        error.raw_os_error()
                    );
                    return false;
                }
            };
            let first = match open_local(&owner.name) {
                Ok(client) => client,
                Err(error) => {
                    eprintln!(
                        "WO112 {label} stage=first_open error={:?}",
                        error.raw_os_error()
                    );
                    return false;
                }
            };
            let initial = slot
                .begin_accept()
                .and_then(|_| slot.wait_accept(Instant::now() + Duration::from_secs(1)));
            eprintln!(
                "WO112 {label} initial_accept={initial:?} state={:?}",
                slot.state
            );
            if !matches!(initial, Ok(true)) {
                return false;
            }
            let disconnected = slot.disconnect();
            eprintln!(
                "WO112 {label} disconnect_ok={} disconnect_error={:?} state={:?}",
                disconnected.is_ok(),
                disconnected.as_ref().err().and_then(|e| e.raw_os_error()),
                slot.state
            );
            if disconnected.is_err() {
                return false;
            }
            drop(first);
            if rearm {
                let accept = slot.begin_accept();
                eprintln!(
                    "WO112 {label} rearm_ok={} accept_error={:?} state={:?}",
                    accept.is_ok(),
                    accept.as_ref().err().and_then(|e| e.raw_os_error()),
                    slot.state
                );
                if accept.is_err() {
                    return false;
                }
            }
            let client = match open_local(&owner.name) {
                Ok(client) => {
                    eprintln!(
                        "WO112 {label} second_open_ok=true error=None state={:?}",
                        slot.state
                    );
                    client
                }
                Err(error) => {
                    eprintln!(
                        "WO112 {label} second_open_ok=false error={:?} state={:?}",
                        error.raw_os_error(),
                        slot.state
                    );
                    // WO116 showed that a disconnected instance is not yet listening.
                    // Preserve this diagnostic as a checked negative observation.
                    return !rearm
                        && slot.state == SlotState::Disconnected
                        && error.raw_os_error() == Some(231);
                }
            };
            if !rearm {
                let accept = slot.begin_accept();
                eprintln!(
                    "WO112 {label} subsequent_accept_ok={} accept_error={:?} state={:?}",
                    accept.is_ok(),
                    accept.as_ref().err().and_then(|e| e.raw_os_error()),
                    slot.state
                );
                if accept.is_err() {
                    return false;
                }
            }
            let complete = slot.wait_accept(Instant::now() + Duration::from_secs(1));
            eprintln!(
                "WO112 {label} completion={complete:?} state={:?}",
                slot.state
            );
            if !matches!(complete, Ok(true)) {
                return false;
            }
            let disconnect = slot.disconnect();
            eprintln!(
                "WO112 {label} final_disconnect_ok={} error={:?} state={:?}",
                disconnect.is_ok(),
                disconnect.as_ref().err().and_then(|e| e.raw_os_error()),
                slot.state
            );
            drop(client);
            disconnect.is_ok()
        }
        // Independent names and owners; run both before reporting either failure.
        let rearmed = diagnose(true);
        let original = diagnose(false);
        assert!(
            rearmed && original,
            "WO112 reconnection diagnostic failed: rearmed={rearmed}, original={original}"
        );
    }

    #[test]
    fn connected_before_accept_can_disconnect_and_rearm() {
        let _serial = test_serial();
        let owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        let client = open_local(&owner.name).unwrap();
        slot.begin_accept().unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(1))
            .unwrap());
        assert_eq!(slot.state, SlotState::Connected);
        assert!(slot.begin_accept().is_err());
        slot.disconnect().unwrap();
        assert_eq!(slot.state, SlotState::Disconnected);
        drop(client);
        // Unlike a new instance, a disconnected instance must be rearmed.
        slot.begin_accept().unwrap();
        assert_eq!(slot.state, SlotState::Pending);
        let second = open_local(&owner.name).unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(1))
            .unwrap());
        slot.disconnect().unwrap();
        drop(second);
    }

    #[test]
    fn pending_accept_completes_after_client_connects() {
        let _serial = test_serial();
        let owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        assert_eq!(slot.state, SlotState::Pending);
        let client = open_local(&owner.name).unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(1))
            .unwrap());
        slot.disconnect().unwrap();
        drop(client);
    }

    #[test]
    fn cancellation_racing_connection_never_exposes_the_connection() {
        let _serial = test_serial();
        let owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        let client = open_local(&owner.name).unwrap();
        slot.cancel_accept().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot.state == SlotState::Pending && Instant::now() < deadline {
            assert!(!slot.poll_completion().unwrap());
            std::thread::yield_now();
        }
        assert!(matches!(
            slot.state,
            SlotState::Available | SlotState::Retired
        ));
        drop(client);
    }

    #[test]
    fn timeout_keeps_pending_resources_until_completion() {
        let _serial = test_serial();
        let owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        assert!(slot.disconnect().is_err());
        slot.begin_accept().unwrap();
        assert_eq!(
            slot.wait_accept(Instant::now()).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(slot.state, SlotState::Pending);
        assert!(slot.begin_accept().is_err());
        let deadline = Instant::now() + Duration::from_secs(2);
        while slot.state == SlotState::Pending && Instant::now() < deadline {
            slot.poll_completion().unwrap();
            std::thread::yield_now();
        }
        assert_eq!(slot.state, SlotState::Retired);
    }

    #[test]
    fn shutdown_counts_live_slots_and_prevents_new_work() {
        let _serial = test_serial();
        let owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        let status = owner.begin_shutdown();
        assert_eq!(status.live_slots, 1);
        assert!(!status.complete());
        assert!(owner.instance().is_err());
        assert!(slot.wait_accept(Instant::now()).is_err());
        drop(slot);
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let status = owner.drain();
            assert!(status.live_slots + status.pending <= super::super::MAX_CLIENTS);
            if status.complete() {
                break;
            }
            assert!(Instant::now() < deadline, "shutdown remains incomplete");
            std::thread::yield_now();
        }
        assert!(owner.instance().is_err());
        assert!(owner.finish_shutdown().is_ok());
    }

    #[test]
    fn pending_resources_remain_counted_after_slot_drop() {
        let _serial = test_serial();
        let owner = PipeOwner::acquire(&name()).unwrap();
        let held: Vec<_> = (0..super::super::MAX_CLIENTS - 1)
            .map(|_| owner.instance().unwrap())
            .collect();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        assert!(slot.wait_accept(Instant::now()).is_err());
        assert!(slot.begin_accept().is_err());
        drop(slot);
        let status = owner.drain();
        assert_eq!(status.live_slots, super::super::MAX_CLIENTS - 1);
        assert_eq!(owner.instances.get(), status.live_slots + status.pending);
        assert!(status.pending <= super::super::MAX_CLIENTS);
        if status.pending != 0 {
            assert!(!status.complete());
            assert!(owner.instance().is_err());
        }
        drop(held);
        let owner = match owner.finish_shutdown() {
            Ok(()) => return,
            Err(owner) => owner,
        };
        assert!(owner.instance().is_err());
        let deadline = Instant::now() + Duration::from_secs(2);
        while !owner.drain().complete() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(owner.drain().complete());
        assert!(owner.finish_shutdown().is_ok());
    }

    #[test]
    fn overlapped_frames_round_trip_without_dispatch() {
        let _serial = test_serial();
        let generation = super::super::generation::Generation::new().unwrap();
        let owner = PipeOwner::acquire_endpoint(&generation.endpoint).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        let record = super::super::rendezvous::Record::active(
            generation.generation,
            generation.session,
            generation.endpoint,
            vec![1],
        )
        .unwrap()
        .encode()
        .unwrap();
        let record = super::super::rendezvous::Record::decode_canonical_active(&record).unwrap();
        let client_owner = ClientOps::new();
        let mut client = connect_record(record, &client_owner).unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(2))
            .unwrap());
        client
            .begin_write_frame(b"request", Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(client.drive_frame().unwrap().is_some());
        slot.begin_read_frame(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert_eq!(slot.drive_frame().unwrap().unwrap(), b"request");
        assert!(slot.identity_read_deadline.is_some());
        slot.begin_write_frame(b"reply", Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert!(slot.identity_read_deadline.is_none());
        assert!(slot.drive_frame().unwrap().is_some());
        client
            .begin_read_frame(Instant::now() + Duration::from_secs(2))
            .unwrap();
        assert_eq!(client.drive_frame().unwrap().unwrap(), b"reply");
        slot.disconnect().unwrap();
        assert!(slot.identity_read_deadline.is_none());
        assert!(client.finish().is_ok());
    }

    #[test]
    fn native_pending_large_write_retains_resources_until_drainage() {
        let _serial = test_serial();
        let owner = PipeOwner::acquire(&name()).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        let client = open_local(&owner.name).unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(2))
            .unwrap());
        // A maximum legal frame exceeds the configured pipe buffer. The client
        // deliberately does not read. Fail if Windows does not actually pend it.
        slot.begin_write_frame(
            &vec![0; super::super::MAX_FRAME],
            Instant::now() + Duration::from_millis(250),
        )
        .unwrap();
        let error = slot
            .drive_frame()
            .expect_err("write unexpectedly completed without a reader");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        let operation = slot
            .message
            .as_ref()
            .expect("write buffer must remain owned");
        assert!(
            operation.native_pending_observed,
            "native write was not observed pending"
        );
        assert!(
            operation.pending,
            "completion must be confirmed before release"
        );
        assert_eq!(owner.begin_shutdown().live_slots, 1);
        drop(slot);
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !owner.drain().complete() {
            assert!(
                Instant::now() < deadline,
                "native write drainage unconfirmed"
            );
            std::thread::yield_now();
        }
        assert!(owner.finish_shutdown().is_ok());
    }

    #[test]
    fn timed_out_read_cannot_disconnect_or_reuse_buffer_while_pending() {
        let _serial = test_serial();
        let generation = super::super::generation::Generation::new().unwrap();
        let owner = PipeOwner::acquire_endpoint(&generation.endpoint).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        let record = super::super::rendezvous::Record::active(
            generation.generation,
            generation.session,
            generation.endpoint,
            vec![1],
        )
        .unwrap()
        .encode()
        .unwrap();
        let record = super::super::rendezvous::Record::decode_canonical_active(&record).unwrap();
        let client_owner = ClientOps::new();
        let client = connect_record(record, &client_owner).unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(2))
            .unwrap());
        slot.begin_read_frame(Instant::now() + Duration::from_millis(10))
            .unwrap();
        assert!(slot.drive_frame().is_err());
        assert!(slot.disconnect().is_err());
        assert!(slot
            .begin_read_frame(Instant::now() + Duration::from_secs(1))
            .is_err());
        drop(slot);
        assert_eq!(owner.begin_shutdown().live_slots, 0);
        drop(client);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !owner.drain().complete() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(owner.drain().complete());
    }

    #[test]
    fn client_timeout_retains_pending_buffer_in_bounded_owner() {
        let _serial = test_serial();
        let generation = super::super::generation::Generation::new().unwrap();
        let owner = PipeOwner::acquire_endpoint(&generation.endpoint).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        let record = super::super::rendezvous::Record::active(
            generation.generation,
            generation.session,
            generation.endpoint,
            vec![1],
        )
        .unwrap()
        .encode()
        .unwrap();
        let record = super::super::rendezvous::Record::decode_canonical_active(&record).unwrap();
        let client_owner = ClientOps::new();
        let mut client = connect_record(record, &client_owner).unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(2))
            .unwrap());
        client
            .begin_read_frame(Instant::now() + Duration::from_millis(10))
            .unwrap();
        assert!(client.drive_frame().is_err());
        slot.disconnect().unwrap();
        drop(client);
        let status = client_owner.begin_shutdown();
        assert!(status.live_slots + status.pending <= super::super::MAX_CLIENTS);
        assert!(!status.complete(), "server owner remains live");
        drop(slot);
        drop(owner);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !client_owner.drain().complete() && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(client_owner.drain().complete());
    }

    #[test]
    fn observed_server_process_is_connection_bound_but_not_authenticated() {
        let _serial = test_serial();
        let generation = super::super::generation::Generation::new().unwrap();
        let owner = PipeOwner::acquire_endpoint(&generation.endpoint).unwrap();
        let mut slot = owner.instance().unwrap();
        slot.begin_accept().unwrap();
        let bytes = super::super::rendezvous::Record::active(
            generation.generation,
            generation.session,
            generation.endpoint,
            vec![1],
        )
        .unwrap()
        .encode()
        .unwrap();
        let record = super::super::rendezvous::Record::decode_canonical_active(&bytes).unwrap();
        let client_owner = ClientOps::new();
        let client = connect_record(record, &client_owner).unwrap();
        assert!(slot
            .wait_accept(Instant::now() + Duration::from_secs(2))
            .unwrap());
        let observation = client
            .observe_server(Instant::now() + Duration::from_secs(2))
            .unwrap();
        drop(observation);
        assert!(client.observe_server(Instant::now()).is_err());
        slot.disconnect().unwrap();
        assert!(client
            .observe_server(Instant::now() + Duration::from_secs(2))
            .is_err());
        assert!(client.finish().is_ok());
    }
}
