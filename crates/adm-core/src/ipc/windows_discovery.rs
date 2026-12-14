//! Exclusive discovery objects and bounded client reads. Publication is test-only
//! until ownership of the database and pipe can be bound to the same lifetime.
use super::{
    generation::Generation,
    handshake::Binding,
    rendezvous::ActiveRecord,
    shared_frame::{self, MAX_FRAME_BYTES},
    windows_identity::Identity,
    windows_security,
};
use sha2::{Digest, Sha256};
use std::{
    io,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr, slice,
};
use windows_sys::Win32::Foundation::{
    DuplicateHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{READ_CONTROL, SYNCHRONIZE};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
    FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
};

const MAP_SDDL: &str = "D:P(A;;0x00020004;;;OW)";
const EVENT_SDDL: &str = "D:P(A;;0x00120000;;;OW)";
const CREATOR_MAPPING_ACCESS: u32 = READ_CONTROL | FILE_MAP_READ | FILE_MAP_WRITE;
const CREATOR_EVENT_ACCESS: u32 = READ_CONTROL | SYNCHRONIZE | EVENT_MODIFY_STATE;

struct Descriptor(PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: successful conversion returned a LocalAlloc-owned descriptor.
        unsafe { LocalFree(self.0) };
    }
}

/// Both handles remain owned together, and partial creation is closed by RAII.
/// No signal, mapping, or handle access is exposed until security checks exist.
pub(super) struct DiscoveryOwner {
    _mapping: OwnedHandle,
    _ready: OwnedHandle,
    mapping_name: Vec<u16>,
    ready_name: Vec<u16>,
}

/// Test-only until publication is bound to the actual database and pipe guards.
pub(crate) struct PublishedDiscovery<'a> {
    _mapping: OwnedHandle,
    _ready: OwnedHandle,
    _pipe: &'a super::windows_pipe_owner::PipeOwner,
    pub(super) generation: &'a Generation,
    pub(super) binding: Binding,
}

impl PublishedDiscovery<'_> {
    pub(super) fn owns_pipe(&self, pipe: &super::windows_pipe_owner::PipeOwner) -> bool {
        std::ptr::eq(self._pipe, pipe)
            && pipe.owns_generation(&self.generation)
            && self.binding.matches_generation(&self.generation)
    }
}

struct View(MEMORY_MAPPED_VIEW_ADDRESS);
impl View {
    fn open(handle: &OwnedHandle, access: u32) -> io::Result<Self> {
        // SAFETY: the live mapping handle is mapped for the fixed, allocated size.
        let view = unsafe { MapViewOfFile(handle.as_raw_handle(), access, 0, 0, MAX_FRAME_BYTES) };
        if view.Value.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(view))
    }
    fn unmap(&mut self) -> io::Result<()> {
        // SAFETY: the view is live and exclusively owned by this guard.
        if unsafe { UnmapViewOfFile(self.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        self.0.Value = ptr::null_mut();
        Ok(())
    }
}
impl Drop for View {
    fn drop(&mut self) {
        if !self.0.Value.is_null() {
            // SAFETY: this guard owns the still-mapped view.
            unsafe { UnmapViewOfFile(self.0) };
        }
    }
}

/// Client holds both verified handles before any future wait or read.
/// This does not yet verify event type/readiness or authenticate a server.
pub(super) struct DiscoveryClient {
    _mapping: OwnedHandle,
    _ready: OwnedHandle,
    client_ops: super::windows_pipe_owner::ClientOps,
}

impl DiscoveryClient {
    pub(super) fn owns_client(&self, owner: &super::windows_pipe_owner::ClientOps) -> bool {
        std::ptr::eq(&self.client_ops, owner)
    }
    pub(super) fn begin_client_shutdown(&self) -> super::windows_pipe_owner::DrainStatus {
        self.client_ops.begin_shutdown()
    }

    pub(super) fn drain_client_io(&self) -> super::windows_pipe_owner::DrainStatus {
        self.client_ops.drain()
    }

    pub(super) fn retry_client_cancellations(&self) {
        self.client_ops.retry_cancellations();
    }
    pub(super) fn open() -> io::Result<Self> {
        let identity = Identity::current()?;
        let (mapping, ready) = names(&identity);
        Self::open_named(&mapping, &ready, &identity)
    }

    fn open_named(
        mapping_name: &[u16],
        ready_name: &[u16],
        identity: &Identity,
    ) -> io::Result<Self> {
        // SAFETY: valid NUL-terminated name; request only read and descriptor access.
        let raw =
            unsafe { OpenFileMappingW(FILE_MAP_READ | READ_CONTROL, 0, mapping_name.as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful open returns a new handle owned by this value.
        let mapping = unsafe { OwnedHandle::from_raw_handle(raw) };
        // SAFETY: valid NUL-terminated name; no event modification right requested.
        let raw = unsafe { OpenEventW(SYNCHRONIZE | READ_CONTROL, 0, ready_name.as_ptr()) };
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful open returns a new handle owned by this value.
        let ready = unsafe { OwnedHandle::from_raw_handle(raw) };
        windows_security::verify_at(
            &mapping,
            identity,
            windows_security::MAPPING_ACCESS,
            "client_mapping_object",
        )?;
        windows_security::verify_at(
            &ready,
            identity,
            windows_security::EVENT_ACCESS,
            "client_event_object",
        )?;
        windows_security::verify_handle_at(
            &mapping,
            windows_security::MAPPING_ACCESS,
            "client_mapping",
        )?;
        windows_security::verify_handle_at(&ready, windows_security::EVENT_ACCESS, "client_event")?;
        Ok(Self {
            _mapping: mapping,
            _ready: ready,
            client_ops: super::windows_pipe_owner::ClientOps::new(),
        })
    }

    /// Discovery is only a candidate for later mutual authentication.
    pub(super) fn read(&self, timeout_ms: u32) -> io::Result<ActiveRecord> {
        if timeout_ms == 0 || timeout_ms > (super::AUTH_TIMEOUT_SECS * 1000) as u32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid discovery timeout",
            ));
        }
        // SAFETY: held event handle has SYNCHRONIZE and remains live during the wait.
        match unsafe { WaitForSingleObject(self._ready.as_raw_handle(), timeout_ms) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "discovery timed out",
                ))
            }
            _ => return Err(io::Error::last_os_error()),
        }
        let view = View::open(&self._mapping, FILE_MAP_READ)?;
        // SAFETY: the view covers exactly MAX_FRAME_BYTES; make a private bounded copy.
        let snapshot =
            unsafe { slice::from_raw_parts(view.0.Value.cast::<u8>(), MAX_FRAME_BYTES) }.to_vec();
        let len = shared_frame::frame_size(&snapshot)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid discovery frame"))?;
        shared_frame::decode_canonical_active(&snapshot[..len])
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid discovery record"))
    }

    /// One local connection attempt after checked discovery. No retries and no
    /// peer authentication are implied. CreateFileW itself is not cancellable here.
    pub(super) fn connect(
        &self,
        timeout_ms: u32,
    ) -> io::Result<super::windows_pipe_owner::ConnectedPipe<'_>> {
        let started = std::time::Instant::now();
        let record = self.read(timeout_ms)?;
        let budget = std::time::Duration::from_millis(u64::from(timeout_ms));
        if started.elapsed() >= budget {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "connection deadline",
            ));
        }
        let connection = super::windows_pipe_owner::connect_record(record, &self.client_ops)?;
        if started.elapsed() >= budget {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "connection deadline",
            ));
        }
        Ok(connection)
    }
}

#[cfg(test)]
pub(super) fn test_names_for_current_identity() -> io::Result<(Vec<u16>, Vec<u16>)> {
    Ok(names(&Identity::current()?))
}

fn names(identity: &Identity) -> (Vec<u16>, Vec<u16>) {
    let mut hash = Sha256::new();
    hash.update(b"ADM-IPC-DISCOVERY-v1\0");
    hash.update((identity.user_sid.len() as u32).to_be_bytes());
    hash.update(&identity.user_sid);
    hash.update((identity.logon_sid.len() as u32).to_be_bytes());
    hash.update(&identity.logon_sid);
    let suffix: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let wide = |kind| {
        format!(r"Local\adm-ipc-{suffix}-{kind}")
            .encode_utf16()
            .chain([0])
            .collect()
    };
    (wide("mapping"), wide("ready"))
}

impl DiscoveryOwner {
    pub(super) fn create() -> io::Result<Self> {
        let identity = Identity::current().map_err(|e| {
            super::startup_diagnostic("discovery_identity", &e);
            e
        })?;
        let (mapping, ready) = names(&identity);
        Self::create_named(&mapping, &ready)
    }

    fn create_named(mapping_name: &[u16], ready_name: &[u16]) -> io::Result<Self> {
        let identity = Identity::current().map_err(|e| {
            super::startup_diagnostic("discovery_identity", &e);
            e
        })?;
        let mapping_descriptor = descriptor(MAP_SDDL, &identity).map_err(|e| {
            super::startup_diagnostic("mapping_descriptor", &e);
            e
        })?;
        let event_descriptor = descriptor(EVENT_SDDL, &identity).map_err(|e| {
            super::startup_diagnostic("event_descriptor", &e);
            e
        })?;
        let mut attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: mapping_descriptor.0,
            bInheritHandle: 0,
        };
        // SAFETY: valid attributes and NUL-terminated name, pagefile-backed bounded mapping.
        let raw = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                &attributes,
                PAGE_READWRITE,
                0,
                MAX_FRAME_BYTES as u32,
                mapping_name.as_ptr(),
            )
        };
        // Capture before any other Win32 operation, including close on error.
        let error = unsafe { GetLastError() };
        if raw.is_null() {
            super::startup_diagnostic(
                "create_mapping",
                &io::Error::from_raw_os_error(error as i32),
            );
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        // SAFETY: CreateFileMappingW returned a new owned handle even on collision.
        let mapping = unsafe { OwnedHandle::from_raw_handle(raw) };
        if error == ERROR_ALREADY_EXISTS {
            super::startup_diagnostic(
                "create_mapping_collision",
                &io::Error::from_raw_os_error(error as i32),
            );
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "discovery collision",
            ));
        }
        windows_security::verify_at(
            &mapping,
            &identity,
            windows_security::MAPPING_ACCESS,
            "creator_mapping_object",
        )
        .map_err(|e| {
            super::startup_diagnostic("mapping_object_verify", &e);
            e
        })?;
        let mapping = restricted_duplicate(mapping, CREATOR_MAPPING_ACCESS, "original_mapping")
            .map_err(|e| {
                super::startup_diagnostic("mapping_duplicate", &e);
                e
            })?;
        windows_security::verify_handle_at(
            &mapping,
            CREATOR_MAPPING_ACCESS,
            "creator_mapping_duplicate",
        )
        .map_err(|e| {
            super::startup_diagnostic("mapping_handle_verify", &e);
            e
        })?;
        attributes.lpSecurityDescriptor = event_descriptor.0;
        // SAFETY: attributes and name are valid; manual-reset and initially nonsignaled.
        let raw = unsafe { CreateEventW(&attributes, 1, 0, ready_name.as_ptr()) };
        let error = unsafe { GetLastError() };
        if raw.is_null() {
            super::startup_diagnostic("create_event", &io::Error::from_raw_os_error(error as i32));
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        // SAFETY: CreateEventW returned an owned handle even on collision.
        let ready = unsafe { OwnedHandle::from_raw_handle(raw) };
        if error == ERROR_ALREADY_EXISTS {
            super::startup_diagnostic(
                "create_event_collision",
                &io::Error::from_raw_os_error(error as i32),
            );
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "discovery collision",
            ));
        }
        windows_security::verify_at(
            &ready,
            &identity,
            windows_security::EVENT_ACCESS,
            "creator_event_object",
        )
        .map_err(|e| {
            super::startup_diagnostic("event_object_verify", &e);
            e
        })?;
        let ready =
            restricted_duplicate(ready, CREATOR_EVENT_ACCESS, "original_event").map_err(|e| {
                super::startup_diagnostic("event_duplicate", &e);
                e
            })?;
        windows_security::verify_handle_at(&ready, CREATOR_EVENT_ACCESS, "creator_event_duplicate")
            .map_err(|e| {
                super::startup_diagnostic("event_handle_verify", &e);
                e
            })?;
        Ok(Self {
            _mapping: mapping,
            _ready: ready,
            mapping_name: mapping_name.to_vec(),
            ready_name: ready_name.to_vec(),
        })
    }

    fn publish<'a>(
        self,
        generation: &'a Generation,
        pipe: &'a super::windows_pipe_owner::PipeOwner,
    ) -> io::Result<PublishedDiscovery<'a>> {
        if !pipe.owns_generation(generation) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "pipe generation mismatch",
            ));
        }
        let (frame, binding) = generation.prepare_record()?;
        shared_frame::decode_canonical_active(&frame)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid publication"))?;
        let mut view = View::open(&self._mapping, FILE_MAP_WRITE)?;
        // SAFETY: view covers MAX_FRAME_BYTES and frame has been bounded by its parser.
        unsafe {
            ptr::copy_nonoverlapping(frame.as_ptr(), view.0.Value.cast::<u8>(), frame.len());
        }
        let identity = Identity::current()?;
        let client = DiscoveryClient::open_named(&self.mapping_name, &self.ready_name, &identity)?;
        view.unmap()?;
        let DiscoveryOwner {
            _mapping: writer,
            _ready: signal,
            ..
        } = self;
        drop(writer);
        let retained = PublishedDiscovery {
            _mapping: client._mapping,
            _ready: client._ready,
            _pipe: pipe,
            generation,
            binding,
        };
        // SAFETY: this is the original creator event handle; no writable mapping handle or view remains.
        if unsafe { SetEvent(signal.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        drop(signal);
        Ok(retained)
    }
}

/// Publication borrows the actual Core owner for its entire lifetime.
pub(super) fn publish_core(owner: &super::CoreIpcOwnership) -> io::Result<PublishedDiscovery<'_>> {
    if !owner.discovery_prerequisites() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Core ownership unavailable",
        ));
    }
    let pipe = owner
        .pipe
        .as_ref()
        .ok_or_else(|| io::Error::other("pipe unavailable"))?;
    DiscoveryOwner::create()?.publish(&owner.generation, pipe)
}

fn restricted_duplicate(
    original: OwnedHandle,
    access: u32,
    stage: &'static str,
) -> io::Result<OwnedHandle> {
    // DuplicateHandle can grant additional rights for some objects; fail closed
    // unless the original already contains every requested capability.
    windows_security::verify_handle_contains(&original, access, stage)?;
    let process = unsafe { GetCurrentProcess() };
    let mut raw = ptr::null_mut();
    // SAFETY: source handle remains owned; process pseudo-handles and out pointer are valid.
    if unsafe {
        DuplicateHandle(
            process,
            original.as_raw_handle(),
            process,
            &mut raw,
            access,
            0,
            0,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if raw.is_null() {
        return Err(io::Error::other("missing duplicated handle"));
    }
    // SAFETY: successful DuplicateHandle returns an independently owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
}

fn descriptor(sddl: &str, identity: &Identity) -> io::Result<Descriptor> {
    let mut sid = ptr::null_mut();
    // SAFETY: identity contains the validated token user SID; output is LocalFree-owned.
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
        String::from_utf16(unsafe { slice::from_raw_parts(sid, length) })
            .map_err(|_| io::Error::other("invalid owner SID string"))
    };
    unsafe { LocalFree(sid.cast()) };
    let wide: Vec<u16> = format!("O:{}{}", owner?, sddl)
        .encode_utf16()
        .chain([0])
        .collect();
    let mut raw: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: input and output buffers are valid for the duration of the call.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &mut raw,
            ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if raw.is_null() {
        return Err(io::Error::other("missing descriptor"));
    }
    Ok(Descriptor(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_names() -> (Vec<u16>, Vec<u16>) {
        let name = uuid::Uuid::new_v4().to_string();
        let wide = |kind| {
            format!(r"Local\adm-test-{name}-{kind}")
                .encode_utf16()
                .chain([0])
                .collect::<Vec<_>>()
        };
        (wide("mapping"), wide("ready"))
    }

    #[test]
    fn wo112_discovery_native_diagnostic() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let identity = Identity::current().unwrap();
        let (mapping_name, event_name) = test_names();
        let mut results = Vec::new();
        for (label, sddl, name, ace_access, handle_access) in [
            (
                "mapping",
                MAP_SDDL,
                mapping_name,
                windows_security::MAPPING_ACCESS,
                CREATOR_MAPPING_ACCESS,
            ),
            (
                "event",
                EVENT_SDDL,
                event_name,
                windows_security::EVENT_ACCESS,
                CREATOR_EVENT_ACCESS,
            ),
        ] {
            let descriptor = descriptor(sddl, &identity).unwrap();
            let attributes = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor.0,
                bInheritHandle: 0,
            };
            let raw = unsafe {
                if label == "mapping" {
                    CreateFileMappingW(
                        INVALID_HANDLE_VALUE,
                        &attributes,
                        PAGE_READWRITE,
                        0,
                        MAX_FRAME_BYTES as u32,
                        name.as_ptr(),
                    )
                } else {
                    CreateEventW(&attributes, 1, 0, name.as_ptr())
                }
            };
            let create_error = unsafe { GetLastError() };
            if raw.is_null() {
                eprintln!("WO112 {label} stage=create error={create_error}");
                results.push(false);
                continue;
            }
            let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
            if create_error == ERROR_ALREADY_EXISTS {
                eprintln!("WO112 {label} stage=collision error={create_error}");
                results.push(false);
                continue;
            }
            let handle = restricted_duplicate(
                handle,
                handle_access,
                if label == "mapping" {
                    "original_mapping"
                } else {
                    "original_event"
                },
            )
            .unwrap();
            windows_security::diagnose(&handle, &identity, ace_access, handle_access, label);
            let object = windows_security::verify(&handle, &identity, ace_access);
            let access = windows_security::verify_handle(&handle, handle_access);
            eprintln!(
                "WO112 {label} original_object_ok={} original_handle_ok={}",
                object.is_ok(),
                access.is_ok()
            );
            results.push(object.is_ok() && access.is_ok());
        }
        assert!(
            results.iter().all(|result| *result),
            "WO112 original discovery checks rejected; inspect diagnostic stages"
        );
    }

    #[test]
    fn creator_uses_verified_user_owner_and_minimum_working_handles() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let identity = Identity::current().unwrap();
        let (mapping, ready) = test_names();
        let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        windows_security::verify(&owner._mapping, &identity, windows_security::MAPPING_ACCESS)
            .unwrap();
        windows_security::verify(&owner._ready, &identity, windows_security::EVENT_ACCESS).unwrap();
        windows_security::verify_handle(&owner._mapping, CREATOR_MAPPING_ACCESS).unwrap();
        windows_security::verify_handle(&owner._ready, CREATOR_EVENT_ACCESS).unwrap();
        assert!(windows_security::verify_handle(
            &owner._mapping,
            CREATOR_MAPPING_ACCESS | 0x0004_0000
        )
        .is_err());
        assert!(
            windows_security::verify_handle(&owner._ready, CREATOR_EVENT_ACCESS | 0x0008_0000)
                .is_err()
        );
    }

    #[test]
    fn canonical_publication_consumption_and_ready_order() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let (mapping, ready) = test_names();
        let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        let identity = Identity::current().unwrap();
        let client = DiscoveryClient::open_named(&mapping, &ready, &identity).unwrap();
        assert_eq!(
            client.read(1).err().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
        let generation = Generation::new().unwrap();
        let pipe =
            super::super::windows_pipe_owner::PipeOwner::acquire_generation(&generation).unwrap();
        let expected = generation.generation;
        let retained = owner.publish(&generation, &pipe).unwrap();
        let record = client.read(1000).unwrap();
        assert_eq!(record.generation, expected);
        assert_eq!(record.generation, retained.generation.generation);
        assert_eq!(
            super::super::windows_dpapi::unprotect(&record.protected_key, &record.session).unwrap(),
            *retained.generation.key()
        );
        windows_security::verify_handle(&retained._mapping, windows_security::MAPPING_ACCESS)
            .unwrap();
        windows_security::verify_handle(&retained._ready, windows_security::EVENT_ACCESS).unwrap();
    }

    #[test]
    fn discovered_endpoint_can_open_a_local_pipe_instance() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let (mapping, ready) = test_names();
        let generation = Generation::new().unwrap();
        let endpoint = generation.endpoint;
        let listener =
            super::super::windows_pipe_owner::PipeOwner::acquire_generation(&generation).unwrap();
        let _instance = listener.instance().unwrap();
        let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        let client =
            DiscoveryClient::open_named(&mapping, &ready, &Identity::current().unwrap()).unwrap();
        let _published = owner.publish(&generation, &listener).unwrap();
        let connected = client.connect(5000).unwrap();
        assert_eq!(connected.record.endpoint, endpoint);
        // Opening is not server acceptance, OS peer validation, or authentication.
    }

    #[test]
    fn publication_rejects_mismatched_generation_and_endpoint_before_ready() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        for mismatch in 0..3 {
            let (mapping, ready) = test_names();
            let original = Generation::new().unwrap();
            let pipe =
                super::super::windows_pipe_owner::PipeOwner::acquire_generation(&original).unwrap();
            let mut other = Generation::new().unwrap();
            match mismatch {
                0 => {
                    other.endpoint = original.endpoint;
                    other.session = original.session;
                }
                1 => {
                    other.generation = original.generation;
                    other.session = original.session;
                }
                _ => {
                    other.generation = original.generation;
                    other.endpoint = original.endpoint;
                }
            }
            let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
            let client =
                DiscoveryClient::open_named(&mapping, &ready, &Identity::current().unwrap())
                    .unwrap();
            assert!(owner.publish(&other, &pipe).is_err());
            assert_eq!(
                client.read(1).err().unwrap().kind(),
                io::ErrorKind::TimedOut
            );
        }
    }

    #[test]
    fn unbound_pipe_guard_cannot_authorize_publication() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let (mapping, ready) = test_names();
        let generation = Generation::new().unwrap();
        let pipe =
            super::super::windows_pipe_owner::PipeOwner::acquire_endpoint(&generation.endpoint)
                .unwrap();
        let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        let client =
            DiscoveryClient::open_named(&mapping, &ready, &Identity::current().unwrap()).unwrap();
        assert!(owner.publish(&generation, &pipe).is_err());
        assert_eq!(
            client.read(1).err().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn ordinary_reopening_denies_write_signal_and_administration() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        use windows_sys::Win32::Foundation::ERROR_ACCESS_DENIED;
        const WRITE_DAC: u32 = 0x0004_0000;
        const WRITE_OWNER: u32 = 0x0008_0000;
        const EVENT_MODIFY_STATE: u32 = 2;
        let (mapping, ready) = test_names();
        let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        let generation = Generation::new().unwrap();
        let pipe =
            super::super::windows_pipe_owner::PipeOwner::acquire_generation(&generation).unwrap();
        let _published = owner.publish(&generation, &pipe).unwrap();
        for access in [FILE_MAP_WRITE, WRITE_DAC, WRITE_OWNER] {
            // SAFETY: NUL-terminated test name; any unexpected handle is immediately owned.
            let handle = unsafe { OpenFileMappingW(access, 0, mapping.as_ptr()) };
            let error = unsafe { GetLastError() };
            if !handle.is_null() {
                drop(unsafe { OwnedHandle::from_raw_handle(handle) });
                panic!("unexpected mapping access");
            }
            assert_eq!(error, ERROR_ACCESS_DENIED);
        }
        for access in [EVENT_MODIFY_STATE, WRITE_DAC, WRITE_OWNER] {
            // SAFETY: NUL-terminated test name; any unexpected handle is immediately owned.
            let handle = unsafe { OpenEventW(access, 0, ready.as_ptr()) };
            let error = unsafe { GetLastError() };
            if !handle.is_null() {
                drop(unsafe { OwnedHandle::from_raw_handle(handle) });
                panic!("unexpected event access");
            }
            assert_eq!(error, ERROR_ACCESS_DENIED);
        }
    }

    #[test]
    fn unsignaled_or_abandoned_publication_times_out() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let (mapping, ready) = test_names();
        let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        let identity = Identity::current().unwrap();
        let client = DiscoveryClient::open_named(&mapping, &ready, &identity).unwrap();
        assert_eq!(
            client.read(1).err().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
        drop(owner);
        assert_eq!(
            client.read(1).err().unwrap().kind(),
            io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn signaled_but_invalid_mapping_is_rejected() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let (mapping, ready) = test_names();
        let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        let identity = Identity::current().unwrap();
        let client = DiscoveryClient::open_named(&mapping, &ready, &identity).unwrap();
        // A test-only fault simulates a corrupt publisher or unexpected object state.
        assert_ne!(unsafe { SetEvent(owner._ready.as_raw_handle()) }, 0);
        assert_eq!(
            client.read(100).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn mismatched_policy_is_rejected_by_validator() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let (mapping, ready) = test_names();
        let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        let identity = Identity::current().unwrap();
        assert!(windows_security::verify(
            &owner._mapping,
            &identity,
            windows_security::EVENT_ACCESS
        )
        .is_err());
        assert!(windows_security::verify(
            &owner._ready,
            &identity,
            windows_security::MAPPING_ACCESS
        )
        .is_err());
    }

    #[test]
    fn discovery_pair_rejects_collision_and_releases_after_drop() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let name = uuid::Uuid::new_v4().to_string();
        let wide = |kind| {
            format!(r"Local\adm-test-{name}-{kind}")
                .encode_utf16()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let mapping = wide("mapping");
        let ready = wide("ready");
        let first = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        assert!(DiscoveryOwner::create_named(&mapping, &ready).is_err());
        drop(first);
        assert!(DiscoveryOwner::create_named(&mapping, &ready).is_ok());
    }

    #[test]
    fn event_collision_releases_partially_created_mapping() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let name = uuid::Uuid::new_v4().to_string();
        let wide = |kind| {
            format!(r"Local\adm-test-{name}-{kind}")
                .encode_utf16()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let first_mapping = wide("first");
        let second_mapping = wide("second");
        let ready = wide("ready");
        let other_ready = wide("other-ready");
        let _first = DiscoveryOwner::create_named(&first_mapping, &ready).unwrap();
        assert!(DiscoveryOwner::create_named(&second_mapping, &ready).is_err());
        assert!(DiscoveryOwner::create_named(&second_mapping, &other_ready).is_ok());
    }

    #[test]
    fn discovery_handles_reject_an_unexpected_owner() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let name = uuid::Uuid::new_v4().to_string();
        let wide = |kind| {
            format!(r"Local\adm-test-{name}-{kind}")
                .encode_utf16()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let pair = DiscoveryOwner::create_named(&wide("mapping"), &wide("ready")).unwrap();
        let current = Identity::current().unwrap();
        windows_security::verify(&pair._mapping, &current, windows_security::MAPPING_ACCESS)
            .unwrap();
        windows_security::verify(&pair._ready, &current, windows_security::EVENT_ACCESS).unwrap();
        let wrong = Identity {
            user_sid: current.logon_sid.clone(),
            logon_sid: current.logon_sid,
        };
        assert!(
            windows_security::verify(&pair._mapping, &wrong, windows_security::MAPPING_ACCESS)
                .is_err()
        );
        assert!(
            windows_security::verify(&pair._ready, &wrong, windows_security::EVENT_ACCESS).is_err()
        );
    }

    #[test]
    fn client_keeps_both_objects_alive_after_server_drop() {
        let _serial = super::super::windows_pipe_owner::test_serial();
        let name = uuid::Uuid::new_v4().to_string();
        let wide = |kind| {
            format!(r"Local\adm-test-{name}-{kind}")
                .encode_utf16()
                .chain([0])
                .collect::<Vec<_>>()
        };
        let mapping = wide("mapping");
        let ready = wide("ready");
        let owner = DiscoveryOwner::create_named(&mapping, &ready).unwrap();
        let identity = Identity::current().unwrap();
        let client = DiscoveryClient::open_named(&mapping, &ready, &identity).unwrap();
        drop(owner);
        assert!(DiscoveryOwner::create_named(&mapping, &ready).is_err());
        drop(client);
        assert!(DiscoveryOwner::create_named(&mapping, &ready).is_ok());
    }
}
