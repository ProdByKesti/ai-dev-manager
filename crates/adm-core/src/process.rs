//! Local supervisor and private parent-to-child shutdown channel (M01-06).
//!
//! The supervisor must be launched independently of a desktop client. Its stdin
//! accepts `shutdown` or EOF. It does not expose a network or IPC endpoint.
use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crate::storage::{ConsumerId, Storage};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const POLL: Duration = Duration::from_millis(100);
const START_TIMEOUT: Duration = Duration::from_secs(5);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);

// Canonicalize the existing parent and, if present, the database itself so
// relative paths and symlink aliases share a lock. The lock file is persistent.
fn normalized_database(path: &Path) -> io::Result<PathBuf> {
    if path.exists() {
        return path.canonicalize();
    }
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "database filename required"))?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    Ok(parent.canonicalize()?.join(name))
}

fn lock_database(path: &Path) -> Result<(PathBuf, File)> {
    let database = normalized_database(path)?;
    let mut lock_name = database.as_os_str().to_os_string();
    lock_name.push(".lock");
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(PathBuf::from(lock_name))?;
    lock.try_lock()
        .map_err(|e| format!("database lock unavailable: {e}"))?;
    Ok((database, lock))
}

// A single bounded line is sufficient: anything other than the shutdown token
// is an error. EOF is a controlled shutdown, including parent loss.
fn shutdown_reader() -> mpsc::Receiver<io::Result<()>> {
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

fn await_readiness(
    child: &mut std::process::Child,
    ready: mpsc::Receiver<bool>,
    pipe: &mut Option<std::process::ChildStdin>,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Err(format!("core exited unexpectedly before readiness: {status}").into())
            }
            Err(e) => {
                drop(pipe.take());
                return Err(format!("startup monitoring failed: {e}; {}", cleanup(child)).into());
            }
            Ok(None) => {}
        }
        match ready.try_recv() {
            Ok(true) => return Ok(()),
            Ok(false) | Err(mpsc::TryRecvError::Disconnected) => {
                drop(pipe.take());
                return Err(
                    format!("invalid or missing readiness signal; {}", cleanup(child)).into(),
                );
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
        if Instant::now() >= deadline {
            drop(pipe.take());
            return Err(format!("core startup timed out; {}", cleanup(child)).into());
        }
        thread::sleep(POLL);
    }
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
        None => return Err(format!("child stdin unavailable; {}", cleanup(&mut child)).into()),
    };
    let output = match child.stdout.take() {
        Some(output) => output,
        None => {
            drop(pipe);
            return Err(format!("child stdout unavailable; {}", cleanup(&mut child)).into());
        }
    };
    let ready = readiness_reader(output);
    let mut pipe = Some(pipe);
    await_readiness(&mut child, ready, &mut pipe, START_TIMEOUT)?;
    eprintln!("supervisor: ready");
    let input = shutdown_reader();
    let mut stopping = false;
    let mut shutdown_deadline = None;
    eprintln!("supervisor: starting");
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if stopping && status.success() {
                    eprintln!("supervisor: stopped");
                    return Ok(());
                }
                return Err(format!("core exited unexpectedly: {status}").into());
            }
            Ok(None) => {}
            Err(e) => {
                return Err(format!("core monitoring failed: {e}; {}", cleanup(&mut child)).into());
            }
        }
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
    let (database, _lock) = lock_database(path)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let storage = runtime.block_on(Storage::open(&database))?;
    let input = shutdown_reader();
    let consumer = ConsumerId::new("core-local".into())?;
    writeln!(io::stdout().lock(), "READY")?;
    eprintln!("core: running");
    let result: Result<()> = loop {
        match input.try_recv() {
            Ok(Ok(())) => {
                eprintln!("core: stopping");
                break Ok(());
            }
            Ok(Err(e)) => break Err(format!("shutdown channel failed: {e}").into()),
            Err(mpsc::TryRecvError::Disconnected) => break Err("shutdown reader failed".into()),
            Err(mpsc::TryRecvError::Empty) => {}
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
    };
    runtime.block_on(storage.close());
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
