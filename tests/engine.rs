//! 单进程引擎的验收：多 job 共存、失败隔离、超时、补跑、并发上限、退出。
//!
//! 这些是「去 Docker 化」的判据——以前一个 job 一个进程，失败隔离靠容器；
//! 合并进一个进程后，隔离必须由引擎本身保证，否则只是把 crash 面做大。

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use ru41::adapters::database::sqlite::SqliteTaskStore;
use ru41::ports::storage::TaskStore;
use ru41::runtime::engine::{
    self, EngineConfig, JobLedger, JobSpec, JobStatus, LEDGER_KIND, runner_fn,
};
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::watch;

fn store() -> (TempDir, Arc<dyn TaskStore>) {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    (dir, store)
}

fn config(once: bool) -> EngineConfig {
    EngineConfig {
        concurrency: 4,
        timeout: Duration::from_secs(5),
        min_interval_secs: 1,
        jitter: false,
        once,
        max_runs_per_job: None,
    }
}

async fn run_once(specs: Vec<JobSpec>, store: Arc<dyn TaskStore>) -> engine::EngineReport {
    let (_tx, rx) = watch::channel(false);
    engine::run(specs, store, config(true), rx).await.unwrap()
}

fn ok_job(counter: Arc<AtomicUsize>) -> Arc<dyn engine::JobRunner> {
    runner_fn(move || {
        let counter = counter.clone();
        async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"ok": true}))
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jittered_first_run_does_not_sleep_forever() {
    let (_dir, store) = store();
    let runs = Arc::new(AtomicUsize::new(0));
    // "chaoxing-work" with 60s interval has a deterministic non-zero stagger offset.
    let specs = vec![JobSpec::new("chaoxing-work", 60, ok_job(runs.clone()))];
    let mut cfg = config(false);
    cfg.jitter = true;
    cfg.max_runs_per_job = Some(1);
    let (_tx, rx) = watch::channel(false);
    let outcome =
        tokio::time::timeout(Duration::from_secs(20), engine::run(specs, store, cfg, rx)).await;
    assert!(
        outcome.is_ok(),
        "staggered first run must not sleep forever"
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_failing_job_does_not_stop_the_others() {
    let (_dir, store) = store();
    let runs = Arc::new(AtomicUsize::new(0));
    let specs = vec![
        JobSpec::new("good-a", 60, ok_job(runs.clone())),
        JobSpec::new(
            "broken",
            60,
            runner_fn(|| async { Err::<serde_json::Value, _>(anyhow::anyhow!("upstream 503")) }),
        ),
        JobSpec::new(
            "panicky",
            60,
            runner_fn(|| async {
                fn boom() -> ! {
                    panic!("model exploded")
                }
                boom()
            }),
        ),
        JobSpec::new("good-b", 60, ok_job(runs.clone())),
    ];

    let report = run_once(specs, store.clone()).await;
    assert_eq!(report.jobs.len(), 4);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "两个健康任务都必须跑到");

    let by_name = |name: &str| report.jobs.iter().find(|j| j.name == name).unwrap();
    assert_eq!(by_name("good-a").status, JobStatus::Ok);
    assert_eq!(by_name("good-b").status, JobStatus::Ok);
    assert_eq!(by_name("broken").status, JobStatus::Error);
    assert!(by_name("broken").error.as_deref().unwrap().contains("503"));
    assert_eq!(by_name("panicky").status, JobStatus::Panic);
    assert!(
        by_name("panicky")
            .error
            .as_deref()
            .unwrap()
            .contains("model exploded")
    );
    assert!(!report.all_ok());

    // 账本如实落库：失败的任务也记了次数与原因。
    let broken = JobLedger::load(store.as_ref(), "broken").unwrap().unwrap();
    assert_eq!(broken.last_status.as_deref(), Some("error"));
    assert_eq!(broken.failures, 1);
    let panicky = JobLedger::load(store.as_ref(), "panicky").unwrap().unwrap();
    assert_eq!(panicky.last_status.as_deref(), Some("panic"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hung_job_times_out_without_blocking_others() {
    let (_dir, store) = store();
    let runs = Arc::new(AtomicUsize::new(0));
    let specs = vec![
        JobSpec::new(
            "hung",
            60,
            runner_fn(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Ok(json!({"never": true}))
            }),
        ),
        JobSpec::new("fast", 60, ok_job(runs.clone())),
    ];
    let mut cfg = config(true);
    cfg.timeout = Duration::from_millis(80);

    let (_tx, rx) = watch::channel(false);
    let report = engine::run(specs, store.clone(), cfg, rx).await.unwrap();

    let hung = report.jobs.iter().find(|j| j.name == "hung").unwrap();
    assert_eq!(hung.status, JobStatus::Timeout);
    assert_eq!(runs.load(Ordering::SeqCst), 1, "卡住的任务不能拖住别的任务");
    let ledger = JobLedger::load(store.as_ref(), "hung").unwrap().unwrap();
    assert_eq!(ledger.last_status.as_deref(), Some("timeout"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn downtime_is_reported_as_missed_but_not_bursted() {
    let (_dir, store) = store();
    let now = engine::unix_now();
    // 账本：三小时前跑完，间隔 600s ⇒ 错过 17 轮。
    JobLedger::update(store.as_ref(), "overnight", 600, |ledger| {
        ledger.last_started = Some(now - 3 * 3_600 - 5);
        ledger.last_finished = Some(now - 3 * 3_600);
        ledger.next_due = Some(now - 3 * 3_600 + 600);
        ledger.last_status = Some(JobStatus::Ok.as_str().into());
        ledger.runs = 1;
    })
    .unwrap();

    let runs = Arc::new(AtomicUsize::new(0));
    let report = run_once(
        vec![JobSpec::new("overnight", 600, ok_job(runs.clone()))],
        store.clone(),
    )
    .await;

    assert_eq!(runs.load(Ordering::SeqCst), 1, "只补跑一轮，不排队 17 次");
    let outcome = &report.jobs[0];
    assert_eq!(outcome.status, JobStatus::Ok);
    assert!(
        outcome.missed >= 16,
        "应记录错过的轮次，实际={}",
        outcome.missed
    );
    let ledger = JobLedger::load(store.as_ref(), "overnight")
        .unwrap()
        .unwrap();
    assert_eq!(ledger.runs, 2);
    assert!(ledger.next_due.unwrap() > now, "下一轮应落在未来");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loop_mode_advances_phase_and_respects_max_runs() {
    let (_dir, store) = store();
    let runs = Arc::new(AtomicUsize::new(0));
    let specs = vec![JobSpec::new("looper", 1, ok_job(runs.clone()))];
    let mut cfg = config(false);
    cfg.max_runs_per_job = Some(2);
    let (_tx, rx) = watch::channel(false);

    let report = engine::run(specs, store.clone(), cfg, rx).await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    let ledger = JobLedger::load(store.as_ref(), "looper").unwrap().unwrap();
    assert_eq!(ledger.runs, 2);
    assert!(ledger.next_due.unwrap() > ledger.last_finished.unwrap());
    assert_eq!(report.jobs[0].runs, 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_cap_is_enforced() {
    let (_dir, store) = store();
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let mut specs = Vec::new();
    for index in 0..6 {
        let active = active.clone();
        let peak = peak.clone();
        specs.push(JobSpec::new(
            format!("job-{index}"),
            60,
            runner_fn(move || {
                let active = active.clone();
                let peak = peak.clone();
                async move {
                    let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(json!({}))
                }
            }),
        ));
    }
    let mut cfg = config(true);
    cfg.concurrency = 2;
    let (_tx, rx) = watch::channel(false);
    let report = engine::run(specs, store, cfg, rx).await.unwrap();

    assert_eq!(report.jobs.len(), 6);
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "并发上限被突破：peak={}",
        peak.load(Ordering::SeqCst)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_stops_the_engine_promptly() {
    let (_dir, store) = store();
    let runs = Arc::new(AtomicUsize::new(0));
    let specs = vec![JobSpec::new("slow-cadence", 3_600, ok_job(runs.clone()))];
    let (tx, rx) = watch::channel(false);
    let handle = tokio::spawn(engine::run(specs, store, config(false), rx));

    // 先让首轮跑完，再发退出信号。
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    tx.send(true).unwrap();

    let report = tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("引擎没有在 2s 内退出")
        .unwrap()
        .unwrap();
    assert_eq!(report.jobs.len(), 1);
    assert_eq!(report.jobs[0].status, JobStatus::Ok);
    assert_eq!(report.jobs[0].runs, 1, "退出前那轮结果要保留");
    assert!(report.all_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_reports_never_run_interrupted_and_orphans() {
    let (_dir, store) = store();
    let now = engine::unix_now();

    JobLedger::update(store.as_ref(), "running-forever", 60, |ledger| {
        ledger.last_started = Some(now - 10);
        ledger.last_status = Some(JobStatus::Running.as_str().into());
    })
    .unwrap();
    store
        .put_document(
            LEDGER_KIND,
            "orphan",
            None,
            &serde_json::to_value(JobLedger::new("orphan", 600)).unwrap(),
        )
        .unwrap();

    let registered = vec![("fresh".to_owned(), 60), ("running-forever".to_owned(), 60)];
    let rows = engine::status(store.as_ref(), &registered, now).unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["fresh", "orphan", "running-forever"]);

    let fresh = &rows[0];
    assert_eq!(fresh.runs, 0);
    assert_eq!(fresh.next_due, None);
    let interrupted = &rows[2];
    assert!(interrupted.interrupted, "账本停在 running 要标出中断");
    let orphan = &rows[1];
    assert!(orphan.last_error.as_deref().unwrap().contains("注册表"));
}
