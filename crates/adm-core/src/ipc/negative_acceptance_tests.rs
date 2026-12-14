//! WO123-F2: native negative exchanges against the actual Core service.
//! Test-only code; run serially in an isolated Windows logon session.
use super::*;
use std::{
    io::{self, BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(20);
const FLAG: &str = "ADM_WO123_F2_SERVER";
const DB: &str = "ADM_WO123_F2_DATABASE";

// A fresh process is needed because terminal admission is process-wide and final.
#[test]
fn native_server_fixture() {
    if std::env::var_os(FLAG).is_none() {
        return;
    }
    let path = PathBuf::from(std::env::var_os(DB).expect("fixture database"));
    crate::process::serve(&path).expect("production Core service");
}

fn capture(target: &Arc<Mutex<(Vec<u8>, bool)>>, bytes: &[u8]) {
    let mut output = target.lock().unwrap();
    if output.0.len().saturating_add(bytes.len()) > 65536 {
        output.1 = true;
        return;
    }
    output.0.extend_from_slice(bytes);
}

/// Capture raw bytes even if a credential would not be valid UTF-8. Both the
/// per-stream read and accumulated output are bounded.
fn read_output<R: Read>(
    source: R,
    target: &Arc<Mutex<(Vec<u8>, bool)>>,
    mut observe: impl FnMut(&str),
) {
    let mut reader = BufReader::new(source.take(65537));
    let mut total = 0usize;
    loop {
        let mut bytes = Vec::new();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(count) => {
                total += count;
                capture(target, &bytes);
                observe(&String::from_utf8_lossy(&bytes));
            }
            Err(_) => {
                target.lock().unwrap().1 = true;
                break;
            }
        }
    }
    if total >= 65537 {
        target.lock().unwrap().1 = true;
    }
}

// Only relay the bounded metadata emitted by windows_security; never forward
// arbitrary fixture stderr or unrecognized fields as diagnostic evidence.
// Parse only fixed, canonical metadata emitted at a failed security check.
fn valid_wo140_diagnostic(line: &str) -> bool {
    if line.len() > 512 {
        return false;
    }
    let line = line
        .strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line);
    let Some(rest) = line.strip_prefix("WO140 ") else {
        return false;
    };
    let mut tokens = rest.split(' ');
    let Some(stage) = tokens.next().and_then(|v| v.strip_prefix("stage=")) else {
        return false;
    };
    let Some(predicate) = tokens.next().and_then(|v| v.strip_prefix("predicate=")) else {
        return false;
    };
    let exact = matches!(
        stage,
        "client_mapping"
            | "client_event"
            | "creator_mapping_duplicate"
            | "creator_event_duplicate"
            | "test_handle_exact"
    );
    let contains = matches!(stage, "original_mapping" | "original_event");
    let object = matches!(
        stage,
        "connected_pipe"
            | "kernel_object"
            | "client_mapping_object"
            | "client_event_object"
            | "creator_mapping_object"
            | "creator_event_object"
    );
    // Field order is the emitter's order. No optional fields are emitted.
    let schema = match predicate {
        "handle_information" if exact || contains => "query_ok:f expected:h32",
        "inheritance" if exact || contains => "inherited:t expected:h32",
        "native_object_query" if exact || contains => "ntstatus:h32 expected:h32",
        "access_exact" if exact => "expected:h32 actual:h32",
        "access_contains" if contains => "required:h32 actual:h32",
        "get_security_info" if object => "status:d32",
        "descriptor_present" | "owner_equal" | "acl_valid" | "ace_present" if object => "value:f",
        "components" if object => "owner_present:b dacl_pointer_present:b identity_present:b",
        "descriptor_control_query" | "get_ace" if object => "query_ok:f",
        "dacl_control" if object => "present:b protected:b expected_mask:h16 actual:h16",
        "ace_count" if object => "expected:one actual:d16",
        "acl_bounds_overflow" if object => "",
        "ace_bounds" if object => "valid:f",
        "ace_fields" if object => "expected_type:zero actual_type:d8 expected_flags:zero actual_flags:d8 expected_size:twenty actual_size:d16 expected_mask:h32 allow_generic_all:b actual_mask:h32 sid_equal_owner_rights:b",
        _ => return false,
    };
    let mut fields = Vec::new();
    for spec in schema.split_whitespace() {
        let (key, kind) = spec.split_once(':').unwrap();
        let Some((actual_key, value)) = tokens.next().and_then(|v| v.split_once('=')) else {
            return false;
        };
        if actual_key != key || !wo140_value(value, kind) {
            return false;
        }
        fields.push((key, value));
    }
    if tokens.next().is_some() {
        return false;
    }
    let value = |key| {
        fields
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| *v)
            .unwrap_or("")
    };
    let hex =
        |key| u32::from_str_radix(value(key).strip_prefix("0x").unwrap_or(""), 16).unwrap_or(0);
    let handle_mask = match stage {
        "client_mapping" => Some(0x20004),
        "client_event" => Some(0x120000),
        "creator_mapping_duplicate" | "original_mapping" => Some(0x20006),
        "creator_event_duplicate" | "original_event" => Some(0x120002),
        _ => None,
    };
    let mask_key = if predicate == "access_contains" {
        "required"
    } else {
        "expected"
    };
    if let Some(mask) = handle_mask {
        if hex(mask_key) != mask {
            return false;
        }
    }
    match predicate {
        "native_object_query" => hex("ntstatus") >= 0x8000_0000,
        "access_exact" => hex("expected") != hex("actual"),
        "access_contains" => hex("actual") & hex("required") != hex("required"),
        "get_security_info" => value("status") != "0",
        "components" => [
            value("owner_present"),
            value("dacl_pointer_present"),
            value("identity_present"),
        ]
        .contains(&"false"),
        "dacl_control" => {
            let actual = hex("actual");
            hex("expected_mask") == 0x1004
                && (actual & 4 != 0) == (value("present") == "true")
                && (actual & 0x1000 != 0) == (value("protected") == "true")
                && actual & 0x1004 != 0x1004
        }
        "ace_count" => value("actual") != "1",
        "ace_fields" => {
            let generic = value("allow_generic_all") == "true";
            let expected = hex("expected_mask");
            let expected_matches_stage = match stage {
                "client_mapping_object" | "creator_mapping_object" => expected == 0x20004,
                "client_event_object" | "creator_event_object" => expected == 0x120000,
                "connected_pipe" => expected == 0x1f01ff,
                "kernel_object" => matches!(expected, 0x20004 | 0x120000),
                _ => false,
            };
            expected_matches_stage
                && generic == (stage == "connected_pipe")
                && (value("actual_type") != "0"
                    || value("actual_flags") != "0"
                    || value("actual_size") != "20"
                    || (hex("actual_mask") != hex("expected_mask")
                        && !(generic && hex("actual_mask") == 0x1000_0000))
                    || value("sid_equal_owner_rights") == "false")
        }
        _ => true,
    }
}

fn wo140_value(value: &str, kind: &str) -> bool {
    match kind {
        "b" => matches!(value, "true" | "false"),
        "f" => value == "false",
        "t" => value == "true",
        "zero" => value == "0",
        "one" => value == "1",
        "twenty" => value == "20",
        "d8" | "d16" | "d32" => {
            let max = match kind {
                "d8" => u8::MAX as u64,
                "d16" => u16::MAX as u64,
                _ => u32::MAX as u64,
            };
            value
                .parse::<u64>()
                .ok()
                .is_some_and(|n| n <= max && n.to_string() == value)
        }
        "h16" | "h32" => value
            .strip_prefix("0x")
            .and_then(|digits| u32::from_str_radix(digits, 16).ok())
            .is_some_and(|n| (kind != "h16" || n <= u16::MAX as u32) && format!("{n:#x}") == value),
        _ => false,
    }
}

fn forward_wo140_diagnostic(line: &str) {
    if valid_wo140_diagnostic(line) {
        let _ = writeln!(io::stderr().lock(), "{}", line.trim_end());
    }
}

#[test]
fn wo142_schema_accepts_each_emitted_predicate() {
    // The field names, order and representations mirror the 18 emitter formats.
    let lines = [
        "WO140 stage=client_mapping predicate=handle_information query_ok=false expected=0x20004",
        "WO140 stage=client_event predicate=inheritance inherited=true expected=0x120000",
        "WO140 stage=original_mapping predicate=native_object_query ntstatus=0xc0000001 expected=0x20006",
        "WO140 stage=creator_mapping_duplicate predicate=access_exact expected=0x20006 actual=0x0",
        "WO140 stage=original_event predicate=access_contains required=0x120002 actual=0x0",
        "WO140 stage=connected_pipe predicate=get_security_info status=5",
        "WO140 stage=kernel_object predicate=descriptor_present value=false",
        "WO140 stage=kernel_object predicate=components owner_present=true dacl_pointer_present=false identity_present=true",
        "WO140 stage=connected_pipe predicate=owner_equal value=false",
        "WO140 stage=kernel_object predicate=descriptor_control_query query_ok=false",
        "WO140 stage=kernel_object predicate=dacl_control present=true protected=false expected_mask=0x1004 actual=0x4",
        "WO140 stage=connected_pipe predicate=acl_valid value=false",
        "WO140 stage=kernel_object predicate=ace_count expected=1 actual=2",
        "WO140 stage=kernel_object predicate=get_ace query_ok=false",
        "WO140 stage=connected_pipe predicate=ace_present value=false",
        "WO140 stage=kernel_object predicate=acl_bounds_overflow",
        "WO140 stage=connected_pipe predicate=ace_bounds valid=false",
        "WO140 stage=kernel_object predicate=ace_fields expected_type=0 actual_type=0 expected_flags=0 actual_flags=0 expected_size=20 actual_size=20 expected_mask=0x20004 allow_generic_all=false actual_mask=0x0 sid_equal_owner_rights=true",
    ];
    assert_eq!(lines.len(), 18);
    for line in lines {
        assert!(valid_wo140_diagnostic(line), "{line}");
    }
    for (stage, mask) in [
        ("client_mapping", "0x20004"),
        ("client_event", "0x120000"),
        ("creator_mapping_duplicate", "0x20006"),
        ("creator_event_duplicate", "0x120002"),
        ("test_handle_exact", "0x0"),
        ("original_mapping", "0x20006"),
        ("original_event", "0x120002"),
    ] {
        let line = format!(
            "WO140 stage={stage} predicate=handle_information query_ok=false expected={mask}"
        );
        assert!(valid_wo140_diagnostic(&line), "{line}");
    }
    for stage in [
        "connected_pipe",
        "kernel_object",
        "client_mapping_object",
        "client_event_object",
        "creator_mapping_object",
        "creator_event_object",
    ] {
        let line = format!("WO140 stage={stage} predicate=descriptor_present value=false");
        assert!(valid_wo140_diagnostic(&line), "{line}");
    }
    for (stage, mask, generic) in [
        ("client_mapping_object", "0x20004", false),
        ("creator_mapping_object", "0x20004", false),
        ("client_event_object", "0x120000", false),
        ("creator_event_object", "0x120000", false),
        ("connected_pipe", "0x1f01ff", true),
        ("kernel_object", "0x20004", false),
        ("kernel_object", "0x120000", false),
    ] {
        let line = format!("WO140 stage={stage} predicate=ace_fields expected_type=0 actual_type=0 expected_flags=0 actual_flags=0 expected_size=20 actual_size=20 expected_mask={mask} allow_generic_all={generic} actual_mask=0x0 sid_equal_owner_rights=true");
        assert!(valid_wo140_diagnostic(&line), "{line}");
    }
}

#[test]
fn wo142_schema_rejects_malformed_and_inconsistent_metadata() {
    let invalid = [
        "WO140 stage=client_mapping predicate=handle_information query_ok=abc expected=0x20004",
        "WO140 stage=client_mapping predicate=access_exact expected=0x20004 actual=xxx",
        "WO140 stage=client_mapping predicate=handle_information query_ok=false",
        "WO140 stage=client_mapping predicate=handle_information query_ok=false expected=0x20004 expected=0x20004",
        "WO140 stage=client_mapping predicate=handle_information query_ok=false expected=0x20004 extra=1",
        "WO140 stage=client_mapping predicate=handle_information query_ok=False expected=0x20004",
        "WO140 stage=client_mapping predicate=handle_information query_ok=false expected=0x020004",
        "WO140 stage=client_mapping predicate=handle_information query_ok=false expected=0x100000000",
        "WO140 stage=kernel_object predicate=ace_count expected=1 actual=65536",
        "WO140 stage=kernel_object predicate=ace_count expected=1 actual=02",
        "WO140 stage=original_mapping predicate=access_exact expected=0x1 actual=0x0",
        "WO140 stage=connected_pipe predicate=inheritance inherited=true expected=0x0",
        "WO140 stage=unknown predicate=acl_bounds_overflow",
        "WO140 stage=kernel_object predicate=unknown",
        "WO140 stage=kernel_object predicate=components owner_present=true dacl_pointer_present=true identity_present=true",
        "WO140 stage=client_mapping predicate=access_exact expected=0x20004 actual=0x20004",
        "WO140 stage=kernel_object predicate=dacl_control present=false protected=false expected_mask=0x1004 actual=0x4",
        "WO140 stage=kernel_object predicate=ace_count expected=1 actual=1",
        "WO140 stage=kernel_object predicate=acl_bounds_overflow\t",
        "WO140 stage=kernel_object predicate=acl_bounds_overflow\nforged",
    ];
    for line in invalid {
        assert!(!valid_wo140_diagnostic(line), "{line}");
    }
    let impossible = "WO140 stage=client_mapping_object predicate=ace_fields expected_type=0 actual_type=0 expected_flags=0 actual_flags=0 expected_size=20 actual_size=20 expected_mask=0xdeadbeef allow_generic_all=false actual_mask=0x0 sid_equal_owner_rights=true";
    assert!(!valid_wo140_diagnostic(impossible));
    for (stage, mask, generic) in [
        ("client_mapping_object", "0x120000", false),
        ("creator_mapping_object", "0x120000", false),
        ("client_event_object", "0x20004", false),
        ("creator_event_object", "0x20004", false),
        ("connected_pipe", "0x20004", true),
        ("kernel_object", "0xdeadbeef", false),
    ] {
        let line = format!("WO140 stage={stage} predicate=ace_fields expected_type=0 actual_type=0 expected_flags=0 actual_flags=0 expected_size=20 actual_size=20 expected_mask={mask} allow_generic_all={generic} actual_mask=0x0 sid_equal_owner_rights=true");
        assert!(!valid_wo140_diagnostic(&line), "{line}");
    }
    let oversized = format!(
        "WO140 stage=kernel_object predicate=acl_bounds_overflow {}",
        "x".repeat(512)
    );
    assert!(!valid_wo140_diagnostic(&oversized));
}

pub(super) struct Server {
    child: Child,
    directory: PathBuf,
    stderr: mpsc::Receiver<String>,
    captured: Arc<Mutex<(Vec<u8>, bool)>>,
    stderr_captured: Arc<Mutex<(Vec<u8>, bool)>>,
    readers_done: mpsc::Receiver<()>,
    clean: bool,
}

impl Server {
    pub(super) fn start() -> Self {
        Self::start_with_recheck_fault(false)
    }

    fn start_with_recheck_fault(inject: bool) -> Self {
        let directory = std::env::temp_dir().join(format!("adm-wo123-f2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).expect("fixture directory");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "ipc::negative_acceptance_tests::native_server_fixture",
                "--nocapture",
            ])
            .env(FLAG, "1")
            .env(DB, directory.join("core.sqlite"))
            .env_remove("ADM_WO123_F21_FAIL_SECOND_RECHECK")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if inject {
            command.env("ADM_WO123_F21_FAIL_SECOND_RECHECK", "1");
        }
        let mut child = command.spawn().expect("start fixture subprocess");
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        let captured = Arc::new(Mutex::new((Vec::new(), false)));
        let stdout_capture = captured.clone();
        let stderr_captured = Arc::new(Mutex::new((Vec::new(), false)));
        let stderr_capture = stderr_captured.clone();
        let (done_tx, done_rx) = mpsc::channel();
        let stdout_done = done_tx.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        thread::spawn(move || {
            read_output(stdout, &stdout_capture, |line| {
                if line.contains("READY") {
                    let _ = ready_tx.send(());
                }
            });
            let _ = stdout_done.send(());
        });
        let (log_tx, log_rx) = mpsc::channel();
        thread::spawn(move || {
            read_output(stderr, &stderr_capture, |line| {
                // The native Core fixture captures stderr internally. Forward only
                // the fixed, bounded security-diagnostic schema to test evidence.
                forward_wo140_diagnostic(line);
                let _ = log_tx.send(line.to_owned());
            });
            let _ = done_tx.send(());
        });
        let fixture = Self {
            child,
            directory,
            stderr: log_rx,
            captured,
            stderr_captured,
            readers_done: done_rx,
            clean: false,
        };
        ready_rx
            .recv_timeout(WAIT)
            .expect("production Core did not become ready");
        fixture
    }

    pub(super) fn await_event(&self, marker: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let line = self
                .stderr
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("server event not observed");
            if line.contains(marker) {
                return;
            }
        }
    }

    pub(super) fn await_marker(&self, marker: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let line = self
                .stderr
                .recv_timeout(remaining)
                .expect("lifecycle observation timed out");
            assert!(
                !line.contains("stage=application_dispatch_entry"),
                "application dispatch reached during lifecycle shutdown"
            );
            if line.contains(marker) {
                return;
            }
        }
    }

    pub(super) fn assert_no_work_after_closure(&self) {
        self.readers_done
            .recv_timeout(WAIT)
            .expect("stdout completion unconfirmed");
        self.readers_done
            .recv_timeout(WAIT)
            .expect("stderr completion unconfirmed");
        let captured = self.stderr_captured.lock().unwrap();
        assert!(!captured.1, "diagnostic output exceeded bound");
        let text = String::from_utf8_lossy(&captured.0);
        let (_, after) = text
            .split_once("WO123-F31 admission=closed")
            .expect("admission closure not observed");
        assert!(
            !after.contains("WO123-F31 io=submitted"),
            "server I/O submitted after admission closure"
        );
        assert!(
            !after.contains("stage=application_dispatch_entry"),
            "dispatch occurred after admission closure"
        );
    }

    fn rejection(&self, required_stage: &str, secret: &[u8]) -> bool {
        let deadline = Instant::now() + WAIT;
        let mut stage = false;
        let mut dispatched = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let line = self
                .stderr
                .recv_timeout(remaining)
                .expect("server rejection not observed");
            assert!(
                !line
                    .as_bytes()
                    .windows(secret.len())
                    .any(|part| part == secret),
                "credential bytes appeared in diagnostics"
            );
            let hex: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
            assert!(
                !line.to_ascii_lowercase().contains(&hex),
                "credential encoding appeared in diagnostics"
            );
            if line.contains("stage=server_connection") {
                stage = false;
                dispatched = false;
            }
            if line.contains("stage=application_dispatch_entry") {
                dispatched = true;
            }
            if line.contains(required_stage) {
                stage = true;
            }
            if line.contains("core: IPC connection rejected") {
                break;
            }
        }
        assert!(stage, "expected authentication phase was not observed");
        dispatched
    }

    fn assert_no_secret_in_output(&self, secret: &[u8]) {
        self.readers_done
            .recv_timeout(WAIT)
            .expect("stdout completion unconfirmed");
        self.readers_done
            .recv_timeout(WAIT)
            .expect("stderr completion unconfirmed");
        let hex: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
        for stream in [&self.captured, &self.stderr_captured] {
            let captured = stream.lock().unwrap();
            assert!(!captured.1, "diagnostic output exceeded bound");
            assert!(
                !captured.0.windows(secret.len()).any(|part| part == secret),
                "credential bytes appeared in output"
            );
            let text = String::from_utf8_lossy(&captured.0).to_ascii_lowercase();
            assert!(!text.contains(&hex), "credential hex appeared in output");
        }
    }

    pub(super) fn request_shutdown(&mut self) {
        let mut input = self.child.stdin.take().expect("server stdin");
        input
            .write_all(b"shutdown\n")
            .expect("cooperative shutdown");
        drop(input);
    }

    pub(super) fn shutdown(&mut self) {
        self.request_shutdown();
        self.wait_shutdown();
    }

    pub(super) fn wait_shutdown(&mut self) {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("server status") {
                self.clean = status.success();
                assert!(self.clean, "server shutdown failed");
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("server shutdown unconfirmed; fixture retained");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        if !self.clean {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                match self.child.try_wait() {
                    Ok(Some(status)) => {
                        self.clean = status.success();
                        break;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(20)),
                    Err(_) => break,
                }
            }
        }
        if self.clean {
            let _ = std::fs::remove_dir_all(&self.directory);
        } else {
            eprintln!("WO123-F2 server cleanup unconfirmed; fixture retained");
        }
    }
}

struct Secret([u8; 32]);
impl Drop for Secret {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

fn send(pipe: &mut windows_pipe_owner::ConnectedPipe<'_>, frame: &[u8], deadline: Instant) {
    pipe.begin_write_frame(frame, deadline)
        .expect("begin framed write");
    assert!(pipe.drive_frame().expect("write frame").is_some());
}

fn receive(
    pipe: &mut windows_pipe_owner::ConnectedPipe<'_>,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    pipe.begin_read_frame(deadline)?;
    pipe.drive_frame()?
        .ok_or_else(|| io::Error::other("incomplete frame"))
}

fn denied_read(pipe: &mut windows_pipe_owner::ConnectedPipe<'_>, deadline: Instant, secret: &[u8]) {
    let error = match receive(pipe, deadline) {
        Ok(_) => panic!("server returned a frame after rejected exchange"),
        Err(error) => error,
    };
    let detail = error.to_string();
    let hex: String = secret.iter().map(|byte| format!("{byte:02x}")).collect();
    assert!(
        !detail
            .as_bytes()
            .windows(secret.len())
            .any(|part| part == secret),
        "credential bytes appeared in error"
    );
    assert!(
        !detail.to_ascii_lowercase().contains(&hex),
        "credential hex appeared in error"
    );
    assert!(
        matches!(
            error.kind(),
            io::ErrorKind::BrokenPipe
                | io::ErrorKind::UnexpectedEof
                | io::ErrorKind::ConnectionReset
        ) || matches!(error.raw_os_error(), Some(109 | 232 | 233)),
        "denial was not a confirmed closed connection"
    );
}

#[test]
fn invalid_proof_rejected_before_dispatch_and_service_recovers() {
    let mut server = Server::start();
    let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
    let mut pipe = discovery.connect(4000).expect("actual connection");
    let secret = Secret(
        windows_dpapi::unprotect(&pipe.record.protected_key, &pipe.record.session)
            .expect("test credential"),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut hello = vec![1];
    hello.extend_from_slice(&[0x45; 32]);
    send(&mut pipe, &hello, deadline);
    let challenge = receive(&mut pipe, deadline).expect("server challenge");
    assert_eq!(challenge.len(), 65);
    assert!(
        !challenge
            .windows(secret.0.len())
            .any(|part| part == secret.0),
        "credential bytes appeared in response"
    );
    let mut invalid_proof = vec![3];
    invalid_proof.extend_from_slice(&[0x55; 32]);
    send(&mut pipe, &invalid_proof, deadline);
    denied_read(&mut pipe, deadline, &secret.0);
    drop(pipe);
    assert!(
        !server.rejection("stage=server_verify_proof", &secret.0),
        "dispatch reached during rejected authentication"
    );
    assert_eq!(
        discovery.begin_client_shutdown().pending,
        0,
        "client cleanup unconfirmed"
    );
    drop(discovery);
    super::ping(123).expect("authorized client must recover after rejection");
    server.shutdown();
    server.assert_no_secret_in_output(&secret.0);
}

#[test]
fn malformed_hello_rejected_before_dispatch_and_service_recovers() {
    let mut server = Server::start();
    let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
    let mut pipe = discovery.connect(4000).expect("actual connection");
    let secret = Secret(
        windows_dpapi::unprotect(&pipe.record.protected_key, &pipe.record.session)
            .expect("test credential"),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    send(&mut pipe, &[0x7f], deadline);
    denied_read(&mut pipe, deadline, &secret.0);
    drop(pipe);
    assert!(
        !server.rejection("stage=server_hello", &secret.0),
        "dispatch reached during rejected authentication"
    );
    assert_eq!(
        discovery.begin_client_shutdown().pending,
        0,
        "client cleanup unconfirmed"
    );
    drop(discovery);
    super::ping(124).expect("authorized client must recover after rejection");
    server.shutdown();
    server.assert_no_secret_in_output(&secret.0);
}

#[test]
fn replayed_proof_is_rejected_before_dispatch_and_service_recovers() {
    let mut server = Server::start();
    let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
    let mut first = discovery.connect(4000).expect("first connection");
    let secret = Secret(
        windows_dpapi::unprotect(&first.record.protected_key, &first.record.session)
            .expect("test credential"),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let binding = handshake::Binding::from_record(&first.record);
    let (hello, client) =
        auth_exchange::ClientAwaitServer::start(&secret.0, binding, deadline).expect("real hello");
    send(&mut first, &hello, deadline);
    let first_challenge = receive(&mut first, deadline).expect("first challenge");
    let (proof, client) = client
        .receive(&first_challenge)
        .expect("verify actual server proof");
    send(&mut first, &proof, deadline);
    let finish = receive(&mut first, deadline).expect("server finish");
    client
        .receive(&finish)
        .expect("verify actual server finish");
    for frame in [&hello, &first_challenge, &proof, &finish] {
        assert!(
            !frame.windows(secret.0.len()).any(|part| part == secret.0),
            "credential bytes appeared in exchange"
        );
    }
    // Deliberately close before a request. The real server rejects the incomplete exchange.
    drop(first);
    assert!(
        !server.rejection("stage=server_verify_proof", &secret.0),
        "dispatch reached during rejected authentication"
    );
    let mut second = discovery.connect(4000).expect("second connection");
    let second_deadline = Instant::now() + Duration::from_secs(4);
    send(&mut second, &hello, second_deadline);
    let second_challenge = receive(&mut second, second_deadline).expect("fresh challenge");
    assert!(
        first_challenge != second_challenge,
        "fresh challenge was repeated"
    );
    send(&mut second, &proof, second_deadline);
    denied_read(&mut second, second_deadline, &secret.0);
    drop(second);
    assert!(
        !server.rejection("stage=server_verify_proof", &secret.0),
        "dispatch reached during rejected authentication"
    );
    assert_eq!(
        discovery.begin_client_shutdown().pending,
        0,
        "client cleanup unconfirmed"
    );
    drop(discovery);
    super::ping(125).expect("authorized client must recover after replay rejection");
    server.shutdown();
    server.assert_no_secret_in_output(&secret.0);
}

#[test]
fn invalid_authenticated_requests_are_denied_before_dispatch() {
    let mut server = Server::start();
    let mut dispatched = false;
    let mut observed_secret = None;
    for (index, request) in [
        &b"not-json"[..],
        &br#"{"jsonrpc":"2.0","id":1,"method":"core.unknown","params":{}}"#[..],
        &br#"{"jsonrpc":"2.0","id":1,"method":"core.ping","params":{"unexpected":1}}"#[..],
    ]
    .into_iter()
    .enumerate()
    {
        let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
        let mut pipe = discovery.connect(4000).expect("actual connection");
        let secret = Secret(
            windows_dpapi::unprotect(&pipe.record.protected_key, &pipe.record.session)
                .expect("test credential"),
        );
        let deadline = Instant::now() + Duration::from_secs(4);
        {
            let mut auth = pipe
                .authenticate(&discovery, deadline, None)
                .expect("real mutual authentication");
            auth.send_test_frame(request, deadline)
                .expect("send test request");
            let error = match auth.receive_test_frame(deadline) {
                Ok(_) => panic!("invalid request received a response"),
                Err(error) => error,
            };
            assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                        | io::ErrorKind::ConnectionReset
                ) || matches!(error.raw_os_error(), Some(109 | 232 | 233)),
                "denial was not a confirmed closed connection"
            );
        }
        drop(pipe);
        dispatched |= server.rejection("stage=server_verify_proof", &secret.0);
        assert_eq!(
            discovery.begin_client_shutdown().pending,
            0,
            "client cleanup unconfirmed"
        );
        drop(discovery);
        super::ping(200 + index as u64)
            .expect("authorized client must recover after rejected request");
        // Scan output accumulated so far without printing the actual secret.
        let captured = server.captured.lock().unwrap();
        assert!(!captured.1, "diagnostic output exceeded bound");
        assert!(
            !captured
                .0
                .windows(secret.0.len())
                .any(|part| part == secret.0),
            "credential bytes appeared in output"
        );
        drop(captured);
        observed_secret = Some(secret);
    }
    server.shutdown();
    server.assert_no_secret_in_output(&observed_secret.as_ref().expect("at least one request").0);
    // The current production implementation parses inside dispatch. This must
    // remain a failing assertion until the implementation enforces this boundary.
    assert!(!dispatched, "invalid request entered application dispatch");
}

#[test]
fn wrong_generation_proof_is_rejected_before_dispatch_and_service_recovers() {
    let mut server = Server::start();
    let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
    let mut pipe = discovery.connect(4000).expect("actual connection");
    let secret = Secret(
        windows_dpapi::unprotect(&pipe.record.protected_key, &pipe.record.session)
            .expect("test credential"),
    );
    let mut generation = pipe.record.generation;
    generation[0] ^= 0x80;
    if generation == [0; 32] {
        generation[1] = 1;
    }
    let stale = rendezvous::ActiveRecord {
        generation,
        session: pipe.record.session,
        endpoint: pipe.record.endpoint,
        protected_key: pipe.record.protected_key.clone(),
        record_hash: pipe.record.record_hash,
    };
    let nonce = [0x67; 32];
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut hello = vec![1];
    hello.extend_from_slice(&nonce);
    send(&mut pipe, &hello, deadline);
    let challenge = receive(&mut pipe, deadline).expect("actual server challenge");
    assert_eq!(challenge.len(), 65);
    assert_eq!(challenge[0], 2);
    let server_nonce: [u8; 32] = challenge[1..33].try_into().unwrap();
    let transcript = handshake::Binding::from_record(&stale)
        .transcript(nonce, server_nonce)
        .expect("valid synthetic stale binding");
    let mut proof = vec![3];
    proof.extend_from_slice(&super::proof(&secret.0, Role::Client, &transcript));
    send(&mut pipe, &proof, deadline);
    denied_read(&mut pipe, deadline, &secret.0);
    drop(pipe);
    assert!(
        !server.rejection("stage=server_verify_proof", &secret.0),
        "dispatch reached during rejected authentication"
    );
    assert_eq!(
        discovery.begin_client_shutdown().pending,
        0,
        "client cleanup unconfirmed"
    );
    drop(discovery);
    super::ping(126).expect("authorized client must recover after generation rejection");
    server.shutdown();
    server.assert_no_secret_in_output(&secret.0);
}

#[test]
fn incomplete_authentication_is_rejected_and_service_recovers() {
    let mut server = Server::start();
    let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
    let mut pipe = discovery.connect(4000).expect("actual connection");
    let secret = Secret(
        windows_dpapi::unprotect(&pipe.record.protected_key, &pipe.record.session)
            .expect("test credential"),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut hello = vec![1];
    hello.extend_from_slice(&[0x38; 32]);
    send(&mut pipe, &hello, deadline);
    let challenge = receive(&mut pipe, deadline).expect("actual server challenge");
    assert_eq!(challenge.len(), 65);
    assert!(
        !challenge
            .windows(secret.0.len())
            .any(|part| part == secret.0),
        "credential bytes appeared in response"
    );
    drop(pipe);
    assert!(
        !server.rejection("stage=server_hello", &secret.0),
        "dispatch reached during incomplete authentication"
    );
    assert_eq!(
        discovery.begin_client_shutdown().pending,
        0,
        "client cleanup unconfirmed"
    );
    drop(discovery);
    super::ping(127).expect("authorized client must recover after incomplete authentication");
    server.shutdown();
    server.assert_no_secret_in_output(&secret.0);
}

#[test]
fn native_discovery_denies_unauthorized_write_and_signal_access() {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ACCESS_DENIED};
    use windows_sys::Win32::System::Memory::{OpenFileMappingW, FILE_MAP_WRITE};
    use windows_sys::Win32::System::Threading::{OpenEventW, EVENT_MODIFY_STATE};
    let mut server = Server::start();
    let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
    let record = discovery.read(4000).expect("actual publication");
    let secret = Secret(
        windows_dpapi::unprotect(&record.protected_key, &record.session).expect("test credential"),
    );
    let (mapping, event) =
        windows_discovery::test_names_for_current_identity().expect("current identity");
    let raw = unsafe { OpenFileMappingW(FILE_MAP_WRITE, 0, mapping.as_ptr()) };
    let error = unsafe { GetLastError() };
    if !raw.is_null() {
        drop(unsafe { OwnedHandle::from_raw_handle(raw) });
        panic!("native mapping write access was granted");
    }
    assert_eq!(
        error, ERROR_ACCESS_DENIED,
        "unexpected mapping denial reason"
    );
    let raw = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, event.as_ptr()) };
    let error = unsafe { GetLastError() };
    if !raw.is_null() {
        drop(unsafe { OwnedHandle::from_raw_handle(raw) });
        panic!("native event signal access was granted");
    }
    assert_eq!(error, ERROR_ACCESS_DENIED, "unexpected event denial reason");
    drop(discovery);
    super::ping(128).expect("authorized client must still work after denied access");
    server.shutdown();
    server.assert_no_secret_in_output(&secret.0);
}

#[test]
fn wrong_supervisor_process_handle_is_rejected_and_service_recovers() {
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let mut server = Server::start();
    let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
    let mut pipe = discovery.connect(4000).expect("actual connection");
    let secret = Secret(
        windows_dpapi::unprotect(&pipe.record.protected_key, &pipe.record.session)
            .expect("test credential"),
    );
    // Synthetic mismatch: this is a genuine handle to the test process, not the
    // server process. It is not exposed as supervisor authority in product code.
    let raw = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE,
            0,
            GetCurrentProcessId(),
        )
    };
    assert!(!raw.is_null(), "open test process handle");
    let wrong = unsafe { OwnedHandle::from_raw_handle(raw) };
    let deadline = Instant::now() + Duration::from_secs(4);
    let error = match pipe.authenticate(&discovery, deadline, Some(&wrong)) {
        Ok(_) => panic!("mismatched supervisor process was accepted"),
        Err(error) => error,
    };
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert!(
        error.to_string().contains("supervisor child mismatch"),
        "wrong failure stage"
    );
    assert!(
        !error.to_string().contains(
            &secret
                .0
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        ),
        "credential appeared in error"
    );
    drop(pipe);
    assert!(
        !server.rejection("stage=server_connection", &secret.0),
        "dispatch reached during rejected connection"
    );
    assert_eq!(
        discovery.begin_client_shutdown().pending,
        0,
        "client cleanup unconfirmed"
    );
    drop(discovery);
    super::ping(129).expect("authorized client must recover after rejected observation");
    server.shutdown();
    server.assert_no_secret_in_output(&secret.0);
}

fn assert_raw_fragment_rejected(fragment: &[u8], recovery_id: u64) {
    let mut server = Server::start();
    let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
    let mut pipe = discovery.connect(4000).expect("actual connection");
    let secret = Secret(
        windows_dpapi::unprotect(&pipe.record.protected_key, &pipe.record.session)
            .expect("test credential"),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    pipe.send_raw_test_fragment(fragment, deadline)
        .expect("send bounded raw fixture");
    // Closing a partial sender produces EOF; it does not claim cancellation completion.
    drop(pipe);
    assert!(
        !server.rejection("stage=server_connection", &secret.0),
        "dispatch reached during rejected framing"
    );
    let cleanup = discovery.begin_client_shutdown();
    assert_eq!(cleanup.live_slots, 0, "client connection remains live");
    assert_eq!(cleanup.pending, 0, "client cleanup unconfirmed");
    drop(discovery);
    super::ping(recovery_id).expect("authorized client must recover after rejected framing");
    server.shutdown();
    server.assert_no_secret_in_output(&secret.0);
}

#[test]
fn zero_length_header_rejected_before_dispatch() {
    assert_raw_fragment_rejected(&0u32.to_be_bytes(), 130);
}

#[test]
fn oversized_length_header_rejected_before_dispatch() {
    assert_raw_fragment_rejected(&((MAX_FRAME as u32) + 1).to_be_bytes(), 131);
}

#[test]
fn partial_header_rejected_before_dispatch() {
    assert_raw_fragment_rejected(&[0, 0], 132);
}

#[test]
fn incomplete_payload_rejected_before_dispatch() {
    assert_raw_fragment_rejected(&[0, 0, 0, 12, 1, 2], 133);
}

#[test]
fn simulated_server_token_recheck_failure_is_denied_and_service_recovers() {
    let mut server = Server::start_with_recheck_fault(true);
    let discovery = windows_discovery::DiscoveryClient::open().expect("actual discovery");
    let mut pipe = discovery.connect(4000).expect("actual connection");
    let secret = Secret(
        windows_dpapi::unprotect(&pipe.record.protected_key, &pipe.record.session)
            .expect("test credential"),
    );
    let deadline = Instant::now() + Duration::from_secs(4);
    let binding = handshake::Binding::from_record(&pipe.record);
    let (hello, client) =
        auth_exchange::ClientAwaitServer::start(&secret.0, binding, deadline).expect("real hello");
    send(&mut pipe, &hello, deadline);
    let challenge = receive(&mut pipe, deadline).expect("actual server challenge");
    let (proof, _client) = client
        .receive(&challenge)
        .expect("verify actual server proof");
    send(&mut pipe, &proof, deadline);
    denied_read(&mut pipe, deadline, &secret.0);
    drop(pipe);
    assert!(
        !server.rejection("stage=simulated_client_recheck_failure", &secret.0),
        "dispatch reached during failed recheck"
    );
    let cleanup = discovery.begin_client_shutdown();
    assert_eq!(cleanup.live_slots, 0, "client connection remains live");
    assert_eq!(cleanup.pending, 0, "client cleanup unconfirmed");
    drop(discovery);
    super::ping(134).expect("authorized client must recover after injected recheck failure");
    server.shutdown();
    server.assert_no_secret_in_output(&secret.0);
}
