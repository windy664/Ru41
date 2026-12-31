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
        force_due: false,
        skip_if_finished_within_secs: None,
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

/// 平台后台的输入契约：`due_in_secs` 必须是「距现在多少秒」，过期给负数。
///
/// Android WorkManager / iOS BGTask 与前端「下次刷新」都按这个字段决定唤醒时间；
/// 换成绝对时间会让客户端自己做时区/时钟换算，两边一旦不一致就漏唤醒。
#[test]
fn status_exposes_due_in_secs_for_platform_wakeups() {
    let (_dir, store) = store();
    let now = engine::unix_now();
    JobLedger::update(store.as_ref(), "papers", 3_600, |ledger| {
        ledger.next_due = Some(now + 120);
        ledger.last_status = Some(JobStatus::Ok.as_str().into());
        ledger.runs = 1;
    })
    .unwrap();
    JobLedger::update(store.as_ref(), "todo-remind", 60, |ledger| {
        ledger.next_due = Some(now - 30);
        ledger.last_status = Some(JobStatus::Ok.as_str().into());
        ledger.runs = 3;
    })
    .unwrap();

    let rows = engine::status(
        store.as_ref(),
        &[
            ("papers".to_owned(), 3_600),
            ("todo-remind".to_owned(), 60),
            ("never-ran".to_owned(), 300),
        ],
        now,
    )
    .unwrap();

    let papers = rows.iter().find(|row| row.name == "papers").unwrap();
    assert_eq!(papers.next_due, Some(now + 120));
    assert_eq!(papers.due_in_secs, Some(120), "{papers:?}");

    let todo = rows.iter().find(|row| row.name == "todo-remind").unwrap();
    assert_eq!(todo.due_in_secs, Some(-30), "过期必须是负数: {todo:?}");

    let never = rows.iter().find(|row| row.name == "never-ran").unwrap();
    assert_eq!(never.due_in_secs, None, "没跑过就没有下次: {never:?}");
}

// ── 跨进程单写者租约 ────────────────────────────────────────────────────

fn slow_job(counter: std::path::PathBuf) -> Arc<dyn engine::JobRunner> {
    runner_fn(move || {
        let counter = counter.clone();
        async move {
            tokio::time::sleep(Duration::from_millis(600)).await;
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&counter)?;
            writeln!(file, "{}", std::process::id())?;
            Ok(json!({"ok": true}))
        }
    })
}

fn lease_config() -> EngineConfig {
    EngineConfig {
        once: true,
        force_due: true,
        skip_if_finished_within_secs: None,
        jitter: false,
        min_interval_secs: 1,
        ..config(true)
    }
}

/// 同进程两个引擎（不同 store 连接）同时跑：只有一个能拿到租约。
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lease_allows_only_one_engine_run_per_job() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.db");
    let counter = dir.path().join("runs.txt");
    let store_a: Arc<dyn TaskStore> = Arc::new(SqliteTaskStore::open(&db).unwrap());
    let store_b: Arc<dyn TaskStore> = Arc::new(SqliteTaskStore::open(&db).unwrap());

    let spec_a = JobSpec::new("lease-slow", 60, slow_job(counter.clone()));
    let spec_b = JobSpec::new("lease-slow", 60, slow_job(counter.clone()));
    let (_tx_a, rx_a) = watch::channel(false);
    let (_tx_b, rx_b) = watch::channel(false);
    let (report_a, report_b) = tokio::join!(
        engine::run(vec![spec_a], store_a, lease_config(), rx_a),
        engine::run(vec![spec_b], store_b, lease_config(), rx_b),
    );
    let report_a = report_a.unwrap();
    let report_b = report_b.unwrap();

    let runs: Vec<String> = std::fs::read_to_string(&counter)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(runs.len(), 1, "两个引擎只能有一个真正执行: {runs:?}");

    let executed = report_a.jobs[0].runs + report_b.jobs[0].runs;
    assert_eq!(executed, 1, "账本轮次合计应为 1: {report_a:?} {report_b:?}");
    let skipped = if report_a.jobs[0].runs == 0 {
        &report_a
    } else {
        &report_b
    };
    assert_eq!(skipped.jobs[0].status, JobStatus::Idle);
    assert!(
        skipped.jobs[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("lease"),
        "{skipped:?}"
    );
}

/// 真·两个进程：父测试把当前测试二进制再拉起两次，子进程跑同一个 job。
///
/// `--exact` 只跑子测试；`go` 文件是起跑线，确保两边同时进入执行窗口。
#[test]
fn engine_lease_is_process_wide() {
    let dir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let mut children = Vec::new();
    for _ in 0..2 {
        children.push(
            std::process::Command::new(&exe)
                .args(["--exact", "engine_lease_child_process", "--nocapture"])
                .env("RU41_LEASE_CHILD_DIR", dir.path())
                .spawn()
                .expect("spawn child test process"),
        );
    }
    std::thread::sleep(Duration::from_millis(400));
    std::fs::write(dir.path().join("go"), b"go").unwrap();

    for mut child in children {
        let status = child.wait().unwrap();
        assert!(status.success(), "子进程失败: {status}");
    }

    let runs = std::fs::read_to_string(dir.path().join("runs.txt")).unwrap_or_default();
    assert_eq!(
        runs.lines().count(),
        1,
        "两个进程只能有一个执行慢任务: {runs:?}"
    );

    let mut executed = 0;
    let mut skipped = 0;
    for entry in std::fs::read_dir(dir.path()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        if !name.starts_with("report-") {
            continue;
        }
        let report: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let runs = report["jobs"][0]["runs"].as_u64().unwrap_or(0);
        executed += runs;
        if runs == 0 {
            skipped += 1;
            assert_eq!(report["jobs"][0]["status"], "idle", "{report}");
        }
    }
    assert_eq!(executed, 1, "两个进程合计只应执行一轮");
    assert_eq!(skipped, 1, "另一个进程应记 idle（租约被占）");
}

/// 子进程测试：只在 `RU41_LEASE_CHILD_DIR` 存在时生效。
#[test]
fn engine_lease_child_process() {
    use std::io::Write;

    let Ok(dir) = std::env::var("RU41_LEASE_CHILD_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !dir.join("go").exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }

    let store: Arc<dyn TaskStore> = Arc::new(SqliteTaskStore::open(&dir.join("state.db")).unwrap());
    let spec = JobSpec::new("lease-slow", 60, slow_job(dir.join("runs.txt")));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (_tx, rx) = watch::channel(false);
    let report = runtime
        .block_on(engine::run(vec![spec], store, lease_config(), rx))
        .unwrap();
    let path = dir.join(format!("report-{}", std::process::id()));
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(serde_json::to_string(&report).unwrap().as_bytes())
        .unwrap();
}

/// 后台唤醒的「新鲜度」守卫：前台刚跑完的那一轮，后台闹钟不应重复执行。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn force_due_skips_jobs_that_just_finished() {
    let (_dir, store) = store();
    let runs = Arc::new(AtomicUsize::new(0));

    // 第一轮：正常跑一次，账本 last_finished ≈ now。
    let first = run_once(
        vec![JobSpec::new("fresh", 60, ok_job(runs.clone()))],
        store.clone(),
    )
    .await;
    assert_eq!(first.jobs[0].status, JobStatus::Ok);
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // 第二轮：force_due + 120s 守卫 ⇒ 直接 idle，不执行。
    let mut guarded = config(true);
    guarded.force_due = true;
    guarded.skip_if_finished_within_secs = Some(120);
    let spec = JobSpec::new("fresh", 60, ok_job(runs.clone()));
    let (_tx, rx) = watch::channel(false);
    let second = engine::run(vec![spec], store.clone(), guarded, rx)
        .await
        .unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 1, "守卫内不能重复执行");
    assert_eq!(second.jobs[0].status, JobStatus::Idle);
    assert!(
        second.jobs[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("fresh"),
        "{:?}",
        second.jobs[0]
    );

    // 守卫过期（把 last_finished 往前挪一小时）⇒ 允许执行。
    JobLedger::update(store.as_ref(), "fresh", 60, |ledger| {
        ledger.last_finished = Some(engine::unix_now() - 3_600);
    })
    .unwrap();
    let mut stale = config(true);
    stale.force_due = true;
    stale.skip_if_finished_within_secs = Some(120);
    let spec = JobSpec::new("fresh", 60, ok_job(runs.clone()));
    let (_tx, rx) = watch::channel(false);
    let third = engine::run(vec![spec], store, stale, rx).await.unwrap();
    assert_eq!(runs.load(Ordering::SeqCst), 2, "过期后应重新执行");
    assert_eq!(third.jobs[0].status, JobStatus::Ok);
}
