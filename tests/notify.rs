use ru41::{
    adapters::database::sqlite::SqliteTaskStore,
    domain::{AgentResult, NotifyRoute, RunContract, TaskStatus},
    ports::channel::NotifyChannel,
    ports::storage::TaskStore,
    runtime::dispatcher::NotifyDispatcher,
};
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct MockChannel {
    id: &'static str,
    sent: Mutex<Vec<(String, Option<String>, String)>>,
    media: Mutex<Vec<(String, String)>>,
    /// 可开关的失败开关：双投重试场景需要「第一次失败、第二次成功」。
    fail: Mutex<bool>,
}

impl NotifyChannel for MockChannel {
    fn channel_id(&self) -> &str {
        self.id
    }
    fn send<'a>(
        &'a self,
        target: &'a str,
        msg_id: Option<&'a str>,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if *self.fail.lock().unwrap() {
                anyhow::bail!("channel down");
            }
            self.sent.lock().unwrap().push((
                target.to_owned(),
                msg_id.map(str::to_owned),
                text.to_owned(),
            ));
            Ok(())
        })
    }

    fn send_media<'a>(
        &'a self,
        target: &'a str,
        _msg_id: Option<&'a str>,
        caption: &'a str,
        media: &'a ru41::ports::channel::MediaRef,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if *self.fail.lock().unwrap() {
                anyhow::bail!("channel down");
            }
            self.media
                .lock()
                .unwrap()
                .push((target.to_owned(), format!("{caption}|{}", media.source)));
            Ok(())
        })
    }
}

fn store_with_terminal_task(dir: &tempfile::TempDir, route: NotifyRoute) -> Arc<dyn TaskStore> {
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let task = store
        .enqueue_with_notify(
            "qq:msg:m1",
            "hello",
            "codex",
            RunContract::AnalysisV1,
            &route,
        )
        .unwrap()
        .task;
    let claim = store.claim("worker", 100, 30).unwrap().unwrap();
    store
        .succeed(
            &claim,
            &AgentResult {
                summary: "处理完成".into(),
                ..Default::default()
            },
            None,
            101,
        )
        .unwrap();
    assert_eq!(
        store.get(task.id).unwrap().unwrap().status,
        TaskStatus::Succeeded
    );
    store
}

fn dispatcher(
    store: Arc<dyn TaskStore>,
    channels: Vec<Arc<dyn NotifyChannel>>,
) -> NotifyDispatcher {
    NotifyDispatcher {
        silent_sources: Vec::new(),
        store,
        channels,
        batch: 10,
        interval: Duration::from_secs(60),
        fanout: Vec::new(),
    }
}

/// 带并行渠道的 dispatcher（主动推送双投）。
fn dispatcher_with_fanout(
    store: Arc<dyn TaskStore>,
    channels: Vec<Arc<dyn NotifyChannel>>,
    fanout: Vec<String>,
) -> NotifyDispatcher {
    NotifyDispatcher {
        fanout,
        ..dispatcher(store, channels)
    }
}

#[tokio::test]
async fn dispatches_terminal_result_to_matching_channel_once() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "group:G1".into(),
        msg_id: Some("m1".into()),
    };
    let store = store_with_terminal_task(&dir, route);
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let other = Arc::new(MockChannel {
        id: "feishu",
        ..Default::default()
    });
    let d = dispatcher(store.clone(), vec![qq.clone(), other.clone()]);
    assert_eq!(d.run_once().await.unwrap(), 1);
    assert_eq!(d.run_once().await.unwrap(), 0);
    let sent = qq.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "group:G1");
    assert_eq!(sent[0].1.as_deref(), Some("m1"));
    // 终态回复只有原生结果，不加脚手架页脚。
    assert_eq!(sent[0].2, "处理完成");
    assert!(other.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_send_is_not_marked_and_retried() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "user:U1".into(),
        msg_id: Some("m2".into()),
    };
    let store = store_with_terminal_task(&dir, route);
    let qq = Arc::new(MockChannel {
        id: "qq",
        fail: Mutex::new(true),
        ..Default::default()
    });
    let d = dispatcher(store.clone(), vec![qq]);
    assert_eq!(d.run_once().await.unwrap(), 0);
    assert_eq!(store.list_unnotified(10).unwrap().len(), 1);
}

#[tokio::test]
async fn task_without_registered_channel_is_left_pending() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "dingtalk".into(),
        target: "user:U1".into(),
        msg_id: None,
    };
    let store = store_with_terminal_task(&dir, route);
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let d = dispatcher(store.clone(), vec![qq]);
    assert_eq!(d.run_once().await.unwrap(), 0);
    assert_eq!(store.list_unnotified(10).unwrap().len(), 1);
}

#[tokio::test]
async fn delivery_record_prevents_double_send_across_dispatchers() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "group:G9".into(),
        msg_id: Some("m9".into()),
    };
    let store = store_with_terminal_task(&dir, route);
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let a = dispatcher(store.clone(), vec![qq.clone()]);
    a.run_once().await.unwrap();
    // 另一个 dispatcher 实例处理同一批：delivery 记录为 sent，不得重发。
    let b = dispatcher(store.clone(), vec![qq.clone()]);
    b.run_once().await.unwrap();
    assert_eq!(qq.sent.lock().unwrap().len(), 1);
    let doc = store.document("delivery", "task-1-1").unwrap().unwrap();
    assert_eq!(doc.value["status"], "sent");
}

/// 运行中任务的 started 进度文档会送达会话，且只送一次。
#[tokio::test]
async fn dispatches_started_progress_once() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "user:U1".into(),
        msg_id: Some("m1".into()),
    };
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let task = store
        .enqueue_with_notify(
            "qq:msg:m1",
            "hello",
            "codex",
            RunContract::AnalysisV1,
            &route,
        )
        .unwrap()
        .task;
    let claim = store.claim("worker", 100, 30).unwrap().unwrap();
    // 模拟 worker 认领后写入的 started 进度文档。
    store
        .put_document(
            "progress",
            "run-1-1-started",
            None,
            &serde_json::json!({
                "task_id": task.id,
                "attempt_id": claim.attempt_id,
                "kind": "started",
                "status": "pending",
                "backend_id": "codex",
            }),
        )
        .unwrap();
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let d = dispatcher(store.clone(), vec![qq.clone()]);
    assert_eq!(d.run_once().await.unwrap(), 1);
    assert_eq!(d.run_once().await.unwrap(), 0);
    let sent = qq.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].1.as_deref(), Some("m1"));
    assert!(sent[0].2.contains("开始执行"), "text: {}", sent[0].2);
    // 底座/尝试次数属于内部细节，不再进推送
    assert!(!sent[0].2.contains("底座"), "text: {}", sent[0].2);
    let doc = store
        .document("progress", "run-1-1-started")
        .unwrap()
        .unwrap();
    assert_eq!(doc.value["status"], "sent");
}

/// 首次失败重试的 retry 进度文档带错误原因送达。
#[tokio::test]
async fn dispatches_retry_progress_with_reason() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "user:U1".into(),
        msg_id: Some("m1".into()),
    };
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let task = store
        .enqueue_with_notify(
            "qq:msg:m1",
            "hello",
            "codex",
            RunContract::AnalysisV1,
            &route,
        )
        .unwrap()
        .task;
    let claim = store.claim("worker", 100, 30).unwrap().unwrap();
    store
        .fail(
            &claim,
            "Codex returned an unexecuted tool call",
            101,
            60,
            false,
            true,
            false,
        )
        .unwrap();
    store
        .put_document(
            "progress",
            "run-1-1-retry",
            None,
            &serde_json::json!({
                "task_id": task.id,
                "attempt_id": claim.attempt_id,
                "kind": "retry",
                "status": "pending",
                "error": "Codex returned an unexecuted tool call",
            }),
        )
        .unwrap();
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let d = dispatcher(store.clone(), vec![qq.clone()]);
    assert_eq!(d.run_once().await.unwrap(), 1);
    let sent = qq.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].2.contains("首次执行失败"), "text: {}", sent[0].2);
    assert!(
        sent[0].2.contains("unexecuted tool call"),
        "text: {}",
        sent[0].2
    );
}

/// 活动流 chunk 按序送达会话；任务终态后剩余 chunk 直接消化。
#[tokio::test]
async fn dispatches_activity_chunks_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "user:U1".into(),
        msg_id: Some("m1".into()),
    };
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let task = store
        .enqueue_with_notify(
            "qq:msg:m1",
            "hello",
            "codex",
            RunContract::AnalysisV1,
            &route,
        )
        .unwrap()
        .task;
    let claim = store.claim("worker", 100, 30).unwrap().unwrap();
    for (seq, lines) in [
        (0, vec!["💭 先分析需求"]),
        (1, vec!["⚙️ $ ls -la", "💬 目录如下"]),
    ] {
        store
            .put_document(
                "activity",
                &format!("run-1-1-a{seq:03}"),
                None,
                &serde_json::json!({
                    "task_id": task.id,
                    "attempt_id": claim.attempt_id,
                    "run_id": "run-1-1",
                    "seq": seq,
                    "lines": lines,
                    "status": "pending",
                }),
            )
            .unwrap();
    }
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let d = dispatcher(store.clone(), vec![qq.clone()]);
    assert_eq!(d.run_once().await.unwrap(), 2);
    assert_eq!(d.run_once().await.unwrap(), 0);
    let sent = qq.sent.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].2, "💭 先分析需求");
    assert_eq!(sent[1].2, "⚙️ $ ls -la\n💬 目录如下");
    let doc = store.document("activity", "run-1-1-a000").unwrap().unwrap();
    assert_eq!(doc.value["status"], "sent");
}

/// 任务终态后残留的 activity chunk 不再补发。
#[tokio::test]
async fn stale_activity_for_terminal_task_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "user:U1".into(),
        msg_id: Some("m1".into()),
    };
    let store = store_with_terminal_task(&dir, route);
    store
        .put_document(
            "activity",
            "run-1-1-a000",
            None,
            &serde_json::json!({
                "task_id": 1,
                "attempt_id": 1,
                "run_id": "run-1-1",
                "seq": 0,
                "lines": ["💭 迟到的事件"],
                "status": "pending",
            }),
        )
        .unwrap();
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let d = dispatcher(store.clone(), vec![qq.clone()]);
    assert_eq!(d.run_once().await.unwrap(), 1);
    let sent = qq.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].2.starts_with("处理完成"));
    let doc = store.document("activity", "run-1-1-a000").unwrap().unwrap();
    assert_eq!(doc.value["status"], "done");
}

/// 任务已终态时 started 进度不再补发，直接消化。
#[tokio::test]
async fn stale_progress_for_terminal_task_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "user:U1".into(),
        msg_id: Some("m1".into()),
    };
    let store = store_with_terminal_task(&dir, route);
    store
        .put_document(
            "progress",
            "run-1-1-started",
            None,
            &serde_json::json!({
                "task_id": 1,
                "attempt_id": 1,
                "kind": "started",
                "status": "pending",
                "backend_id": "codex",
            }),
        )
        .unwrap();
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let d = dispatcher(store.clone(), vec![qq.clone()]);
    // 只发终态通知；过期的 started 进度被消化不重发。
    assert_eq!(d.run_once().await.unwrap(), 1);
    let sent = qq.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].2.starts_with("处理完成"));
    let doc = store
        .document("progress", "run-1-1-started")
        .unwrap()
        .unwrap();
    assert_eq!(doc.value["status"], "done");
}

/// 结果里带媒体时，媒体要随消息一起发出（QQ 会传成平台媒体）。
#[tokio::test]
async fn dispatches_result_media_to_channel() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "group:G1".into(),
        msg_id: Some("m1".into()),
    };
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    store
        .enqueue_with_notify(
            "qq:msg:m2",
            "hello",
            "codex",
            RunContract::AnalysisV1,
            &route,
        )
        .unwrap();
    let claim = store.claim("worker", 100, 30).unwrap().unwrap();
    store
        .succeed(
            &claim,
            &AgentResult {
                summary: "图给你".into(),
                media: vec![ru41::ports::channel::MediaRef::new(
                    ru41::ports::channel::MediaKind::Image,
                    "/data/runs/x/shot.png",
                )],
            },
            None,
            101,
        )
        .unwrap();
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let d = dispatcher(store, vec![qq.clone()]);
    assert_eq!(d.run_once().await.unwrap(), 1);
    let media = qq.media.lock().unwrap();
    assert_eq!(media.len(), 1, "媒体应随结果发出");
    assert!(media[0].1.contains("shot.png"), "{:?}", media[0]);
}

/// 主动推送（路由无 msg_id）双投：同一份结果发主渠道 + 并行渠道。
#[tokio::test]
async fn proactive_push_fans_out_to_extra_channel() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "user:U1".into(),
        msg_id: None,
    };
    let store = store_with_terminal_task(&dir, route);
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let telegram = Arc::new(MockChannel {
        id: "telegram",
        ..Default::default()
    });
    let d = dispatcher_with_fanout(
        store.clone(),
        vec![qq.clone(), telegram.clone()],
        vec!["telegram".into()],
    );
    assert_eq!(d.run_once().await.unwrap(), 1);
    assert_eq!(qq.sent.lock().unwrap().len(), 1);
    assert_eq!(telegram.sent.lock().unwrap().len(), 1);
    // 并行渠道走自己的 default 目标（由 notifier 解析）。
    assert_eq!(telegram.sent.lock().unwrap()[0].0, "default");
    // 任务已标记送达，不重发。
    assert_eq!(d.run_once().await.unwrap(), 0);
    assert_eq!(qq.sent.lock().unwrap().len(), 1);
}

/// 聊天任务（路由带 msg_id）不双投：只回原会话，不打扰别的渠道。
#[tokio::test]
async fn chat_reply_does_not_fan_out() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "group:G1".into(),
        msg_id: Some("m1".into()),
    };
    let store = store_with_terminal_task(&dir, route);
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let telegram = Arc::new(MockChannel {
        id: "telegram",
        ..Default::default()
    });
    let d = dispatcher_with_fanout(
        store.clone(),
        vec![qq.clone(), telegram.clone()],
        vec!["telegram".into()],
    );
    assert_eq!(d.run_once().await.unwrap(), 1);
    assert_eq!(qq.sent.lock().unwrap().len(), 1);
    assert!(telegram.sent.lock().unwrap().is_empty());
}

/// 并行渠道失败重试：已送达的主渠道不重发（按渠道分别记账）。
#[tokio::test]
async fn failed_fanout_channel_retries_without_resending_primary() {
    let dir = tempfile::tempdir().unwrap();
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "user:U1".into(),
        msg_id: None,
    };
    let store = store_with_terminal_task(&dir, route);
    let qq = Arc::new(MockChannel {
        id: "qq",
        ..Default::default()
    });
    let telegram = Arc::new(MockChannel {
        id: "telegram",
        fail: Mutex::new(true),
        ..Default::default()
    });
    let d = dispatcher_with_fanout(
        store.clone(),
        vec![qq.clone(), telegram.clone()],
        vec!["telegram".into()],
    );
    // 第一轮：主渠道成功、并行渠道失败 → 整体未完成。
    assert_eq!(d.run_once().await.unwrap(), 0);
    assert_eq!(qq.sent.lock().unwrap().len(), 1);
    assert!(telegram.sent.lock().unwrap().is_empty());
    // 投递记录进入退避，等窗口过去再试：清掉退避时间立刻重试。
    let delivery = store
        .document("delivery", "task-1-1")
        .unwrap()
        .expect("delivery record");
    let mut value = delivery.value.clone();
    value["next_at"] = serde_json::json!(0);
    store
        .put_document("delivery", "task-1-1", Some(delivery.revision), &value)
        .unwrap();
    // 第二轮：并行渠道恢复 → 成功，且主渠道不重发。
    *telegram.fail.lock().unwrap() = false;
    assert_eq!(d.run_once().await.unwrap(), 1);
    assert_eq!(qq.sent.lock().unwrap().len(), 1, "主渠道不应重发");
    assert_eq!(telegram.sent.lock().unwrap().len(), 1);
}
