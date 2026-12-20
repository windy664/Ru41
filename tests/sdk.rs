//! Rust SDK 验收：只走 `ru41::api` 的公开面，不碰内部装配。
//!
//! 这条测试就是「外部 Rust 程序能不能用」的判据：配置、存储、时钟全部
//! 由 builder 注入，不读环境变量、不依赖 cwd、不加载插件。

use ru41::{
    adapters::database::sqlite::SqliteTaskStore,
    api::{ApiErrorKind, FixedClock, Ru41},
    bootstrap::config::Config,
    domain::{
        schedule::{EventInput, EventRecurrence},
        todo::{TodoInput, TodoPriority, TodoView},
    },
    ports::storage::TaskStore,
};
use std::sync::Arc;

const NOW: i64 = 1_700_000_000;

fn sdk() -> (Ru41, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let sdk = Ru41::builder()
        .config(Config::default())
        .store(store)
        .clock(Arc::new(FixedClock(NOW)))
        .load_plugins(false)
        .build()
        .unwrap();
    (sdk, dir)
}

#[test]
fn builder_uses_injected_clock_and_store() {
    let (sdk, _dir) = sdk();
    assert_eq!(sdk.now(), NOW);
    assert!(sdk.config_path().is_none());
}

#[test]
fn todo_roundtrip_through_facade() {
    let (sdk, _dir) = sdk();
    let item = sdk
        .add_todo(TodoInput {
            title: "写周报".into(),
            priority: TodoPriority::High,
            labels: vec!["工作".into()],
            due_at: None,
            remind_at: None,
            source: None,
        })
        .unwrap();
    assert_eq!(item.title, "写周报");

    let listed = sdk.list_todos(TodoView::All, 10).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, item.id);

    let done = sdk.todos().complete(&item.id, NOW + 60).unwrap();
    assert_eq!(done.status, ru41::domain::todo::TodoStatus::Completed);
}

#[test]
fn event_roundtrip_through_facade() {
    let (sdk, _dir) = sdk();
    let event = sdk
        .add_event(EventInput {
            title: "组会".into(),
            starts_at: NOW + 3600,
            ends_at: NOW + 7200,
            location: Some("线上".into()),
            recurrence: EventRecurrence::None,
            source: None,
        })
        .unwrap();
    assert_eq!(event.title, "组会");

    let upcoming = sdk.upcoming_events(1, 10).unwrap();
    assert_eq!(upcoming.len(), 1);
    assert_eq!(upcoming[0].title, "组会");
}

#[test]
fn secret_roundtrip_through_facade() {
    let (sdk, _dir) = sdk();
    let secrets = sdk.secrets();
    let id = secrets.set("ftp", "s3cret-pw").unwrap();
    assert_eq!(secrets.plaintext(&id).unwrap(), "s3cret-pw");
    assert_eq!(secrets.list().unwrap().len(), 1);
    assert_eq!(secrets.delete(&id).unwrap(), id);
    assert!(secrets.list().unwrap().is_empty());
}

#[test]
fn task_enqueue_and_list_through_facade() {
    let (sdk, _dir) = sdk();
    let enqueued = sdk.enqueue_task("sdk-test", "hello").unwrap();
    assert!(enqueued.task.id > 0);
    let tasks = sdk.list_tasks(10).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].request_key, "sdk-test");
}

#[test]
fn error_kind_is_stable() {
    let error = ru41::api::ApiError::config(anyhow::anyhow!("bad toml"));
    assert_eq!(error.kind(), ApiErrorKind::Config);
    assert!(!error.is_not_found());
}
