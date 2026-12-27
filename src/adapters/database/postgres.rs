mod consumers;
use super::TaskStatusCounts;
use crate::{
    domain::{
        AgentResult, Attempt, Claim, EnqueueResult, RunContract, Task, TaskStatus, TokenUsage,
    },
    ports::storage::{MAX_DEFERRED_ATTEMPTS, TaskStore, UsageRecord, UsageRun},
};
use anyhow::{Context, Result, bail};
use postgres::{Client, NoTls, Row};
use std::{
    mem::ManuallyDrop,
    sync::{Mutex, MutexGuard},
};

/// 迁移互斥用的事务级咨询锁键（ASCII "RU41"）。
const MIGRATION_LOCK: i64 = 0x5255_3431;

const TASK_COLUMNS: &str = "id, request_key, prompt, status, \
    to_char(created_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS created_at, \
    to_char(updated_at AT TIME ZONE 'UTC','YYYY-MM-DD\"T\"HH24:MI:SS.MS\"Z\"') AS updated_at, \
    attempt_count, max_attempts, active_attempt_id, lease_until, available_at, \
    result_json, last_error, backend_id, contract, \
    notify_channel, notify_target, notify_msg_id, notified_at";

/// `TaskStore` 的 PostgreSQL 适配器，语义与 SQLite 实现一致。
pub struct PostgresTaskStore {
    client: Mutex<ManuallyDrop<Client>>,
}

/// postgres 同步客户端内部会 block_on；在 tokio runtime 中需先离开执行上下文。
fn outside_runtime<T>(f: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(f),
        Err(_) => f(),
    }
}

impl PostgresTaskStore {
    pub fn open(url: &str) -> Result<Self> {
        let mut client = Client::connect(url, NoTls).context("cannot connect to PostgreSQL")?;
        let mut tx = client.transaction()?;
        // 在读取版本号前，用事务级咨询锁与其他进程串行化启动迁移。
        tx.execute("SELECT pg_advisory_xact_lock($1)", &[&MIGRATION_LOCK])?;
        tx.batch_execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations (\
                version INT PRIMARY KEY, applied_at TIMESTAMPTZ NOT NULL DEFAULT now())",
        )?;
        let version: Option<i32> = tx
            .query_one("SELECT max(version) FROM schema_migrations", &[])?
            .get(0);
        match version {
            None => {
                tx.batch_execute(include_str!("../../../migrations/postgres/001_tasks.sql"))?;
                tx.execute("INSERT INTO schema_migrations(version) VALUES (1)", &[])?;
            }
            Some(1..=8) => {}
            Some(other) => bail!("unsupported database version {other}; expected 8"),
        }
        if version.unwrap_or(0) < 2 {
            tx.batch_execute(include_str!("../../../migrations/postgres/002_notify.sql"))?;
            tx.execute("INSERT INTO schema_migrations(version) VALUES (2)", &[])?;
        }
        if version.unwrap_or(0) < 3 {
            tx.batch_execute(include_str!("../../../migrations/postgres/003_records.sql"))?;
            tx.execute("INSERT INTO schema_migrations(version) VALUES (3)", &[])?;
        }
        if version.unwrap_or(0) < 4 {
            tx.batch_execute(include_str!("../../../migrations/postgres/004_events.sql"))?;
            tx.execute("INSERT INTO schema_migrations(version) VALUES (4)", &[])?;
        }
        if version.unwrap_or(0) < 5 {
            tx.batch_execute(include_str!(
                "../../../migrations/postgres/005_consumers.sql"
            ))?;
            tx.execute("INSERT INTO schema_migrations(version) VALUES (5)", &[])?;
        }
        if version.unwrap_or(0) < 6 {
            tx.batch_execute(include_str!("../../../migrations/postgres/006_usage.sql"))?;
            tx.execute("INSERT INTO schema_migrations(version) VALUES (6)", &[])?;
        }
        if version.unwrap_or(0) < 7 {
            tx.batch_execute(include_str!(
                "../../../migrations/postgres/007_deferred_attempts.sql"
            ))?;
            tx.execute("INSERT INTO schema_migrations(version) VALUES (7)", &[])?;
        }
        if version.unwrap_or(0) < 8 {
            tx.batch_execute(include_str!(
                "../../../migrations/postgres/008_run_events.sql"
            ))?;
            tx.execute("INSERT INTO schema_migrations(version) VALUES (8)", &[])?;
        }
        tx.commit()?;
        Ok(Self {
            client: Mutex::new(ManuallyDrop::new(client)),
        })
    }

    pub fn task_status_counts(&self) -> Result<TaskStatusCounts> {
        outside_runtime(|| {
            let rows = self
                .client()?
                .query("SELECT status, COUNT(*) FROM tasks GROUP BY status", &[])?;
            let mut counts = TaskStatusCounts::default();
            for row in rows {
                let status: String = row.get(0);
                let count: i64 = row.get(1);
                counts.insert(&status, count)?;
            }
            Ok(counts)
        })
    }

    fn client(&self) -> Result<MutexGuard<'_, ManuallyDrop<Client>>> {
        self.client
            .lock()
            .map_err(|_| anyhow::anyhow!("task store lock poisoned"))
    }
}

impl Drop for PostgresTaskStore {
    fn drop(&mut self) {
        // Client 的 Drop 内部会 block_on；在 tokio runtime 里析构会 panic，
        // 此时放弃显式关闭，连接随进程退出由系统回收。
        if tokio::runtime::Handle::try_current().is_err()
            && let Ok(client) = self.client.get_mut()
        {
            unsafe { ManuallyDrop::drop(client) };
        }
    }
}

impl TaskStore for PostgresTaskStore {
    fn reply_interaction(&self, id: &str, response: &serde_json::Value, now: i64) -> Result<bool> {
        outside_runtime(|| {
            let mut client = self.client()?;
            let mut tx = client.transaction()?;
            let Some(row) = tx.query_opt(
                "SELECT body FROM records WHERE kind='interaction' AND id=$1 FOR UPDATE",
                &[&id],
            )?
            else {
                return Ok(false);
            };
            let mut request: crate::domain::records::Interaction =
                serde_json::from_str(row.get::<_, &str>(0))?;
            if request.status != "pending"
                || request.expires_at <= now
                || !request.options.contains(response)
            {
                return Ok(false);
            }
            // 插件来源的交互（run_id 形如 "plugin:<名>"）不挂在任何 agent 运行
            // 上，跳过运行活性校验（与 sqlite 实现一致）。
            if !request.run_id.starts_with("plugin:") {
                let Some(row) = tx.query_opt(
                    "SELECT body FROM records WHERE kind='run' AND id=$1 FOR UPDATE",
                    &[&request.run_id],
                )?
                else {
                    return Ok(false);
                };
                let run: serde_json::Value = serde_json::from_str(row.get::<_, &str>(0))?;
                let (Some(task), Some(attempt)) =
                    (run["task_id"].as_i64(), run["attempt_id"].as_i64())
                else {
                    return Ok(false);
                };
                if run["status"] != "running" {
                    return Ok(false);
                }
                let active = tx.query_opt("SELECT id FROM tasks WHERE id=$1 AND active_attempt_id=$2 AND status='running' AND lease_until>$3 FOR UPDATE", &[&task,&attempt,&now])?;
                if active.is_none() {
                    return Ok(false);
                }
            }
            request.status = "answered".into();
            request.response = Some(response.clone());
            tx.execute(
                "UPDATE records SET body=$2,revision=revision+1 WHERE kind='interaction' AND id=$1",
                &[&id, &serde_json::to_string(&request)?],
            )?;
            tx.commit()?;
            Ok(true)
        })
    }

    fn document(&self, kind: &str, id: &str) -> Result<Option<crate::domain::records::Document>> {
        outside_runtime(|| {
            self.client()?
                .query_opt(
                    "SELECT revision,body FROM records WHERE kind=$1 AND id=$2",
                    &[&kind, &id],
                )?
                .map(|r| {
                    Ok(crate::domain::records::Document {
                        id: id.into(),
                        revision: r.get(0),
                        value: serde_json::from_str(r.get::<_, &str>(1))?,
                    })
                })
                .transpose()
        })
    }
    fn documents(&self, kind: &str, limit: u32) -> Result<Vec<crate::domain::records::Document>> {
        outside_runtime(|| {
            self.client()?
                .query(
                    "SELECT id,revision,body FROM records WHERE kind=$1 ORDER BY id LIMIT $2",
                    &[&kind, &i64::from(limit)],
                )?
                .into_iter()
                .map(|r| {
                    Ok(crate::domain::records::Document {
                        id: r.get(0),
                        revision: r.get(1),
                        value: serde_json::from_str(r.get::<_, &str>(2))?,
                    })
                })
                .collect()
        })
    }
    fn put_document(
        &self,
        kind: &str,
        id: &str,
        expected: Option<i64>,
        value: &serde_json::Value,
    ) -> Result<bool> {
        outside_runtime(|| {
            let body = serde_json::to_string(value)?;
            let mut c = self.client()?;
            let n = if let Some(rev) = expected {
                c.execute("UPDATE records SET body=$3,revision=revision+1 WHERE kind=$1 AND id=$2 AND revision=$4", &[&kind,&id,&body,&rev])?
            } else {
                c.execute(
                    "INSERT INTO records(kind,id,body) VALUES ($1,$2,$3) ON CONFLICT DO NOTHING",
                    &[&kind, &id, &body],
                )?
            };
            Ok(n == 1)
        })
    }

    fn enqueue_for(
        &self,
        request_key: &str,
        prompt: &str,
        backend: &str,
        contract: RunContract,
    ) -> Result<EnqueueResult> {
        outside_runtime(|| {
            anyhow::ensure!(
                !backend.trim().is_empty() && backend.len() <= 128,
                "invalid backend ID"
            );
            let mut client = self.client()?;
            let mut tx = client.transaction()?;
            let changed = tx.execute(
                "INSERT INTO tasks (request_key, prompt, backend_id, contract) VALUES ($1, $2, $3, $4) ON CONFLICT(request_key) DO NOTHING",
                &[&request_key, &prompt, &backend, &contract.as_str()],
            )?;
            let task = task_from_row(&tx.query_one(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE request_key = $1"),
                &[&request_key],
            )?)?;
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
        })
    }

    fn get(&self, id: i64) -> Result<Option<Task>> {
        outside_runtime(|| {
            self.client()?
                .query_opt(
                    &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = $1"),
                    &[&id],
                )?
                .map(|row| task_from_row(&row))
                .transpose()
        })
    }

    fn list(&self, limit: u32) -> Result<Vec<Task>> {
        outside_runtime(|| {
            self.client()?
                .query(
                    &format!("SELECT {TASK_COLUMNS} FROM tasks ORDER BY id DESC LIMIT $1"),
                    &[&(limit as i64)],
                )?
                .iter()
                .map(task_from_row)
                .collect()
        })
    }

    fn cancel(&self, id: i64) -> Result<Task> {
        outside_runtime(|| {
            let mut client = self.client()?;
            let mut tx = client.transaction()?;
            let task = get_task(&mut tx, id)?.context("task not found")?;
            if matches!(task.status, TaskStatus::Succeeded | TaskStatus::Failed) {
                bail!("terminal task cannot be cancelled");
            }
            tx.execute("UPDATE attempts SET status='cancelled', finished_at=extract(epoch from now())::bigint, error='cancelled by user' WHERE task_id=$1 AND status='running'", &[&id])?;
            tx.execute("UPDATE tasks SET status='cancelled', active_attempt_id=NULL, lease_until=NULL, updated_at=now() WHERE id=$1", &[&id])?;
            let task = get_task(&mut tx, id)?.context("task not found")?;
            tx.commit()?;
            Ok(task)
        })
    }

    fn retry(&self, id: i64) -> Result<Task> {
        outside_runtime(|| {
            let changed = self.client()?.execute("UPDATE tasks SET status='queued', available_at=0, max_attempts=attempt_count+3, last_error=NULL, notified_at=NULL, updated_at=now() WHERE id=$1 AND status='failed'", &[&id])?;
            anyhow::ensure!(changed == 1, "only a failed task can be retried");
            self.get(id)?.context("task not found")
        })
    }

    fn attempts(&self, id: i64) -> Result<Vec<Attempt>> {
        outside_runtime(|| {
            self.get(id)?.context("task not found")?;
            self.client()?
                .query(
                    "SELECT id, task_id, worker_id, status, started_at, finished_at, run_dir, session_id, result_json, error, backend_id, model, contract FROM attempts WHERE task_id=$1 ORDER BY id",
                    &[&id],
                )?
                .iter()
                .map(attempt_from_row)
                .collect()
        })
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
        outside_runtime(|| {
            anyhow::ensure!(
                !worker.is_empty() && (1..=86400).contains(&lease_secs),
                "invalid worker or lease"
            );
            let mut client = self.client()?;
            let mut tx = client.transaction()?;
            // 恢复与认领共享同一事务。租约过期的原属主无法再提交。
            tx.execute("UPDATE attempts SET status='interrupted', finished_at=$1, error='worker lease expired' WHERE id IN (SELECT active_attempt_id FROM tasks WHERE status='running' AND lease_until<=$1)", &[&now])?;
            // 租约过期回收：判定放宽到延后类预算（延后类失败时 attempt_count 被退回，
            // 可能已等于 max_attempts，但任务仍在 retry_scheduled 等重投）。
            tx.execute("UPDATE tasks SET status=CASE WHEN (attempt_count<max_attempts OR deferred_attempts<$2) THEN 'retry_scheduled' ELSE 'failed' END, available_at=$1, active_attempt_id=NULL, lease_until=NULL, last_error='worker lease expired', updated_at=now() WHERE status='running' AND lease_until<=$1", &[&now, &MAX_DEFERRED_ATTEMPTS])?;
            // SKIP LOCKED 让并发 Worker 各自领到不同任务。
            // 延后类（配额耗尽、跑太慢）走自己的预算：attempt_count 已退回，
            // 不能被瞬态预算挡住。
            let task = tx
                .query_opt(
                    &format!(
                        "SELECT {TASK_COLUMNS} FROM tasks WHERE backend_id=$2 AND contract=$3 AND request_key NOT LIKE 'ui:conv:%' AND status IN ('queued','retry_scheduled') AND available_at<=$1 AND (attempt_count<max_attempts OR (status='retry_scheduled' AND deferred_attempts<$4)) ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"
                    ),
                    &[&now, &backend, &contract.as_str(), &MAX_DEFERRED_ATTEMPTS],
                )?
                .map(|row| task_from_row(&row))
                .transpose()?;
            let Some(task) = task else {
                tx.commit()?;
                return Ok(None);
            };
            let attempt_id: i64 = tx
                .query_one(
                    "INSERT INTO attempts(task_id,worker_id,status,started_at,backend_id,model,contract) VALUES($1,$2,'running',$3,$4,$5,$6) RETURNING id",
                    &[&task.id, &worker, &now, &backend, &model, &contract.as_str()],
                )?
                .get(0);
            tx.execute("UPDATE tasks SET status='running', attempt_count=attempt_count+1, active_attempt_id=$2, lease_until=$3, updated_at=now() WHERE id=$1", &[&task.id,&attempt_id,&(now+lease_secs)])?;
            let task = get_task(&mut tx, task.id)?.context("claimed task missing")?;
            tx.commit()?;
            Ok(Some(Claim { task, attempt_id }))
        })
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
        outside_runtime(|| {
            anyhow::ensure!(
                !worker.is_empty() && (1..=86400).contains(&lease_secs),
                "invalid worker or lease"
            );
            let mut client = self.client()?;
            let mut tx = client.transaction()?;
            tx.execute("UPDATE attempts SET status='interrupted', finished_at=$1, error='worker lease expired' WHERE id IN (SELECT active_attempt_id FROM tasks WHERE status='running' AND lease_until<=$1)", &[&now])?;
            tx.execute("UPDATE tasks SET status=CASE WHEN (attempt_count<max_attempts OR deferred_attempts<$2) THEN 'retry_scheduled' ELSE 'failed' END, available_at=$1, active_attempt_id=NULL, lease_until=NULL, last_error='worker lease expired', updated_at=now() WHERE status='running' AND lease_until<=$1", &[&now, &MAX_DEFERRED_ATTEMPTS])?;
            let task = tx
                .query_opt(
                    &format!(
                        "SELECT {TASK_COLUMNS} FROM tasks WHERE id=$2 AND request_key LIKE 'ui:conv:%' AND backend_id=$3 AND contract=$4 AND status IN ('queued','retry_scheduled') AND available_at<=$1 AND (attempt_count<max_attempts OR (status='retry_scheduled' AND deferred_attempts<$5)) FOR UPDATE"
                    ),
                    &[&now, &id, &backend, &contract.as_str(), &MAX_DEFERRED_ATTEMPTS],
                )?
                .map(|row| task_from_row(&row))
                .transpose()?;
            let Some(task) = task else {
                tx.commit()?;
                return Ok(None);
            };
            let attempt_id: i64 = tx
                .query_one(
                    "INSERT INTO attempts(task_id,worker_id,status,started_at,backend_id,model,contract) VALUES($1,$2,'running',$3,$4,$5,$6) RETURNING id",
                    &[&task.id, &worker, &now, &backend, &model, &contract.as_str()],
                )?
                .get(0);
            tx.execute("UPDATE tasks SET status='running', attempt_count=attempt_count+1, active_attempt_id=$2, lease_until=$3, updated_at=now() WHERE id=$1", &[&task.id,&attempt_id,&(now+lease_secs)])?;
            let task = get_task(&mut tx, task.id)?.context("claimed task missing")?;
            tx.commit()?;
            Ok(Some(Claim { task, attempt_id }))
        })
    }

    fn heartbeat(&self, claim: &Claim, now: i64, lease_secs: i64) -> Result<bool> {
        outside_runtime(|| {
            Ok(self.client()?.execute("UPDATE tasks SET lease_until=$3 WHERE id=$1 AND active_attempt_id=$2 AND status='running' AND lease_until>$4", &[&claim.task.id,&claim.attempt_id,&(now+lease_secs),&now])? == 1)
        })
    }

    fn attach_run(&self, claim: &Claim, dir: &str, now: i64) -> Result<()> {
        outside_runtime(|| {
            let changed = self.client()?.execute("UPDATE attempts SET run_dir=$3 WHERE id=$2 AND task_id=$1 AND status='running' AND EXISTS(SELECT 1 FROM tasks WHERE id=$1 AND active_attempt_id=$2 AND status='running' AND lease_until>$4)", &[&claim.task.id,&claim.attempt_id,&dir,&now])?;
            anyhow::ensure!(changed == 1, "task lease lost");
            Ok(())
        })
    }

    fn enqueue_with_notify(
        &self,
        request_key: &str,
        prompt: &str,
        backend: &str,
        contract: RunContract,
        notify: &crate::domain::NotifyRoute,
    ) -> Result<EnqueueResult> {
        outside_runtime(|| {
            anyhow::ensure!(
                !notify.channel.trim().is_empty() && notify.channel.len() <= 64,
                "invalid notify channel"
            );
            anyhow::ensure!(!notify.target.trim().is_empty(), "invalid notify target");
            let mut client = self.client()?;
            let mut tx = client.transaction()?;
            let changed = tx.execute(
                "INSERT INTO tasks (request_key, prompt, backend_id, contract, notify_channel, notify_target, notify_msg_id) VALUES ($1, $2, $3, $4, $5, $6, $7) ON CONFLICT(request_key) DO NOTHING",
                &[&request_key, &prompt, &backend, &contract.as_str(), &notify.channel, &notify.target, &notify.msg_id],
            )?;
            let task = task_from_row(&tx.query_one(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE request_key = $1"),
                &[&request_key],
            )?)?;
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
        })
    }

    fn list_unnotified(&self, limit: u32) -> Result<Vec<Task>> {
        outside_runtime(|| {
            self.client()?
                .query(
                    &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE notify_channel IS NOT NULL AND notified_at IS NULL AND status IN ('succeeded','failed') ORDER BY id LIMIT $1"),
                    &[&(limit as i64)],
                )?
                .iter()
                .map(task_from_row)
                .collect()
        })
    }

    fn mark_notified(&self, id: i64) -> Result<bool> {
        outside_runtime(|| {
            Ok(self.client()?.execute(
                "UPDATE tasks SET notified_at=now() WHERE id=$1 AND notified_at IS NULL",
                &[&id],
            )? == 1)
        })
    }

    fn set_attempt_model(&self, attempt_id: i64, model: &str) -> Result<bool> {
        outside_runtime(|| {
            let changed = self.client()?.execute(
                "UPDATE attempts SET model=$2 WHERE id=$1 AND (model IS NULL OR model<>$2)",
                &[&attempt_id, &model],
            )?;
            Ok(changed == 1)
        })
    }

    fn succeed(
        &self,
        claim: &Claim,
        result: &AgentResult,
        session: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        outside_runtime(|| {
            result.validate().map_err(anyhow::Error::msg)?;
            let json = serde_json::to_string(result)?;
            let mut client = self.client()?;
            let mut tx = client.transaction()?;
            let changed = tx.execute("UPDATE tasks SET status='succeeded', result_json=$3, last_error=NULL, active_attempt_id=NULL, lease_until=NULL, updated_at=now() WHERE id=$1 AND active_attempt_id=$2 AND status='running' AND lease_until>$4", &[&claim.task.id,&claim.attempt_id,&json,&now])?;
            if changed == 1 {
                tx.execute("UPDATE attempts SET status='succeeded', result_json=$2, session_id=$3, finished_at=$4 WHERE id=$1", &[&claim.attempt_id,&json,&session,&now])?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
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
        outside_runtime(|| {
            anyhow::ensure!(delay_secs >= 0, "retry delay must not be negative");
            let error = crate::util::truncate_chars(error, crate::util::ERROR_MAX_CHARS);
            let mut client = self.client()?;
            let mut tx = client.transaction()?;
            // 与 sqlite 一致：三条互不消耗的重投路径。
            //  ① interrupted：不算真实失败，无条件重排（16 次上限）。
            //  ② retryable（瞬态）：attempt_count < max_attempts。
            //  ③ deferred（配额耗尽、跑太慢）：独立的 deferred_attempts 预算，
            //     并把 attempt_count 退回去——它不该偷吃瞬态预算。
            let changed = tx.execute("UPDATE tasks SET status=CASE WHEN ($6 AND attempt_count<max_attempts) OR ($7 AND attempt_count<16) OR ($8 AND deferred_attempts<$9) THEN 'retry_scheduled' ELSE 'failed' END, attempt_count=attempt_count-CASE WHEN $8 THEN 1 ELSE 0 END, deferred_attempts=deferred_attempts+CASE WHEN $8 THEN 1 ELSE 0 END, available_at=$3, last_error=$4, active_attempt_id=NULL, lease_until=NULL, updated_at=now() WHERE id=$1 AND active_attempt_id=$2 AND status='running' AND lease_until>$5", &[&claim.task.id,&claim.attempt_id,&(now+delay_secs),&error,&now,&retryable,&interrupted,&deferred,&MAX_DEFERRED_ATTEMPTS])?;
            if changed == 1 {
                tx.execute(
                    "UPDATE attempts SET status=$2, error=$3, finished_at=$4 WHERE id=$1",
                    &[
                        &claim.attempt_id,
                        &(if interrupted { "interrupted" } else { "failed" }),
                        &error,
                        &now,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(changed == 1)
        })
    }

    fn record_usage(&self, claim: &Claim, usage: &TokenUsage) -> Result<()> {
        outside_runtime(|| {
            let input = usage.input_tokens as i64;
            let cached = usage.cached_input_tokens as i64;
            let output = usage.output_tokens as i64;
            let total = usage.total_tokens as i64;
            self.client()?.execute(
                "UPDATE attempts SET input_tokens=$2, cached_input_tokens=$3, output_tokens=$4, total_tokens=$5 WHERE id=$1",
                &[&claim.attempt_id, &input, &cached, &output, &total],
            )?;
            Ok(())
        })
    }

    fn usage_runs_since(&self, since: i64) -> Result<Vec<UsageRun>> {
        outside_runtime(|| {
            let rows = self.client()?.query(
                "SELECT a.task_id, a.id, t.request_key, a.started_at, a.backend_id, a.model, \
                        a.input_tokens, a.cached_input_tokens, a.output_tokens, a.total_tokens, \
                        a.status, a.finished_at \
                 FROM attempts a JOIN tasks t ON a.task_id=t.id \
                 WHERE a.started_at>=$1 ORDER BY a.started_at",
                &[&since],
            )?;
            Ok(rows
                .iter()
                .map(|row| UsageRun {
                    task_id: row.get(0),
                    attempt_id: row.get(1),
                    request_key: row.get(2),
                    started_at: row.get(3),
                    backend_id: row.get(4),
                    model: row.get(5),
                    input_tokens: row.get(6),
                    cached_input_tokens: row.get(7),
                    output_tokens: row.get(8),
                    total_tokens: row.get(9),
                    status: row.get(10),
                    finished_at: row.get(11),
                })
                .collect())
        })
    }

    fn usage_since(&self, since: i64) -> Result<Vec<UsageRecord>> {
        outside_runtime(|| {
            let rows = self.client()?.query(
                "SELECT a.task_id, a.id, t.request_key, a.started_at, a.model, a.input_tokens, a.cached_input_tokens, a.output_tokens, a.total_tokens \
                 FROM attempts a JOIN tasks t ON a.task_id=t.id \
                 WHERE a.started_at>=$1 AND a.total_tokens IS NOT NULL ORDER BY a.started_at",
                &[&since],
            )?;
            Ok(rows
                .iter()
                .map(|row| UsageRecord {
                    task_id: row.get(0),
                    attempt_id: row.get(1),
                    request_key: row.get(2),
                    started_at: row.get(3),
                    model: row.get(4),
                    input_tokens: row.get(5),
                    cached_input_tokens: row.get(6),
                    output_tokens: row.get(7),
                    total_tokens: row.get(8),
                })
                .collect())
        })
    }
}

fn task_from_row(row: &Row) -> Result<Task> {
    let raw_status: String = row.get("status");
    let status: TaskStatus = raw_status
        .parse()
        .map_err(|error: String| anyhow::anyhow!(error))?;
    let contract: RunContract = row
        .get::<_, String>("contract")
        .parse()
        .map_err(|error: String| anyhow::anyhow!(error))?;
    Ok(Task {
        id: row.get("id"),
        request_key: row.get("request_key"),
        backend_id: row.get("backend_id"),
        contract,
        prompt: row.get("prompt"),
        status,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        attempt_count: row.get("attempt_count"),
        max_attempts: row.get("max_attempts"),
        active_attempt_id: row.get("active_attempt_id"),
        lease_until: row.get("lease_until"),
        available_at: row.get("available_at"),
        result: json_column(row, "result_json")?,
        last_error: row.get("last_error"),
        notify: row
            .get::<_, Option<String>>("notify_channel")
            .map(|channel| crate::domain::NotifyRoute {
                channel,
                target: row.get("notify_target"),
                msg_id: row.get("notify_msg_id"),
            }),
        notified_at: row.get("notified_at"),
    })
}

fn attempt_from_row(row: &Row) -> Result<Attempt> {
    let contract: RunContract = row
        .get::<_, String>("contract")
        .parse()
        .map_err(|error: String| anyhow::anyhow!(error))?;
    Ok(Attempt {
        id: row.get("id"),
        task_id: row.get("task_id"),
        worker_id: row.get("worker_id"),
        status: row.get("status"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
        run_dir: row.get("run_dir"),
        session_id: row.get("session_id"),
        backend_id: row.get("backend_id"),
        model: row.get("model"),
        contract,
        result: json_column(row, "result_json")?,
        error: row.get("error"),
    })
}

fn get_task(tx: &mut postgres::Transaction<'_>, id: i64) -> Result<Option<Task>> {
    tx.query_opt(
        &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id=$1"),
        &[&id],
    )?
    .map(|row| task_from_row(&row))
    .transpose()
}

fn json_column(row: &Row, name: &str) -> Result<Option<AgentResult>> {
    let raw: Option<String> = row.get(name);
    raw.map(|s| serde_json::from_str(&s).map_err(anyhow::Error::from))
        .transpose()
}

impl crate::ports::events::EventStore for PostgresTaskStore {
    fn events_after(
        &self,
        after: i64,
        limit: u32,
    ) -> Result<Vec<crate::domain::events::DomainEvent>> {
        anyhow::ensure!(
            after >= 0 && (1..=1000).contains(&limit),
            "invalid event cursor or limit"
        );
        outside_runtime(|| {
            Ok(self
                .client()?
                .query(
                    "SELECT * FROM events WHERE id>$1 ORDER BY id LIMIT $2",
                    &[&after, &i64::from(limit)],
                )?
                .into_iter()
                .map(|row| crate::domain::events::DomainEvent {
                    id: row.get("id"),
                    version: row.get("version"),
                    kind: row.get("kind"),
                    occurred_at: row.get("occurred_at"),
                    resource_id: row.get("resource_id"),
                    task_id: row.get("task_id"),
                    attempt_id: row.get("attempt_id"),
                    run_id: row.get("run_id"),
                    status: row.get("status"),
                })
                .collect())
        })
    }
    fn event_cursor(&self) -> Result<i64> {
        outside_runtime(|| {
            Ok(self
                .client()?
                .query_one("SELECT COALESCE(MAX(id),0) FROM events", &[])?
                .get(0))
        })
    }
}

impl crate::ports::run_events::RunEventStore for PostgresTaskStore {
    fn append_run_events(
        &self,
        events: &[crate::ports::run_events::NewRunEvent],
    ) -> Result<Vec<crate::ports::run_events::RunEvent>> {
        use crate::ports::run_events::RunEvent;
        if events.is_empty() {
            return Ok(Vec::new());
        }
        let task_id = events[0].task_id;
        anyhow::ensure!(
            events.iter().all(|event| event.task_id == task_id),
            "run event batch must belong to one task"
        );
        outside_runtime(|| {
            let mut guard = self.client()?;
            let client: &mut Client = &mut guard;
            let mut tx = client.transaction()?;
            let mut seq: i64 = tx
                .query_one(
                    "SELECT COALESCE(MAX(seq),0) FROM run_events WHERE task_id=$1",
                    &[&task_id],
                )?
                .get(0);
            let mut out = Vec::with_capacity(events.len());
            for event in events {
                seq += 1;
                let payload = event
                    .payload
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?;
                let row = tx.query_one(
                    "INSERT INTO run_events(task_id,attempt_id,run_id,seq,kind,payload) \
                     VALUES($1,$2,$3,$4,$5,$6) RETURNING id",
                    &[
                        &event.task_id,
                        &event.attempt_id,
                        &event.run_id,
                        &seq,
                        &event.kind,
                        &payload,
                    ],
                )?;
                out.push(RunEvent {
                    id: row.get(0),
                    task_id: event.task_id,
                    attempt_id: event.attempt_id,
                    run_id: event.run_id.clone(),
                    seq,
                    kind: event.kind.clone(),
                    payload: event.payload.clone(),
                });
            }
            tx.execute(
                "DELETE FROM run_events WHERE task_id=$1 AND seq <= \
                 (SELECT seq FROM run_events WHERE task_id=$1 ORDER BY seq DESC OFFSET 2000 LIMIT 1)",
                &[&task_id],
            )?;
            tx.commit()?;
            Ok(out)
        })
    }

    fn run_events_after(
        &self,
        task_id: i64,
        after: i64,
        limit: u32,
    ) -> Result<Vec<crate::ports::run_events::RunEvent>> {
        anyhow::ensure!(
            after >= 0 && (1..=1000).contains(&limit),
            "invalid run event cursor or limit"
        );
        outside_runtime(|| {
            self.client()?
                .query(
                    "SELECT id,task_id,attempt_id,run_id,seq,kind,payload FROM run_events \
                     WHERE task_id=$1 AND seq>$2 ORDER BY seq LIMIT $3",
                    &[&task_id, &after, &i64::from(limit)],
                )?
                .into_iter()
                .map(|row| {
                    let payload: Option<String> = row.get("payload");
                    Ok::<_, anyhow::Error>(crate::ports::run_events::RunEvent {
                        id: row.get("id"),
                        task_id: row.get("task_id"),
                        attempt_id: row.get("attempt_id"),
                        run_id: row.get("run_id"),
                        seq: row.get("seq"),
                        kind: row.get("kind"),
                        payload: payload.as_deref().map(serde_json::from_str).transpose()?,
                    })
                })
                .collect::<Result<Vec<_>>>()
        })
    }

    fn run_event_cursor(&self, task_id: i64) -> Result<i64> {
        outside_runtime(|| {
            Ok(self
                .client()?
                .query_one(
                    "SELECT COALESCE(MAX(seq),0) FROM run_events WHERE task_id=$1",
                    &[&task_id],
                )?
                .get(0))
        })
    }
}
