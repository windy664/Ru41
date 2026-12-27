//! 调度账本：每个 job 的「上次跑没跑、跑成功没有、下次什么时候跑」。
//!
//! 落在通用的 `records` 表（`kind = job_schedule`，`id = job 名`）里，
//! 不新增表也不新增迁移：账本是派生状态，丢了最多相位重置一次，
//! 不应该阻断任何一个任务执行。
//!
//! 写入走 revision CAS（`put_document(Some(rev))`），因为同一台机器上
//! 可能同时存在「旧的一容器一 job」和新的引擎进程（灰度期），也可能有
//! `engine status` 之外的调试写入。`put_document(None)` 是 insert-or-ignore，
//! 用它写账本会让时间永远停在第一次（这个坑在 meta 键上踩过）。

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::ports::storage::TaskStore;

/// 账本在 `records` 里的 kind。
pub const LEDGER_KIND: &str = "job_schedule";

/// 单轮执行的结局。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    /// 本次进程还没轮到它（退出信号先到了）。不是失败。
    Idle,
    /// 正在跑（进程被杀时账本会停在这个状态，下次启动据此判断「上次没跑完」）。
    Running,
    Ok,
    /// 任务自己返回了错误。
    Error,
    /// 单轮超过超时被中断。
    Timeout,
    /// 任务 panic（单独 task 隔离，不拖垮引擎）。
    Panic,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Timeout => "timeout",
            Self::Panic => "panic",
        }
    }

    /// 健康 = 跑过且成功，或这次进程里压根还没跑（不是失败）。
    pub fn is_healthy(&self) -> bool {
        matches!(self, Self::Ok | Self::Idle)
    }
}

/// 一个 job 的调度账本。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobLedger {
    pub name: String,
    pub interval_secs: u64,
    /// 本轮开始时刻（Unix 秒）。
    #[serde(default)]
    pub last_started: Option<i64>,
    /// 本轮结束时刻；调度相位按它推进。
    #[serde(default)]
    pub last_finished: Option<i64>,
    #[serde(default)]
    pub next_due: Option<i64>,
    #[serde(default)]
    pub last_status: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_duration_ms: Option<u64>,
    /// 累计执行轮次。
    #[serde(default)]
    pub runs: u64,
    /// 累计失败轮次（error/timeout/panic）。
    #[serde(default)]
    pub failures: u64,
    /// 最近一次启动时发现的错过轮次。
    #[serde(default)]
    pub missed: u32,
    #[serde(default)]
    pub updated_at: i64,
}

impl JobLedger {
    pub fn new(name: &str, interval_secs: u64) -> Self {
        Self {
            name: name.to_owned(),
            interval_secs,
            last_started: None,
            last_finished: None,
            next_due: None,
            last_status: None,
            last_error: None,
            last_duration_ms: None,
            runs: 0,
            failures: 0,
            missed: 0,
            updated_at: 0,
        }
    }

    /// 读一个 job 的账本；记录不存在或内容损坏都返回 `None`
    /// （账本是派生状态，损坏不该挡住任务执行）。
    pub fn load(store: &dyn TaskStore, name: &str) -> Result<Option<JobLedger>> {
        let Some(document) = store.document(LEDGER_KIND, name)? else {
            return Ok(None);
        };
        match serde_json::from_value(document.value) {
            Ok(ledger) => Ok(Some(ledger)),
            Err(error) => {
                eprintln!("[engine] 账本 {} 无法解析，按未运行处理: {error}", name);
                Ok(None)
            }
        }
    }

    /// 列出所有账本，按名字排序。
    pub fn load_all(store: &dyn TaskStore) -> Result<Vec<JobLedger>> {
        let mut ledgers = Vec::new();
        // documents() 按 id 排序；账本条目数等于 job 数（几十个），一次取完。
        for document in store.documents(LEDGER_KIND, 10_000)? {
            match serde_json::from_value::<JobLedger>(document.value) {
                Ok(ledger) => ledgers.push(ledger),
                Err(error) => {
                    eprintln!("[engine] 账本 {} 无法解析，已跳过: {error}", document.id);
                }
            }
        }
        ledgers.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(ledgers)
    }

    /// 读-改-写的 CAS 更新；冲突时重读重试。
    ///
    /// `mutate` 必须只依赖传入的账本（不做 I/O），否则重试语义会变。
    pub fn update<F>(
        store: &dyn TaskStore,
        name: &str,
        interval_secs: u64,
        mutate: F,
    ) -> Result<JobLedger>
    where
        F: Fn(&mut JobLedger),
    {
        for attempt in 0..8 {
            let (mut ledger, revision) = match store.document(LEDGER_KIND, name)? {
                Some(document) => {
                    let revision = document.revision;
                    let ledger = serde_json::from_value(document.value)
                        .unwrap_or_else(|_| JobLedger::new(name, interval_secs));
                    (ledger, Some(revision))
                }
                None => (JobLedger::new(name, interval_secs), None),
            };
            ledger.name = name.to_owned();
            ledger.interval_secs = interval_secs;
            mutate(&mut ledger);
            let value = serde_json::to_value(&ledger)?;
            if store.put_document(LEDGER_KIND, name, revision, &value)? {
                return Ok(ledger);
            }
            // 冲突：别人先写了。小睡后重读，避免活锁。
            std::thread::sleep(std::time::Duration::from_millis(10 * (attempt + 1)));
        }
        anyhow::bail!("调度账本 {name} 更新冲突：连续 8 次 CAS 失败")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::database::sqlite::SqliteTaskStore;
    use std::sync::Arc;

    fn store() -> (tempfile::TempDir, Arc<SqliteTaskStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(&dir.path().join("state.db")).unwrap();
        (dir, Arc::new(store))
    }

    #[test]
    fn missing_ledger_is_none() {
        let (_dir, store) = store();
        assert!(JobLedger::load(store.as_ref(), "papers").unwrap().is_none());
    }

    #[test]
    fn update_round_trips_and_accumulates() {
        let (_dir, store) = store();
        JobLedger::update(store.as_ref(), "papers", 600, |ledger| {
            ledger.last_started = Some(1_000);
            ledger.last_status = Some(JobStatus::Running.as_str().into());
        })
        .unwrap();
        let ledger = JobLedger::update(store.as_ref(), "papers", 600, |ledger| {
            ledger.last_finished = Some(1_010);
            ledger.next_due = Some(1_610);
            ledger.last_status = Some(JobStatus::Ok.as_str().into());
            ledger.last_duration_ms = Some(10_000);
            ledger.runs += 1;
        })
        .unwrap();
        assert_eq!(ledger.runs, 1);
        assert_eq!(
            ledger.last_started,
            Some(1_000),
            "第二次更新不能丢掉第一次的字段"
        );

        let loaded = JobLedger::load(store.as_ref(), "papers").unwrap().unwrap();
        assert_eq!(loaded.next_due, Some(1_610));
        assert_eq!(loaded.last_status.as_deref(), Some("ok"));
    }

    #[test]
    fn concurrent_updates_do_not_lose_writes() {
        let (_dir, store) = store();
        let mut handles = Vec::new();
        for _ in 0..8 {
            let store = store.clone();
            handles.push(std::thread::spawn(move || {
                JobLedger::update(store.as_ref(), "rss", 600, |ledger| ledger.runs += 1).unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let ledger = JobLedger::load(store.as_ref(), "rss").unwrap().unwrap();
        assert_eq!(ledger.runs, 8, "CAS 更新不能丢计数");
    }

    #[test]
    fn corrupted_ledger_is_treated_as_missing() {
        let (_dir, store) = store();
        store
            .put_document(
                LEDGER_KIND,
                "broken",
                None,
                &serde_json::json!({"not": "a ledger"}),
            )
            .unwrap();
        // 缺 name 字段 → 反序列化失败 → 当成没跑过，而不是把引擎炸掉。
        assert!(JobLedger::load(store.as_ref(), "broken").unwrap().is_none());
    }
}
