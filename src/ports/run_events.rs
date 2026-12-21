//! 按任务的运行事件流（流式思考/工具/正文增量）。
//!
//! 与 `ports::events` 的业务状态日志分开：这里允许高频、可截断，
//! 由 worker 写入、`/api/v1/tasks/{id}/stream` 读取。

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 一条待写入的运行事件；`seq` 由存储按 task 分配。
#[derive(Clone, Debug)]
pub struct NewRunEvent {
    pub task_id: i64,
    pub attempt_id: Option<i64>,
    pub run_id: String,
    pub kind: String,
    pub payload: Option<Value>,
}

/// 已落库的运行事件。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunEvent {
    pub id: i64,
    pub task_id: i64,
    pub attempt_id: Option<i64>,
    pub run_id: String,
    pub seq: i64,
    pub kind: String,
    pub payload: Option<Value>,
}

pub trait RunEventStore: Send + Sync {
    /// 批量追加；返回带 seq 的落库事件。超出保留窗口的旧事件会被裁剪。
    fn append_run_events(&self, events: &[NewRunEvent]) -> Result<Vec<RunEvent>>;
    /// 按 task 的 seq 游标读取。
    fn run_events_after(&self, task_id: i64, after: i64, limit: u32) -> Result<Vec<RunEvent>>;
    /// 当前 task 的最大 seq（空为 0）。
    fn run_event_cursor(&self, task_id: i64) -> Result<i64>;
}

impl<T: RunEventStore + ?Sized> RunEventStore for std::sync::Arc<T> {
    fn append_run_events(&self, events: &[NewRunEvent]) -> Result<Vec<RunEvent>> {
        (**self).append_run_events(events)
    }
    fn run_events_after(&self, task_id: i64, after: i64, limit: u32) -> Result<Vec<RunEvent>> {
        (**self).run_events_after(task_id, after, limit)
    }
    fn run_event_cursor(&self, task_id: i64) -> Result<i64> {
        (**self).run_event_cursor(task_id)
    }
}
