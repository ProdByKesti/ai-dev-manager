//! M01-07 local IPC implementation candidate.
//!
//! Production paths require independent review and native security validation;
//! source-level integration does not itself establish a security boundary.
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

pub const MAX_FRAME: usize = 16 * 1024;
pub const MAX_CLIENTS: usize = 4;
pub const AUTH_TIMEOUT_SECS: u64 = 5;
pub const MESSAGE_TIMEOUT_SECS: u64 = 5;
const DOMAIN: &[u8] = b"ADM-IPC-HMAC-SHA256-v2\0";
pub const PROTOCOL_VERSION: u32 = 2;

mod auth_exchange;
mod client_protocol;
mod generation;
mod handshake;
#[cfg(all(test, windows))]
mod lifecycle_acceptance_tests;
#[cfg(all(test, windows))]
mod negative_acceptance_tests;
mod rendezvous;
#[cfg(all(test, windows))]
mod response_lifetime_tests;
mod shared_frame;
#[cfg(windows)]
mod windows_client_identity;
#[cfg(windows)]
mod windows_discovery;
#[cfg(windows)]
mod windows_dpapi;
#[cfg(windows)]
mod windows_identity;
#[cfg(windows)]
mod windows_message;
#[cfg(windows)]
mod windows_peer;
#[cfg(windows)]
mod windows_pipe_owner;
#[cfg(windows)]
mod windows_security;
mod wire;

// Storage owns the actual writer guard; moving it here prevents clean release
// until the listener and process-wide retained I/O have drained.
#[cfg(windows)]
pub(crate) struct CoreIpcOwnership {
    storage: Option<crate::storage::Storage>,
    pipe: Option<windows_pipe_owner::PipeOwner>,
    generation: generation::Generation,
}

#[cfg(windows)]
pub(crate) fn startup_diagnostic(stage: &'static str, error: &std::io::Error) {
    let code = error
        .raw_os_error()
        .map_or_else(|| "none".to_owned(), |v| v.to_string());
    eprintln!("WO180 stage={stage} native_code={code}");
}

#[cfg(windows)]
impl CoreIpcOwnership {
    pub(crate) fn acquire(
        storage: crate::storage::Storage,
    ) -> Result<Self, (crate::storage::Storage, std::io::Error)> {
        let generation = match generation::Generation::new() {
            Ok(value) => value,
            Err(error) => return Err((storage, error)),
        };
        let pipe = match windows_pipe_owner::PipeOwner::acquire_generation(&generation) {
            Ok(value) => value,
            Err(error) => return Err((storage, error)),
        };
        Ok(Self {
            storage: Some(storage),
            pipe: Some(pipe),
            generation,
        })
    }

    pub(crate) fn storage(&self) -> &crate::storage::Storage {
        self.storage.as_ref().expect("owned storage")
    }

    /// Binding prerequisite only; this does not create or publish discovery.
    fn discovery_prerequisites(&self) -> bool {
        self.storage.is_some()
            && self
                .pipe
                .as_ref()
                .is_some_and(|pipe| pipe.owns_generation(&self.generation))
    }

    /// Internal authority borrows this actual live owner; it cannot outlive or
    /// be independently detached from the held storage, generation and pipe.
    fn execution_context(
        &self,
    ) -> std::io::Result<windows_client_identity::CoreExecutionContext<'_>> {
        windows_client_identity::CoreExecutionContext::from_live_owner(self)
    }

    /// Prepare discovery for the service while this ownership remains live.
    pub(crate) fn publish_discovery(
        &self,
    ) -> std::io::Result<windows_discovery::PublishedDiscovery<'_>> {
        windows_discovery::publish_core(self)
    }

    /// Arm a listener before publishing discovery; the service borrows this owner.
    pub(crate) fn start_service(&self) -> std::io::Result<CoreIpcService<'_>> {
        let core = self.execution_context().map_err(|e| {
            startup_diagnostic("execution_context", &e);
            e
        })?;
        let pipe = self
            .pipe
            .as_ref()
            .ok_or_else(|| std::io::Error::other("pipe unavailable"))
            .map_err(|e| {
                startup_diagnostic("pipe_unavailable", &e);
                e
            })?;
        let mut slot = pipe.instance().map_err(|e| {
            startup_diagnostic("pipe_instance", &e);
            e
        })?;
        slot.begin_accept().map_err(|e| {
            startup_diagnostic("begin_accept", &e);
            e
        })?;
        let publication = self.publish_discovery().map_err(|e| {
            startup_diagnostic("publish_discovery", &e);
            e
        })?;
        Ok(CoreIpcService {
            core,
            pipe,
            publication,
            slot: Some(slot),
        })
    }

    /// Close process admission and return Storage only when all I/O has drained.
    /// Incomplete cleanup returns the ownership object for a later poll.
    pub(crate) fn finish(mut self) -> Result<crate::storage::Storage, Self> {
        windows_pipe_owner::terminal_shutdown();
        if let Some(pipe) = self.pipe.take() {
            if let Err(pipe) = pipe.finish_shutdown() {
                self.pipe = Some(pipe);
                return Err(self);
            }
        }
        if windows_pipe_owner::terminal_shutdown() != 0 {
            return Err(self);
        }
        Ok(self.storage.take().expect("owned storage"))
    }
}

#[cfg(windows)]
impl Drop for CoreIpcOwnership {
    fn drop(&mut self) {
        // Close admission even on early return or unwinding. PipeOwner transfers
        // unresolved operations to central retention; Storage retains its guard
        // on unconfirmed shutdown rather than reporting a clean release.
        windows_pipe_owner::terminal_shutdown();
    }
}

/// Authenticated, bounded ping for an independent local client. This verifies
/// the server under Option A; it does not assert exclusive executable identity.
#[cfg(windows)]
pub fn ping(id: u64) -> std::io::Result<()> {
    ping_inner(id, None)
}

/// Revoke admission on the shutdown-reader thread, without draining resources.
#[cfg(windows)]
pub(crate) fn close_admission() {
    windows_pipe_owner::close_admission();
}

#[cfg(windows)]
pub(crate) fn admission_closed() -> bool {
    windows_pipe_owner::admission_closed()
}

/// Retry completion checks for globally retained client I/O. A nonzero value is
/// unconfirmed cleanup, not permission to discard retained resources.
#[cfg(windows)]
pub fn retry_client_cleanup() -> usize {
    windows_pipe_owner::drain_retained_clients()
}

#[cfg(windows)]
pub(crate) fn ping_supervised(
    id: u64,
    core: &crate::process::SupervisedCore<'_>,
) -> std::io::Result<()> {
    let handle = core.duplicate_child_handle()?;
    ping_inner(id, Some(&handle))
}

#[cfg(windows)]
fn ping_inner(
    id: u64,
    supervisor_child: Option<&std::os::windows::io::OwnedHandle>,
) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(AUTH_TIMEOUT_SECS);
    let discovery = windows_discovery::DiscoveryClient::open()?;
    let outcome = (|| {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let millis = remaining.as_millis().min(u128::from(u32::MAX)) as u32;
        if millis == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "discovery deadline",
            ));
        }
        let mut connection = discovery.connect(millis)?;
        let authenticated = connection.authenticate(&discovery, deadline, supervisor_child)?;
        authenticated.ping(id, deadline)
    })();
    // Dropping a connection transfers unresolved operations to its discovery owner.
    let cleanup = discovery.begin_client_shutdown();
    if cleanup.live_slots != 0 || cleanup.pending != 0 {
        return Err(std::io::Error::other(match outcome {
            Ok(()) => "client cleanup unconfirmed after ping".to_owned(),
            Err(error) => format!("client failure: {error}; cleanup unconfirmed"),
        }));
    }
    outcome
}

/// Live publication, listener and Core capability borrow the same owner.
#[cfg(windows)]
pub(crate) struct CoreIpcService<'owner> {
    core: windows_client_identity::CoreExecutionContext<'owner>,
    pipe: &'owner windows_pipe_owner::PipeOwner,
    publication: windows_discovery::PublishedDiscovery<'owner>,
    slot: Option<windows_pipe_owner::PipeInstance<'owner>>,
}

#[cfg(windows)]
impl<'owner> CoreIpcService<'owner> {
    /// A single connection is processed per poll with one bounded deadline.
    pub(crate) fn poll(&mut self) -> std::io::Result<()> {
        let slot = self
            .slot
            .as_mut()
            .ok_or_else(|| std::io::Error::other("listener unavailable"))?;
        if !slot.poll_accept_ready()? {
            return Ok(());
        }
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(AUTH_TIMEOUT_SECS);
        let result =
            windows_pipe_owner::serve_accepted(&self.core, &self.publication, slot, deadline);
        // Drop transfers any unresolved operation to the existing bounded owner.
        drop(self.slot.take());
        let _ = self.pipe.drain();
        let mut next = self.pipe.instance()?;
        next.begin_accept()?;
        self.slot = Some(next);
        // A bad client is retired without disclosing its frame or credentials.
        if result.is_err() {
            eprintln!("core: IPC connection rejected");
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for CoreIpcService<'_> {
    fn drop(&mut self) {
        // Keep publication and the borrowed Core owner alive while cancellation
        // is incomplete. Cancellation itself never confirms completion.
        windows_pipe_owner::terminal_shutdown();
        drop(self.slot.take());
        let mut reported = false;
        while !self.pipe.begin_shutdown().complete() {
            if !reported {
                eprintln!("core: IPC shutdown incomplete; retaining ownership");
                reported = true;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        #[cfg(test)]
        eprintln!("WO123-F3 service=drained");
    }
}

type HmacSha256 = Hmac<Sha256>;

/// Both nonces and the session identifier must be fresh random values.
#[derive(Clone, Copy)]
pub struct Transcript {
    pub protocol_version: u32,
    pub generation: [u8; 32],
    pub session: [u8; 32],
    pub endpoint: [u8; 32],
    pub record_hash: [u8; 32],
    pub client_nonce: [u8; 32],
    pub server_nonce: [u8; 32],
}

#[derive(Clone, Copy)]
pub enum Role {
    Client,
    Server,
    ServerFinish,
}

fn transcript_mac(key: &[u8; 32], role: Role, transcript: &Transcript) -> HmacSha256 {
    let mut mac = <HmacSha256 as KeyInit>::new_from_slice(key).expect("HMAC accepts a 256-bit key");
    mac.update(DOMAIN);
    mac.update(match role {
        Role::Client => b"client\0",
        Role::Server => b"server\0",
        Role::ServerFinish => b"server-finish\0",
    });
    mac.update(&transcript.protocol_version.to_be_bytes());
    mac.update(&transcript.generation);
    mac.update(&transcript.session);
    mac.update(&transcript.endpoint);
    mac.update(&transcript.record_hash);
    mac.update(&transcript.client_nonce);
    mac.update(&transcript.server_nonce);
    mac
}

pub fn proof(key: &[u8; 32], role: Role, transcript: &Transcript) -> [u8; 32] {
    transcript_mac(key, role, transcript)
        .finalize()
        .into_bytes()
        .into()
}

pub fn verify_proof(key: &[u8; 32], role: Role, transcript: &Transcript, proof: &[u8]) -> bool {
    transcript_mac(key, role, transcript)
        .verify_slice(proof)
        .is_ok()
}

/// Decode a four-byte big-endian frame length before allocating a body.
pub fn frame_length(header: [u8; 4]) -> Option<usize> {
    let length = u32::from_be_bytes(header) as usize;
    (length > 0 && length <= MAX_FRAME).then_some(length)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    jsonrpc: String,
    id: u64,
    method: String,
    params: EmptyParams,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyParams {}

#[derive(Debug, Serialize)]
pub struct Response {
    jsonrpc: &'static str,
    id: u64,
    result: PingResult,
}

#[derive(Debug, Serialize)]
struct PingResult {
    status: &'static str,
}

/// A validated, narrowly authorized ping request. Its fields are private so
/// untrusted frames cannot manufacture a dispatchable value.
struct AuthorizedPing {
    id: u64,
}

fn authorize_ping(frame: &[u8]) -> Option<AuthorizedPing> {
    if frame.is_empty() || frame.len() > MAX_FRAME {
        return None;
    }
    let request: Request = serde_json::from_slice(frame).ok()?;
    if request.jsonrpc != "2.0" || request.method != "core.ping" {
        return None;
    }
    Some(AuthorizedPing { id: request.id })
}

fn dispatch_authorized_ping(request: AuthorizedPing) -> Response {
    Response {
        jsonrpc: "2.0",
        id: request.id,
        result: PingResult { status: "ok" },
    }
}

/// Pure protocol compatibility helper; transport dispatch must additionally
/// hold the connection-bound identity and authentication guard.
pub fn dispatch(frame: &[u8]) -> Option<Response> {
    authorize_ping(frame).map(dispatch_authorized_ping)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn core_ownership_keeps_storage_until_terminal_drain() {
        let _serial = super::windows_pipe_owner::test_serial();
        const FLAG: &str = "ADM_CORE_OWNERSHIP_SUBPROCESS";
        if std::env::var_os(FLAG).is_none() {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "ipc::tests::core_ownership_keeps_storage_until_terminal_drain",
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
                            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                                continue
                            }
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
        let directory = std::env::temp_dir().join(format!("adm-owner-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("core.sqlite");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let storage = runtime
            .block_on(crate::storage::Storage::open_test(&path))
            .unwrap();
        let ownership = match CoreIpcOwnership::acquire(storage) {
            Ok(value) => value,
            Err(_) => panic!("ownership acquisition failed"),
        };
        assert!(ownership.discovery_prerequisites());
        assert!(runtime
            .block_on(crate::storage::Storage::open_test(&path))
            .is_err());
        let other = super::windows_pipe_owner::PipeOwner::acquire("ownership-test-other").unwrap();
        let ownership = match ownership.finish() {
            Err(value) => value,
            Ok(_) => panic!("live owner must block shutdown"),
        };
        assert!(runtime
            .block_on(crate::storage::Storage::open_test(&path))
            .is_err());
        drop(other);
        let storage = match ownership.finish() {
            Ok(value) => value,
            Err(_) => panic!("shutdown remains incomplete"),
        };
        runtime.block_on(storage.close()).unwrap();
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn ping_round_trip_preserves_id() {
        let response =
            dispatch(br#"{"jsonrpc":"2.0","id":7,"method":"core.ping","params":{}}"#).unwrap();
        assert_eq!(
            serde_json::to_value(response).unwrap(),
            serde_json::json!({
                "jsonrpc": "2.0", "id": 7, "result": {"status": "ok"}
            })
        );
    }

    #[test]
    fn rejects_invalid_requests_and_unknown_fields() {
        for input in [
            &b"not json"[..],
            &br#"{"jsonrpc":"1.0","id":1,"method":"core.ping","params":{}}"#[..],
            &br#"{"jsonrpc":"2.0","id":1,"method":"shutdown","params":{}}"#[..],
            &br#"{"jsonrpc":"2.0","id":1,"method":"core.ping","params":{"x":1}}"#[..],
            &br#"{"jsonrpc":"2.0","id":1,"method":"core.ping","params":{},"extra":1}"#[..],
            &br#"{"jsonrpc":"2.0","id":1,"id":2,"method":"core.ping","params":{}}"#[..],
            &br#"{"jsonrpc":"2.0","id":null,"method":"core.ping","params":{}}"#[..],
            &br#"{"jsonrpc":"2.0","id":1,"method":"core.ping"}"#[..],
            &br#"{"jsonrpc":"2.0","id":1,"method":"core.ping","params":{}} trailing"#[..],
        ] {
            assert!(dispatch(input).is_none());
        }
        assert!(dispatch(&vec![b' '; MAX_FRAME + 1]).is_none());
    }

    #[test]
    fn bounds_frame_before_allocation() {
        assert_eq!(frame_length(0u32.to_be_bytes()), None);
        assert_eq!(
            frame_length((MAX_FRAME as u32).to_be_bytes()),
            Some(MAX_FRAME)
        );
        assert_eq!(frame_length((MAX_FRAME as u32 + 1).to_be_bytes()), None);
        assert_eq!(frame_length(u32::MAX.to_be_bytes()), None);
    }

    #[test]
    fn proof_binds_role_session_and_both_nonces() {
        let key = [1; 32];
        let transcript = Transcript {
            protocol_version: PROTOCOL_VERSION,
            generation: [6; 32],
            session: [2; 32],
            endpoint: [7; 32],
            record_hash: [8; 32],
            client_nonce: [3; 32],
            server_nonce: [4; 32],
        };
        let tag = proof(&key, Role::Server, &transcript);
        assert!(verify_proof(&key, Role::Server, &transcript, &tag));
        assert!(!verify_proof(&key, Role::Client, &transcript, &tag));
        assert!(!verify_proof(&[9; 32], Role::Server, &transcript, &tag));
        for changed in [
            Transcript {
                protocol_version: PROTOCOL_VERSION + 1,
                ..transcript
            },
            Transcript {
                generation: [5; 32],
                ..transcript
            },
            Transcript {
                session: [5; 32],
                ..transcript
            },
            Transcript {
                endpoint: [5; 32],
                ..transcript
            },
            Transcript {
                record_hash: [5; 32],
                ..transcript
            },
            Transcript {
                client_nonce: [5; 32],
                ..transcript
            },
            Transcript {
                server_nonce: [5; 32],
                ..transcript
            },
        ] {
            assert!(!verify_proof(&key, Role::Server, &changed, &tag));
        }
        assert!(!verify_proof(&key, Role::Server, &transcript, &tag[..31]));
    }

    #[test]
    fn prior_proof_is_rejected_for_a_new_handshake() {
        let key = [11; 32];
        let old = Transcript {
            protocol_version: PROTOCOL_VERSION,
            generation: [10; 32],
            session: [12; 32],
            endpoint: [16; 32],
            record_hash: [17; 32],
            client_nonce: [13; 32],
            server_nonce: [14; 32],
        };
        let new = Transcript {
            server_nonce: [15; 32],
            ..old
        };
        for role in [Role::Client, Role::Server] {
            let old_proof = proof(&key, role, &old);
            assert!(!verify_proof(&key, role, &new, &old_proof));
        }
    }
}
