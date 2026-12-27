use crate::domain::{
    AgentResult, Attempt, Claim, EnqueueResult, NotifyRoute, RunContract, Task, TokenUsage,
};
use anyhow::Result;
use std::sync::Arc;

/// 延后类失败（配额耗尽、跑太慢没跑完）的**独立**重投上限。
///
/// 与瞬态预算是两套：延后类只消耗自己的 `deferred_attempts`，
/// 不消耗瞬态预算（`attempt_count` / `max_attempts`）。
///
/// 2026-11-30 晚的教训：一条课堂笔记任务撞 MiniMax 配额耗尽，
/// 3 次瞬态重试全走同一条路（额度没恢复）⇒ 20 分钟预算烧光还全灭。
/// 改成延后类后：每次隔 10 分钟重投、共 6 次（≈1 小时），
/// 额度恢复后自动跑完，不碰瞬态预算。
pub const MAX_DEFERRED_ATTEMPTS: i64 = 6;

/// 一次尝试的 token 用量记录；用量聚合查询（`usage_since`）返回的行。
/// 四个 token 数为 NULL（底座未上报）的尝试不会出现在查询结果里。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UsageRecord {
    pub task_id: i64,
    pub attempt_id: i64,
    pub request_key: String,
    pub started_at: i64,
    /// 本次运行实际使用的模型（底座 + 供应方组合，如 minimax/MiniMax-M3）。
    pub model: Option<String>,
    pub input_tokens: i64,
    pub cached_input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
}

/// 窗口内的一次运行（含底座未上报用量的）。
///
/// 与 [UsageRecord] 的区别：这里不筛掉没上报 token 的运行——统计"跑了多少次"
/// 与"花了多少 token"是两件事，只统计后者会让报告看起来空空如也。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UsageRun {
    pub task_id: i64,
    pub attempt_id: i64,
    pub request_key: String,
    pub started_at: i64,
    /// 运行使用的底座（codex / pi）。
    pub backend_id: String,
    /// 实际使用的模型（底座 + 供应方组合，如 minimax/MiniMax-M3）。
    pub model: Option<String>,
    pub input_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    /// 本次运行的状态（succeeded / failed / interrupted / running）。
    pub status: String,
    /// 结束时刻（秒），未结束为 None——用于算耗时。
    pub finished_at: Option<i64>,
}

/// 任务与尝试的持久化边界；SQLite 是默认适配器。
/// 实现必须原子地执行 fencing 与租约规则；任务和审核状态变化的事件也必须同事务写入。
pub trait TaskStore: super::consumers::ConsumerStore {
    /// 在同一事务中校验交互、所属运行、当前 attempt 与租约，并记录回复。
    /// 不存在、过期、已回答或失效运行返回 false；存储故障返回错误。
    fn reply_interaction(&self, id: &str, response: &serde_json::Value, now: i64) -> Result<bool>;

    fn document(&self, kind: &str, id: &str) -> Result<Option<crate::domain::records::Document>>;
    fn documents(&self, kind: &str, limit: u32) -> Result<Vec<crate::domain::records::Document>>;
    fn put_document(
        &self,
        kind: &str,
        id: &str,
        expected: Option<i64>,
        value: &serde_json::Value,
    ) -> Result<bool>;

    fn enqueue_for(
        &self,
        request_key: &str,
        prompt: &str,
        backend: &str,
        contract: RunContract,
    ) -> Result<EnqueueResult>;
    fn get(&self, id: i64) -> Result<Option<Task>>;
    fn list(&self, limit: u32) -> Result<Vec<Task>>;
    fn cancel(&self, id: i64) -> Result<Task>;
    /// 手动重试授予新的三次尝试预算，不删除历史。
    fn retry(&self, id: i64) -> Result<Task>;
    fn attempts(&self, id: i64) -> Result<Vec<Attempt>>;
    fn claim_for(
        &self,
        worker: &str,
        backend: &str,
        model: Option<&str>,
        contract: RunContract,
        now: i64,
        lease_secs: i64,
    ) -> Result<Option<Claim>>;
    /// 按 id 认领一条**前端交互**任务（`request_key = ui:conv:*`）。
    ///
    /// 交互任务不进后台 worker 的认领池，由 `ru41 serve` 就地执行；
    /// 该方法仍走同一套 attempt/租约/fencing，崩溃后可由 API 重启续跑。
    fn claim_ui_by_id(
        &self,
        id: i64,
        worker: &str,
        backend: &str,
        model: Option<&str>,
        contract: RunContract,
        now: i64,
        lease_secs: i64,
    ) -> Result<Option<Claim>>;
    fn heartbeat(&self, claim: &Claim, now: i64, lease_secs: i64) -> Result<bool>;
    fn attach_run(&self, claim: &Claim, dir: &str, now: i64) -> Result<()>;
    /// 附带终态通知路由的入队，幂等规则与 enqueue_for 相同。
    fn enqueue_with_notify(
        &self,
        request_key: &str,
        prompt: &str,
        backend: &str,
        contract: RunContract,
        notify: &NotifyRoute,
    ) -> Result<EnqueueResult>;
    /// 已到终态、带通知路由且尚未通知的任务，按 id 升序。
    fn list_unnotified(&self, limit: u32) -> Result<Vec<Task>>;
    /// 标记已通知；并发下最多一个调用者得到 true。
    fn mark_notified(&self, id: i64) -> Result<bool>;
    fn succeed(
        &self,
        claim: &Claim,
        result: &AgentResult,
        session: Option<&str>,
        now: i64,
    ) -> Result<bool>;
    /// 回写本次运行实际使用的模型（底座带 fallback 链时与认领的模型可能不同）。
    /// 默认实现返回 false（不支持回写）；实现方按 attempt_id 更新 model 列。
    fn set_attempt_model(&self, attempt_id: i64, model: &str) -> Result<bool> {
        let _ = (attempt_id, model);
        Ok(false)
    }
    /// 终态写入失败记录；`retryable=false` 时跳过重试预算直接 failed。
    /// `interrupted=true`（进程被关停打断）不算真实失败：无条件重排
    /// （实现侧带 sanity 上限），不消耗 max_attempts 的公平预算。
    ///
    /// `deferred=true` 表示「延后类」失败（配额耗尽、跑太慢没跑完）：
    /// 走**独立**的重投预算（`deferred_attempts`），**不消耗**瞬态预算
    /// （`attempt_count`）。2026-11-30 晚的教训：这类失败在几十秒内重投
    /// 只会再撞同一堵墙，把瞬态预算白白烧光。
    fn fail(
        &self,
        claim: &Claim,
        error: &str,
        now: i64,
        delay_secs: i64,
        interrupted: bool,
        retryable: bool,
        deferred: bool,
    ) -> Result<bool>;

    /// 记录一次尝试的 token 用量（底座事件流上报）；仅宿主 worker 调用，
    /// 插件桥接不经过此路径。默认空实现，存储适配器负责落库。
    fn record_usage(&self, claim: &Claim, usage: &TokenUsage) -> Result<()> {
        let _ = (claim, usage);
        Ok(())
    }

    /// 窗口内的全部运行（含底座未上报用量的），按 started_at 升序。
    /// 默认空实现；SQLite/PostgreSQL 适配器负责实现。
    fn usage_runs_since(&self, since: i64) -> Result<Vec<UsageRun>> {
        let _ = since;
        Ok(Vec::new())
    }

    /// `started_at >= since` 且底座上报过用量的尝试，按 started_at 升序。
    /// 默认空实现；SQLite/PostgreSQL 适配器负责实现。
    fn usage_since(&self, since: i64) -> Result<Vec<UsageRecord>> {
        let _ = since;
        Ok(Vec::new())
    }

    fn enqueue(&self, request_key: &str, prompt: &str) -> Result<EnqueueResult> {
        self.enqueue_for(request_key, prompt, "codex", RunContract::AnalysisV1)
    }

    fn claim(&self, worker: &str, now: i64, lease_secs: i64) -> Result<Option<Claim>> {
        self.claim_for(
            worker,
            "codex",
            None,
            RunContract::AnalysisV1,
            now,
            lease_secs,
        )
    }
}

impl<T: TaskStore + ?Sized> TaskStore for Arc<T> {
    fn reply_interaction(&self, id: &str, response: &serde_json::Value, now: i64) -> Result<bool> {
        (**self).reply_interaction(id, response, now)
    }

    fn document(&self, kind: &str, id: &str) -> Result<Option<crate::domain::records::Document>> {
        (**self).document(kind, id)
    }
    fn documents(&self, kind: &str, limit: u32) -> Result<Vec<crate::domain::records::Document>> {
        (**self).documents(kind, limit)
    }
    fn put_document(
        &self,
        kind: &str,
        id: &str,
        expected: Option<i64>,
        value: &serde_json::Value,
    ) -> Result<bool> {
        (**self).put_document(kind, id, expected, value)
    }

    fn enqueue_for(
        &self,
        request_key: &str,
        prompt: &str,
        backend: &str,
        contract: RunContract,
    ) -> Result<EnqueueResult> {
        (**self).enqueue_for(request_key, prompt, backend, contract)
    }
    fn get(&self, id: i64) -> Result<Option<Task>> {
        (**self).get(id)
    }
    fn list(&self, limit: u32) -> Result<Vec<Task>> {
        (**self).list(limit)
    }
    fn cancel(&self, id: i64) -> Result<Task> {
        (**self).cancel(id)
    }
    fn retry(&self, id: i64) -> Result<Task> {
        (**self).retry(id)
    }
    fn attempts(&self, id: i64) -> Result<Vec<Attempt>> {
        (**self).attempts(id)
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
        (**self).claim_for(worker, backend, model, contract, now, lease_secs)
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
        (**self).claim_ui_by_id(id, worker, backend, model, contract, now, lease_secs)
    }
    fn heartbeat(&self, claim: &Claim, now: i64, lease_secs: i64) -> Result<bool> {
        (**self).heartbeat(claim, now, lease_secs)
    }
    fn attach_run(&self, claim: &Claim, dir: &str, now: i64) -> Result<()> {
        (**self).attach_run(claim, dir, now)
    }
    fn enqueue_with_notify(
        &self,
        request_key: &str,
        prompt: &str,
        backend: &str,
        contract: RunContract,
        notify: &NotifyRoute,
    ) -> Result<EnqueueResult> {
        (**self).enqueue_with_notify(request_key, prompt, backend, contract, notify)
    }
    fn list_unnotified(&self, limit: u32) -> Result<Vec<Task>> {
        (**self).list_unnotified(limit)
    }
    fn mark_notified(&self, id: i64) -> Result<bool> {
        (**self).mark_notified(id)
    }
    fn set_attempt_model(&self, attempt_id: i64, model: &str) -> Result<bool> {
        (**self).set_attempt_model(attempt_id, model)
    }
    fn succeed(
        &self,
        claim: &Claim,
        result: &AgentResult,
        session: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        (**self).succeed(claim, result, session, now)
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
        (**self).fail(
            claim,
            error,
            now,
            delay_secs,
            interrupted,
            retryable,
            deferred,
        )
    }
    fn record_usage(&self, claim: &Claim, usage: &TokenUsage) -> Result<()> {
        (**self).record_usage(claim, usage)
    }
    fn usage_runs_since(&self, since: i64) -> Result<Vec<UsageRun>> {
        (**self).usage_runs_since(since)
    }
    fn usage_since(&self, since: i64) -> Result<Vec<UsageRecord>> {
        (**self).usage_since(since)
    }
}
