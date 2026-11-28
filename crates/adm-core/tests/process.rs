use adm_core::{domain::ProjectId, storage::Storage};
use sqlx::{sqlite::SqliteConnectOptions, Connection, Row, SqliteConnection};
use std::{
    io::Write,
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const LIMIT: Duration = Duration::from_secs(15);
struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("adm-process-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        Self {
            db: dir.join("core.sqlite"),
            dir,
        }
    }
    fn seed(&self, n: usize) {
        runtime().block_on(async {
            let storage = Storage::open(&self.db).await.unwrap();
            for _ in 0..n {
                storage
                    .insert_project_with_tasks(ProjectId::new(), &[])
                    .await
                    .unwrap();
            }
            storage.close().await;
        });
    }
    fn effects(&self) -> i64 {
        runtime().block_on(async {
            let options = SqliteConnectOptions::new().filename(&self.db).read_only(true);
            let mut db = SqliteConnection::connect_with(&options).await.unwrap();
            let row = sqlx::query("SELECT COALESCE((SELECT effect_count FROM consumer_progress WHERE consumer_id = 'core-local'), 0) AS n")
                .fetch_one(&mut db).await.unwrap();
            let count = row.get("n");
            db.close().await.unwrap();
            count
        })
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}
struct Process(Child);
impl Process {
    fn start(mode: &str, db: &PathBuf) -> Self {
        Self(
            Command::new(env!("CARGO_BIN_EXE_adm-core"))
                .arg(mode)
                .arg(db)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }
    fn wait(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "process did not exit");
            thread::sleep(Duration::from_millis(20));
        }
    }
    fn shutdown(&mut self) {
        self.0
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"shutdown\n")
            .unwrap();
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            match self.0.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        eprintln!("test process {} exited unsuccessfully; descendant termination is unconfirmed", self.0.id());
                    }
                    return;
                }
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                result => {
                    eprintln!(
                        "test process {} did not exit cleanly: {result:?}; descendants may remain",
                        self.0.id()
                    );
                    if let Err(e) = self.0.kill() {
                        eprintln!("test process kill failed: {e}");
                    }
                    break;
                }
            }
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match self.0.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
                result => {
                    eprintln!("test process {} termination unconfirmed: {result:?}; descendants may remain", self.0.id());
                    break;
                }
            }
        }
    }
}
fn until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !condition() {
        assert!(Instant::now() < deadline, "condition timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn independent_client_exit_does_not_stop_core_processing() {
    let f = Fixture::new();
    f.seed(10);
    let mut core = Process::start("supervise", &f.db);
    until(|| f.effects() == 10);
    let mut client = Process(
        Command::new(env!("CARGO_BIN_EXE_adm-core"))
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    assert!(client.wait().success());
    f.seed(1);
    until(|| f.effects() == 11);
    assert!(core.0.try_wait().unwrap().is_none());
    core.shutdown();
    assert!(core.wait().success());
}
#[test]
fn explicit_shutdown_stops_supervisor_and_core() {
    let f = Fixture::new();
    f.seed(1);
    let mut core = Process::start("supervise", &f.db);
    until(|| f.effects() == 1);
    core.shutdown();
    assert!(core.wait().success());
    let mut next = Process::start("serve", &f.db);
    next.shutdown();
    assert!(next.wait().success());
}
#[test]
fn supervisor_channel_eof_causes_controlled_shutdown() {
    let f = Fixture::new();
    f.seed(1);
    let mut core = Process::start("serve", &f.db);
    until(|| f.effects() == 1);
    drop(core.0.stdin.take());
    assert!(core.wait().success());
}
#[test]
fn unexpected_core_exit_is_reported_as_failure() {
    let f = Fixture::new();
    f.seed(1);
    let mut owner = Process::start("serve", &f.db);
    until(|| f.effects() == 1);
    let mut supervisor = Command::new(env!("CARGO_BIN_EXE_adm-core"))
        .arg("supervise")
        .arg(&f.db)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + LIMIT;
    while supervisor.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = supervisor.kill();
            let _ = supervisor.wait();
            panic!("supervisor did not report failure");
        }
        thread::sleep(Duration::from_millis(20));
    }
    let output = supervisor.wait_with_output().unwrap();
    assert!(!output.status.success());
    let report = String::from_utf8_lossy(&output.stderr);
    assert!(
        report.contains("core exited unexpectedly before readiness")
            || report.contains("invalid or missing readiness signal"),
        "{report}"
    );
    assert!(report.contains("database lock unavailable"), "{report}");
    owner.shutdown();
    assert!(owner.wait().success());
}
#[test]
fn competing_instances_reject_second_owner() {
    let f = Fixture::new();
    f.seed(1);
    let mut first = Process::start("serve", &f.db);
    until(|| f.effects() == 1);
    let mut second = Process::start("serve", &f.db);
    assert!(!second.wait().success());
    assert!(first.0.try_wait().unwrap().is_none());
    first.shutdown();
    assert!(first.wait().success());
}
#[test]
fn restart_resumes_persisted_pending_events_without_replay_effects() {
    let f = Fixture::new();
    f.seed(1);
    let mut first = Process::start("serve", &f.db);
    until(|| f.effects() == 1);
    first.shutdown();
    assert!(first.wait().success());
    f.seed(1);
    let mut second = Process::start("serve", &f.db);
    until(|| f.effects() == 2);
    second.shutdown();
    assert!(second.wait().success());
    assert_eq!(f.effects(), 2);
}
