//! Core-owned SQLite storage; migrations are embedded in the executable.
use std::{
    error::Error,
    fmt,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use sqlx::{
    error::ErrorKind,
    migrate::{MigrateError, Migration, MigrationType, Migrator},
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    Row, SqlSafeStr, SqliteConnection, SqlitePool,
};

use crate::domain::{CredentialReference, ProjectId, Task, TaskId, TaskState};
use crate::settings::ApplicationSettings;

#[derive(Debug)]
pub enum StorageError {
    Constraint(sqlx::Error),
    Ownership(String),
    Migration(MigrateError),
    Storage(sqlx::Error),
    Validation(String),
    /// The transaction's rollback failed; its outcome must be reconciled.
    Rollback {
        cause: Box<StorageError>,
        rollback: sqlx::Error,
    },
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Constraint(e) => write!(f, "constraint violation: {e}"),
            Self::Ownership(e) => write!(f, "database lock unavailable: {e}"),
            Self::Migration(e) => write!(f, "migration failed: {e}"),
            Self::Storage(e) => write!(f, "storage error: {e}"),
            Self::Validation(e) => write!(f, "invalid stored value: {e}"),
            Self::Rollback { cause, rollback } => write!(f, "{cause}; rollback failed: {rollback}"),
        }
    }
}

impl Error for StorageError {}

fn db_error(error: sqlx::Error) -> StorageError {
    if let sqlx::Error::Database(ref db) = error {
        if matches!(
            db.kind(),
            ErrorKind::UniqueViolation
                | ErrorKind::ForeignKeyViolation
                | ErrorKind::NotNullViolation
                | ErrorKind::CheckViolation
        ) {
            return StorageError::Constraint(error);
        }
    }
    StorageError::Storage(error)
}

fn migrator() -> Migrator {
    Migrator::with_migrations(vec![
        Migration::new(
            1,
            "foundation".into(),
            MigrationType::Simple,
            include_str!("../migrations/0001_foundation.sql").into_sql_str(),
            false,
        ),
        Migration::new(
            2,
            "event outbox".into(),
            MigrationType::Simple,
            include_str!("../migrations/0002_event_outbox.sql").into_sql_str(),
            false,
        ),
        Migration::new(
            3,
            "application settings".into(),
            MigrationType::Simple,
            include_str!("../migrations/0003_application_settings.sql").into_sql_str(),
            false,
        ),
    ])
}

async fn append_event(
    connection: &mut SqliteConnection,
    kind: &'static str,
    subject: String,
) -> Result<(), StorageError> {
    let id = uuid::Uuid::new_v4().to_string();
    let row = sqlx::query("INSERT INTO event_log (event_id, kind, subject_id) VALUES (?, ?, ?)")
        .bind(id)
        .bind(kind)
        .bind(subject)
        .execute(&mut *connection)
        .await
        .map_err(db_error)?;
    sqlx::query("INSERT INTO outbox (event_sequence) VALUES (?)")
        .bind(row.last_insert_rowid())
        .execute(&mut *connection)
        .await
        .map_err(db_error)?;
    Ok(())
}

// Validate the open database file after acquiring its path lock, before SQLite
// is started. Filesystem mutations by non-cooperating processes can still race
// this check; this is not an OS isolation boundary.
#[cfg(windows)]
fn single_link(file: &File) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info.nNumberOfLinks == 1)
}

#[cfg(unix)]
fn single_link(file: &File) -> io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink() == 1)
}

#[cfg(not(any(windows, unix)))]
fn single_link(_: &File) -> io::Result<bool> {
    Err(io::Error::other("unsupported database filesystem"))
}

// Keep the lock on uncertain shutdown, including cancellation and unwinding.
// A leaked handle is released by the OS at process exit, rather than allowing
// another core to acquire ownership while SQLx cleanup may still be pending.
struct DatabaseGuard(Option<File>);

impl DatabaseGuard {
    fn acquire(path: &Path) -> io::Result<(PathBuf, Self)> {
        let database = if path.exists() {
            path.canonicalize()?
        } else {
            let name = path.file_name().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "database filename required")
            })?;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            parent.canonicalize()?.join(name)
        };
        let mut lock_name = database.as_os_str().to_os_string();
        lock_name.push(".lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(PathBuf::from(lock_name))?;
        lock.try_lock().map_err(io::Error::other)?;
        Ok((database, Self(Some(lock))))
    }

    fn release(&mut self) {
        drop(self.0.take());
    }
}

impl Drop for DatabaseGuard {
    fn drop(&mut self) {
        if let Some(lock) = self.0.take() {
            std::mem::forget(lock);
        }
    }
}

/// Owns the pool and exclusive database guard until confirmed pool shutdown.
/// External callers cannot construct writable storage:
/// ```compile_fail
/// let _ = adm_core::storage::Storage::open(&todo!(), std::path::Path::new("core.sqlite"));
/// ```
pub struct Storage {
    pool: SqlitePool,
    guard: DatabaseGuard,
}

/// Identifies one local consumer. Its progress is persisted independently.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConsumerId(String);

impl ConsumerId {
    pub fn new(value: String) -> Result<Self, StorageError> {
        if value.trim().is_empty() {
            return Err(StorageError::Validation("blank consumer ID".into()));
        }
        Ok(Self(value))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EventSubject {
    ProjectCreated(ProjectId),
    TaskCreated(TaskId),
    SettingsUpdated,
    CredentialReferenceUpdated,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoredEvent {
    pub sequence: i64,
    pub id: uuid::Uuid,
    pub subject: EventSubject,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProcessOutcome {
    Applied,
    AlreadyProcessed,
}

fn decode_event(row: &sqlx::sqlite::SqliteRow) -> Result<StoredEvent, StorageError> {
    let sequence: i64 = row.try_get("sequence").map_err(db_error)?;
    let raw_id: String = row.try_get("event_id").map_err(db_error)?;
    let id = uuid::Uuid::parse_str(&raw_id)
        .map_err(|_| StorageError::Validation("invalid event ID".into()))?;
    if id.is_nil() || sequence <= 0 {
        return Err(StorageError::Validation("invalid event identity".into()));
    }
    let kind: String = row.try_get("kind").map_err(db_error)?;
    let subject: String = row.try_get("subject_id").map_err(db_error)?;
    let subject = match kind.as_str() {
        "project_created" => EventSubject::ProjectCreated(subject.parse().map_err(
            |e: crate::domain::ValidationError| StorageError::Validation(e.to_string()),
        )?),
        "task_created" => EventSubject::TaskCreated(subject.parse().map_err(
            |e: crate::domain::ValidationError| StorageError::Validation(e.to_string()),
        )?),
        "settings_updated" if subject == "application" => EventSubject::SettingsUpdated,
        "credential_reference_updated" if subject == "application" => {
            EventSubject::CredentialReferenceUpdated
        }
        _ => return Err(StorageError::Validation("unknown event kind".into())),
    };
    Ok(StoredEvent {
        sequence,
        id,
        subject,
    })
}

impl Storage {
    /// Returns only an opaque identifier, never credential material.
    pub async fn credential_reference(&self) -> Result<Option<CredentialReference>, StorageError> {
        let value: Option<String> =
            sqlx::query_scalar("SELECT reference_id FROM credential_reference WHERE singleton = 1")
                .fetch_optional(&self.pool)
                .await
                .map_err(db_error)?;
        value
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| StorageError::Validation("invalid credential reference".into()))
            })
            .transpose()
    }

    /// Replace or clear the opaque reference; validation precedes any writes.
    pub async fn update_credential_reference(
        &self,
        input: Option<&str>,
    ) -> Result<(), StorageError> {
        let reference: Option<CredentialReference> = input
            .map(|value| {
                value
                    .parse()
                    .map_err(|_| StorageError::Validation("invalid credential reference".into()))
            })
            .transpose()?;
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let result: Result<(), StorageError> = async {
            if let Some(reference) = reference {
                sqlx::query("INSERT INTO credential_reference (singleton, reference_id) VALUES (1, ?) ON CONFLICT(singleton) DO UPDATE SET reference_id = excluded.reference_id")
                    .bind(reference.to_string()).execute(&mut *tx).await.map_err(db_error)?;
            } else {
                sqlx::query("DELETE FROM credential_reference WHERE singleton = 1")
                    .execute(&mut *tx).await.map_err(db_error)?;
            }
            append_event(&mut tx, "credential_reference_updated", "application".into()).await?;
            Ok(())
        }.await;
        if let Err(cause) = result {
            return match tx.rollback().await {
                Ok(()) => Err(cause),
                Err(rollback) => Err(StorageError::Rollback {
                    cause: Box::new(cause),
                    rollback,
                }),
            };
        }
        tx.commit().await.map_err(db_error)
    }

    /// Missing settings use deterministic defaults; malformed persisted data fails closed.
    pub async fn application_settings(&self) -> Result<ApplicationSettings, StorageError> {
        let json: Option<String> = sqlx::query_scalar(
            "SELECT settings_json FROM application_settings WHERE singleton = 1",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(db_error)?;
        match json {
            None => Ok(ApplicationSettings::default()),
            Some(json) => serde_json::from_str(&json)
                .map_err(|_| StorageError::Validation("invalid application settings".into())),
        }
    }

    /// Validate the complete untrusted input before touching persistent state.
    pub async fn update_application_settings(&self, input: &str) -> Result<(), StorageError> {
        let settings: ApplicationSettings = serde_json::from_str(input)
            .map_err(|_| StorageError::Validation("invalid application settings".into()))?;
        let json = serde_json::to_string(&settings)
            .map_err(|_| StorageError::Validation("invalid application settings".into()))?;
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let result: Result<(), StorageError> = async {
            sqlx::query("INSERT INTO application_settings (singleton, settings_json) VALUES (1, ?) ON CONFLICT(singleton) DO UPDATE SET settings_json = excluded.settings_json")
                .bind(json)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            append_event(&mut tx, "settings_updated", "application".into()).await?;
            Ok(())
        }.await;
        if let Err(cause) = result {
            return match tx.rollback().await {
                Ok(()) => Err(cause),
                Err(rollback) => Err(StorageError::Rollback {
                    cause: Box::new(cause),
                    rollback,
                }),
            };
        }
        tx.commit().await.map_err(db_error)
    }

    pub(crate) async fn open(
        _core: &crate::process::CoreWriter,
        path: &Path,
    ) -> Result<Self, StorageError> {
        let (database, mut guard) = DatabaseGuard::acquire(path)
            .map_err(|error| StorageError::Ownership(error.to_string()))?;
        // No SQLite work exists yet, so failures here can safely unlock.
        let checked = (|| -> io::Result<()> {
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&database)?;
            if !single_link(&file)? {
                return Err(io::Error::other(
                    "database hardlink aliases are unsupported",
                ));
            }
            Ok(())
        })();
        if let Err(error) = checked {
            guard.release();
            return Err(StorageError::Ownership(error.to_string()));
        }
        let options = SqliteConnectOptions::new()
            .filename(database)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(db_error)?;
        let storage = Self { pool, guard };
        if let Err(error) = storage.migrate().await {
            storage.close().await?;
            return Err(error);
        }
        Ok(storage)
    }

    #[cfg(test)]
    pub(crate) async fn open_test(path: &Path) -> Result<Self, StorageError> {
        Self::open(&crate::process::test_writer(), path).await
    }

    pub async fn migrate(&self) -> Result<(), StorageError> {
        migrator()
            .run(&self.pool)
            .await
            .map_err(StorageError::Migration)
    }

    pub async fn close(mut self) -> Result<(), StorageError> {
        // SQLx pool close discards individual connection-close errors. Close the
        // only connection explicitly so ownership is released only after the
        // SQLite worker confirms shutdown. Cancellation or an error retains it.
        let connection = self.pool.acquire().await.map_err(db_error)?;
        connection.close().await.map_err(db_error)?;
        self.pool.close().await;
        self.guard.release();
        Ok(())
    }

    /// Read events in persistent sequence order, including events not yet processed.
    pub async fn events(&self) -> Result<Vec<StoredEvent>, StorageError> {
        let rows = sqlx::query(
            "SELECT sequence, event_id, kind, subject_id FROM event_log ORDER BY sequence",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        rows.iter().map(decode_event).collect()
    }

    /// A local, persistent processing effect for this minimal consumer.
    pub async fn consumer_effect_count(&self, consumer: &ConsumerId) -> Result<i64, StorageError> {
        let count: Option<i64> =
            sqlx::query_scalar("SELECT effect_count FROM consumer_progress WHERE consumer_id = ?")
                .bind(&consumer.0)
                .fetch_optional(&self.pool)
                .await
                .map_err(db_error)?;
        Ok(count.unwrap_or(0))
    }

    /// Applies only the next event for this consumer. A replay is a no-op.
    pub async fn process_event(
        &self,
        consumer: &ConsumerId,
        event_id: uuid::Uuid,
    ) -> Result<ProcessOutcome, StorageError> {
        if event_id.is_nil() {
            return Err(StorageError::Validation("nil event ID".into()));
        }
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let result: Result<ProcessOutcome, StorageError> = async {
            sqlx::query("INSERT INTO consumer_progress (consumer_id) VALUES (?) ON CONFLICT(consumer_id) DO NOTHING")
                .bind(&consumer.0).execute(&mut *tx).await.map_err(db_error)?;
            let row = sqlx::query("SELECT sequence, event_id, kind, subject_id FROM event_log WHERE event_id = ?")
                .bind(event_id.to_string()).fetch_optional(&mut *tx).await.map_err(db_error)?
                .ok_or_else(|| StorageError::Validation("unknown event".into()))?;
            let event = decode_event(&row)?;
            let processed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM consumer_processed WHERE consumer_id = ? AND event_sequence = ?")
                .bind(&consumer.0).bind(event.sequence).fetch_one(&mut *tx).await.map_err(db_error)?;
            if processed != 0 { return Ok(ProcessOutcome::AlreadyProcessed); }
            let last: i64 = sqlx::query_scalar("SELECT last_sequence FROM consumer_progress WHERE consumer_id = ?")
                .bind(&consumer.0).fetch_one(&mut *tx).await.map_err(db_error)?;
            let next: Option<i64> = sqlx::query_scalar("SELECT MIN(sequence) FROM event_log WHERE sequence > ?")
                .bind(last).fetch_one(&mut *tx).await.map_err(db_error)?;
            if next != Some(event.sequence) { return Err(StorageError::Validation("event is not next in sequence".into())); }
            let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox WHERE event_sequence = ?")
                .bind(event.sequence).fetch_one(&mut *tx).await.map_err(db_error)?;
            if queued != 1 { return Err(StorageError::Validation("next event is missing from outbox".into())); }
            sqlx::query("UPDATE consumer_progress SET effect_count = effect_count + 1 WHERE consumer_id = ?")
                .bind(&consumer.0).execute(&mut *tx).await.map_err(db_error)?;
            sqlx::query("INSERT INTO consumer_processed (consumer_id, event_sequence) VALUES (?, ?)")
                .bind(&consumer.0).bind(event.sequence).execute(&mut *tx).await.map_err(db_error)?;
            sqlx::query("UPDATE consumer_progress SET last_sequence = ? WHERE consumer_id = ?")
                .bind(event.sequence).bind(&consumer.0).execute(&mut *tx).await.map_err(db_error)?;
            Ok(ProcessOutcome::Applied)
        }.await;
        match result {
            Ok(value) => {
                tx.commit().await.map_err(db_error)?;
                Ok(value)
            }
            Err(cause) => match tx.rollback().await {
                Ok(()) => Err(cause),
                Err(rollback) => Err(StorageError::Rollback {
                    cause: Box::new(cause),
                    rollback,
                }),
            },
        }
    }

    /// Inserts a project reference and its tasks atomically.
    pub async fn insert_project_with_tasks(
        &self,
        project: ProjectId,
        tasks: &[Task],
    ) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let result: Result<(), StorageError> = async {
            sqlx::query("INSERT INTO projects (id) VALUES (?)")
                .bind(project.to_string())
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            append_event(&mut tx, "project_created", project.to_string()).await?;
            for task in tasks {
                let state = match task.state() {
                    TaskState::Open => "open",
                    TaskState::Completed => "completed",
                };
                sqlx::query("INSERT INTO tasks (id, project_id, title, state) VALUES (?, ?, ?, ?)")
                    .bind(task.id().to_string())
                    .bind(task.project_id().to_string())
                    .bind(task.title())
                    .bind(state)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_error)?;
                append_event(&mut tx, "task_created", task.id().to_string()).await?;
            }
            Ok(())
        }
        .await;
        if let Err(cause) = result {
            return match tx.rollback().await {
                Ok(()) => Err(cause),
                Err(rollback) => Err(StorageError::Rollback {
                    cause: Box::new(cause),
                    rollback,
                }),
            };
        }
        tx.commit().await.map_err(db_error)
    }

    pub async fn insert_task(&self, task: &Task) -> Result<(), StorageError> {
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let state = match task.state() {
            TaskState::Open => "open",
            TaskState::Completed => "completed",
        };
        let result: Result<(), StorageError> = async {
            sqlx::query("INSERT INTO tasks (id, project_id, title, state) VALUES (?, ?, ?, ?)")
                .bind(task.id().to_string())
                .bind(task.project_id().to_string())
                .bind(task.title())
                .bind(state)
                .execute(&mut *tx)
                .await
                .map_err(db_error)?;
            append_event(&mut tx, "task_created", task.id().to_string()).await?;
            Ok(())
        }
        .await;
        if let Err(cause) = result {
            return match tx.rollback().await {
                Ok(()) => Err(cause),
                Err(rollback) => Err(StorageError::Rollback {
                    cause: Box::new(cause),
                    rollback,
                }),
            };
        }
        tx.commit().await.map_err(db_error)
    }

    pub async fn tasks_for_project(&self, project: ProjectId) -> Result<Vec<Task>, StorageError> {
        let rows = sqlx::query(
            "SELECT id, project_id, title, state FROM tasks WHERE project_id = ? ORDER BY id",
        )
        .bind(project.to_string())
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        rows.into_iter()
            .map(|row| {
                let id: String = row.try_get("id").map_err(db_error)?;
                let project: String = row.try_get("project_id").map_err(db_error)?;
                let title: String = row.try_get("title").map_err(db_error)?;
                let state: String = row.try_get("state").map_err(db_error)?;
                let state = match state.as_str() {
                    "open" => TaskState::Open,
                    "completed" => TaskState::Completed,
                    _ => return Err(StorageError::Validation("unknown task state".into())),
                };
                let id: TaskId = id.parse().map_err(|e: crate::domain::ValidationError| {
                    StorageError::Validation(e.to_string())
                })?;
                let project: ProjectId =
                    project
                        .parse()
                        .map_err(|e: crate::domain::ValidationError| {
                            StorageError::Validation(e.to_string())
                        })?;
                Task::new(id, project, title, state)
                    .map_err(|e| StorageError::Validation(e.to_string()))
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "event_tests.rs"]
mod event_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ApplicationLanguage, ApplicationMode};
    use std::path::PathBuf;

    struct TestDb {
        dir: PathBuf,
        path: PathBuf,
    }

    impl TestDb {
        fn new() -> Self {
            let dir =
                std::env::temp_dir().join(format!("adm-storage-test-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            Self {
                path: dir.join("test.sqlite"),
                dir,
            }
        }
    }

    impl Drop for TestDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(self.path.with_file_name("test.sqlite.lock"));
            let _ = std::fs::remove_dir(&self.dir);
        }
    }

    fn run(future: impl std::future::Future<Output = ()>) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future);
    }

    fn make_task(project: ProjectId) -> Task {
        Task::new(
            TaskId::new(),
            project,
            "Synthetic task".into(),
            TaskState::Open,
        )
        .unwrap()
    }

    #[test]
    fn settings_ac01_defaults_round_trip_and_reopen() {
        run(async {
            let db = TestDb::new();
            let storage = Storage::open_test(&db.path).await.unwrap();
            assert_eq!(
                storage.application_settings().await.unwrap(),
                ApplicationSettings {
                    mode: ApplicationMode::Standard,
                    language: ApplicationLanguage::English,
                }
            );
            storage
                .update_application_settings(r#"{"mode":"expert","language":"german"}"#)
                .await
                .unwrap();
            let expected = ApplicationSettings {
                mode: ApplicationMode::Expert,
                language: ApplicationLanguage::German,
            };
            assert_eq!(storage.application_settings().await.unwrap(), expected);
            let events = storage.events().await.unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].subject, EventSubject::SettingsUpdated);
            let outbox: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM outbox WHERE event_sequence = ?")
                    .bind(events[0].sequence)
                    .fetch_one(&storage.pool)
                    .await
                    .unwrap();
            assert_eq!(outbox, 1);
            storage.close().await.unwrap();
            let storage = Storage::open_test(&db.path).await.unwrap();
            assert_eq!(storage.application_settings().await.unwrap(), expected);
            assert_eq!(storage.events().await.unwrap(), events);
            storage.close().await.unwrap();
        });
    }

    #[test]
    fn settings_ac02_reject_invalid_updates_without_changes() {
        run(async {
            let db = TestDb::new();
            let storage = Storage::open_test(&db.path).await.unwrap();
            storage
                .update_application_settings(r#"{"mode":"expert","language":"german"}"#)
                .await
                .unwrap();
            let expected = storage.application_settings().await.unwrap();
            for input in [
                r#"{"mode":"invalid","language":"english"}"#,
                r#"{"mode":"standard","language":"invalid"}"#,
                r#"{"mode":"standard"}"#,
                r#"{"mode":"standard","language":"english","credential":"secret"}"#,
                "not json",
            ] {
                assert!(matches!(
                    storage.update_application_settings(input).await,
                    Err(StorageError::Validation(_))
                ));
                assert_eq!(storage.application_settings().await.unwrap(), expected);
            }
            assert_eq!(storage.events().await.unwrap().len(), 1);
            storage.close().await.unwrap();
            let storage = Storage::open_test(&db.path).await.unwrap();
            assert_eq!(storage.application_settings().await.unwrap(), expected);
            storage.close().await.unwrap();
        });
    }

    #[test]
    fn settings_outbox_failure_rolls_back_state_and_event() {
        run(async {
            let db = TestDb::new();
            let storage = Storage::open_test(&db.path).await.unwrap();
            storage
                .update_application_settings(r#"{"mode":"expert","language":"german"}"#)
                .await
                .unwrap();
            let expected = storage.application_settings().await.unwrap();
            sqlx::query("CREATE TRIGGER fail_settings_outbox BEFORE INSERT ON outbox BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END")
                .execute(&storage.pool).await.unwrap();
            assert!(storage
                .update_application_settings(r#"{"mode":"standard","language":"english"}"#)
                .await
                .is_err());
            assert_eq!(storage.application_settings().await.unwrap(), expected);
            assert_eq!(storage.events().await.unwrap().len(), 1);
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
                .fetch_one(&storage.pool)
                .await
                .unwrap();
            assert_eq!(count, 1);
            storage.close().await.unwrap();
        });
    }

    #[test]
    fn malformed_persisted_settings_are_not_silently_defaulted() {
        run(async {
            let db = TestDb::new();
            let storage = Storage::open_test(&db.path).await.unwrap();
            sqlx::query(
                "INSERT INTO application_settings (singleton, settings_json) VALUES (1, ?)",
            )
            .bind(r#"{"mode":"unknown","language":"english"}"#)
            .execute(&storage.pool)
            .await
            .unwrap();
            assert!(matches!(
                storage.application_settings().await,
                Err(StorageError::Validation(_))
            ));
            storage.close().await.unwrap();
        });
    }

    #[test]
    fn credential_reference_absence_round_trip_invalid_update_and_clear() {
        run(async {
            let db = TestDb::new();
            let storage = Storage::open_test(&db.path).await.unwrap();
            assert_eq!(storage.credential_reference().await.unwrap(), None);
            let reference = CredentialReference::new();
            storage
                .update_credential_reference(Some(&reference.to_string()))
                .await
                .unwrap();
            for invalid in [
                "not-a-uuid",
                "00000000-0000-0000-0000-000000000000",
                "secret material",
            ] {
                assert!(matches!(
                    storage.update_credential_reference(Some(invalid)).await,
                    Err(StorageError::Validation(_))
                ));
                assert_eq!(
                    storage.credential_reference().await.unwrap(),
                    Some(reference)
                );
            }
            let events = storage.events().await.unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].subject, EventSubject::CredentialReferenceUpdated);
            let subject: String =
                sqlx::query_scalar("SELECT subject_id FROM event_log WHERE sequence = ?")
                    .bind(events[0].sequence)
                    .fetch_one(&storage.pool)
                    .await
                    .unwrap();
            assert_eq!(subject, "application");
            let outbox: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM outbox WHERE event_sequence = ?")
                    .bind(events[0].sequence)
                    .fetch_one(&storage.pool)
                    .await
                    .unwrap();
            assert_eq!(outbox, 1);
            storage.close().await.unwrap();
            let storage = Storage::open_test(&db.path).await.unwrap();
            assert_eq!(
                storage.credential_reference().await.unwrap(),
                Some(reference)
            );
            storage.update_credential_reference(None).await.unwrap();
            storage.close().await.unwrap();
            let storage = Storage::open_test(&db.path).await.unwrap();
            assert_eq!(storage.credential_reference().await.unwrap(), None);
            storage.close().await.unwrap();
        });
    }

    #[test]
    fn credential_reference_outbox_failure_rolls_back() {
        run(async {
            let db = TestDb::new();
            let storage = Storage::open_test(&db.path).await.unwrap();
            let reference = CredentialReference::new();
            storage
                .update_credential_reference(Some(&reference.to_string()))
                .await
                .unwrap();
            sqlx::query("CREATE TRIGGER fail_reference_outbox BEFORE INSERT ON outbox BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END")
                .execute(&storage.pool).await.unwrap();
            assert!(storage.update_credential_reference(None).await.is_err());
            assert_eq!(
                storage.credential_reference().await.unwrap(),
                Some(reference)
            );
            assert_eq!(storage.events().await.unwrap().len(), 1);
            storage.close().await.unwrap();
        });
    }

    #[test]
    fn hardlink_aliases_are_rejected_before_sqlite_and_unlock() {
        run(async {
            let db = TestDb::new();
            std::fs::write(&db.path, []).unwrap();
            let alias = db.dir.join("alias.sqlite");
            std::fs::hard_link(&db.path, &alias).unwrap();
            assert!(matches!(
                Storage::open_test(&db.path).await,
                Err(StorageError::Ownership(_))
            ));
            assert!(matches!(
                Storage::open_test(&alias).await,
                Err(StorageError::Ownership(_))
            ));
            std::fs::remove_file(&alias).unwrap();
            let storage = Storage::open_test(&db.path).await.unwrap();
            storage.close().await.unwrap();
            let _ = std::fs::remove_file(db.dir.join("alias.sqlite.lock"));
        });
    }

    #[test]
    fn exclusive_storage_blocks_second_writer_until_close() {
        run(async {
            let db = TestDb::new();
            let storage = Storage::open_test(&db.path).await.unwrap();
            assert!(matches!(
                Storage::open_test(&db.path).await,
                Err(StorageError::Ownership(_))
            ));
            storage.close().await.unwrap();
            let reopened = Storage::open_test(&db.path).await.unwrap();
            reopened.close().await.unwrap();
        });
    }

    #[test]
    fn cancelled_close_retains_guard() {
        run(async {
            let db = TestDb::new();
            let storage = Storage::open_test(&db.path).await.unwrap();
            let connection = storage.pool.acquire().await.unwrap();
            let mut close = Box::pin(storage.close());
            use std::future::Future;
            let waker = std::task::Waker::noop();
            let mut context = std::task::Context::from_waker(waker);
            assert!(close.as_mut().poll(&mut context).is_pending());
            drop(close);
            assert!(matches!(
                Storage::open_test(&db.path).await,
                Err(StorageError::Ownership(_))
            ));
            connection.close().await.unwrap();
        });
    }

    #[test]
    fn ac01_migrate_reopen_and_preserve_records() {
        run(async {
            let db = TestDb::new();
            let project = ProjectId::new();
            let task = make_task(project);
            let storage = Storage::open_test(&db.path).await.unwrap();
            storage
                .insert_project_with_tasks(project, std::slice::from_ref(&task))
                .await
                .unwrap();
            storage.migrate().await.unwrap();
            storage.close().await.unwrap();
            let reopened = Storage::open_test(&db.path).await.unwrap();
            assert_eq!(
                reopened.tasks_for_project(project).await.unwrap(),
                vec![task]
            );
            reopened.migrate().await.unwrap();
            reopened.close().await.unwrap();
        });
    }

    #[test]
    fn ac02_duplicate_ids_and_foreign_keys_after_reopen() {
        run(async {
            let db = TestDb::new();
            let project = ProjectId::new();
            let task = make_task(project);
            let storage = Storage::open_test(&db.path).await.unwrap();
            storage
                .insert_project_with_tasks(project, std::slice::from_ref(&task))
                .await
                .unwrap();
            assert!(matches!(
                storage.insert_project_with_tasks(project, &[]).await,
                Err(StorageError::Constraint(_))
            ));
            assert!(matches!(
                storage.insert_task(&task).await,
                Err(StorageError::Constraint(_))
            ));
            storage.close().await.unwrap();
            let storage = Storage::open_test(&db.path).await.unwrap();
            let fk: i64 = sqlx::query_scalar("PRAGMA foreign_keys")
                .fetch_one(&storage.pool)
                .await
                .unwrap();
            assert_eq!(fk, 1);
            assert!(matches!(
                storage.insert_task(&make_task(ProjectId::new())).await,
                Err(StorageError::Constraint(_))
            ));
            storage.close().await.unwrap();
        });
    }

    #[test]
    fn ac02_failed_batch_rolls_back_project_and_tasks() {
        run(async {
            let db = TestDb::new();
            let project = ProjectId::new();
            let first = make_task(project);
            let storage = Storage::open_test(&db.path).await.unwrap();
            assert!(matches!(
                storage
                    .insert_project_with_tasks(project, &[first.clone(), first])
                    .await,
                Err(StorageError::Constraint(_))
            ));
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE id = ?")
                .bind(project.to_string())
                .fetch_one(&storage.pool)
                .await
                .unwrap();
            assert_eq!(count, 0);
            assert!(storage.tasks_for_project(project).await.unwrap().is_empty());
            storage.close().await.unwrap();
        });
    }

    #[test]
    fn ac02_invalid_stored_ids_titles_and_states_are_rejected() {
        run(async {
            let db = TestDb::new();
            let project = ProjectId::new();
            let task = make_task(project);
            let storage = Storage::open_test(&db.path).await.unwrap();
            storage
                .insert_project_with_tasks(project, std::slice::from_ref(&task))
                .await
                .unwrap();
            sqlx::query("PRAGMA ignore_check_constraints = ON")
                .execute(&storage.pool)
                .await
                .unwrap();
            sqlx::query("UPDATE tasks SET id = 'invalid'")
                .execute(&storage.pool)
                .await
                .unwrap();
            assert!(matches!(
                storage.tasks_for_project(project).await,
                Err(StorageError::Validation(_))
            ));
            sqlx::query("UPDATE tasks SET id = ?, title = '   '")
                .bind(task.id().to_string())
                .execute(&storage.pool)
                .await
                .unwrap();
            assert!(matches!(
                storage.tasks_for_project(project).await,
                Err(StorageError::Validation(_))
            ));
            sqlx::query("UPDATE tasks SET title = 'ok', state = 'invalid'")
                .execute(&storage.pool)
                .await
                .unwrap();
            assert!(matches!(
                storage.tasks_for_project(project).await,
                Err(StorageError::Validation(_))
            ));
            storage.close().await.unwrap();
        });
    }
}
