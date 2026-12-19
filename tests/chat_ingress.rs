//! 共享入站语义：幂等、单聊打断、排队统计。渠道适配器只负责翻译消息，
//! 这些行为必须在 `ChatIngress` 实现里统一成立。

use ru41::{
    adapters::database::sqlite::SqliteTaskStore,
    app::{chat_ingress::TaskIngress, task::TaskService},
    domain::{NotifyRoute, TaskStatus},
    ports::{
        ingress::{ChatIngress, ChatMessage},
        storage::TaskStore,
    },
};
use std::sync::Arc;

fn store() -> (tempfile::TempDir, Arc<dyn TaskStore>) {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    (dir, store)
}

fn message(channel: &str, target: &str, msg_id: &str, private: bool) -> ChatMessage {
    ChatMessage {
        channel: channel.into(),
        target: target.into(),
        msg_id: msg_id.into(),
        dedupe_id: msg_id.into(),
        prompt: format!("prompt {msg_id}"),
        private,
    }
}

fn enqueue(store: &Arc<dyn TaskStore>, key: &str, channel: &str, target: &str, msg_id: &str) {
    TaskService::new(store.clone())
        .enqueue_with_notify(
            key,
            "old task",
            "pi",
            &NotifyRoute {
                channel: channel.into(),
                target: target.into(),
                msg_id: Some(msg_id.into()),
            },
        )
        .unwrap();
}

#[test]
fn duplicate_message_returns_existing_task_without_interrupting() {
    let (_dir, store) = store();
    let ingress = TaskIngress::new(store.clone(), "pi");

    let first = ingress
        .ingest(&message("qq", "user:U1", "m1", true))
        .unwrap();
    assert!(first.created);

    let again = ingress
        .ingest(&message("qq", "user:U1", "m1", true))
        .unwrap();
    assert!(!again.created, "重推同一条消息不能新建任务");
    assert_eq!(again.task_id, first.task_id);
    assert_eq!(again.interrupted, 0, "判重必须先于打断");
    assert_eq!(store.list(50).unwrap().len(), 1);
}

#[test]
fn private_message_interrupts_only_same_target() {
    let (_dir, store) = store();
    enqueue(&store, "qq:msg:old-same", "qq", "user:U1", "old-same");
    enqueue(&store, "qq:msg:old-other", "qq", "user:U2", "old-other");
    let ingress = TaskIngress::new(store.clone(), "pi");

    let receipt = ingress
        .ingest(&message("qq", "user:U1", "new", true))
        .unwrap();
    assert_eq!(receipt.interrupted, 1);
    assert!(receipt.interrupt_text().is_some(), "打断要有即时回执");

    let tasks = store.list(50).unwrap();
    let same = tasks
        .iter()
        .find(|task| task.request_key == "qq:msg:old-same")
        .unwrap();
    let other = tasks
        .iter()
        .find(|task| task.request_key == "qq:msg:old-other")
        .unwrap();
    assert_eq!(same.status, TaskStatus::Cancelled);
    assert_eq!(other.status, TaskStatus::Queued, "别的会话不能被误伤");
}

#[test]
fn group_message_does_not_interrupt() {
    let (_dir, store) = store();
    enqueue(&store, "qq:msg:old", "qq", "group:G1", "old");
    let ingress = TaskIngress::new(store.clone(), "pi");

    let receipt = ingress
        .ingest(&message("qq", "group:G1", "new", false))
        .unwrap();
    assert_eq!(receipt.interrupted, 0);
    let tasks = store.list(50).unwrap();
    let old = tasks
        .iter()
        .find(|task| task.request_key == "qq:msg:old")
        .unwrap();
    assert_eq!(old.status, TaskStatus::Queued);
}

#[test]
fn ahead_counts_other_pending_tasks() {
    let (_dir, store) = store();
    enqueue(&store, "rss:daily:1", "qq", "user:U1", "a");
    enqueue(&store, "rss:daily:2", "qq", "user:U1", "b");
    let ingress = TaskIngress::new(store.clone(), "pi");

    let receipt = ingress
        .ingest(&message("qq", "user:U1", "new", false))
        .unwrap();
    assert_eq!(receipt.ahead, 2, "排队位置不含自己");
}

#[test]
fn telegram_style_dedupe_id_keeps_chat_scope() {
    let (_dir, store) = store();
    let ingress = TaskIngress::new(store.clone(), "pi");

    // 同一个 message_id 出现在两个 chat 里：dedupe_id 带 chat，不能互相顶掉。
    for chat in ["12345", "67890"] {
        let mut msg = message("telegram", &format!("chat:{chat}"), "7", false);
        msg.dedupe_id = format!("{chat}:7");
        assert!(
            ingress.ingest(&msg).unwrap().created,
            "chat {chat} 首条要新建"
        );
    }
    let tasks = store.list(50).unwrap();
    assert_eq!(tasks.len(), 2);
    assert!(
        tasks
            .iter()
            .any(|task| task.request_key == "telegram:msg:12345:7")
    );
    assert!(
        tasks
            .iter()
            .any(|task| task.request_key == "telegram:msg:67890:7")
    );
}
