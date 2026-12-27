mod consumers;
use super::TaskStatusCounts;
use crate::{
    domain::{AgentResult, Attempt, Claim, EnqueueResult, RunContract, Task, TokenUsage},
    ports::storage::{MAX_DEFERRED_ATTEMPTS, TaskStore, UsageRecord, UsageRun},
};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, TransactionBehavior, params};
use std::{
    path::Path,
    sync::{Mutex, MutexGuard},
    time::Duration,
};

/// 是否为 SQLite 锁冲突（SQLITE_BUSY；journal_mode 切换不走 busy handler）。
fn is_sqlite_busy(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(failure, _))
            if matches!(failure.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// 默认 `TaskStore` 适配器，基于单个 SQLite 数据库文件。
pub struct SqliteTaskStore {
    connection: Mutex<Connection>,
}

impl SqliteTaskStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).context("cannot create database directory")?;
        }
        // 全新库文件上多进程同时 open：journal_mode=WAL 的切换不经过 busy
        // handler，会立刻 SQLITE_BUSY（首启 21 个容器并发的真实场景）。退避重试
        // 覆盖整个初始化窗口；既有库 WAL 已持久化，基本不会走到重试。
        let mut attempt = 0;
        loop {
            match Self::open_initialized(path) {
                Ok(store) => return Ok(store),
                Err(err) if is_sqlite_busy(&err) && attempt < 50 => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(err) => return Err(err),
            }
        }
    }

    fn open_initialized(path: &Path) -> Result<Self> {
        let mut connection = Connection::open(path).context("cannot open task database")?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.pragma_update(None, "foreign_keys", "ON")?;
        // WAL：多容器共享同一库文件时读写不互斥（delete 模式下 21 个容器
        // 抢全库写锁，busy 等待曾把轮询循环卡死数小时，2026-10-29 实证）。
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        // 在读取版本号前，先与其他进程串行化启动迁移。
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        match version {
            0 => {
                tx.execute_batch(include_str!("../../../migrations/001_tasks.sql"))?;
                tx.execute_batch(include_str!("../../../migrations/002_execution.sql"))?;
            }
            1 => tx.execute_batch(include_str!("../../../migrations/002_execution.sql"))?,
            2..=10 => {}
            other => bail!("unsupported database version {other}; expected 10"),
        }
        if version < 3 {
            tx.execute_batch(include_str!("../../../migrations/003_backends.sql"))?;
        }
        if version < 4 {
            tx.execute_batch(include_str!("../../../migrations/004_notify.sql"))?;
        }
        if version < 5 {
            tx.execute_batch(include_str!("../../../migrations/005_records.sql"))?;
        }
        if version < 6 {
            tx.execute_batch(include_str!("../../../migrations/006_events.sql"))?;
        }
        if version < 7 {
            tx.execute_batch(include_str!("../../../migrations/007_consumers.sql"))?;
        }
        if version < 8 {
            tx.execute_batch(include_str!("../../../migrations/008_usage.sql"))?;
        }
        if version < 9 {
            tx.execute_batch(include_str!(
                "../../../migrations/009_deferred_attempts.sql"
            ))?;
        }
        if version < 10 {
            tx.execute_batch(include_str!("../../../migrations/010_run_events.sql"))?;
        }
        tx.commit()?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }

    pub fn task_status_counts(&self) -> Result<TaskStatusCounts> {
        let connection = self.connection()?;
        let mut statement =
            connection.prepare("SELECT status, COUNT(*) FROM tasks GROUP BY status")?;
        let mut rows = statement.query([])?;
        let mut counts = TaskStatusCounts::default();
        while let Some(row) = rows.next()? {
            let status: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            counts.insert(&status, count)?;
        }
        Ok(counts)
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        self.connection
            .lock()
            .map_err(|_| anyhow::anyhow!("task store lock poisoned"))
    }
}

impl TaskStore for SqliteTaskStore {
    fn reply_interaction(&self, id: &str, response: &serde_json::Value, now: i64) -> Result<bool> {
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let body: Option<String> = tx
            .query_row(
                "SELECT body FROM records WHERE kind='interaction' AND id=?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(body) = body else {
            return Ok(false);
        };
        let mut request: crate::domain::records::Interaction = serde_json::from_str(&body)?;
        if request.status != "pending"
            || request.expires_at <= now
            || !request.options.contains(response)
        {
            return Ok(false);
        }
        let run_body: Option<String> = tx
            .query_row(
                "SELECT body FROM records WHERE kind='run' AND id=?1",
                [&request.run_id],
                |r| r.get(0),
            )
            .optional()?;
        // 插件来源的交互（run_id 形如 "plugin:<名>"）不挂在任何 agent 运行上，
        // 跳过运行活性校验——发起者是长驻服务（如作业临期提醒），不是一次性尝试。
        if !request.run_id.starts_with("plugin:") {
            let Some(run_body) = run_body else {
                return Ok(false);
            };
            let run: serde_json::Value = serde_json::from_str(&run_body)?;
            let (Some(task), Some(attempt)) = (run["task_id"].as_i64(), run["attempt_id"].as_i64())
            else {
                return Ok(false);
            };
            if run["status"] != "running" {
                return Ok(false);
            }
            let active: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND active_attempt_id=?2 AND status='running' AND lease_until>?3)", params![task,attempt,now], |r| r.get(0))?;
            if !active {
                return Ok(false);
            }
        }
        request.status = "answered".into();
        request.response = Some(response.clone());
        tx.execute(
            "UPDATE records SET body=?2,revision=revision+1 WHERE kind='interaction' AND id=?1",
            params![id, serde_json::to_string(&request)?],
        )?;
        tx.commit()?;
        Ok(true)
    }

    fn document(&self, kind: &str, id: &str) -> Result<Option<crate::domain::records::Document>> {
        let conn = self.connection()?;
        let row: Option<(i64, String)> = conn
            .query_row(
                "SELECT revision,body FROM records WHERE kind=?1 AND id=?2",
                params![kind, id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        row.map(|(revision, body)| {
            Ok(crate::domain::records::Document {
                id: id.into(),
                revision,
                value: serde_json::from_str(&body)?,
            })
        })
        .transpose()
    }
    fn documents(&self, kind: &str, limit: u32) -> Result<Vec<crate::domain::records::Document>> {
        let conn = self.connection()?;
        let mut stmt = conn
            .prepare("SELECT id,revision,body FROM records WHERE kind=?1 ORDER BY id LIMIT ?2")?;
        let rows = stmt.query_map(params![kind, limit], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        rows.map(|r| {
            let (id, revision, body) = r?;
            Ok(crate::domain::records::Document {
                id,
                revision,
                value: serde_json::from_str(&body)?,
            })
        })
        .collect()
    }
    fn put_document(
        &self,
        kind: &str,
        id: &str,
        expected: Option<i64>,
        value: &serde_json::Value,
    ) -> Result<bool> {
        let conn = self.connection()?;
        let body = serde_json::to_string(value)?;
        let n = if let Some(rev) = expected {
            conn.execute("UPDATE records SET body=?3,revision=revision+1 WHERE kind=?1 AND id=?2 AND revision=?4",params![kind,id,body,rev])?
        } else {
            conn.execute(
                "INSERT INTO records(kind,id,body) VALUES (?1,?2,?3) ON CONFLICT DO NOTHING",
                params![kind, id, body],
            )?
        };
        Ok(n == 1)
    }

    fn enqueue_for(
        &self,
        request_key: &str,
        prompt: &str,
        backend: &str,
        contract: RunContract,
    ) -> Result<EnqueueResult> {
        anyhow::ensure!(
            !backend.trim().is_empty() && backend.len() <= 128,
            "invalid backend ID"
        );
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO tasks (request_key, prompt, backend_id, contract) VALUES (?1, ?2, ?3, ?4) ON CONFLICT(request_key) DO NOTHING",
            params![request_key, prompt, backend, contract.as_str()],
        )?;
        let task = tx.query_row(
            "SELECT * FROM tasks WHERE request_key = ?1",
            [request_key],
            task_from_row,
        )?;
        if task.prompt != prompt || task.backend_id != backend || task.contract != contract {
            bail!(
                "request key already belongs to a different prompt or backend contract; use a new key"
            );
        }
        tx.commit()?;
        Ok(EnqueueResult {
            created: changed == 1,
            task,
        })
    }

    fn get(&self, id: i64) -> Result<Option<Task>> {
        Ok(self
            .connection()?
            .query_row("SELECT * FROM tasks WHERE id = ?1", [id], task_from_row)
            .optional()?)
    }

    fn list(&self, limit: u32) -> Result<Vec<Task>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare("SELECT * FROM tasks ORDER BY id DESC LIMIT ?1")?;
        let tasks = statement
            .query_map([limit], task_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tasks)
    }

    fn cancel(&self, id: i64) -> Result<Task> {
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = get_task(&tx, id)?.context("task not found")?;
        if matches!(
            task.status,
            crate::domain::TaskStatus::Succeeded | crate::domain::TaskStatus::Failed
        ) {
            bail!("terminal task cannot be cancelled");
        }
        tx.execute("UPDATE attempts SET status='cancelled', finished_at=unixepoch(), error='cancelled by user' WHERE task_id=?1 AND status='running'", [id])?;
        tx.execute("UPDATE tasks SET status='cancelled', active_attempt_id=NULL, lease_until=NULL, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1", [id])?;
        let task = get_task(&tx, id)?.context("task not found")?;
        tx.commit()?;
        Ok(task)
    }

    fn retry(&self, id: i64) -> Result<Task> {
        let changed = self.connection()?.execute("UPDATE tasks SET status='queued', available_at=0, max_attempts=attempt_count+3, last_error=NULL, notified_at=NULL, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1 AND status='failed'", [id])?;
        anyhow::ensure!(changed == 1, "only a failed task can be retried");
        self.get(id)?.context("task not found")
    }

    fn attempts(&self, id: i64) -> Result<Vec<Attempt>> {
        self.get(id)?.context("task not found")?;
        let connection = self.connection()?;
        let mut q = connection.prepare("SELECT * FROM attempts WHERE task_id=?1 ORDER BY id")?;
        Ok(q.query_map([id], |r| {
            Ok(Attempt {
                id: r.get("id")?,
                task_id: r.get("task_id")?,
                worker_id: r.get("worker_id")?,
                status: r.get("status")?,
                started_at: r.get("started_at")?,
                finished_at: r.get("finished_at")?,
                run_dir: r.get("run_dir")?,
                session_id: r.get("session_id")?,
                backend_id: r.get("backend_id")?,
                model: r.get("model")?,
                contract: contract_column(r)?,
                result: json_column(r, "result_json")?,
                error: r.get("error")?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn claim_for(
        &self,
        worker: &str,
        backend: &str,
        model: Option<&str>,
        contract: RunContract,
        now: i64,
        lease_secs: i64,
    ) -> Result<Option<Claim>> {
        anyhow::ensure!(
            !worker.is_empty() && (1..=86400).contains(&lease_secs),
            "invalid worker or lease"
        );
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // 恢复与认领共享同一事务。租约过期的原属主无法再提交。
        tx.execute("UPDATE attempts SET status='interrupted', finished_at=?1, error='worker lease expired' WHERE id IN (SELECT active_attempt_id FROM tasks WHERE status='running' AND lease_until<=?1)", [now])?;
        // 租约过期回收：任务卡在 running（worker 被杀）时的兜底。
        // 判定要放宽到延后类预算：延后类失败时 attempt_count 被退回，
        // 可能已经等于 max_attempts，但任务仍在 retry_scheduled 等重投。
        tx.execute("UPDATE tasks SET status=CASE WHEN (attempt_count<max_attempts OR deferred_attempts<?2) THEN 'retry_scheduled' ELSE 'failed' END, available_at=?1, active_attempt_id=NULL, lease_until=NULL, last_error='worker lease expired', updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE status='running' AND lease_until<=?1", params![now, MAX_DEFERRED_ATTEMPTS])?;
        // 认领：瞬态预算没烧完的照常认领；延后类（配额耗尽、跑太慢）
        // 走自己的预算——它的 attempt_count 已退回，不能被瞬态预算挡住。
        // 前端交互任务由 `ru41 serve` 就地执行，不进后台 worker 池。
        let task = tx.query_row("SELECT * FROM tasks WHERE backend_id=?2 AND contract=?3 AND request_key NOT LIKE 'ui:conv:%' AND status IN ('queued','retry_scheduled') AND available_at<=?1 AND (attempt_count<max_attempts OR (status='retry_scheduled' AND deferred_attempts<?4)) ORDER BY id LIMIT 1", params![now,backend,contract.as_str(),MAX_DEFERRED_ATTEMPTS], task_from_row).optional()?;
        let Some(task) = task else {
            tx.commit()?;
            return Ok(None);
        };
        tx.execute(
            "INSERT INTO attempts(task_id,worker_id,status,started_at,backend_id,model,contract) VALUES(?1,?2,'running',?3,?4,?5,?6)",
            params![task.id, worker, now, backend, model, contract.as_str()],
        )?;
        let attempt_id = tx.last_insert_rowid();
        tx.execute("UPDATE tasks SET status='running', attempt_count=attempt_count+1, active_attempt_id=?2, lease_until=?3, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1", params![task.id,attempt_id,now+lease_secs])?;
        let task = get_task(&tx, task.id)?.context("claimed task missing")?;
        tx.commit()?;
        Ok(Some(Claim { task, attempt_id }))
    }

    fn claim_ui_by_id(
        &self,
        id: i64,
        worker: &str,
        backend: &str,
        model: Option<&str>,
        contract: RunContract,
        now: i64,
        lease_secs: i64,
    ) -> Result<Option<Claim>> {
        anyhow::ensure!(
            !worker.is_empty() && (1..=86400).contains(&lease_secs),
            "invalid worker or lease"
        );
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("UPDATE attempts SET status='interrupted', finished_at=?1, error='worker lease expired' WHERE id IN (SELECT active_attempt_id FROM tasks WHERE status='running' AND lease_until<=?1)", [now])?;
        tx.execute("UPDATE tasks SET status=CASE WHEN (attempt_count<max_attempts OR deferred_attempts<?2) THEN 'retry_scheduled' ELSE 'failed' END, available_at=?1, active_attempt_id=NULL, lease_until=NULL, last_error='worker lease expired', updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE status='running' AND lease_until<=?1", params![now, MAX_DEFERRED_ATTEMPTS])?;
        let task = tx.query_row("SELECT * FROM tasks WHERE id=?2 AND request_key LIKE 'ui:conv:%' AND backend_id=?3 AND contract=?4 AND status IN ('queued','retry_scheduled') AND available_at<=?1 AND (attempt_count<max_attempts OR (status='retry_scheduled' AND deferred_attempts<?5))", params![now,id,backend,contract.as_str(),MAX_DEFERRED_ATTEMPTS], task_from_row).optional()?;
        let Some(task) = task else {
            tx.commit()?;
            return Ok(None);
        };
        tx.execute(
            "INSERT INTO attempts(task_id,worker_id,status,started_at,backend_id,model,contract) VALUES(?1,?2,'running',?3,?4,?5,?6)",
            params![task.id, worker, now, backend, model, contract.as_str()],
        )?;
        let attempt_id = tx.last_insert_rowid();
        tx.execute("UPDATE tasks SET status='running', attempt_count=attempt_count+1, active_attempt_id=?2, lease_until=?3, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1", params![task.id,attempt_id,now+lease_secs])?;
        let task = get_task(&tx, task.id)?.context("claimed task missing")?;
        tx.commit()?;
        Ok(Some(Claim { task, attempt_id }))
    }

    fn heartbeat(&self, claim: &Claim, now: i64, lease_secs: i64) -> Result<bool> {
        Ok(self.connection()?.execute("UPDATE tasks SET lease_until=?3 WHERE id=?1 AND active_attempt_id=?2 AND status='running' AND lease_until>?4", params![claim.task.id,claim.attempt_id,now+lease_secs,now])? == 1)
    }

    fn attach_run(&self, claim: &Claim, dir: &str, now: i64) -> Result<()> {
        let changed = self.connection()?.execute("UPDATE attempts SET run_dir=?3 WHERE id=?2 AND task_id=?1 AND status='running' AND EXISTS(SELECT 1 FROM tasks WHERE id=?1 AND active_attempt_id=?2 AND status='running' AND lease_until>?4)", params![claim.task.id,claim.attempt_id,dir,now])?;
        anyhow::ensure!(changed == 1, "task lease lost");
        Ok(())
    }

    fn enqueue_with_notify(
        &self,
        request_key: &str,
        prompt: &str,
        backend: &str,
        contract: RunContract,
        notify: &crate::domain::NotifyRoute,
    ) -> Result<EnqueueResult> {
        anyhow::ensure!(
            !notify.channel.trim().is_empty() && notify.channel.len() <= 64,
            "invalid notify channel"
        );
        anyhow::ensure!(!notify.target.trim().is_empty(), "invalid notify target");
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO tasks (request_key, prompt, backend_id, contract, notify_channel, notify_target, notify_msg_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ON CONFLICT(request_key) DO NOTHING",
            params![request_key, prompt, backend, contract.as_str(), notify.channel, notify.target, notify.msg_id],
        )?;
        let task = tx.query_row(
            "SELECT * FROM tasks WHERE request_key = ?1",
            [request_key],
            task_from_row,
        )?;
        if task.prompt != prompt
            || task.backend_id != backend
            || task.contract != contract
            || task.notify.as_ref() != Some(notify)
        {
            bail!(
                "request key already belongs to a different prompt or backend contract; use a new key"
            );
        }
        tx.commit()?;
        Ok(EnqueueResult {
            created: changed == 1,
            task,
        })
    }

    fn list_unnotified(&self, limit: u32) -> Result<Vec<Task>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT * FROM tasks WHERE notify_channel IS NOT NULL AND notified_at IS NULL AND status IN ('succeeded','failed') ORDER BY id LIMIT ?1",
        )?;
        let tasks = statement
            .query_map([limit], task_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(tasks)
    }

    fn mark_notified(&self, id: i64) -> Result<bool> {
        Ok(self.connection()?.execute(
            "UPDATE tasks SET notified_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1 AND notified_at IS NULL",
            [id],
        )? == 1)
    }

    fn set_attempt_model(&self, attempt_id: i64, model: &str) -> Result<bool> {
        let connection = self.connection()?;
        let changed = connection.execute(
            "UPDATE attempts SET model=?2 WHERE id=?1 AND (model IS NULL OR model<>?2)",
            params![attempt_id, model],
        )?;
        Ok(changed == 1)
    }

    fn succeed(
        &self,
        claim: &Claim,
        result: &AgentResult,
        session: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        result.validate().map_err(anyhow::Error::msg)?;
        let json = serde_json::to_string(result)?;
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute("UPDATE tasks SET status='succeeded', result_json=?3, last_error=NULL, active_attempt_id=NULL, lease_until=NULL, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1 AND active_attempt_id=?2 AND status='running' AND lease_until>?4", params![claim.task.id,claim.attempt_id,json,now])?;
        if changed == 1 {
            tx.execute("UPDATE attempts SET status='succeeded', result_json=?2, session_id=?3, finished_at=?4 WHERE id=?1", params![claim.attempt_id,json,session,now])?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    fn fail(
        &self,
        claim: &Claim,
        error: &str,
        now: i64,
        delay_secs: i64,
        interrupted: bool,
        retryable: bool,
        deferred: bool,
    ) -> Result<bool> {
        anyhow::ensure!(delay_secs >= 0, "retry delay must not be negative");
        let error = crate::util::truncate_chars(error, crate::util::ERROR_MAX_CHARS);
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // 三条**互不消耗**的重投路径：
        //  ① interrupted（进程被关停打断）：不算真实失败，无条件重排
        //     （16 次 sanity 上限防病态循环），不消耗 max_attempts 的公平预算。
        //  ② retryable（瞬态）：attempt_count < max_attempts 才重排。
        //  ③ deferred（配额耗尽、跑太慢）：走**独立**的 deferred_attempts 预算，
        //     并且把 attempt_count 退回去 —— 它不该偷吃瞬态预算。
        //     （2026-11-30 晚：额度没恢复时 3 次瞬态重试全走同一条路，
        //      20 分钟预算烧光还全灭。）
        let changed = tx.execute("UPDATE tasks SET status=CASE WHEN (?7 AND attempt_count<16) OR (?6 AND attempt_count<max_attempts) OR (?8 AND deferred_attempts<?9) THEN 'retry_scheduled' ELSE 'failed' END, attempt_count=attempt_count-CASE WHEN ?8 THEN 1 ELSE 0 END, deferred_attempts=deferred_attempts+CASE WHEN ?8 THEN 1 ELSE 0 END, available_at=?3, last_error=?4, active_attempt_id=NULL, lease_until=NULL, updated_at=strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE id=?1 AND active_attempt_id=?2 AND status='running' AND lease_until>?5", params![claim.task.id,claim.attempt_id,now+delay_secs,error,now,retryable,interrupted,deferred,MAX_DEFERRED_ATTEMPTS])?;
        if changed == 1 {
            tx.execute(
                "UPDATE attempts SET status=?2, error=?3, finished_at=?4 WHERE id=?1",
                params![
                    claim.attempt_id,
                    if interrupted { "interrupted" } else { "failed" },
                    error,
                    now
                ],
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    fn record_usage(&self, claim: &Claim, usage: &TokenUsage) -> Result<()> {
        let connection = self.connection()?;
        connection.execute(
            "UPDATE attempts SET input_tokens=?2, cached_input_tokens=?3, output_tokens=?4, total_tokens=?5 WHERE id=?1",
            params![
                claim.attempt_id,
                usage.input_tokens as i64,
                usage.cached_input_tokens as i64,
                usage.output_tokens as i64,
                usage.total_tokens as i64,
            ],
        )?;
        Ok(())
    }

    fn usage_runs_since(&self, since: i64) -> Result<Vec<UsageRun>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT a.task_id, a.id, t.request_key, a.started_at, a.backend_id, a.model, \
                    a.input_tokens, a.cached_input_tokens, a.output_tokens, a.total_tokens, \
                    a.status, a.finished_at \
             FROM attempts a JOIN tasks t ON a.task_id=t.id \
             WHERE a.started_at>=?1 ORDER BY a.started_at",
        )?;
        let rows = statement.query_map([since], |row| {
            Ok(UsageRun {
                task_id: row.get(0)?,
                attempt_id: row.get(1)?,
                request_key: row.get(2)?,
                started_at: row.get(3)?,
                backend_id: row.get(4)?,
                model: row.get(5)?,
                input_tokens: row.get(6)?,
                cached_input_tokens: row.get(7)?,
                output_tokens: row.get(8)?,
                total_tokens: row.get(9)?,
                status: row.get(10)?,
                finished_at: row.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn usage_since(&self, since: i64) -> Result<Vec<UsageRecord>> {
        let connection = self.connection()?;
        let mut statement = connection.prepare(
            "SELECT a.task_id, a.id, t.request_key, a.started_at, a.model, a.input_tokens, a.cached_input_tokens, a.output_tokens, a.total_tokens \
             FROM attempts a JOIN tasks t ON a.task_id=t.id \
             WHERE a.started_at>=?1 AND a.total_tokens IS NOT NULL ORDER BY a.started_at",
        )?;
        let rows = statement.query_map([since], |row| {
            Ok(UsageRecord {
                task_id: row.get(0)?,
                attempt_id: row.get(1)?,
                request_key: row.get(2)?,
                started_at: row.get(3)?,
                model: row.get(4)?,
                input_tokens: row.get(5)?,
                cached_input_tokens: row.get(6)?,
                output_tokens: row.get(7)?,
                total_tokens: row.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn task_from_row(row: &Row<'_>) -> rusqlite::Result<Task> {
    // 一律按列名取：002 迁移重建过 tasks 表，列序由迁移历史决定，
    // 位置索引在后续迁移加列时会静默错位（postgres 侧早已全命名）。
    let raw_status: String = row.get("status")?;
    let status = raw_status.parse().map_err(|error: String| {
        rusqlite::Error::FromSqlConversionFailure(
            3,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, error)),
        )
    })?;
    Ok(Task {
        id: row.get("id")?,
        request_key: row.get("request_key")?,
        backend_id: row.get("backend_id")?,
        contract: contract_column(row)?,
        prompt: row.get("prompt")?,
        status,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        attempt_count: row.get("attempt_count")?,
        max_attempts: row.get("max_attempts")?,
        active_attempt_id: row.get("active_attempt_id")?,
        lease_until: row.get("lease_until")?,
        available_at: row.get("available_at")?,
        result: json_column(row, "result_json")?,
        last_error: row.get("last_error")?,
        notify: notify_column(row)?,
        notified_at: row.get("notified_at")?,
    })
}

fn notify_column(row: &Row<'_>) -> rusqlite::Result<Option<crate::domain::NotifyRoute>> {
    let channel: Option<String> = row.get("notify_channel")?;
    Ok(channel.map(|channel| crate::domain::NotifyRoute {
        channel,
        target: row.get("notify_target").unwrap_or_default(),
        msg_id: row.get("notify_msg_id").unwrap_or(None),
    }))
}

fn get_task(conn: &Connection, id: i64) -> Result<Option<Task>> {
    Ok(conn
        .query_row("SELECT * FROM tasks WHERE id=?1", [id], task_from_row)
        .optional()?)
}

fn json_column(row: &Row<'_>, name: &str) -> rusqlite::Result<Option<AgentResult>> {
    let raw: Option<String> = row.get(name)?;
    raw.map(|s| {
        serde_json::from_str(&s).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
        })
    })
    .transpose()
}

fn contract_column(row: &Row<'_>) -> rusqlite::Result<RunContract> {
    let raw: String = row.get("contract")?;
    raw.parse().map_err(|e: String| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        )
    })
}

impl crate::ports::events::EventStore for SqliteTaskStore {
    fn events_after(
        &self,
        after: i64,
        limit: u32,
    ) -> Result<Vec<crate::domain::events::DomainEvent>> {
        anyhow::ensure!(
            after >= 0 && (1..=1000).contains(&limit),
            "invalid event cursor or limit"
        );
        let conn = self.connection()?;
        let mut query = conn.prepare("SELECT * FROM events WHERE id>?1 ORDER BY id LIMIT ?2")?;
        Ok(query
            .query_map(params![after, limit], |row| {
                Ok(crate::domain::events::DomainEvent {
                    id: row.get("id")?,
                    version: row.get("version")?,
                    kind: row.get("kind")?,
                    occurred_at: row.get("occurred_at")?,
                    resource_id: row.get("resource_id")?,
                    task_id: row.get("task_id")?,
                    attempt_id: row.get("attempt_id")?,
                    run_id: row.get("run_id")?,
                    status: row.get("status")?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
    fn event_cursor(&self) -> Result<i64> {
        Ok(self
            .connection()?
            .query_row("SELECT COALESCE(MAX(id),0) FROM events", [], |r| r.get(0))?)
    }
}

impl crate::ports::run_events::RunEventStore for SqliteTaskStore {
    fn append_run_events(
        &self,
        events: &[crate::ports::run_events::NewRunEvent],
    ) -> anyhow::Result<Vec<crate::ports::run_events::RunEvent>> {
        use crate::ports::run_events::RunEvent;
        use rusqlite::{TransactionBehavior, params};
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let task_id = events[0].task_id;
        anyhow::ensure!(
            events.iter().all(|event| event.task_id == task_id),
            "run event batch must belong to one task"
        );
        let mut connection = self.connection()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM run_events WHERE task_id=?1",
            [task_id],
            |row| row.get(0),
        )?;
        let mut out = Vec::with_capacity(events.len());
        for event in events {
            seq += 1;
            let payload = event
                .payload
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            tx.execute(
                "INSERT INTO run_events(task_id,attempt_id,run_id,seq,kind,payload) \
                 VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    event.task_id,
                    event.attempt_id,
                    event.run_id,
                    seq,
                    event.kind,
                    payload
                ],
            )?;
            out.push(RunEvent {
                id: tx.last_insert_rowid(),
                task_id: event.task_id,
                attempt_id: event.attempt_id,
                run_id: event.run_id.clone(),
                seq,
                kind: event.kind.clone(),
                payload: event.payload.clone(),
            });
        }
        // 每个任务保留最近 2000 条，避免 token 流无限增长。
        tx.execute(
            "DELETE FROM run_events WHERE task_id=?1 AND seq <= \
             (SELECT seq FROM run_events WHERE task_id=?1 ORDER BY seq DESC LIMIT 1 OFFSET 2000)",
            [task_id],
        )?;
        tx.commit()?;
        Ok(out)
    }

    fn run_events_after(
        &self,
        task_id: i64,
        after: i64,
        limit: u32,
    ) -> anyhow::Result<Vec<crate::ports::run_events::RunEvent>> {
        anyhow::ensure!(
            after >= 0 && (1..=1000).contains(&limit),
            "invalid run event cursor or limit"
        );
        let connection = self.connection()?;
        let mut query = connection.prepare(
            "SELECT id,task_id,attempt_id,run_id,seq,kind,payload FROM run_events \
             WHERE task_id=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
        )?;
        Ok(query
            .query_map(params![task_id, after, limit], |row| {
                let payload: Option<String> = row.get("payload")?;
                Ok(crate::ports::run_events::RunEvent {
                    id: row.get("id")?,
                    task_id: row.get("task_id")?,
                    attempt_id: row.get("attempt_id")?,
                    run_id: row.get("run_id")?,
                    seq: row.get("seq")?,
                    kind: row.get("kind")?,
                    payload: payload
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .map_err(|error| {
                            rusqlite::Error::FromSqlConversionFailure(
                                0,
                                rusqlite::types::Type::Text,
                                Box::new(error),
                            )
                        })?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn run_event_cursor(&self, task_id: i64) -> anyhow::Result<i64> {
        Ok(self.connection()?.query_row(
            "SELECT COALESCE(MAX(seq),0) FROM run_events WHERE task_id=?1",
            [task_id],
            |row| row.get(0),
        )?)
    }
}
