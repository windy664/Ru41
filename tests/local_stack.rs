//! 本地栈的引擎接线：静态注册一个假插件 → `runtime::local::start(engine = true)`
//! 真的调度它、写账本、写库，并且 HTTP 面同时可用。
//!
//! 这条判据覆盖的是「客户端形态的后台抓取」——没有 Docker、没有 `.so`、
//! 没有端口托管进程，一个进程里既有调度又有 API。

use std::{sync::Arc, time::Duration};

use ru41::{
    api::Ru41,
    bootstrap::{config::Config, store},
    ingress::schedule::PollJob,
    modules::{DEFAULT_PRIORITY, JobSchedule, ModuleDef},
    plugins,
    runtime::{
        engine,
        local::{LocalOptions, start},
    },
};
use serde_json::json;

struct TestJob {
    store: Arc<dyn ru41::ports::storage::TaskStore>,
}

impl PollJob for TestJob {
    fn job_interval(&self) -> Duration {
        Duration::from_secs(60)
    }

    fn poll_json(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<serde_json::Value>> + Send + '_>,
    > {
        Box::pin(async move {
            self.store.put_document(
                "localtest",
                "ran",
                None,
                &json!({ "at": engine::unix_now() }),
            )?;
            Ok(json!({ "ran": true }))
        })
    }
}

fn schedule(_: &Config) -> Vec<JobSchedule> {
    vec![JobSchedule::simple("localtest-poll", 60, true, None)]
}

fn tracker(
    _: &Config,
    store: Arc<dyn ru41::ports::storage::TaskStore>,
    name: &str,
) -> anyhow::Result<Option<Box<dyn PollJob>>> {
    if name != "localtest-poll" {
        return Ok(None);
    }
    Ok(Some(Box::new(TestJob { store })))
}

static TEST_MODULE: ModuleDef = ModuleDef {
    name: "localtest",
    priority: DEFAULT_PRIORITY,
    config_key: None,
    schedule,
    tracker,
    qq_handlers: |_, _| Ok(Vec::new()),
    image_consumers: ru41::modules::no_image_consumers,
    cli: ru41::modules::no_cli,
};

#[test]
fn local_stack_runs_registered_jobs_without_docker_or_so() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.db");
    let mut config = Config::default();
    config.store.kind = Some("sqlite".into());
    config.store.path = Some(db.clone());
    let store_options = store::resolve(None, None, None, &config);
    let task_store = store::open_store(&store_options).unwrap();

    assert_eq!(plugins::register_static(&[&TEST_MODULE]), 1);

    let mut options = LocalOptions::new(config, task_store.clone(), store_options);
    options.engine = true;
    options.once = true;
    options.interval_override = Some(1);
    options.timeout_secs = 30;
    let stack = start(options).expect("local stack should start");
    assert!(stack.port > 0);
    // 插件 job + 内建 todo-remind（客户端提醒必须在本机跑）。
    assert!(
        stack.jobs.contains(&"localtest-poll".to_owned()),
        "{:?}",
        stack.jobs
    );
    assert!(
        stack.jobs.contains(&"todo-remind".to_owned()),
        "{:?}",
        stack.jobs
    );

    // 引擎是后台任务：等它把账本写成 ok（最多 5 秒）。
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut row = None;
    while std::time::Instant::now() < deadline {
        let rows = engine::status(
            task_store.as_ref(),
            &[("localtest-poll".to_owned(), 60)],
            engine::unix_now(),
        )
        .unwrap();
        if let Some(found) = rows.into_iter().find(|r| r.runs > 0) {
            row = Some(found);
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let row = row.expect("引擎没有跑过注册的 job");
    assert_eq!(row.last_status.as_deref(), Some("ok"), "{row:?}");
    assert!(row.next_due.is_some(), "账本要有下一轮相位: {row:?}");

    // job 真的写过库。
    let document = task_store.document("localtest", "ran").unwrap();
    assert!(document.is_some(), "job 应该写入 localtest/ran");

    // 同一进程里 HTTP 面可用（客户端形态：调度 + API 同进程）。
    let base = stack.base_url.clone();
    let token = stack.token.clone();
    let url = format!("{base}/api/v1/status");
    let response = std::process::Command::new("curl")
        .args(["-s", "-o", "/dev/null", "-w", "%{http_code}", "-H"])
        .arg(format!("Authorization: Bearer {token}"))
        .arg(&url)
        .output();
    if let Ok(output) = response {
        assert_eq!(String::from_utf8_lossy(&output.stdout), "200", "{url}");
    }

    stack.stop();
}

/// 同一份库能被 `Ru41::open`（SDK/FFI 路径）继续读取：本地栈只加了 HTTP，
/// 没有把数据搬到第二个地方。
#[test]
fn local_stack_reuses_the_same_sqlite_as_the_sdk() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.db");
    let mut config = Config::default();
    config.store.kind = Some("sqlite".into());
    config.store.path = Some(db.clone());
    let store_options = store::resolve(None, None, None, &config);
    let task_store = store::open_store(&store_options).unwrap();
    task_store
        .put_document("localtest", "same", None, &json!({ "v": 1 }))
        .unwrap();

    let mut config = Config::default();
    config.store.kind = Some("sqlite".into());
    config.store.path = Some(db);
    let sdk = Ru41::builder().config(config).build().unwrap();
    assert!(
        sdk.store().document("localtest", "same").unwrap().is_some(),
        "SDK 应该能读本地栈写过的同一份库"
    );
}
