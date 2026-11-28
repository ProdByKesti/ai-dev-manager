//! Local supervisor and private parent-to-child shutdown channel (M01-06).
//!
//! The supervisor must be launched independently of a desktop client. Its stdin
//! accepts `shutdown` or EOF. It does not expose a network or IPC endpoint.
use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use crate::storage::{ConsumerId, Storage};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const POLL: Duration = Duration::from_millis(100);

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

/// Starts and monitors one core child. No automatic restart is attempted.
pub fn supervise(database: &Path) -> Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg("serve")
        .arg(database)
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()?;
    let mut pipe = child.stdin.take().ok_or("child stdin unavailable")?;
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
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("core monitoring failed: {e}").into());
            }
        }
        if shutdown_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("core shutdown timed out".into());
        }
        if !stopping {
            match input.try_recv() {
                Ok(signal) => {
                    stopping = true;
                    shutdown_deadline = Some(Instant::now() + Duration::from_secs(10));
                    eprintln!("supervisor: stopping");
                    let write = pipe.write_all(b"shutdown\n");
                    if let Err(e) = signal.and(write) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("shutdown channel failed: {e}").into());
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("shutdown reader failed".into());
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
