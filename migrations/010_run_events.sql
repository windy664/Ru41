-- 流式运行事件：按任务的 seq 递增，供 /api/v1/tasks/{id}/stream 消费。
-- 与业务事件 events 分离：run_events 是高频过程流，events 是状态日志。
CREATE TABLE IF NOT EXISTS run_events (
 id INTEGER PRIMARY KEY AUTOINCREMENT,
 task_id INTEGER NOT NULL,
 attempt_id INTEGER,
 run_id TEXT NOT NULL,
 seq INTEGER NOT NULL,
 kind TEXT NOT NULL,
 payload TEXT,
 created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
 UNIQUE(task_id, seq)
);
CREATE INDEX IF NOT EXISTS idx_run_events_task_seq ON run_events(task_id, seq);
PRAGMA user_version = 10;
