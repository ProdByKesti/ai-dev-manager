use super::*;
use std::{future::Future, path::PathBuf};

struct TestDb {
    dir: PathBuf,
    path: PathBuf,
}
impl TestDb {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("adm-events-test-{}", uuid::Uuid::new_v4()));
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
fn run(f: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f);
}
fn task(project: ProjectId) -> Task {
    Task::new(TaskId::new(), project, "Synthetic".into(), TaskState::Open).unwrap()
}
fn consumer() -> ConsumerId {
    ConsumerId::new("local-test".into()).unwrap()
}

#[test]
fn ac01_state_event_outbox_commit_atomically() {
    run(async {
        let db = TestDb::new();
        let storage = Storage::open_test(&db.path).await.unwrap();
        let project = ProjectId::new();
        let task = task(project);
        storage
            .insert_project_with_tasks(project, std::slice::from_ref(&task))
            .await
            .unwrap();
        assert_eq!(
            storage.tasks_for_project(project).await.unwrap(),
            vec![task]
        );
        let events = storage.events().await.unwrap();
        assert_eq!(events.len(), 2);
        assert!(events[0].sequence < events[1].sequence);
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
            .fetch_one(&storage.pool)
            .await
            .unwrap();
        assert_eq!(n, 2);
        storage.close().await.unwrap();
    });
}

#[test]
fn ac01_failure_after_writes_rolls_back_all_three() {
    run(async {
        let db = TestDb::new();
        let storage = Storage::open_test(&db.path).await.unwrap();
        let project = ProjectId::new();
        let item = task(project);
        assert!(storage
            .insert_project_with_tasks(project, &[item.clone(), item])
            .await
            .is_err());
        for query in [
            "SELECT COUNT(*) FROM projects",
            "SELECT COUNT(*) FROM tasks",
            "SELECT COUNT(*) FROM event_log",
            "SELECT COUNT(*) FROM outbox",
        ] {
            let n: i64 = sqlx::query_scalar(query)
                .fetch_one(&storage.pool)
                .await
                .unwrap();
            assert_eq!(n, 0);
        }
        storage.close().await.unwrap();
    });
}

#[test]
fn ac01_single_task_write_also_enqueues_event() {
    run(async {
        let db = TestDb::new();
        let storage = Storage::open_test(&db.path).await.unwrap();
        let project = ProjectId::new();
        let item = task(project);
        storage
            .insert_project_with_tasks(project, &[])
            .await
            .unwrap();
        storage.insert_task(&item).await.unwrap();
        let events = storage.events().await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].subject, EventSubject::TaskCreated(item.id()));
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM outbox")
            .fetch_one(&storage.pool)
            .await
            .unwrap();
        assert_eq!(n, 2);
        storage.close().await.unwrap();
    });
}

#[test]
fn ac02_ordered_effect_and_replay_survive_reopen() {
    run(async {
        let db = TestDb::new();
        let project = ProjectId::new();
        let c = consumer();
        let storage = Storage::open_test(&db.path).await.unwrap();
        storage
            .insert_project_with_tasks(project, &[task(project)])
            .await
            .unwrap();
        let events = storage.events().await.unwrap();
        assert!(matches!(
            storage.process_event(&c, events[1].id).await,
            Err(StorageError::Validation(_))
        ));
        assert_eq!(storage.consumer_effect_count(&c).await.unwrap(), 0);
        assert_eq!(
            storage.process_event(&c, events[0].id).await.unwrap(),
            ProcessOutcome::Applied
        );
        assert_eq!(storage.consumer_effect_count(&c).await.unwrap(), 1);
        storage.close().await.unwrap();
        let storage = Storage::open_test(&db.path).await.unwrap();
        assert_eq!(
            storage.process_event(&c, events[0].id).await.unwrap(),
            ProcessOutcome::AlreadyProcessed
        );
        assert_eq!(storage.consumer_effect_count(&c).await.unwrap(), 1);
        assert_eq!(
            storage.process_event(&c, events[1].id).await.unwrap(),
            ProcessOutcome::Applied
        );
        assert_eq!(storage.consumer_effect_count(&c).await.unwrap(), 2);
        storage.close().await.unwrap();
    });
}

#[test]
fn ac02_deduplication_is_per_consumer() {
    run(async {
        let db = TestDb::new();
        let storage = Storage::open_test(&db.path).await.unwrap();
        storage
            .insert_project_with_tasks(ProjectId::new(), &[])
            .await
            .unwrap();
        let event = storage.events().await.unwrap().remove(0);
        let a = ConsumerId::new("a".into()).unwrap();
        let b = ConsumerId::new("b".into()).unwrap();
        assert_eq!(
            storage.process_event(&a, event.id).await.unwrap(),
            ProcessOutcome::Applied
        );
        assert_eq!(
            storage.process_event(&b, event.id).await.unwrap(),
            ProcessOutcome::Applied
        );
        assert_eq!(storage.consumer_effect_count(&a).await.unwrap(), 1);
        assert_eq!(storage.consumer_effect_count(&b).await.unwrap(), 1);
        storage.close().await.unwrap();
    });
}

#[test]
fn ac02_failed_effect_does_not_advance_or_mark_processed() {
    run(async {
        let db = TestDb::new();
        let storage = Storage::open_test(&db.path).await.unwrap();
        let project = ProjectId::new();
        let c = consumer();
        storage
            .insert_project_with_tasks(project, &[task(project)])
            .await
            .unwrap();
        let events = storage.events().await.unwrap();
        sqlx::query("CREATE TRIGGER fail_effect BEFORE UPDATE OF effect_count ON consumer_progress BEGIN SELECT RAISE(ABORT, 'synthetic failure'); END").execute(&storage.pool).await.unwrap();
        assert!(storage.process_event(&c, events[0].id).await.is_err());
        assert_eq!(storage.consumer_effect_count(&c).await.unwrap(), 0);
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM consumer_processed")
            .fetch_one(&storage.pool)
            .await
            .unwrap();
        assert_eq!(n, 0);
        assert!(storage.process_event(&c, events[1].id).await.is_err());
        sqlx::query("DROP TRIGGER fail_effect")
            .execute(&storage.pool)
            .await
            .unwrap();
        assert_eq!(
            storage.process_event(&c, events[0].id).await.unwrap(),
            ProcessOutcome::Applied
        );
        storage.close().await.unwrap();
    });
}

#[test]
fn migration_preserves_existing_m01_04_records() {
    run(async {
        let db = TestDb::new();
        let project = ProjectId::new();
        let item = task(project);
        let options = SqliteConnectOptions::new()
            .filename(&db.path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .unwrap();
        let m = Migrator::with_migrations(vec![Migration::new(
            1,
            "foundation".into(),
            MigrationType::Simple,
            include_str!("../migrations/0001_foundation.sql").into_sql_str(),
            false,
        )]);
        m.run(&pool).await.unwrap();
        sqlx::query("INSERT INTO projects (id) VALUES (?)")
            .bind(project.to_string())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO tasks (id, project_id, title, state) VALUES (?, ?, ?, ?)")
            .bind(item.id().to_string())
            .bind(project.to_string())
            .bind(item.title())
            .bind("open")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;
        let storage = Storage::open_test(&db.path).await.unwrap();
        assert_eq!(
            storage.tasks_for_project(project).await.unwrap(),
            vec![item]
        );
        assert!(storage.events().await.unwrap().is_empty());
        storage.close().await.unwrap();
    });
}
