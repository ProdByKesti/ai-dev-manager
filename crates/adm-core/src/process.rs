//! Local supervisor and private parent-to-child shutdown channel (M01-06).
//!
//! The supervisor must be launched independently of a desktop client. Its stdin
//! accepts `shutdown` or EOF. It does not expose a network or IPC endpoint.
use std::{
    io::{self, BufRead, Write},
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crate::storage::{ConsumerId, Storage};

// Only this module can construct the production writer capability.
pub(crate) struct CoreWriter(());

#[cfg(test)]
pub(crate) fn test_writer() -> CoreWriter {
    CoreWriter(())
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const POLL: Duration = Duration::from_millis(100);
const START_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

// A single bounded line is sufficient: anything other than the shutdown token
// is an error. EOF is a controlled shutdown, including parent loss.
fn shutdown_reader() -> mpsc::Receiver<io::Result<()>> {
    shutdown_reader_with(|| {})
}

fn shutdown_reader_with(
    on_observed: impl FnOnce() + Send + 'static,
) -> mpsc::Receiver<io::Result<()>> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut bytes = Vec::new();
        let result = loop {
            let mut byte = [0];
            match io::Read::read(&mut input, &mut byte) {
                Ok(0) => break Ok(()),
                Ok(_) if byte[0] == b'\n' => {
                    break if bytes == b"shutdown" || bytes == b"shutdown\r" {
                        Ok(())
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "invalid shutdown signal",
                        ))
                    };
                }
                Ok(_) if bytes.len() < 16 => bytes.push(byte[0]),
                Ok(_) => {
                    break Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "shutdown signal too long",
                    ))
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => break Err(e),
            }
        };
        // Close admission before publishing the result to the service loop.
        on_observed();
        let _ = tx.send(result);
    });
    rx
}

fn cleanup(child: &mut std::process::Child) -> String {
    let kill = child.kill();
    let deadline = Instant::now() + CLEANUP_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return format!("core terminated: {status}"),
            Err(e) => return format!("core termination unconfirmed: {e}; kill: {kill:?}"),
            Ok(None) if Instant::now() >= deadline => {
                return format!("core termination unconfirmed after timeout; kill: {kill:?}")
            }
            Ok(None) => thread::sleep(POLL),
        }
    }
}

fn readiness_reader(output: impl io::Read + Send + 'static) -> mpsc::Receiver<bool> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let ok = io::BufReader::new(output.take(64))
            .read_line(&mut line)
            .is_ok()
            && line == "READY\n";
        let _ = tx.send(ok);
    });
    rx
}

// Test-only fault injection observes the existing write and monitoring paths.
// Non-test builds still call Child::try_wait directly through this wrapper.
#[cfg(all(test, windows))]
thread_local! {
    static MONITOR_FAULTS: std::cell::RefCell<Option<(usize, std::sync::Arc<std::sync::atomic::AtomicUsize>)>> = const { std::cell::RefCell::new(None) };
    static WRITE_OBSERVER: std::cell::RefCell<Option<mpsc::Sender<io::Result<()>>>> = const { std::cell::RefCell::new(None) };
    static START_OBSERVER: std::cell::RefCell<Option<mpsc::Sender<()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(windows)]
fn monitor_startup_child(
    child: &mut std::process::Child,
) -> io::Result<Option<std::process::ExitStatus>> {
    #[cfg(test)]
    if MONITOR_FAULTS.with(|faults| {
        let mut faults = faults.borrow_mut();
        if let Some((remaining, observed)) = faults.as_mut() {
            if *remaining > 0 {
                *remaining -= 1;
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return true;
            }
        }
        false
    }) {
        return Err(io::Error::other("WO89 injected monitor failure"));
    }
    child.try_wait()
}

#[cfg(windows)]
fn startup_failure(
    child: &mut std::process::Child,
    pipe: &mut Option<std::process::ChildStdin>,
    reason: String,
) -> Result<()> {
    eprintln!("supervisor: {reason}; shutdown incomplete, monitoring core");
    #[cfg(test)]
    START_OBSERVER.with(|value| {
        if let Some(observer) = value.borrow_mut().take() {
            let _ = observer.send(());
        }
    });
    if let Some(mut control) = pipe.take() {
        #[cfg(test)]
        let observer = WRITE_OBSERVER.with(|value| value.borrow_mut().take());
        thread::spawn(move || {
            let result = control.write_all(b"shutdown\n");
            #[cfg(test)]
            if let Some(observer) = observer {
                let _ = observer.send(result);
            }
            #[cfg(not(test))]
            let _ = result;
        });
    }
    let mut reported = false;
    loop {
        match monitor_startup_child(child) {
            Ok(Some(status)) => {
                if crate::ipc::retry_client_cleanup() == 0 {
                    return Err(format!("{reason}; core exited: {status}").into());
                }
                if !reported {
                    eprintln!("supervisor: client cleanup incomplete; retaining I/O");
                    reported = true;
                }
            }
            Ok(None) => {}
            Err(error) => {
                if !reported {
                    eprintln!("supervisor: core exit unconfirmed: {error}");
                    reported = true;
                }
            }
        }
        thread::sleep(POLL);
    }
}

fn await_readiness(
    child: &mut std::process::Child,
    ready: mpsc::Receiver<bool>,
    pipe: &mut Option<std::process::ChildStdin>,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        #[cfg(windows)]
        let observation = monitor_startup_child(child);
        #[cfg(not(windows))]
        let observation = child.try_wait();
        match observation {
            Ok(Some(status)) => {
                return Err(format!("core exited unexpectedly before readiness: {status}").into())
            }
            Err(e) => {
                #[cfg(windows)]
                return startup_failure(child, pipe, format!("startup monitoring failed: {e}"));
                #[cfg(not(windows))]
                {
                    drop(pipe.take());
                    return Err(
                        format!("startup monitoring failed: {e}; {}", cleanup(child)).into(),
                    );
                }
            }
            Ok(None) => {}
        }
        match ready.try_recv() {
            Ok(true) => return Ok(()),
            Ok(false) | Err(mpsc::TryRecvError::Disconnected) => {
                #[cfg(windows)]
                return startup_failure(child, pipe, "invalid or missing readiness signal".into());
                #[cfg(not(windows))]
                {
                    drop(pipe.take());
                    return Err(
                        format!("invalid or missing readiness signal; {}", cleanup(child)).into(),
                    );
                }
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            #[cfg(windows)]
            return startup_failure(child, pipe, "core startup timed out".into());
            #[cfg(not(windows))]
            {
                drop(pipe.take());
                return Err(format!("core startup timed out; {}", cleanup(child)).into());
            }
        }
        thread::sleep(POLL);
    }
}

#[cfg(windows)]
fn note_incomplete_shutdown(deadline: &mut Option<Instant>) -> bool {
    if deadline.is_some_and(|value| Instant::now() >= value) {
        *deadline = None;
        eprintln!("supervisor: shutdown incomplete; continuing to monitor core");
        true
    } else {
        false
    }
}

/// Constructible only within the supervisor module from the Child it owns.
#[cfg(windows)]
pub(crate) struct SupervisedCore<'a> {
    child: &'a std::process::Child,
}

#[cfg(windows)]
impl SupervisedCore<'_> {
    pub(crate) fn duplicate_child_handle(&self) -> io::Result<std::os::windows::io::OwnedHandle> {
        use std::os::windows::io::AsHandle;
        self.child.as_handle().try_clone_to_owned()
    }
}

/// Lifecycle integration must call this only with the Child created by supervise.
#[cfg(windows)]
fn ping_supervised_core(child: &std::process::Child, id: u64) -> io::Result<()> {
    let core = SupervisedCore { child };
    crate::ipc::ping_supervised(id, &core)
}

/// Starts and monitors one core child. No automatic restart is attempted.
pub fn supervise(database: &Path) -> Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg("serve")
        .arg(database)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let pipe = match child.stdin.take() {
        Some(pipe) => pipe,
        None => {
            #[cfg(windows)]
            return startup_failure(&mut child, &mut None, "child stdin unavailable".into());
            #[cfg(not(windows))]
            return Err(format!("child stdin unavailable; {}", cleanup(&mut child)).into());
        }
    };
    let output = match child.stdout.take() {
        Some(output) => output,
        None => {
            #[cfg(windows)]
            return startup_failure(
                &mut child,
                &mut Some(pipe),
                "child stdout unavailable".into(),
            );
            #[cfg(not(windows))]
            {
                drop(pipe);
                return Err(format!("child stdout unavailable; {}", cleanup(&mut child)).into());
            }
        }
    };
    let ready = readiness_reader(output);
    let mut pipe = Some(pipe);
    await_readiness(&mut child, ready, &mut pipe, START_TIMEOUT)?;
    #[cfg(windows)]
    if let Err(error) = ping_supervised_core(&child, 0) {
        return startup_failure(
            &mut child,
            &mut pipe,
            format!("authenticated readiness failed: {error}"),
        );
    }
    eprintln!("supervisor: ready");
    let input = shutdown_reader();
    let mut stopping = false;
    let mut shutdown_deadline = None;
    #[cfg(windows)]
    let mut shutdown_error: Option<String> = None;
    #[cfg(windows)]
    let mut monitor_error_reported = false;
    eprintln!("supervisor: starting");
    loop {
        #[cfg(windows)]
        if crate::ipc::retry_client_cleanup() != 0 && !monitor_error_reported {
            eprintln!("supervisor: client cleanup incomplete; retaining I/O");
            monitor_error_reported = true;
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                #[cfg(windows)]
                if crate::ipc::retry_client_cleanup() != 0 {
                    if !monitor_error_reported {
                        eprintln!("supervisor: client cleanup incomplete; retaining I/O");
                        monitor_error_reported = true;
                    }
                    thread::sleep(POLL);
                    continue;
                }
                if stopping && status.success() {
                    #[cfg(windows)]
                    if let Some(error) = shutdown_error {
                        return Err(error.into());
                    }
                    eprintln!("supervisor: stopped");
                    return Ok(());
                }
                return Err(format!("core exited unexpectedly: {status}").into());
            }
            Ok(None) => {}
            Err(e) => {
                #[cfg(windows)]
                if stopping {
                    if !monitor_error_reported {
                        eprintln!("supervisor: shutdown incomplete; core monitoring failed: {e}");
                        monitor_error_reported = true;
                    }
                    thread::sleep(POLL);
                    continue;
                }
                #[cfg(windows)]
                return startup_failure(
                    &mut child,
                    &mut pipe,
                    format!("core monitoring failed: {e}"),
                );
                #[cfg(not(windows))]
                return Err(format!("core monitoring failed: {e}; {}", cleanup(&mut child)).into());
            }
        }
        #[cfg(windows)]
        note_incomplete_shutdown(&mut shutdown_deadline);
        #[cfg(not(windows))]
        if shutdown_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(format!("core shutdown timed out; {}", cleanup(&mut child)).into());
        }
        if !stopping {
            match input.try_recv() {
                Ok(signal) => {
                    stopping = true;
                    shutdown_deadline = Some(Instant::now() + Duration::from_secs(10));
                    eprintln!("supervisor: stopping");
                    if let Err(e) = signal {
                        drop(pipe.take());
                        #[cfg(windows)]
                        {
                            shutdown_error = Some(format!("shutdown channel failed: {e}"));
                            eprintln!(
                                "supervisor: shutdown incomplete; continuing to monitor core"
                            );
                            continue;
                        }
                        #[cfg(not(windows))]
                        return Err(format!(
                            "shutdown channel failed: {e}; {}",
                            cleanup(&mut child)
                        )
                        .into());
                    }
                    let mut control = pipe.take().expect("shutdown pipe available");
                    thread::spawn(move || {
                        let _ = control.write_all(b"shutdown\n");
                    });
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    #[cfg(windows)]
                    return startup_failure(&mut child, &mut pipe, "shutdown reader failed".into());
                    #[cfg(not(windows))]
                    return Err(format!("shutdown reader failed; {}", cleanup(&mut child)).into());
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        thread::sleep(POLL);
    }
}

/// Holds the database lock through storage shutdown and processes persistent events.
pub fn serve(path: &Path) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let storage = runtime.block_on(Storage::open(&CoreWriter(()), path))?;
    #[cfg(windows)]
    let mut ownership = match crate::ipc::CoreIpcOwnership::acquire(storage) {
        Ok(value) => value,
        Err((storage, error)) => {
            crate::ipc::startup_diagnostic("ownership_acquire", &error);
            runtime.block_on(storage.close())?;
            return Err(error.into());
        }
    };
    #[cfg(windows)]
    let storage = ownership.storage();
    let result: Result<()> = (|| {
        #[cfg(windows)]
        let input = shutdown_reader_with(crate::ipc::close_admission);
        #[cfg(not(windows))]
        let input = shutdown_reader();
        let consumer = ConsumerId::new("core-local".into())?;
        #[cfg(windows)]
        let mut service = ownership.start_service()?;
        writeln!(io::stdout().lock(), "READY")?;
        eprintln!("core: running");
        loop {
            match input.try_recv() {
                Ok(Ok(())) => {
                    eprintln!("core: stopping");
                    break Ok(());
                }
                Ok(Err(e)) => break Err(format!("shutdown channel failed: {e}").into()),
                Err(mpsc::TryRecvError::Disconnected) => break Err("shutdown reader failed".into()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            #[cfg(windows)]
            if let Err(error) = service.poll() {
                if crate::ipc::admission_closed() {
                    // The reader closes the gate before sending its result. Wait
                    // for that result rather than misclassifying this race as IPC failure.
                    match input.recv_timeout(Duration::from_secs(1)) {
                        Ok(Ok(())) => {
                            eprintln!("core: stopping");
                            break Ok(());
                        }
                        Ok(Err(e)) => break Err(format!("shutdown channel failed: {e}").into()),
                        Err(_) => break Err("shutdown observation incomplete".into()),
                    }
                }
                break Err(format!("IPC service failure: {error}").into());
            }
            let processed = runtime.block_on(async {
                for event in storage.events().await? {
                    storage.process_event(&consumer, event.id).await?;
                }
                Ok::<_, crate::storage::StorageError>(())
            });
            if let Err(e) = processed {
                break Err(format!("event processing failed: {e}").into());
            }
            thread::sleep(POLL);
        }
    })();
    #[cfg(windows)]
    let storage = {
        let mut reported = false;
        loop {
            match ownership.finish() {
                Ok(storage) => break storage,
                Err(value) => {
                    ownership = value;
                    if !reported {
                        eprintln!("core: shutdown incomplete; retaining ownership");
                        reported = true;
                    }
                    thread::sleep(Duration::from_secs(1));
                }
            }
        }
    };
    runtime.block_on(storage.close())?;
    eprintln!("core: stopped");
    result
}

#[cfg(test)]
mod readiness_tests {
    use super::*;

    #[test]
    fn readiness_accepts_only_the_complete_signal() {
        let reader = readiness_reader(&b"READY\n"[..]);
        assert!(reader.recv_timeout(Duration::from_secs(1)).unwrap());
    }

    #[test]
    fn readiness_rejects_early_eof() {
        let reader = readiness_reader(&b"READ"[..]);
        assert!(!reader.recv_timeout(Duration::from_secs(1)).unwrap());
    }
    // The fixture is enabled only in the test binary, never in the product.
    #[test]
    fn subprocess_fixture() {
        match std::env::var("ADM_LIFECYCLE_TEST_FIXTURE").as_deref() {
            Ok("wait") => thread::sleep(Duration::from_secs(30)),
            Ok("exit") => std::process::exit(17),
            Ok("short") => thread::sleep(Duration::from_millis(500)),
            #[cfg(windows)]
            Ok("gated") => {
                use std::io::Read;
                writeln!(io::stdout(), "WO89_READY").unwrap();
                let mut byte = [0];
                io::stdin().read_exact(&mut byte).unwrap();
                assert_eq!(byte, [b'p']);
                writeln!(io::stdout(), "WO89_ALIVE").unwrap();
                io::stdin().read_exact(&mut byte).unwrap();
                assert_eq!(byte, [b'q']);
                std::process::exit(42);
            }
            #[cfg(windows)]
            Ok("f31_cooperative") => {
                let mut line = String::new();
                io::stdin().read_line(&mut line).unwrap();
                assert_eq!(line, "shutdown\n");
                writeln!(io::stdout(), "WO123_F31_CHILD_SHUTDOWN").unwrap();
                thread::sleep(Duration::from_secs(1));
                std::process::exit(42);
            }
            #[cfg(windows)]
            Ok("closed_stdin") => {
                use std::os::windows::io::AsRawHandle;
                // The fixture owns this inherited read handle; close it before
                // notifying the parent so the attempted write must fail.
                let handle = io::stdin().as_raw_handle();
                assert_ne!(
                    unsafe { windows_sys::Win32::Foundation::CloseHandle(handle as _) },
                    0
                );
                writeln!(io::stdout(), "WO89_CLOSED").unwrap();
                thread::sleep(Duration::from_millis(400));
                writeln!(io::stdout(), "WO89_ALIVE").unwrap();
                thread::sleep(Duration::from_secs(5));
                std::process::exit(42);
            }
            _ => {}
        }
    }

    struct TestChild(std::process::Child);
    impl Drop for TestChild {
        fn drop(&mut self) {
            let message = cleanup(&mut self.0);
            if message.contains("unconfirmed") {
                eprintln!("test fixture: {message}");
            }
        }
    }
    fn fixture(mode: &str) -> TestChild {
        TestChild(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "process::readiness_tests::subprocess_fixture"])
                .env("ADM_LIFECYCLE_TEST_FIXTURE", mode)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    #[cfg(windows)]
    #[test]
    fn shutdown_deadline_keeps_existing_child_alive() {
        let mut child = fixture("wait");
        let mut deadline = Some(Instant::now());
        assert!(note_incomplete_shutdown(&mut deadline));
        assert!(deadline.is_none());
        assert!(!note_incomplete_shutdown(&mut deadline));
        assert!(child.0.try_wait().unwrap().is_none());
    }

    #[cfg(not(windows))]
    #[test]
    fn startup_timeout_terminates_actual_subprocess_within_bound() {
        let mut child = fixture("wait");
        let (_sender, receiver) = mpsc::channel();
        let start = Instant::now();
        let error = await_readiness(
            &mut child.0,
            receiver,
            &mut None,
            Duration::from_millis(300),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("startup timed out"));
        assert!(error.contains("core terminated"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(8));
        assert!(child.0.try_wait().unwrap().is_some());
    }

    #[cfg(windows)]
    fn gated_fixture(mode: &str) -> (TestChild, std::process::ChildStdin, mpsc::Receiver<String>) {
        let mut child = TestChild(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "process::readiness_tests::subprocess_fixture",
                    "--nocapture",
                ])
                .env("ADM_LIFECYCLE_TEST_FIXTURE", mode)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let input = child.0.stdin.take().unwrap();
        let output = child.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in io::BufReader::new(output).lines() {
                if tx.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        (child, input, rx)
    }

    #[cfg(windows)]
    fn expect_fixture_line(lines: &mpsc::Receiver<String>, marker: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let line = lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("fixture did not report progress");
            if line.contains(marker) {
                return;
            }
        }
    }

    // WO81: the live child must respond while startup failure is being monitored;
    // only the explicit fixture release permits the distinctive natural exit.
    #[cfg(windows)]
    fn assert_monitored_natural_exit(invalid: bool, inject_monitor_errors: bool) {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let (mut child, mut input, lines) = gated_fixture("gated");
        expect_fixture_line(&lines, "WO89_READY");
        let faults = Arc::new(AtomicUsize::new(0));
        let observed = faults.clone();
        let (finished, result) = mpsc::channel();
        let (started_tx, started_rx) = mpsc::channel();
        thread::spawn(move || {
            START_OBSERVER.with(|value| *value.borrow_mut() = Some(started_tx));
            if inject_monitor_errors {
                MONITOR_FAULTS.with(|value| *value.borrow_mut() = Some((2, observed)));
            }
            let (sender, receiver) = mpsc::channel();
            if invalid {
                sender.send(false).unwrap();
            }
            let error = await_readiness(&mut child.0, receiver, &mut None, Duration::ZERO)
                .unwrap_err()
                .to_string();
            let status = child
                .0
                .try_wait()
                .unwrap()
                .expect("child exit was not confirmed");
            finished.send((error, status.code())).unwrap();
        });
        started_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("startup failure monitoring did not start");
        if inject_monitor_errors {
            let deadline = Instant::now() + Duration::from_secs(10);
            while faults.load(Ordering::SeqCst) < 2 {
                assert!(
                    Instant::now() < deadline,
                    "monitor failures were not exercised"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }
        input.write_all(b"p").unwrap();
        expect_fixture_line(&lines, "WO89_ALIVE");
        assert!(
            matches!(
                result.recv_timeout(Duration::from_millis(250)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "supervision returned while the child remained alive"
        );
        if inject_monitor_errors {
            assert_eq!(faults.load(Ordering::SeqCst), 2);
        }
        input.write_all(b"q").unwrap();
        let (error, code) = result.recv_timeout(Duration::from_secs(10)).unwrap();
        let expected = if inject_monitor_errors {
            "startup monitoring failed: WO89 injected monitor failure"
        } else if invalid {
            "invalid or missing readiness signal"
        } else {
            "core startup timed out"
        };
        assert!(error.contains(expected), "{error}");
        assert!(error.contains("core exited"), "{error}");
        assert_eq!(
            code,
            Some(42),
            "fixture did not exit naturally with its distinctive code"
        );
    }

    #[cfg(windows)]
    #[test]
    fn startup_timeout_monitors_child_until_exit() {
        assert_monitored_natural_exit(false, false);
    }

    #[cfg(windows)]
    #[test]
    fn invalid_readiness_monitors_child_until_exit() {
        assert_monitored_natural_exit(true, false);
    }

    #[cfg(windows)]
    #[test]
    fn startup_monitoring_errors_retain_the_live_child_until_natural_exit() {
        assert_monitored_natural_exit(false, true);
    }

    #[cfg(windows)]
    #[test]
    fn failed_shutdown_write_keeps_monitoring_the_same_live_child() {
        let (mut child, input, lines) = gated_fixture("closed_stdin");
        expect_fixture_line(&lines, "WO89_CLOSED");
        let (write_tx, write_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            WRITE_OBSERVER.with(|value| *value.borrow_mut() = Some(write_tx));
            let mut pipe = Some(input);
            let error = startup_failure(&mut child.0, &mut pipe, "WO89 write failure".into())
                .unwrap_err()
                .to_string();
            let status = child
                .0
                .try_wait()
                .unwrap()
                .expect("child exit was not confirmed");
            done_tx
                .send((error, status.code(), pipe.is_none()))
                .unwrap();
        });
        let failure = write_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::BrokenPipe);
        expect_fixture_line(&lines, "WO89_ALIVE");
        assert!(
            matches!(
                done_rx.recv_timeout(Duration::from_millis(200)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "supervision returned while the child remained alive"
        );
        let (error, code, pipe_taken) = done_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(error.contains("WO89 write failure; core exited"), "{error}");
        assert_eq!(code, Some(42));
        assert!(pipe_taken);
    }

    // Inject only the failure outcome; exercise the actual startup_failure
    // supervision path and its real child-control write and exit observation.
    #[cfg(windows)]
    #[test]
    fn authenticated_readiness_failure_cooperatively_monitors_same_child() {
        let (mut child, input, lines) = gated_fixture("f31_cooperative");
        let child_id = child.0.id();
        let (write_tx, write_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            WRITE_OBSERVER.with(|value| *value.borrow_mut() = Some(write_tx));
            let mut pipe = Some(input);
            let error = startup_failure(
                &mut child.0,
                &mut pipe,
                "authenticated readiness failed: injected".into(),
            )
            .unwrap_err()
            .to_string();
            let status = child.0.try_wait().unwrap().expect("child exit unconfirmed");
            done_tx.send((child.0.id(), status.code(), error)).unwrap();
        });
        write_rx
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .expect("cooperative write failed");
        expect_fixture_line(&lines, "WO123_F31_CHILD_SHUTDOWN");
        assert!(
            matches!(
                done_rx.recv_timeout(Duration::from_millis(100)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "supervision returned while child was live"
        );
        let (observed_id, code, error) = done_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("natural child exit not observed");
        assert_eq!(observed_id, child_id);
        assert_eq!(code, Some(42));
        assert!(error.contains("authenticated readiness failed: injected; core exited"));
    }

    #[test]
    fn early_subprocess_exit_is_a_startup_failure() {
        let mut child = fixture("exit");
        let (_sender, receiver) = mpsc::channel();
        let error = await_readiness(&mut child.0, receiver, &mut None, Duration::from_secs(5))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("exited unexpectedly before readiness"),
            "{error}"
        );
        assert!(!child.0.try_wait().unwrap().unwrap().success());
    }

    #[cfg(not(windows))]
    #[test]
    fn invalid_readiness_cleans_up_actual_subprocess() {
        let mut child = fixture("wait");
        let (sender, receiver) = mpsc::channel();
        sender.send(false).unwrap();
        let start = Instant::now();
        let error = await_readiness(&mut child.0, receiver, &mut None, Duration::from_secs(5))
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid or missing readiness"), "{error}");
        assert!(error.contains("core terminated"), "{error}");
        assert!(start.elapsed() < Duration::from_secs(7));
        assert!(child.0.try_wait().unwrap().is_some());
    }
}
