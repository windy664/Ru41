//! 进程内本地栈：客户端（Flutter/FFI）形态的「一整台服务器」。
//!
//! 目标：**不连任何自建服务器**时，前端仍能用现有 HTTP 契约拿到全部页面数据。
//! 做法不是把 40 个方法在 FFI 里再实现一遍，而是把 `ru41 serve` 那套栈
//! （存储 + 消息/日程/办事服务 + Agent 执行器 + 可选调度引擎）**起在进程内**，
//! 只监听 `127.0.0.1`，端口随机、令牌随机，由 FFI 回写给前端。
//!
//! 关键约束（踩过就知道）：
//! - `CalendarCloudService` / `ChaoxingGroupService` / `MessageService` 内部是
//!   `reqwest::blocking::Client`，**不能在 tokio runtime 里构造**（会 panic），
//!   所以在起 runtime 之前、在普通线程上装配。
//! - 监听端口用 `:0` 由内核分配，避免多实例/端口占用；令牌每次随机，
//!   不落盘、不出进程。
//! - 引擎是**可选**的：测试与只读客户端不需要它；`engine = true` 时才调度
//!   已注册插件的 job（静态编入的插件必须在调用前 `register_static`）。
//!
//! 生命周期：`start` 返回 [`LocalStack`]，`stop`/Drop 时通过 watch 通道
//! 让 HTTP 服务优雅退出，并关掉 runtime（后台任务随 runtime 一起收掉）。

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};

use crate::{
    app::{
        affairs::AffairsService, calendar_cloud::CalendarCloudService,
        chaoxing_group::ChaoxingGroupService, messages::MessageService,
    },
    bootstrap::{assembly, config::Config, store},
    ingress::http::{ApiState, router},
    ports::{run_events::RunEventStore, storage::TaskStore},
    runtime::{
        engine::{self, EngineConfig, JobSpec},
        local_notify::{self, LocalNotifier},
        proactive::ProactiveDispatcher,
        remind::TodoRemindJob,
        worker::{DirectChat, WorkerConfig},
    },
};

/// 本地栈的启动参数。
pub struct LocalOptions {
    pub config: Config,
    /// 与 FFI 句柄共用的存储（同一份 SQLite 连接池）。
    pub store: Arc<dyn TaskStore>,
    pub store_options: store::StoreOptions,
    /// 显式令牌；None 时随机生成（长度 48）。
    pub token: Option<String>,
    /// 监听端口；0 = 内核分配。
    pub port: u16,
    /// 是否启动调度引擎（默认关：只读客户端与测试不需要后台抓取）。
    pub engine: bool,
    /// 要调度的 job 名；空 = 全部 enabled。
    pub jobs: Vec<String>,
    pub interval_override: Option<u64>,
    /// 每个 job 只跑一轮（自检/测试用）。
    pub once: bool,
    pub concurrency: usize,
    pub timeout_secs: u64,
}

impl LocalOptions {
    pub fn new(
        config: Config,
        store: Arc<dyn TaskStore>,
        store_options: store::StoreOptions,
    ) -> Self {
        Self {
            config,
            store,
            store_options,
            token: None,
            port: 0,
            engine: false,
            jobs: Vec::new(),
            interval_override: None,
            once: false,
            concurrency: 4,
            timeout_secs: 1_800,
        }
    }
}

/// 起好的本地栈。`Drop` 即优雅停机。
pub struct LocalStack {
    pub base_url: String,
    pub token: String,
    pub port: u16,
    pub jobs: Vec<String>,
    shutdown: watch::Sender<bool>,
    server: JoinHandle<()>,
    engine: Option<JoinHandle<()>>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl LocalStack {
    pub fn is_running(&self) -> bool {
        !self.server.is_finished()
    }

    /// 显式停机（幂等；Drop 也会做一次）。
    pub fn stop(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        let _ = self.shutdown.send(true);
        self.engine.take();
        self.server.abort();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_secs(2));
        }
    }
}

impl Drop for LocalStack {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// 启动本地栈（同步入口：内部自建 runtime，调用方不需要在 async 上下文里）。
pub fn start(options: LocalOptions) -> Result<LocalStack> {
    let LocalOptions {
        config,
        store,
        store_options,
        token,
        port,
        engine: with_engine,
        jobs,
        interval_override,
        once,
        concurrency,
        timeout_secs,
    } = options;

    let token = token.unwrap_or_else(random_token);
    anyhow::ensure!(
        token.len() >= 24,
        "local token must contain at least 24 bytes"
    );

    // ── 阻塞服务：必须在 runtime 之外装配 ───────────────────────────────
    let todo_options = config.todo.options()?;
    let BlockingServices {
        calendar_cloud,
        chaoxing_groups,
        messages,
    } = build_blocking_services(&config, todo_options);
    let affairs = match AffairsService::from_config(&config) {
        Ok(service) => Some(Arc::new(service)),
        Err(error) => {
            eprintln!("[local] affairs disabled: {error:#}");
            None
        }
    };
    let knowledge = assembly::knowledge_service(&config).ok().flatten();
    let run_events: Option<Arc<dyn RunEventStore>> = match store::open_run_events(&store_options) {
        Ok(events) => Some(events),
        Err(error) => {
            eprintln!("[local] run_events disabled（/tasks/{{id}}/stream 会 503）: {error:#}");
            None
        }
    };
    let backends = Arc::new(crate::bootstrap::agents::registry(
        &config.agent,
        crate::bootstrap::agents::AgentOverrides {
            // 客户端形态：agent 能读本机待办/日程（只读工具）。
            app_store: Some(store.clone()),
            todo_options: Some(todo_options),
            ..Default::default()
        },
    )?);
    let sanitizer: Arc<dyn crate::privacy::Sanitizer> = if config.worker.sanitize.unwrap_or(true) {
        Arc::new(crate::privacy::RandomSanitizer::default())
    } else {
        Arc::new(crate::privacy::NoopSanitizer)
    };
    let runs_dir: PathBuf = config
        .worker
        .runs_dir
        .clone()
        .unwrap_or_else(|| Config::default_data_dir().join("runs"));
    std::fs::create_dir_all(&runs_dir)
        .with_context(|| format!("创建运行目录失败 {}", runs_dir.display()))?;
    let direct_chat = Arc::new(DirectChat {
        store: store.clone(),
        backends: backends.clone(),
        sanitizer,
        knowledge,
        silent_sources: config.notify.silent_sources.clone().unwrap_or_default(),
        run_events: run_events.clone(),
        config: WorkerConfig {
            worker_id: format!("local-{}", std::process::id()),
            runs_dir,
            timeout: Duration::from_secs(timeout_secs),
            lease_secs: 120,
            retry_delay_secs: 30,
            deferred_retry_delay_secs: 600,
        },
    });

    let specs: Vec<JobSpec> = if with_engine {
        engine_specs(
            &config,
            store.clone(),
            &jobs,
            interval_override,
            todo_options,
        )?
    } else {
        Vec::new()
    };
    let job_names: Vec<String> = specs.iter().map(|spec| spec.name.clone()).collect();

    let state = ApiState::with_default_backend(
        store.clone(),
        backends,
        token.clone(),
        config.agent.default_backend().to_owned(),
    )?
    .with_todo_options(todo_options)
    .with_messages(messages)
    .with_calendar_cloud(calendar_cloud)
    .with_chaoxing_groups(chaoxing_groups)
    .with_affairs(affairs)
    .with_run_events(run_events)
    .with_db_path(store_options.1.clone())
    .with_engine_jobs(assembly::engine_registry(&config))
    .with_direct_chat(Some(direct_chat.clone()));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("ru41-local")
        .build()
        .context("建立本地 runtime 失败")?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (bound, server, engine_task) = runtime.block_on(async move {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| format!("监听 127.0.0.1:{port} 失败"))?;
        let bound = listener.local_addr()?;

        let app = router(state);
        let mut server_shutdown = shutdown_rx.clone();
        let server = tokio::spawn(async move {
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = server_shutdown.changed().await;
                })
                .await;
            if let Err(error) = result {
                eprintln!("[local] HTTP 服务退出：{error}");
            }
        });

        // 前端交互任务（ui:conv:*）由本进程就地执行，重启后补跑遗留。
        tokio::spawn(async move { direct_chat.resume_pending().await });

        let engine_task = if specs.is_empty() {
            None
        } else {
            let engine_config = EngineConfig {
                concurrency,
                timeout: Duration::from_secs(timeout_secs),
                min_interval_secs: if once { 1 } else { engine::MIN_INTERVAL_SECS },
                jitter: !once,
                once,
                max_runs_per_job: None,
                force_due: false,
                skip_if_finished_within_secs: None,
            };
            let engine_store = store.clone();
            let engine_shutdown = shutdown_rx.clone();
            Some(tokio::spawn(async move {
                match engine::run(specs, engine_store, engine_config, engine_shutdown).await {
                    Ok(report) => eprintln!(
                        "[local] 引擎退出：{} 个任务，{} 轮失败",
                        report.jobs.len(),
                        report.jobs.iter().filter(|job| job.failures > 0).count()
                    ),
                    Err(error) => eprintln!("[local] 引擎失败：{error:#}"),
                }
            }))
        };

        Ok::<_, anyhow::Error>((bound, server, engine_task))
    })?;

    Ok(LocalStack {
        base_url: format!("http://{bound}"),
        token,
        port: bound.port(),
        jobs: job_names,
        shutdown: shutdown_tx,
        server,
        engine: engine_task,
        runtime: Some(runtime),
    })
}

fn random_token() -> String {
    format!(
        "{:016x}{:016x}{:016x}",
        rand::random::<u64>(),
        rand::random::<u64>(),
        rand::random::<u64>()
    )
}

/// 三个服务内部都是阻塞 HTTP 客户端，必须在 runtime 外构造。
struct BlockingServices {
    calendar_cloud: Option<Arc<CalendarCloudService>>,
    chaoxing_groups: Option<Arc<ChaoxingGroupService>>,
    messages: Option<Arc<MessageService>>,
}

fn build_blocking_services(
    config: &Config,
    todo_options: crate::domain::todo::TodoOptions,
) -> BlockingServices {
    let calendar_cloud = CalendarCloudService::from_config(config, todo_options)
        .ok()
        .flatten()
        .map(Arc::new);
    let chaoxing_groups = ChaoxingGroupService::from_config(config)
        .ok()
        .flatten()
        .map(Arc::new);
    let messages = MessageService::from_config(config).ok().map(Arc::new);
    BlockingServices {
        calendar_cloud,
        chaoxing_groups,
        messages,
    }
}

/// 平台后台一次运行的清单：插件 job（按注册表）+ 内建 `todo-remind`。
///
/// `selected` 为空 = 全部 enabled；只给 `["todo-remind"]` 时只跑内建提醒。
pub fn engine_specs(
    config: &Config,
    store: Arc<dyn TaskStore>,
    selected: &[String],
    interval_override: Option<u64>,
    todo_options: crate::domain::todo::TodoOptions,
) -> Result<Vec<JobSpec>> {
    let plugin_selected: Vec<String> = selected
        .iter()
        .filter(|name| name.as_str() != "todo-remind")
        .cloned()
        .collect();
    let only_todo = !selected.is_empty() && plugin_selected.is_empty();
    let mut specs = if only_todo {
        Vec::new()
    } else {
        build_jobs(config, store.clone(), &plugin_selected, interval_override)?
    };
    if selected.is_empty() || selected.iter().any(|name| name == "todo-remind") {
        specs.push(todo_remind_spec(store, todo_options, 60));
    }
    Ok(specs)
}

/// 内建提醒 job（不在插件注册表里）：客户端没有 QQ/TG 网关，写本机通知表。
pub fn todo_remind_spec(
    store: Arc<dyn TaskStore>,
    todo_options: crate::domain::todo::TodoOptions,
    interval_secs: u64,
) -> JobSpec {
    let notifier = Arc::new(LocalNotifier::new(store.clone()));
    let dispatcher = Arc::new(ProactiveDispatcher::new(
        store.clone(),
        vec![notifier],
        Vec::new(),
    ));
    JobSpec::new(
        "todo-remind",
        interval_secs,
        Arc::new(crate::ingress::schedule::PollJobRunner(Box::new(
            TodoRemindJob::new(
                crate::app::todo::TodoService::new(store, todo_options),
                dispatcher,
                local_notify::local_route(),
                todo_options,
                interval_secs,
            ),
        ))),
    )
}

/// 与 `ru41-client` / `ru41 engine` 同一口径：注册表 → tracker → JobSpec。
fn build_jobs(
    config: &Config,
    store: Arc<dyn TaskStore>,
    selected: &[String],
    interval_override: Option<u64>,
) -> Result<Vec<JobSpec>> {
    let registry = assembly::scheduled_jobs(config);
    let names: Vec<String> = if selected.is_empty() {
        registry
            .iter()
            .filter(|job| job.enabled)
            .map(|job| job.name.clone())
            .collect()
    } else {
        selected.to_vec()
    };

    let mut specs = Vec::new();
    for name in names {
        let entry = registry.iter().find(|job| job.name == name);
        let interval = interval_override
            .or_else(|| entry.and_then(|job| job.interval_secs))
            .unwrap_or(300);
        let Some(tracker) = assembly::tracker_job(config, store.clone(), &name)? else {
            anyhow::bail!("任务 {name} 没有轮询入口（插件未静态编入？检查 PLUGINS 清单）");
        };
        specs.push(JobSpec::new(
            name,
            interval,
            Arc::new(crate::ingress::schedule::PollJobRunner(tracker)),
        ));
    }
    Ok(specs)
}
