//! 单进程引擎：**一个进程跑多个定时任务**，替代「一个功能一个容器」。
//!
//! 这是「去 Docker 化」的第一步，刻意不依赖任何守护方式（systemd / launchd /
//! 服务管理器）：进程本身就是一个普通的跨平台前台程序，谁来看护它是下一层的事
//! （见 `docs/process-model.md`）。
//!
//! 设计要点：
//! - **每个 job 一个独立 tokio task**：一个 job panic 或超时不会拖垮其他 job，
//!   也不会带走引擎（tokio 的 task 边界就是 panic 边界）。
//! - **相位落库**（[`JobLedger`]）：进程重启后接着上次的 `last_finished` 排，
//!   停机期间错过的轮次只记录、不补跑（任务本身幂等/全量拉取是既有约定）。
//! - **并发上限**：30 个 job 同时重启时不能一起打上游，用信号量兜住。
//! - **单轮超时**：长任务（转写、agent）拖住循环会饿死后面的任务，
//!   超时按 `timeout` 中断并记 `timeout` 账，不消耗下一轮的相位。
//!
//! 刻意「不」做的事：不做 cron 表达式、不做分布式锁、不做任务持久队列。
//! 这些等真有需求再加，现在只需要「一个进程、一份相位、一个写者」。

pub mod lease;
pub mod ledger;
pub mod schedule;

use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::Result;
use futures_util::FutureExt;
use serde::Serialize;
use tokio::sync::{Semaphore, watch};

use crate::ports::storage::TaskStore;

pub use lease::EngineLease;
pub use ledger::{JobLedger, JobStatus, LEDGER_KIND};
pub use schedule::{Due, JobClock, MIN_INTERVAL_SECS};

/// 单轮执行入口。任何现有 tracker（`PollJob`）包一层即可复用。
pub trait JobRunner: Send + Sync {
    fn run(&self)
    -> std::pin::Pin<Box<dyn Future<Output = Result<serde_json::Value>> + Send + '_>>;
}

/// 闭包形式的 job（测试与 `ru41-client` 里的内建任务用）。
pub fn runner_fn<F, Fut>(f: F) -> Arc<dyn JobRunner>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<serde_json::Value>> + Send + 'static,
{
    struct FnRunner<F>(F);
    impl<F, Fut> JobRunner for FnRunner<F>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<serde_json::Value>> + Send + 'static,
    {
        fn run(
            &self,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<serde_json::Value>> + Send + '_>>
        {
            Box::pin(self.0())
        }
    }
    Arc::new(FnRunner(f))
}

/// 一个可被引擎调度的任务。
#[derive(Clone)]
pub struct JobSpec {
    pub name: String,
    /// 轮询间隔（秒）；实际会被 `EngineConfig::min_interval_secs` 抬底线。
    pub interval_secs: u64,
    pub runner: Arc<dyn JobRunner>,
}

impl JobSpec {
    pub fn new(name: impl Into<String>, interval_secs: u64, runner: Arc<dyn JobRunner>) -> Self {
        Self {
            name: name.into(),
            interval_secs,
            runner,
        }
    }
}

/// 引擎运行参数。
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// 同时执行的任务上限（不是任务总数）。
    pub concurrency: usize,
    /// 单轮执行的超时。
    pub timeout: Duration,
    /// 间隔下限；生产用 [`MIN_INTERVAL_SECS`]，测试可设小值。
    pub min_interval_secs: u64,
    /// 是否给首次运行加确定性抖动（生产开，测试关）。
    pub jitter: bool,
    /// 每个 job 只跑一轮后退出（等价于 `--once`）。
    pub once: bool,
    /// 每个 job 最多跑多少轮后退出（测试与自检用）。
    pub max_runs_per_job: Option<u64>,
    /// 忽略账本相位，立刻跑一轮（平台后台「现在醒一次」用）。
    ///
    /// 默认 false：相位按上轮结束推进；后台唤醒不能因为 `next_due` 还剩
    /// 40 秒就空等——系统给的时间片很短。
    pub force_due: bool,
    /// 强制到期时的「新鲜度」守卫：上次结束不到这么多秒就跳过。
    ///
    /// 前台常驻引擎与后台唤醒共用同一份库：后台闹钟可能紧接着前台刚跑完
    /// 的那一轮触发，没有守卫就会重复抓取/重复提醒。
    pub skip_if_finished_within_secs: Option<u64>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            concurrency: 4,
            timeout: Duration::from_secs(1_800),
            min_interval_secs: MIN_INTERVAL_SECS,
            jitter: true,
            once: false,
            max_runs_per_job: None,
            force_due: false,
            skip_if_finished_within_secs: None,
        }
    }
}

/// 单个 job 的结局（报告用）。
#[derive(Debug, Clone, Serialize)]
pub struct JobOutcome {
    pub name: String,
    pub status: JobStatus,
    pub duration_ms: u64,
    pub runs: u64,
    pub failures: u64,
    pub missed: u32,
    pub next_due: Option<i64>,
    pub error: Option<String>,
}

/// 一次引擎运行的汇总。
#[derive(Debug, Clone, Serialize)]
pub struct EngineReport {
    pub jobs: Vec<JobOutcome>,
    pub started_at: i64,
    pub finished_at: i64,
    pub elapsed_ms: u64,
}

impl EngineReport {
    /// 只要有一个 job 这一轮不健康就返回 false（`--once` 的退出码依据）。
    pub fn all_ok(&self) -> bool {
        self.jobs.iter().all(|job| job.status.is_healthy())
    }
}

/// 跑引擎直到所有 job 退出（`--once` / `max_runs_per_job`）或收到 shutdown。
pub async fn run(
    specs: Vec<JobSpec>,
    store: Arc<dyn TaskStore>,
    config: EngineConfig,
    shutdown: watch::Receiver<bool>,
) -> Result<EngineReport> {
    let started_at = unix_now();
    let started = Instant::now();
    let permits = Arc::new(Semaphore::new(config.concurrency.max(1)));
    let config = Arc::new(config);

    // 每个引擎运行一个唯一 owner：跨进程靠它识别「这次是我持有的租约」。
    let owner: Arc<str> = Arc::from(format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let mut set = tokio::task::JoinSet::new();
    for spec in specs {
        let store = store.clone();
        let config = config.clone();
        let permits = permits.clone();
        let owner = owner.clone();
        let mut shutdown = shutdown.clone();
        set.spawn(async move {
            let clock = if config.jitter {
                JobClock::new(spec.interval_secs, config.min_interval_secs).staggered(&spec.name)
            } else {
                JobClock::new(spec.interval_secs, config.min_interval_secs)
            };
            job_loop(spec, clock, store, config, permits, &owner, &mut shutdown).await
        });
    }

    let mut jobs = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok(outcome) => jobs.push(outcome),
            Err(error) => {
                // 只会在 job_loop 自身被 abort 时走到；如实记录，不静默。
                jobs.push(JobOutcome {
                    name: "<unknown>".into(),
                    status: JobStatus::Panic,
                    duration_ms: 0,
                    runs: 0,
                    failures: 1,
                    missed: 0,
                    next_due: None,
                    error: Some(format!("job task joined with error: {error}")),
                });
            }
        }
    }
    jobs.sort_by(|a, b| a.name.cmp(&b.name));

    Ok(EngineReport {
        jobs,
        started_at,
        finished_at: unix_now(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

async fn job_loop(
    spec: JobSpec,
    clock: JobClock,
    store: Arc<dyn TaskStore>,
    config: Arc<EngineConfig>,
    permits: Arc<Semaphore>,
    owner: &str,
    shutdown: &mut watch::Receiver<bool>,
) -> JobOutcome {
    let name = spec.name.clone();
    let mut runs: u64 = 0;
    let mut failures: u64 = 0;
    let mut last_status = JobStatus::Idle;
    let mut last_error: Option<String> = None;
    let mut last_duration_ms: u64 = 0;
    let mut last_missed: u32 = 0;
    let anchor = unix_now();

    loop {
        let ledger = JobLedger::load(store.as_ref(), &name).ok().flatten();
        let last_run = ledger.as_ref().and_then(|l| l.last_finished);
        let previous_status = ledger
            .as_ref()
            .and_then(|l| l.last_status.clone())
            .unwrap_or_default();
        if previous_status == JobStatus::Running.as_str() && !config.once {
            // 上一轮没跑完就退出了（崩溃/被杀）。账本如实保留这个状态，
            // 这里只提示：执行轮次照常推进，别把「没跑完」当成成功。
            eprintln!("[engine] {name} 上次执行未完成（进程中断），本轮照常调度");
        }

        let now = unix_now();
        if config.force_due
            && let Some(guard) = config.skip_if_finished_within_secs
            && let Some(finished) = last_run
            && now.saturating_sub(finished) < guard as i64
        {
            eprintln!(
                "[engine] {name} {}s 前刚跑完（守卫 {guard}s），本轮跳过",
                now - finished
            );
            last_status = JobStatus::Idle;
            last_error = Some(format!("fresh: finished {}s ago", now - finished));
            if config.once {
                break;
            }
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
            continue;
        }
        let due = if config.force_due {
            Due {
                at: now,
                overdue_secs: 0,
                missed: 0,
            }
        } else {
            clock.due(last_run, anchor, now)
        };
        if !due.is_due(now) {
            let wait = Duration::from_secs(due.wait_secs(now).max(0) as u64);
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(wait) => {}
            }
            continue;
        }
        if due.missed > 0 {
            eprintln!(
                "[engine] {name} 停机错过 {} 轮（已过期 {}s），本轮立即执行，不补跑",
                due.missed, due.overdue_secs
            );
        }
        last_missed = due.missed;

        // 并发许可：拿不到就等，但 shutdown 要能打断等待。
        let _permit = tokio::select! {
            permit = permits.acquire() => match permit { Ok(p) => p, Err(_) => break },
            _ = shutdown.changed() => break,
        };

        // 跨进程互斥：同一个 job 只允许一个持有者执行（TTL 覆盖单轮超时）。
        let lease = match EngineLease::acquire(
            store.clone(),
            &name,
            owner,
            config.timeout.as_secs() + 60,
        ) {
            Ok(Some(lease)) => Some(lease),
            Ok(None) => {
                eprintln!("[engine] {name} 由另一个进程执行中，本轮跳过");
                last_status = JobStatus::Idle;
                last_error = Some("lease held by another process".to_owned());
                if config.once {
                    break;
                }
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                }
                continue;
            }
            Err(error) => {
                eprintln!("[engine] {name} 取租约失败，按可执行处理: {error:#}");
                // 取租约失败（磁盘/锁冲突）不应让任务永远不跑；继续执行，
                // 由 SQLite 的账本 CAS 兜底。
                let _ = error;
                None
            }
        };

        let started_at = unix_now();
        let started = Instant::now();
        let _ = JobLedger::update(store.as_ref(), &name, clock.interval_secs(), |ledger| {
            ledger.last_started = Some(started_at);
            ledger.last_status = Some(JobStatus::Running.as_str().into());
            ledger.last_error = None;
            ledger.missed = due.missed;
            ledger.updated_at = started_at;
        });

        // catch_unwind 在外、timeout 在内：超时要能打断一个卡死的 future；
        // panic 要被转成账本里的 panic 状态，而不是让 task 直接消失。
        let attempt = AssertUnwindSafe(spec.runner.run()).catch_unwind();
        let outcome = tokio::select! {
            result = tokio::time::timeout(config.timeout, attempt) => result,
            _ = shutdown.changed() => {
                eprintln!("[engine] {name} 收到退出信号，中断本轮（账本保留 running 状态）");
                break;
            }
        };

        let finished_at = unix_now();
        last_duration_ms = started.elapsed().as_millis() as u64;
        runs += 1;

        let (status, error) = match outcome {
            Ok(Ok(Ok(_report))) => (JobStatus::Ok, None),
            Ok(Ok(Err(error))) => (JobStatus::Error, Some(format!("{error:#}"))),
            Ok(Err(panic)) => (JobStatus::Panic, Some(panic_message(panic.as_ref()))),
            Err(_) => (
                JobStatus::Timeout,
                Some(format!("单轮超过 {}s 未完成", config.timeout.as_secs())),
            ),
        };
        if !status.is_healthy() {
            failures += 1;
            eprintln!(
                "[engine] {name} {} ({last_duration_ms}ms): {}",
                status.as_str(),
                error.as_deref().unwrap_or("-")
            );
        }
        last_status = status;
        last_error = error;
        let next_due = clock.next_after(finished_at);

        let _ = JobLedger::update(store.as_ref(), &name, clock.interval_secs(), |ledger| {
            ledger.last_finished = Some(finished_at);
            ledger.next_due = Some(next_due);
            ledger.last_status = Some(status.as_str().into());
            ledger.last_error = last_error.clone();
            ledger.last_duration_ms = Some(last_duration_ms);
            ledger.runs += 1;
            if !status.is_healthy() {
                ledger.failures += 1;
            }
            ledger.missed = due.missed;
            ledger.updated_at = finished_at;
        });

        drop(lease);
        if config.once || config.max_runs_per_job.is_some_and(|max| runs >= max) {
            break;
        }
    }

    JobOutcome {
        name,
        status: last_status,
        duration_ms: last_duration_ms,
        runs,
        failures,
        missed: last_missed,
        next_due: JobLedger::load(store.as_ref(), &spec.name)
            .ok()
            .flatten()
            .and_then(|l| l.next_due),
        error: last_error,
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_owned();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "job panicked with non-string payload".into()
}

/// 账本视图：`ru41 engine status` 与前端「下次什么时候跑」共用。
#[derive(Debug, Clone, Serialize)]
pub struct JobState {
    pub name: String,
    pub interval_secs: u64,
    pub last_started: Option<i64>,
    pub last_finished: Option<i64>,
    pub next_due: Option<i64>,
    /// 距下次到期还有多少秒（负数表示已经过期多久）。
    pub due_in_secs: Option<i64>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub last_duration_ms: Option<u64>,
    pub runs: u64,
    pub failures: u64,
    pub missed: u32,
    /// 账本停在 running：上次进程没跑完就退出了。
    pub interrupted: bool,
}

/// 汇总「注册了哪些 job」+「账本里怎么说」。
///
/// `registered` 是 `(name, interval_secs)`，来自注册表；账本里有、注册表里没有的
/// 条目也会列出来（配置删掉后残留的账本要能看见，而不是悄悄消失）。
pub fn status(
    store: &dyn TaskStore,
    registered: &[(String, u64)],
    now: i64,
) -> Result<Vec<JobState>> {
    let ledgers = JobLedger::load_all(store)?;
    let mut rows: Vec<JobState> = Vec::new();
    for (name, interval_secs) in registered {
        let ledger = ledgers.iter().find(|l| &l.name == name);
        rows.push(state_row(name, *interval_secs, ledger, None, now));
    }
    for ledger in &ledgers {
        if registered.iter().any(|(name, _)| name == &ledger.name) {
            continue;
        }
        rows.push(state_row(
            &ledger.name,
            ledger.interval_secs,
            Some(ledger),
            Some("账本存在但注册表里没有（配置已移除？）"),
            now,
        ));
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

fn state_row(
    name: &str,
    interval_secs: u64,
    ledger: Option<&JobLedger>,
    hint: Option<&str>,
    now: i64,
) -> JobState {
    let last_status = ledger.and_then(|l| l.last_status.clone());
    let interrupted = last_status.as_deref() == Some(JobStatus::Running.as_str());
    let next_due = ledger.and_then(|l| l.next_due);
    JobState {
        name: name.to_owned(),
        interval_secs,
        last_started: ledger.and_then(|l| l.last_started),
        last_finished: ledger.and_then(|l| l.last_finished),
        next_due,
        due_in_secs: next_due.map(|due| due - now),
        last_status,
        last_error: ledger
            .and_then(|l| l.last_error.clone())
            .or_else(|| hint.map(str::to_owned)),
        last_duration_ms: ledger.and_then(|l| l.last_duration_ms),
        runs: ledger.map(|l| l.runs).unwrap_or(0),
        failures: ledger.map(|l| l.failures).unwrap_or(0),
        missed: ledger.map(|l| l.missed).unwrap_or(0),
        interrupted,
    }
}

pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
