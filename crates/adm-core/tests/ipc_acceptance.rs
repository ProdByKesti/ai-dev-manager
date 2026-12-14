//! WO123-F native production-path acceptance candidates. Windows only.
//! Run serially in an isolated session with no other ADM Core instance.
#![cfg(windows)]

use std::{
    io::{BufRead, BufReader, Write},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(30);

enum StderrEvent {
    Line(String),
    Eof,
    ReadError,
}

fn read_stderr(reader: impl std::io::Read, sender: mpsc::Sender<StderrEvent>) {
    let mut reader = BufReader::new(reader);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => {
                let _ = sender.send(StderrEvent::Eof);
                break;
            }
            Ok(_) => {
                if line.ends_with('\n') {
                    line.pop();
                    if line.ends_with('\r') {
                        line.pop();
                    }
                }
                let _ = sender.send(StderrEvent::Line(line));
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = sender.send(StderrEvent::ReadError);
                break;
            }
        }
    }
}

#[test]
fn stderr_read_error_after_stop_marker_is_not_eof() {
    struct FaultAfterMarker(bool);
    impl std::io::Read for FaultAfterMarker {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 {
                return Err(std::io::Error::other("synthetic read failure"));
            }
            self.0 = true;
            let marker = b"core: stopped\n";
            buf[..marker.len()].copy_from_slice(marker);
            Ok(marker.len())
        }
    }
    let (sender, receiver) = mpsc::channel();
    read_stderr(FaultAfterMarker(false), sender);
    assert!(matches!(receiver.recv(), Ok(StderrEvent::Line(line)) if line == "core: stopped"));
    assert!(matches!(receiver.recv(), Ok(StderrEvent::ReadError)));
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

struct SupervisedFixture {
    child: Child,
    directory: PathBuf,
    confirmed_exit: bool,
    label: &'static str,
}

impl SupervisedFixture {
    fn start() -> (Self, mpsc::Receiver<StderrEvent>) {
        let directory =
            std::env::temp_dir().join(format!("adm-acceptance-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory).expect("create isolated fixture directory");
        let database = directory.join("core.sqlite");
        let mut child = Command::new(env!("CARGO_BIN_EXE_adm-core"))
            .arg("supervise")
            .arg(database)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start actual supervisor");
        let stderr = child.stderr.take().expect("supervisor stderr");
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || read_stderr(stderr, sender));
        (
            Self {
                child,
                directory,
                confirmed_exit: false,
                label: "fixture",
            },
            receiver,
        )
    }

    fn await_ready(&mut self, lines: &mpsc::Receiver<StderrEvent>) {
        let deadline = Instant::now() + LIMIT;
        loop {
            assert!(
                self.child.try_wait().expect("observe supervisor").is_none(),
                "supervisor exited before authenticated readiness"
            );
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "authenticated supervisor readiness timed out"
            );
            match lines.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(StderrEvent::Line(line)) if line == "supervisor: ready" => return,
                Ok(StderrEvent::Line(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(StderrEvent::Eof | StderrEvent::ReadError) => {
                    panic!("supervisor diagnostics ended before readiness")
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("supervisor diagnostics closed before readiness")
                }
            }
        }
    }

    fn shutdown(&mut self) {
        let mut input = self.child.stdin.take().expect("supervisor control channel");
        input
            .write_all(b"shutdown\n")
            .expect("request cooperative shutdown");
        drop(input);
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.child.try_wait().expect("observe supervisor exit") {
                self.confirmed_exit = true;
                assert!(
                    status.success(),
                    "supervisor reported unsuccessful shutdown"
                );
                return;
            }
            assert!(
                Instant::now() < deadline,
                "shutdown unconfirmed; fixture retained"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for SupervisedFixture {
    fn drop(&mut self) {
        // Do not kill the process or remove its database when cleanup is unknown.
        drop(self.child.stdin.take());
        let mut observation = "deadline";
        let mut exit_code = None;
        let mut native_error = None;
        if !self.confirmed_exit {
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                match self.child.try_wait() {
                    Ok(Some(status)) => {
                        observation = "exited";
                        exit_code = status.code();
                        self.confirmed_exit = self.label != "contender" && status.success();
                        break;
                    }
                    Ok(None) => thread::sleep(Duration::from_millis(20)),
                    Err(error) => {
                        observation = "wait_error";
                        native_error = error.raw_os_error();
                        break;
                    }
                }
            }
        }
        if self.confirmed_exit {
            let _ = std::fs::remove_dir_all(&self.directory);
        } else {
            eprintln!("WO180 cleanup label={} observation={} exit_code={exit_code:?} native_error={native_error:?}", self.label, observation);
            eprintln!("acceptance fixture cleanup unconfirmed; directory retained");
        }
    }
}

// Reconstruct only fixed stage names and canonical numeric error codes; never
// forward arbitrary child stderr, paths, credentials, or error messages.
fn forward_startup_diagnostic(line: &str) {
    let Some(rest) = line.strip_prefix("WO180 stage=") else {
        return;
    };
    let Some((stage, code)) = rest.split_once(" native_code=") else {
        return;
    };
    if !matches!(
        stage,
        "ownership_acquire"
            | "execution_context"
            | "pipe_unavailable"
            | "pipe_instance"
            | "begin_accept"
            | "publish_discovery"
            | "discovery_identity"
            | "mapping_descriptor"
            | "event_descriptor"
            | "create_mapping"
            | "create_mapping_collision"
            | "mapping_object_verify"
            | "mapping_duplicate"
            | "mapping_handle_verify"
            | "create_event"
            | "create_event_collision"
            | "event_object_verify"
            | "event_duplicate"
            | "event_handle_verify"
    ) {
        return;
    }
    if code != "none"
        && !code
            .parse::<i32>()
            .ok()
            .is_some_and(|v| v.to_string() == code)
    {
        return;
    }
    eprintln!("WO180 contender stage={stage} native_code={code}");
}

// Isolate a potentially blocked client in a dedicated test subprocess. A forced
// stop is always reported as failure, never as confirmed product cleanup.
fn bounded_ping(id: u64) -> std::io::Result<()> {
    let mut child = Command::new(std::env::current_exe().expect("test executable"))
        .args(["--exact", "client_ping_subprocess", "--nocapture"])
        .env("ADM_WO123_F3_CLIENT_ID", id.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start client subprocess");
    let deadline = Instant::now() + LIMIT;
    loop {
        if let Some(status) = child.try_wait().expect("observe client subprocess") {
            let mut output = String::new();
            use std::io::Read;
            child
                .stdout
                .take()
                .expect("client output")
                .read_to_string(&mut output)
                .expect("read client result");
            if !status.success() {
                panic!("client subprocess failed; cleanup not established");
            }
            return if output.contains("WO123_F3_PING_OK") {
                Ok(())
            } else if output.contains("WO123_F3_PING_DENIED") {
                Err(std::io::Error::other("authenticated ping denied"))
            } else {
                panic!("client result missing; cleanup not established")
            };
        }
        if Instant::now() >= deadline {
            let killed = child.kill().is_ok();
            let reap_deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < reap_deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            panic!(
                "{}",
                if killed {
                    "client deadline exceeded; subprocess termination requested; product cleanup unconfirmed"
                } else {
                    "client deadline exceeded; subprocess termination and product cleanup unconfirmed"
                }
            );
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn client_ping_subprocess() {
    let Some(id) = std::env::var_os("ADM_WO123_F3_CLIENT_ID") else {
        return;
    };
    let id: u64 = id.to_string_lossy().parse().expect("client request id");
    match adm_core::ipc::ping(id) {
        Ok(()) => println!("WO123_F3_PING_OK"),
        Err(error) => {
            let message = error.to_string();
            assert!(!message.contains("protected_key"));
            assert!(!message.contains("client_nonce"));
            assert!(!message.contains("server_nonce"));
            println!("WO123_F3_PING_DENIED");
        }
    }
    assert_eq!(
        adm_core::ipc::retry_client_cleanup(),
        0,
        "client cleanup unconfirmed"
    );
}

#[test]
fn ac01_supervised_start_and_independent_reconnect() {
    let (mut fixture, lines) = SupervisedFixture::start();
    // In the production path this message follows the supervisor's successful
    // authenticated ping bound to its own Child handle.
    fixture.await_ready(&lines);
    bounded_ping(0x1234).expect("first independent authenticated typed ping");
    bounded_ping(0x5678).expect("independent reconnect and typed ping");
    assert!(fixture
        .child
        .try_wait()
        .expect("supervisor status")
        .is_none());
    // The listener has been rearmed, so shutdown exercises a pending accept.
    fixture.shutdown();
    assert_eq!(
        adm_core::ipc::retry_client_cleanup(),
        0,
        "client I/O cleanup remains unconfirmed"
    );
}

#[test]
fn ac02_absent_service_is_denied_without_credentials() {
    // This test must run in a clean, isolated logon session without another Core.
    let error = bounded_ping(0x9999).expect_err("an absent service must not authorize ping");
    let message = error.to_string();
    assert!(!message.contains("protected_key"));
    assert!(!message.contains("client_nonce"));
    assert!(!message.contains("server_nonce"));
    assert_eq!(
        adm_core::ipc::retry_client_cleanup(),
        0,
        "client I/O cleanup remains unconfirmed"
    );
}

#[test]
fn competing_discovery_initialization_fails_under_supervision() {
    let (mut owner, owner_lines) = SupervisedFixture::start();
    owner.label = "owner";
    owner.await_ready(&owner_lines);
    let (mut contender, lines) = SupervisedFixture::start();
    contender.label = "contender";
    let deadline = Instant::now() + LIMIT;
    let mut collision = false;
    let mut mapping_denied = false;
    let mut core_stopped = false;
    let mut ready = false;
    let mut eof = false;
    let status = loop {
        while let Ok(event) = lines.try_recv() {
            match event {
                StderrEvent::Line(line) => {
                    forward_startup_diagnostic(&line);
                    collision |= line.contains("discovery collision");
                    mapping_denied |= line == "WO180 stage=create_mapping native_code=5";
                    core_stopped |= line == "core: stopped";
                    ready |= line == "supervisor: ready";
                }
                StderrEvent::Eof => eof = true,
                StderrEvent::ReadError => {
                    panic!("contender output read error; cleanup unconfirmed")
                }
            }
        }
        if let Some(status) = contender
            .child
            .try_wait()
            .expect("observe contender supervisor")
        {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "contender startup cleanup unconfirmed"
        );
        thread::sleep(Duration::from_millis(20));
    };
    // Drain diagnostics to EOF so a late readiness or collision line cannot be missed.
    while !eof {
        match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(StderrEvent::Line(line)) => {
                forward_startup_diagnostic(&line);
                collision |= line.contains("discovery collision");
                mapping_denied |= line == "WO180 stage=create_mapping native_code=5";
                core_stopped |= line == "core: stopped";
                ready |= line == "supervisor: ready";
            }
            Ok(StderrEvent::Eof) => eof = true,
            Ok(StderrEvent::ReadError) => {
                panic!("contender output read error; cleanup unconfirmed")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("contender output channel disconnected without EOF; cleanup unconfirmed")
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("contender output completion unconfirmed")
            }
        }
    }
    assert!(
        !status.success(),
        "contending supervisor unexpectedly succeeded"
    );
    assert!(!ready, "contending supervisor reported readiness");
    // The Core emits this only after ownership drainage and storage close.
    assert!(core_stopped, "contender Core cleanup unconfirmed");
    assert!(eof, "contender output EOF unconfirmed");
    contender.confirmed_exit = true;
    assert!(owner
        .child
        .try_wait()
        .expect("observe original supervisor")
        .is_none());
    bounded_ping(0x331).expect("original Core must remain available");
    // In this controlled same-identity fixture the authenticated owner still
    // holds discovery. Its read-only ACL can deny CreateFileMappingW's broader
    // access before Windows reports ERROR_ALREADY_EXISTS. Do not treat other
    // access denials as a collision.
    assert!(
        collision || mapping_denied,
        "failure did not identify IPC discovery initialization"
    );
    owner.shutdown();
}
