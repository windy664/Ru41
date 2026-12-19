//! 共享入站语义：所有聊天渠道（QQ / Telegram / 未来的 Web、Discord…）
//! 都走这一份「幂等 → 打断 → 入队」逻辑，渠道适配器只负责协议与渲染。

use crate::app::task::TaskService;
use crate::domain::{NotifyRoute, TaskStatus};
use crate::ports::commands::msg_request_key;
use crate::ports::ingress::{ChatIngress, ChatMessage, IngestReceipt};
use crate::ports::storage::TaskStore;
use anyhow::{Result, ensure};
use std::sync::Arc;

/// 基于任务存储的默认入站实现。
pub struct TaskIngress {
    store: Arc<dyn TaskStore>,
    backend: String,
}

impl TaskIngress {
    pub fn new(store: Arc<dyn TaskStore>, backend: impl Into<String>) -> Self {
        Self {
            store,
            backend: backend.into(),
        }
    }

    pub fn backend(&self) -> &str {
        &self.backend
    }
}

impl ChatIngress for TaskIngress {
    fn ingest(&self, message: &ChatMessage) -> Result<IngestReceipt> {
        ensure!(
            !message.channel.trim().is_empty()
                && !message.target.trim().is_empty()
                && !message.dedupe_id.trim().is_empty(),
            "invalid inbound message: channel/target/dedupe_id are required"
        );
        let request_key = msg_request_key(&message.channel, &message.dedupe_id);
        // 幂等短路：同一条消息重复送达（平台重推）直接回执原任务，
        // **不能先打断再判重**——否则重推的同一条消息会把原任务取消掉。
        if let Some(existing) = self
            .store
            .list(200)?
            .into_iter()
            .find(|task| task.request_key == request_key)
        {
            return Ok(IngestReceipt {
                task_id: existing.id,
                created: false,
                interrupted: 0,
                ahead: 0,
            });
        }

        let mut service = TaskService::new(self.store.clone());
        // 单聊新消息取代旧消息：打断同 target 未完成（排队/运行/等待重试）的任务。
        // 群聊不打断——群里多人共用 target，打断会互相踩。
        let mut interrupted = 0_usize;
        if message.private {
            for task in self.store.list(50)? {
                if !matches!(
                    task.status,
                    TaskStatus::Queued | TaskStatus::Running | TaskStatus::RetryScheduled
                ) {
                    continue;
                }
                if task.notify.as_ref().map(|route| route.target.as_str())
                    != Some(message.target.as_str())
                {
                    continue;
                }
                match service.cancel(task.id) {
                    Ok(_) => interrupted += 1,
                    Err(error) => eprintln!(
                        "[{}] interrupt task {} failed: {error:#}",
                        message.channel, task.id
                    ),
                }
            }
        }

        let enqueued = service.enqueue_with_notify(
            &request_key,
            &message.prompt,
            &self.backend,
            &NotifyRoute {
                channel: message.channel.clone(),
                target: message.target.clone(),
                msg_id: Some(message.msg_id.clone()),
            },
        )?;

        // 排队位置：除本任务外仍在排队/执行的任务数，让用户知道要等多久。
        let ahead = self
            .store
            .list(50)?
            .into_iter()
            .filter(|task| task.id != enqueued.task.id)
            .filter(|task| matches!(task.status, TaskStatus::Queued | TaskStatus::Running))
            .count();

        Ok(IngestReceipt {
            task_id: enqueued.task.id,
            created: enqueued.created,
            interrupted,
            ahead,
        })
    }
}
