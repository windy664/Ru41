use anyhow::{Context, Result};
use clap::Parser;
use ru41::bootstrap::agents::{AgentOverrides, registry, registry_with_gateway};
use ru41::bootstrap::assembly::{
    channel_command_handlers, default_notifier, default_notify_route, knowledge_service,
    notify_channels, qq_api, qq_image_consumers, scheduled_jobs, telegram_allowed_user_ids,
    telegram_api, telegram_bind_secret, telegram_token, todo_notify_route, tracker_job,
};
use ru41::bootstrap::store::{open_run_events, open_store, resolve as resolve_store};
use ru41::{
    app::{
        calendar_cloud::{CalendarCloudOptions, cache_cloud_occurrences, merge_occurrences},
        schedule::ScheduleService,
        task::TaskService,
        todo::TodoService,
    },
    bootstrap::config::Config,
    channels::qq::{CoalesceState, QqBot, ReplySequencer},
    channels::telegram::{TelegramNotifier, bot::TelegramBot},
    domain::schedule::{EventInput, EventSource, parse_event_when},
    domain::todo::{TodoInput, parse_due},
    ingress::cli::{
        AffairsCommand, Cli, Command, EngineCommand, EventCommand, KnowledgeCommand,
        MailPasswordCommand, QqCommand, ScheduleCommand, SecretCommand, ServiceCommand,
        TaskCommand, TelegramCommand, TodoCommand, TrackerCommand,
    },
    ingress::cli_ops,
    privacy::{NoopSanitizer, RandomSanitizer, Sanitizer},
    runtime::dispatcher::NotifyDispatcher,
    runtime::engine::{self, EngineConfig, JobSpec},
    runtime::remind::TodoRemindJob,
    runtime::worker::{Worker, WorkerConfig},
};
use std::collections::HashMap;
use std::sync::Mutex;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::watch;

#[tokio::main]
async fn main() -> Result<()> {
    // goose/oi-kit 的依赖同时启用了 rustls 的 aws-lc-rs 与 ring，rustls 0.23
    // 无法自动判定进程级 CryptoProvider，首次 TLS 初始化会 panic（2026-12-28 生产
    // 实锤：ru41-serve / ru41-qq 启动后立刻 101）。这里显式选定 ring。
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    if let Some(outcome) = cli_ops::try_run(&cli).await? {
        println!("{}", serde_json::to_string_pretty(&outcome.value)?);
        if !outcome.success {
            std::process::exit(1);
        }
        return Ok(());
    }
    // 服务安装不需要读配置/插件：先处理，避免配置坏了就装不了服务。
    if let Command::Service { command } = &cli.command {
        let value = handle_service(command)?;
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    let (config, config_path) = Config::load(cli.config.as_deref())?;
    let store_config = resolve_store(
        cli.store.clone(),
        cli.db.clone(),
        cli.pg_url.clone(),
        &config,
    );
    if let Some(path) = &config_path
        && std::env::var("RU41_VERBOSE").is_ok()
    {
        eprintln!("[config] using {}", path.display());
    }
    // 动态插件（cdylib）：启动时扫描加载，失败只告警不挡启动。
    if config.plugins.is_enabled() {
        let dir = config.plugins.dir_or_default();
        match ru41::plugins::load_all(&dir) {
            Ok(n) if n > 0 => eprintln!("[plugins] {n} 个外部插件已注册"),
            Ok(_) => {}
            Err(error) => eprintln!("[plugins] 插件目录 {} 加载失败: {error:#}", dir.display()),
        }
    }
    // 插件加载完成后再做 [sources] 未知键告警（否则插件的配置段全被误报）。
    ru41::bootstrap::config::warn_unknown_source_keys(&config.sources);
    // 附属通用入口（ru41 <模块名> poll|run|<专属子命令>）：模块名经注册表校验；
    // poll|run 统一走 tracker 分发，其余子命令交给模块自己的 cli 钩子（如 youtube prep）。
    if let Command::Tracker(args) = &cli.command {
        let name = args
            .first()
            .context("用法: ru41 <模块名> poll|run（模块名见 schedule list）")?;
        let defs = ru41::modules::sorted();
        let def = defs
            .iter()
            .find(|def| def.name == name.as_str())
            .with_context(|| format!("未知模块: {name}（可用模块见 schedule list）"))?;
        match args.get(1).map(String::as_str) {
            Some("poll") | Some("run") => {
                let tracker_command = if args[1] == "poll" {
                    TrackerCommand::Poll
                } else {
                    TrackerCommand::Run
                };
                let output = tracker_or_exit(
                    tracker_cli(name, tracker_command, &config, &store_config).await?,
                )?;
                println!("{}", serde_json::to_string_pretty(&output)?);
            }
            _ => {
                let output = (def.cli)(&config, open_store(&store_config)?, &args[1..])
                    .await?
                    .with_context(|| format!("用法: ru41 {name} poll|run（或该模块专属子命令）"))?;
                println!("{}", serde_json::to_string_pretty(&output)?);
            }
        }
        return Ok(());
    }
    let output = match cli.command {
        Command::Serve {
            listen,
            no_worker,
            qq,
            no_notify,
        } => {
            #[cfg(feature = "http")]
            {
                // 令牌优先级：环境变量 > 配置文件。
                let token = std::env::var("RU41_API_TOKEN")
                    .ok()
                    .or_else(|| config.api.token.clone())
                    .context("API token required: RU41_API_TOKEN or api.token in config")?;
                let listen = listen
                    .map(|addr| addr.to_string())
                    .or_else(|| config.api.listen.clone())
                    .unwrap_or_else(|| "127.0.0.1:4141".into());
                let listen: std::net::SocketAddr =
                    listen.parse().context("invalid api listen address")?;
                let run_events = open_run_events_logged(&store_config).await;
                let todo_options = config.todo.options()?;
                // 这些服务内部是 reqwest::blocking::Client；在 tokio runtime 里构造会
                // panic（blocking client 禁止在异步上下文创建），放到普通线程里装配。
                let (calendar_cloud, chaoxing_groups, messages) = std::thread::scope(|scope| {
                    scope
                        .spawn(|| {
                            let calendar_cloud =
                                ru41::app::calendar_cloud::CalendarCloudService::from_config(
                                    &config,
                                    todo_options,
                                )
                                .ok()
                                .flatten()
                                .map(Arc::new);
                            let chaoxing_groups =
                                ru41::app::chaoxing_group::ChaoxingGroupService::from_config(
                                    &config,
                                )
                                .ok()
                                .flatten()
                                .map(Arc::new);
                            let messages =
                                ru41::app::messages::MessageService::from_config(&config)
                                    .ok()
                                    .map(Arc::new);
                            (calendar_cloud, chaoxing_groups, messages)
                        })
                        .join()
                        .expect("装配学习通/消息服务线程失败")
                });
                let (gateway, gateway_models) =
                    match ru41::gateway_process::GatewayProcess::start(&config.gateway) {
                        Ok(Some(process)) => {
                            let models = process.model_ids();
                            (
                                Some(Arc::new(ru41::ingress::http::GatewayProxy::new(process))),
                                models,
                            )
                        }
                        Ok(None) => (None, Vec::new()),
                        Err(error) => {
                            eprintln!("[gateway] 启动内嵌课程 AI 网关失败: {error:#}");
                            (None, Vec::new())
                        }
                    };
                let affairs = match ru41::app::affairs::AffairsService::from_config(&config) {
                    Ok(service) => Some(Arc::new(service)),
                    Err(error) => {
                        eprintln!("[affairs] disabled: {error:#}");
                        None
                    }
                };
                let store = open_store(&store_config)?;
                let backends = Arc::new(registry_with_gateway(
                    &config.agent,
                    gateway.as_ref().map(|_| &config.gateway),
                    &gateway_models,
                    AgentOverrides {
                        // goose 的只读 App 数据工具（待办/日程）。
                        app_store: Some(store.clone()),
                        todo_options: Some(config.todo.options()?),
                        ..Default::default()
                    },
                )?);
                let knowledge = knowledge_service(&config).ok().flatten();
                let sanitizer: Arc<dyn Sanitizer> = if config.worker.sanitize.unwrap_or(true) {
                    Arc::new(RandomSanitizer::default())
                } else {
                    Arc::new(NoopSanitizer)
                };
                // serve 内置 worker 复用同一份依赖（构造 DirectChat/state 前先克隆）。
                let worker_knowledge = knowledge.clone();
                let worker_sanitizer = sanitizer.clone();
                let direct_chat = Arc::new(ru41::runtime::worker::DirectChat {
                    store: store.clone(),
                    backends: backends.clone(),
                    sanitizer,
                    knowledge: knowledge.clone(),
                    silent_sources: config.notify.silent_sources.clone().unwrap_or_default(),
                    run_events: run_events.clone(),
                    config: WorkerConfig {
                        worker_id: format!("api-{}", std::process::id()),
                        runs_dir: config
                            .worker
                            .runs_dir
                            .clone()
                            .unwrap_or_else(|| Config::default_data_dir().join("runs")),
                        timeout: Duration::from_secs(config.worker.timeout_secs.unwrap_or(300)),
                        lease_secs: 30,
                        retry_delay_secs: config.worker.retry_delay_secs.unwrap_or(10) as i64,
                        deferred_retry_delay_secs: config
                            .worker
                            .deferred_retry_delay_secs
                            .unwrap_or(600)
                            as i64,
                    },
                });
                {
                    let direct_chat = direct_chat.clone();
                    tokio::spawn(async move { direct_chat.resume_pending().await });
                }
                let worker_store = store.clone();
                let worker_backends = backends.clone();
                let worker_run_events = run_events.clone();
                // 终态通知派发：QQ 模式由 bot 自带的 dispatcher 负责（要带 QQ 序号器），
                // 否则在 serve 里跑一份独立循环（原 notify 容器）。
                let notify_dispatcher: Option<NotifyDispatcher> = if qq || no_notify {
                    None
                } else {
                    match notify_channels(&config, store.clone(), None, None) {
                        Ok(channels) if !channels.is_empty() => Some(NotifyDispatcher {
                            store: store.clone(),
                            channels,
                            batch: 20,
                            interval: Duration::from_secs(2),
                            silent_sources: config
                                .notify
                                .silent_sources
                                .clone()
                                .unwrap_or_default(),
                            fanout: config.notify.fanout.clone().unwrap_or_default(),
                        }),
                        Ok(_) => {
                            eprintln!(
                                "[serve] 未配置通知渠道，跳过终态通知派发（--qq 或 [notify] 配置后启用）"
                            );
                            None
                        }
                        Err(error) => {
                            eprintln!("[serve] 通知渠道装配失败，跳过派发：{error:#}");
                            None
                        }
                    }
                };
                // QQ 网关（原 qq 容器）：装配失败只记日志，不拖垮 API。
                let qq_runtime = if qq {
                    match build_qq_runtime(&config, store.clone()) {
                        Ok(bot) => Some(bot),
                        Err(error) => {
                            eprintln!("[serve] QQ 网关装配失败，仅提供 API：{error:#}");
                            None
                        }
                    }
                } else {
                    None
                };
                let state = ru41::ingress::http::ApiState::with_default_backend(
                    store,
                    backends,
                    token,
                    config.agent.default_backend().to_owned(),
                )?
                .with_chat_session_backend({
                    let session =
                        ru41::bootstrap::agents::chat_backend(&config.agent, Some("pi".into()));
                    (session != "pi").then_some(session)
                })
                .with_todo_options(config.todo.options()?)
                .with_knowledge(knowledge)
                .with_calendar_cloud(calendar_cloud)
                .with_chaoxing_groups(chaoxing_groups)
                .with_messages(messages)
                .with_gateway(gateway)
                .with_db_path(store_config.1.clone())
                .with_run_events(run_events)
                .with_affairs(affairs)
                .with_engine_jobs(ru41::bootstrap::assembly::engine_registry(&config))
                .with_direct_chat(Some(direct_chat));
                // 后台任务执行器并入 serve：一个进程同时提供 API 与跑 agent 任务，
                // 省掉独立的 worker 容器。任务认领是数据库原子的，旧 worker 容器
                // 并存时也安全（回滚期间可两边同时跑）。
                let mut shutdown = shutdown_channel()?;
                if !no_worker {
                    let mut worker = Worker {
                        store: worker_store,
                        backends: worker_backends,
                        sanitizer: worker_sanitizer,
                        knowledge: worker_knowledge,
                        silent_sources: config.notify.silent_sources.clone().unwrap_or_default(),
                        run_events: worker_run_events,
                        config: WorkerConfig {
                            worker_id: format!("api-worker-{}", std::process::id()),
                            runs_dir: config
                                .worker
                                .runs_dir
                                .clone()
                                .unwrap_or_else(|| Config::default_data_dir().join("runs")),
                            timeout: Duration::from_secs(config.worker.timeout_secs.unwrap_or(300)),
                            lease_secs: 30,
                            retry_delay_secs: config.worker.retry_delay_secs.unwrap_or(10) as i64,
                            deferred_retry_delay_secs: config
                                .worker
                                .deferred_retry_delay_secs
                                .unwrap_or(600)
                                as i64,
                        },
                    };
                    let worker_shutdown = shutdown.clone();
                    tokio::spawn(async move {
                        eprintln!("[serve] 内置任务执行器已启动（--no-worker 可关闭）");
                        loop {
                            if *worker_shutdown.borrow() {
                                break;
                            }
                            match worker.run_once(worker_shutdown.clone()).await {
                                Ok(Some(report)) => {
                                    eprintln!(
                                        "[serve.worker] {}",
                                        serde_json::to_string(&report).unwrap_or_default()
                                    );
                                }
                                Ok(None) => {
                                    tokio::time::sleep(Duration::from_secs(1)).await;
                                }
                                Err(error) => {
                                    eprintln!("[serve.worker] run_once 失败：{error:#}");
                                    tokio::time::sleep(Duration::from_secs(5)).await;
                                }
                            }
                        }
                    });
                }
                if let Some(dispatcher) = notify_dispatcher {
                    let rx = shutdown.clone();
                    tokio::spawn(async move {
                        eprintln!("[serve] 终态通知派发已合并启动");
                        if let Err(error) = dispatcher.run_loop(rx).await {
                            eprintln!("[serve] 通知派发退出：{error:#}");
                        }
                    });
                }
                if let Some((bot, dispatcher)) = qq_runtime {
                    let rx = shutdown.clone();
                    tokio::spawn(async move {
                        eprintln!("[serve] QQ 网关已合并启动（后台）");
                        tokio::select! {
                            result = bot.run(rx.clone()) => {
                                if let Err(error) = result {
                                    eprintln!("[serve] QQ 网关退出：{error:#}");
                                }
                            }
                            result = dispatcher.run_loop(rx) => {
                                if let Err(error) = result {
                                    eprintln!("[serve] QQ 通知派发退出：{error:#}");
                                }
                            }
                        }
                    });
                }
                let listener = tokio::net::TcpListener::bind(listen).await?;
                axum::serve(listener, ru41::ingress::http::router(state))
                    .with_graceful_shutdown(async move {
                        let _ = shutdown.changed().await;
                    })
                    .await?;
                return Ok(());
            }
            #[cfg(not(feature = "http"))]
            {
                let _ = listen;
                anyhow::bail!(
                    "本二进制未编译 http feature；需要 `ru41 serve` 请用默认特性或 --features http 重编"
                );
            }
        }
        Command::Init { .. }
        | Command::Doctor { .. }
        | Command::Config { .. }
        | Command::Vault { .. }
        | Command::Notes { .. }
        | Command::Status
        | Command::Dump => {
            unreachable!("handled by cli_ops")
        }
        Command::Backends => {
            serde_json::to_value(registry(&config.agent, AgentOverrides::default())?.descriptors())?
        }
        Command::Worker {
            once,
            runs_dir,
            codex_bin,
            model,
            no_sanitize,
            timeout_secs,
        } => {
            // worker 是真正跑 Pi 的进程：网关启用时在 worker 内就地起一份，
            // 并把自动注册的 Pi 供应方指向它。这样 `[gateway] enable = true`
            // 就是完整接入，不要求 worker 能访问 serve 容器里的 127.0.0.1。
            let gateway = ru41::gateway_process::GatewayProcess::start(&config.gateway)
                .context("启动内嵌课程 AI 网关失败")?;
            let gateway_models = gateway
                .as_ref()
                .map(ru41::gateway_process::GatewayProcess::model_ids)
                .unwrap_or_default();
            let worker_store = open_store(&store_config)?;
            let backends = registry_with_gateway(
                &config.agent,
                gateway.as_ref().map(|_| &config.gateway),
                &gateway_models,
                AgentOverrides {
                    codex_bin,
                    codex_model: model,
                    app_store: Some(worker_store.clone()),
                    todo_options: Some(config.todo.options()?),
                },
            )?;
            let sanitize = if no_sanitize {
                false
            } else {
                config.worker.sanitize.unwrap_or(true)
            };
            let sanitizer: Arc<dyn Sanitizer> = if sanitize {
                Arc::new(RandomSanitizer::default())
            } else {
                Arc::new(NoopSanitizer)
            };
            let run_events = open_run_events_logged(&store_config).await;
            let mut worker = Worker {
                store: worker_store,
                backends: Arc::new(backends),
                sanitizer,
                // 知识库初始化失败（模型缓存损坏等）不拖垮 worker，降级为无注入。
                knowledge: knowledge_service(&config).unwrap_or_else(|error| {
                    eprintln!("[knowledge] disabled: {error:#}");
                    None
                }),
                silent_sources: config.notify.silent_sources.clone().unwrap_or_default(),
                run_events,
                config: WorkerConfig {
                    worker_id: format!("worker-{}", std::process::id()),
                    runs_dir: runs_dir
                        .or_else(|| config.worker.runs_dir.clone())
                        .unwrap_or_else(|| Config::default_data_dir().join("runs")),
                    timeout: Duration::from_secs(
                        timeout_secs.or(config.worker.timeout_secs).unwrap_or(300),
                    ),
                    lease_secs: 30,
                    // 瞬态重试基数：原来硬编码 10，改成可配。
                    retry_delay_secs: config.worker.retry_delay_secs.unwrap_or(10) as i64,
                    // 延后类（配额耗尽、跑太慢）的重投间隔：默认 10 分钟。
                    // 这类失败走独立预算，等更久才重来，不消耗瞬态预算。
                    deferred_retry_delay_secs: config
                        .worker
                        .deferred_retry_delay_secs
                        .unwrap_or(600) as i64,
                },
            };
            let receiver = shutdown_channel()?;
            loop {
                if *receiver.borrow() {
                    break;
                }
                let report = worker.run_once(receiver.clone()).await?;
                if let Some(report) = &report {
                    println!("{}", serde_json::to_string(report)?);
                } else if once {
                    println!("{{\"status\":\"idle\"}}");
                }
                if once {
                    break;
                }
                if report.is_none() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
            return Ok(());
        }
        Command::Qq { command } => match command {
            QqCommand::Run {
                credentials,
                backend,
                bind_secret,
            } => {
                // 聊天走带会话的底座变体（pi-session）：同一会话的多轮消息才能续接上下文；
                // 命令处理器仍用无会话的底座，插件的一次性任务不必落会话文件。
                let base_backend =
                    backend.unwrap_or_else(|| config.agent.default_backend().to_owned());
                let backend = ru41::bootstrap::agents::chat_backend(
                    &config.agent,
                    Some(base_backend.clone()),
                );
                let bind_secret = bind_secret.or_else(|| config.channel.qq.bind_secret.clone());
                let api = Arc::new(qq_api(&credentials, &config)?);
                let store = open_store(&store_config)?;
                let command_handlers = channel_command_handlers(&config, &base_backend)?;
                let image_consumers = qq_image_consumers(&config)?;
                // 回执与终态/进度通知共享序号器，同 msg_id 被动回复 seq 不撞车。
                let sequencer = Arc::new(ReplySequencer::default());
                let pricing = ru41::app::usage_report::Pricing::from_config(&config.pricing);
                let ingress: Arc<dyn ru41::ports::ingress::ChatIngress> = Arc::new(
                    ru41::app::chat_ingress::TaskIngress::new(store.clone(), backend),
                );
                let bot = Arc::new(QqBot {
                    api: api.clone(),
                    store: store.clone(),
                    ingress,
                    bind_secret,
                    command_handlers,
                    image_consumers,
                    sequencer: sequencer.clone(),
                    typing_sent_at: Mutex::new(HashMap::new()),
                    coalesce: Arc::new(Mutex::new(CoalesceState::default())),
                    pricing,
                });
                let channels = notify_channels(&config, store.clone(), Some(api), Some(sequencer))?;
                let dispatcher = NotifyDispatcher {
                    store,
                    channels,
                    batch: 20,
                    interval: Duration::from_secs(2),
                    silent_sources: config.notify.silent_sources.clone().unwrap_or_default(),
                    fanout: config.notify.fanout.clone().unwrap_or_default(),
                };
                let receiver = shutdown_channel()?;
                tokio::select! {
                    result = bot.run(receiver.clone()) => result?,
                    result = dispatcher.run_loop(receiver) => result?,
                }
                return Ok(());
            }
            QqCommand::Send {
                credentials,
                group_openid,
                user_openid,
                text,
                media,
                kind,
            } => {
                let api = qq_api(&credentials, &config)?;
                let value = match (group_openid, user_openid, media) {
                    (Some(group), None, media) => {
                        qq_send(&api, SendTarget::Group(&group), &text, media, kind).await?
                    }
                    (None, Some(user), media) => {
                        qq_send(&api, SendTarget::User(&user), &text, media, kind).await?
                    }
                    _ => anyhow::bail!("--group-openid 与 --user-openid 必须二选一"),
                };
                serde_json::to_value(value)?
            }
            QqCommand::Doctor { .. } | QqCommand::Onboard => unreachable!("handled by cli_ops"),
        },
        Command::Telegram { command } => match command {
            TelegramCommand::Send { chat_id, text } => {
                // 目标缺省用配置里的默认 chat（占位符 default 由通知器解析）。
                let target =
                    chat_id.unwrap_or_else(|| ru41::channels::telegram::DEFAULT_TARGET.to_owned());
                let notifier = default_notifier(&config, "telegram")?;
                notifier.send(&target, None, &text).await?;
                serde_json::json!({"ok": true, "channel": "telegram", "target": target})
            }
            TelegramCommand::Run {
                backend,
                bind_secret,
            } => {
                // 聊天走带会话的底座变体（pi-session）：同一会话的多轮消息才能续接上下文。
                let base_backend =
                    backend.unwrap_or_else(|| config.agent.default_backend().to_owned());
                let backend = ru41::bootstrap::agents::chat_backend(
                    &config.agent,
                    Some(base_backend.clone()),
                );
                let bind_secret = bind_secret.or_else(|| telegram_bind_secret(&config));
                let token = telegram_token(&config).context(
                    "telegram bot token required: RU41_TELEGRAM_BOT_TOKEN or channel.telegram.bot_token",
                )?;
                let api = Arc::new(telegram_api(&config, token));
                let store = open_store(&store_config)?;
                let command_handlers = channel_command_handlers(&config, &base_backend)?;
                let pricing = ru41::app::usage_report::Pricing::from_config(&config.pricing);
                let notifier = TelegramNotifier::new(
                    api.clone(),
                    config.channel.telegram.default_chat_id.clone(),
                );
                let ingress: Arc<dyn ru41::ports::ingress::ChatIngress> = Arc::new(
                    ru41::app::chat_ingress::TaskIngress::new(store.clone(), backend),
                );
                let bot = Arc::new(TelegramBot {
                    api,
                    notifier,
                    store: store.clone(),
                    ingress,
                    bind_secret,
                    command_handlers,
                    allowed_user_ids: telegram_allowed_user_ids(&config),
                    pricing,
                });
                let channels = notify_channels(&config, store.clone(), None, None)?;
                let dispatcher = NotifyDispatcher {
                    store,
                    channels,
                    batch: 20,
                    interval: Duration::from_secs(2),
                    silent_sources: config.notify.silent_sources.clone().unwrap_or_default(),
                    fanout: config.notify.fanout.clone().unwrap_or_default(),
                };
                let receiver = shutdown_channel()?;
                tokio::select! {
                    result = bot.run(receiver.clone()) => result?,
                    result = dispatcher.run_loop(receiver) => result?,
                }
                return Ok(());
            }
            TelegramCommand::Doctor => unreachable!("handled by cli_ops"),
        },
        Command::Affairs { command } => {
            let client = ru41::adapters::ehall::EhallClient::new(
                ru41::adapters::ehall::EhallConfig::from_config(&config)?,
            );
            match command {
                AffairsCommand::Users {
                    search,
                    page,
                    rows,
                    dept,
                    org_class,
                    all,
                    out,
                    local_search,
                } => {
                    if all {
                        let (total, mut users) = client.bpm_all_users(rows.max(1000)).await?;
                        if let Some(query) = local_search
                            .as_deref()
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                        {
                            let needle = query.to_lowercase();
                            users.retain(|user| {
                                user.name.to_lowercase().contains(&needle)
                                    || user.userid.to_lowercase().contains(&needle)
                                    || user.department.to_lowercase().contains(&needle)
                                    || user.job_title.to_lowercase().contains(&needle)
                            });
                        }
                        let value = serde_json::json!({
                            "total": total,
                            "returned": users.len(),
                            "users": users,
                        });
                        if let Some(path) = out {
                            std::fs::write(&path, serde_json::to_vec_pretty(&value)?)?;
                            serde_json::json!({
                                "total": total,
                                "returned": users.len(),
                                "out": path.display().to_string(),
                            })
                        } else {
                            value
                        }
                    } else {
                        let result = if let Some(folder) = dept.as_deref() {
                            client
                                .bpm_department_users(
                                    &org_class,
                                    folder,
                                    page,
                                    rows,
                                    search.as_deref(),
                                )
                                .await?
                        } else {
                            client.bpm_users(page, rows, search.as_deref()).await?
                        };
                        serde_json::json!({
                            "total": result.total,
                            "page": page,
                            "rows": rows,
                            "users": result.rows,
                        })
                    }
                }
                AffairsCommand::Org {
                    id,
                    org_class,
                    dtype,
                } => {
                    let parent = id.map(|id| ru41::adapters::bpm_directory::BpmOrgNode {
                        id,
                        text: String::new(),
                        org_class,
                        dtype,
                        state: "closed".to_owned(),
                        children: Vec::new(),
                    });
                    let nodes = client.bpm_org_nodes(parent.as_ref()).await?;
                    serde_json::json!({"count": nodes.len(), "nodes": nodes})
                }
            }
        }
        Command::Notify => {
            let store = open_store(&store_config)?;
            let channels = notify_channels(&config, store.clone(), None, None)?;
            anyhow::ensure!(
                !channels.is_empty(),
                "no notify channel configured (e.g. channel.feishu.webhook_url)"
            );
            let dispatcher = NotifyDispatcher {
                store,
                channels,
                batch: 20,
                interval: Duration::from_secs(2),
                silent_sources: config.notify.silent_sources.clone().unwrap_or_default(),
                fanout: config.notify.fanout.clone().unwrap_or_default(),
            };
            dispatcher.run_loop(shutdown_channel()?).await?;
            return Ok(());
        }
        Command::Tracker(_) => unreachable!("handled by tracker dispatch above"),
        Command::Task { command } => {
            let mut service = TaskService::new(open_store(&store_config)?);
            match command {
                TaskCommand::Add {
                    key,
                    prompt,
                    backend,
                    notify,
                } => {
                    let backend =
                        backend.unwrap_or_else(|| config.agent.default_backend().to_owned());
                    registry(&config.agent, AgentOverrides::default())?.get(&backend)?;
                    match notify {
                        false => {
                            serde_json::to_value(service.enqueue_for(&key, &prompt, &backend)?)?
                        }
                        true => {
                            let route = default_notify_route(&config)?.context(
                                "no default notify channel configured ([notify].channel)",
                            )?;
                            serde_json::to_value(
                                service.enqueue_with_notify(&key, &prompt, &backend, &route)?,
                            )?
                        }
                    }
                }
                TaskCommand::List { limit } => serde_json::to_value(service.list(limit)?)?,
                TaskCommand::Show { id } => serde_json::to_value(service.get(id)?)?,
                TaskCommand::Trace { id } => {
                    // 汇总最近一次尝试的底座事件：工具、技能包、改动文件、命令。
                    let attempts = service.attempts(id)?;
                    let mut summary = ru41::app::agent_trace::TraceSummary::default();
                    let mut scanned = 0usize;
                    for attempt in attempts.iter().rev() {
                        let Some(run_dir) = attempt.run_dir.as_deref() else {
                            continue;
                        };
                        let path = std::path::Path::new(run_dir).join("events.jsonl");
                        if !path.exists() {
                            continue;
                        }
                        summary = ru41::app::agent_trace::summarize_events(&path)?;
                        scanned += 1;
                        break;
                    }
                    serde_json::json!({
                        "task_id": id,
                        "attempts_scanned": scanned,
                        "tools": summary.tools,
                        "skills": summary.skills,
                        "changed_files": summary.changed_files,
                        "messages": summary.messages,
                        "commands": summary.commands,
                    })
                }
                TaskCommand::Cancel { id } => serde_json::to_value(service.cancel(id)?)?,
                TaskCommand::Retry { id } => serde_json::to_value(service.retry(id)?)?,
                TaskCommand::Attempts { id } => serde_json::to_value(service.attempts(id)?)?,
                TaskCommand::Usage { days, out } => {
                    let store = open_store(&store_config)?;
                    let now = ru41::util::now();
                    let since = now - i64::from(days) * 86_400;
                    let week = ru41::app::usage::overview(&store.usage_runs_since(since)?, days);
                    if let Some(path) = out {
                        let day =
                            ru41::app::usage::overview(&store.usage_runs_since(now - 86_400)?, 1);
                        let report = ru41::app::usage_report::render(
                            &week,
                            &day,
                            ru41::app::usage_report::Style::Doc,
                            &ru41::app::usage_report::Pricing::from_config(&config.pricing),
                        );
                        if let Some(parent) = std::path::Path::new(&path).parent() {
                            std::fs::create_dir_all(parent)?;
                        }
                        std::fs::write(&path, report)?;
                        serde_json::json!({ "written": path })
                    } else {
                        serde_json::json!({
                            "window_days": days,
                            "runs": week.runs,
                            "reported_runs": week.reported_runs,
                            "input_tokens": week.input_tokens,
                            "cached_input_tokens": week.cached_input_tokens,
                            "output_tokens": week.output_tokens,
                            "total_tokens": week.total_tokens,
                            "by_model": week.by_model,
                            "by_source": week.by_source,
                            "by_day": week.by_day,
                        })
                    }
                }
            }
        }
        Command::Todo { command } => {
            let options = config.todo.options()?;
            let service = TodoService::new(open_store(&store_config)?, options);
            let now = ru41::util::now();
            match command {
                TodoCommand::List { view, limit } => match view {
                    Some(view) => serde_json::to_value(service.list(
                        view.into_domain(),
                        now,
                        limit as usize,
                    )?)?,
                    None => serde_json::to_value(service.overview(now, limit as usize)?)?,
                },
                TodoCommand::Add {
                    title,
                    due,
                    remind,
                    labels,
                    priority,
                } => {
                    let due_at = due
                        .as_deref()
                        .map(|text| parse_due(text, now, &options))
                        .transpose()?;
                    let explicit_remind_at = remind
                        .as_deref()
                        .map(|text| parse_due(text, now, &options))
                        .transpose()?;
                    let remind_at = explicit_remind_at.or(due_at);
                    serde_json::to_value(service.add(
                        TodoInput {
                            title,
                            priority: priority.into_domain(),
                            labels,
                            due_at,
                            remind_at,
                            source: Some(ru41::domain::todo::TodoSource {
                                channel: "cli".into(),
                                source_id: None,
                            }),
                        },
                        now,
                    )?)?
                }
                TodoCommand::Done { id } => serde_json::to_value(service.complete(&id, now)?)?,
                TodoCommand::Postpone { id, until } => {
                    serde_json::to_value(service.postpone(&id, &until, now)?)?
                }
                TodoCommand::Cancel { id } => serde_json::to_value(service.cancel(&id, now)?)?,
                TodoCommand::Restore { id } => serde_json::to_value(service.restore(&id, now)?)?,
                TodoCommand::Remind {
                    once,
                    interval_secs,
                    channel,
                    target,
                } => {
                    if once {
                        let route = todo_notify_route(&config, channel, target)?;
                        // 主动推送投递器：主渠道 + fanout 渠道（提醒类消息也要双投）。
                        let deliverer = ru41::bootstrap::assembly::proactive_dispatcher(
                            &config,
                            service.store().clone(),
                        )?;
                        let report = ru41::app::todo::send_due_reminders(
                            &service, &deliverer, &route, options,
                        )
                        .await?;
                        // 本地日程提醒默认开启：学习通只是云端日程库，通知仍由 Ru41 发。
                        // 临时关闭：RU41_LOCAL_SCHEDULE_REMINDERS=0。
                        if ru41::app::schedule::local_schedule_reminders_enabled() {
                            let events = ScheduleService::new(service.store().clone(), options);
                            ru41::app::schedule::send_event_reminders(
                                &events, &deliverer, &route, options,
                            )
                            .await?;
                        }
                        println!("{}", serde_json::to_string_pretty(&report)?);
                    } else {
                        run_todo_remind_loop(&config, &service, interval_secs, channel, target)
                            .await?;
                    }
                    return Ok(());
                }
            }
        }
        // 凭据托管：逻辑在 app::secret::SecretService（CLI 与 Rust SDK 共用）。
        Command::Secret { command } => {
            let store = open_store(&store_config)?;
            let service = ru41::app::secret::SecretService::new(store);
            match command {
                SecretCommand::Exec { id, command } => {
                    let outcome = service.exec(&id, &command).await?;
                    print!("{}", outcome.stdout);
                    eprint!("{}", outcome.stderr);
                    std::process::exit(outcome.exit_code);
                }
                SecretCommand::Get { id, allow_plain } => {
                    // 明文会进模型上下文：默认拒绝，agent 应该用 secret exec。
                    if !allow_plain {
                        anyhow::bail!(
                            "拒绝直接输出明文：明文进上下文即视为泄露。请用 \
                             `ru41 secret exec --id {id} -- <命令>`（真值注入环境变量、输出掩码），\
                             人工确需读取再加 --allow-plain"
                        );
                    }
                    println!("{}", service.plaintext(&id)?);
                }
                SecretCommand::List => {
                    for entry in service.list()? {
                        println!("{}\t{}", entry.id, entry.label);
                    }
                }
                SecretCommand::Set { label, value } => {
                    println!("{}", service.set(&label, &value)?);
                }
                SecretCommand::Delete { id } => {
                    println!("deleted: {}", service.delete(&id)?);
                }
                SecretCommand::Unseal { text } => {
                    println!("{}", service.unseal(&text));
                }
                SecretCommand::Audit { limit } => {
                    for entry in service.audit(limit as usize)? {
                        let ids = entry.credential_ids.join(",");
                        println!("{}\t{}\t{}", entry.at, ids, entry.command);
                    }
                }
            }
            return Ok(());
        }
        Command::Event { command } => {
            let options = config.todo.options()?;
            let service = ScheduleService::new(open_store(&store_config)?, options);
            let cloud = CalendarCloudOptions::from_config(&config, options)?;
            let now = ru41::util::now();
            match command {
                EventCommand::Add {
                    when,
                    title,
                    location,
                } => {
                    let (starts_at, ends_at, recurrence) =
                        parse_event_when(&when, now, &options)
                            .with_context(|| format!("无法解析时间：{when}"))?;
                    let item = service.add(
                        EventInput {
                            title,
                            starts_at,
                            ends_at,
                            location,
                            recurrence,
                            source: Some(EventSource {
                                channel: "cli".into(),
                                source_id: None,
                            }),
                        },
                        now,
                    )?;
                    // 写入以学习通为准；本地缓存先落盘，确保提醒立即可见。
                    if let Some(cloud) = cloud {
                        let pushed = item.clone();
                        match tokio::task::spawn_blocking(move || {
                            cloud.service().push_event(&pushed, now)
                        })
                        .await
                        {
                            Ok(Ok(_)) => {}
                            Ok(Err(error)) => {
                                eprintln!("[calendar] 学习通日程写入失败（等镜像重试）: {error:#}")
                            }
                            Err(error) => eprintln!("[calendar] 学习通日程写入线程失败: {error}"),
                        }
                    }
                    serde_json::to_value(item)?
                }
                EventCommand::List { days } => {
                    let mut items = service.upcoming(now, days, 100)?;
                    let cache_store = service.store().clone();
                    if let Some(cloud) = cloud {
                        let end = now + days * 86_400;
                        match tokio::task::spawn_blocking(move || {
                            cloud.service().occurrences_between(now, end)
                        })
                        .await
                        {
                            Ok(Ok(remote)) => {
                                cache_cloud_occurrences(
                                    &cache_store,
                                    &remote,
                                    options.offset_seconds,
                                    now,
                                );
                                items = merge_occurrences(items, remote);
                            }
                            Ok(Err(error)) => {
                                eprintln!("[calendar] 读取学习通日程失败，回退本地缓存: {error:#}")
                            }
                            Err(error) => eprintln!("[calendar] 学习通日程读取线程失败: {error}"),
                        }
                    }
                    serde_json::to_value(items)?
                }
                EventCommand::Cancel { id } => {
                    let item = service.cancel(&id, now)?;
                    if let Some(cloud) = cloud {
                        let removed = item.clone();
                        match tokio::task::spawn_blocking(move || {
                            cloud.service().remove_event(&removed, now)
                        })
                        .await
                        {
                            Ok(Ok(_)) => {}
                            Ok(Err(error)) => {
                                eprintln!("[calendar] 学习通日程删除失败（等镜像重试）: {error:#}")
                            }
                            Err(error) => eprintln!("[calendar] 学习通日程删除线程失败: {error}"),
                        }
                    }
                    serde_json::to_value(item)?
                }
                EventCommand::Conflicts { when } => {
                    let (starts_at, ends_at, _) = parse_event_when(&when, now, &options)
                        .with_context(|| format!("无法解析时间：{when}"))?;
                    let mut items = service.conflicts(starts_at, ends_at, now)?;
                    let cache_store = service.store().clone();
                    if let Some(cloud) = cloud {
                        let scan_end = ends_at.max(now + 86_400);
                        match tokio::task::spawn_blocking(move || {
                            cloud.service().occurrences_between(starts_at, scan_end)
                        })
                        .await
                        {
                            Ok(Ok(remote)) => {
                                cache_cloud_occurrences(
                                    &cache_store,
                                    &remote,
                                    options.offset_seconds,
                                    now,
                                );
                                let remote = remote
                                    .into_iter()
                                    .filter(|occurrence| {
                                        occurrence.starts_at < ends_at
                                            && occurrence.ends_at > starts_at
                                    })
                                    .collect();
                                items = merge_occurrences(items, remote)
                                    .into_iter()
                                    .filter(|occurrence| {
                                        occurrence.starts_at < ends_at
                                            && occurrence.ends_at > starts_at
                                    })
                                    .collect();
                            }
                            Ok(Err(error)) => {
                                eprintln!("[calendar] 读取学习通日程失败，回退本地缓存: {error:#}")
                            }
                            Err(error) => eprintln!("[calendar] 学习通日程读取线程失败: {error}"),
                        }
                    }
                    serde_json::to_value(items)?
                }
            }
        }
        Command::Engine { command } => match command {
            EngineCommand::Run {
                jobs,
                once,
                concurrency,
                timeout_secs,
                interval_secs,
                no_jitter,
                max_runs,
                channel,
                target,
            } => {
                let store = open_store(&store_config)?;
                let specs = build_engine_jobs(
                    &config,
                    store.clone(),
                    &jobs,
                    &channel,
                    target.as_deref(),
                    interval_secs,
                )?;
                anyhow::ensure!(
                    !specs.is_empty(),
                    "没有可运行的任务（`ru41 engine list` 查看注册表；无插件时只有 notes）"
                );
                if !once {
                    eprintln!(
                        "[engine] 启动 {} 个任务，并发上限 {}，单轮超时 {}s（Ctrl-C 退出）",
                        specs.len(),
                        concurrency,
                        timeout_secs.unwrap_or(1_800)
                    );
                }
                let engine_config = EngineConfig {
                    concurrency,
                    timeout: Duration::from_secs(timeout_secs.unwrap_or(1_800)),
                    min_interval_secs: if max_runs.is_some() || once {
                        // 自检/单轮模式允许把间隔压到 1 秒，生产下限仍是 30 秒。
                        1
                    } else {
                        engine::MIN_INTERVAL_SECS
                    },
                    jitter: !no_jitter && !once,
                    once,
                    max_runs_per_job: max_runs,
                    force_due: false,
                    skip_if_finished_within_secs: None,
                };
                let report = engine::run(specs, store, engine_config, shutdown_channel()?).await?;
                let healthy = report.all_ok();
                println!("{}", serde_json::to_string_pretty(&report)?);
                if once && !healthy {
                    std::process::exit(1);
                }
                return Ok(());
            }
            EngineCommand::Status => {
                let store = open_store(&store_config)?;
                let jobs = scheduled_jobs(&config);
                let mut registered: Vec<(String, u64)> = jobs
                    .iter()
                    .map(|job| (job.name.clone(), job.interval_secs.unwrap_or(300)))
                    .collect();
                for (name, interval_secs) in ENGINE_BUILTIN_JOBS {
                    if !registered.iter().any(|(known, _)| known == name) {
                        registered.push(((*name).to_owned(), *interval_secs));
                    }
                }
                serde_json::to_value(engine::status(
                    store.as_ref(),
                    &registered,
                    engine::unix_now(),
                )?)?
            }
            EngineCommand::List => {
                let registered = scheduled_jobs(&config);
                let mut rows: Vec<serde_json::Value> = registered
                    .iter()
                    .map(|job| {
                        serde_json::json!({
                            "name": job.name,
                            "interval_secs": job.interval_secs,
                            "enabled": job.enabled,
                            "source": "registry",
                            "notes": job.notes,
                            "poll_command": job.poll_command,
                            "run_command": job.run_command,
                        })
                    })
                    .collect();
                // 宿主内建 job 不依赖插件注册表；插件没加载时也要看得见。
                for (name, interval_secs) in ENGINE_BUILTIN_JOBS {
                    if registered.iter().any(|job| job.name == *name) {
                        continue;
                    }
                    rows.push(serde_json::json!({
                        "name": name,
                        "interval_secs": interval_secs,
                        "enabled": true,
                        "source": "builtin",
                        "notes": "宿主内建；不需要插件",
                        "poll_command": null,
                        "run_command": format!("engine run --jobs {name}"),
                    }));
                }
                serde_json::json!({
                    "jobs": rows,
                    "hint": "`ru41 engine run --jobs a,b` 在同一个进程里跑这些任务；缺省跑全部 enabled",
                })
            }
        },
        // 已在读配置之前处理（见 handle_service）。
        Command::Service { .. } => unreachable!("service 命令在读配置前已处理"),
        #[cfg(feature = "mail")]
        Command::MailPassword { command } => match command {
            MailPasswordCommand::Run { dry_run, force } => {
                let store = open_store(&store_config)?;
                let service =
                    ru41::app::mail_password::MailPasswordService::from_config(&config, store)?;
                service
                    .run_once(ru41::app::mail_password::MailPasswordOptions { dry_run, force })
                    .await?
            }
        },
        #[cfg(not(feature = "mail"))]
        Command::MailPassword { .. } => {
            anyhow::bail!("当前构建未启用 mail feature，不支持邮箱密码自动维护")
        }
        Command::Schedule { command } => match command {
            ScheduleCommand::List => serde_json::to_value(scheduled_jobs(&config))?,
            ScheduleCommand::Run {
                job,
                interval_secs,
                channel,
                target,
            } => {
                let store = open_store(&store_config)?;
                if job == "todo-remind" {
                    let options = config.todo.options()?;
                    let service = TodoService::new(store, options);
                    run_todo_remind_loop(
                        &config,
                        &service,
                        interval_secs.unwrap_or(60),
                        channel,
                        target,
                    )
                    .await?;
                    return Ok(());
                }
                #[cfg(feature = "mail")]
                if job == "mail-password" {
                    let service =
                        ru41::app::mail_password::MailPasswordService::from_config(&config, store)?;
                    let interval = interval_secs
                        .map(Duration::from_secs)
                        .unwrap_or(Duration::from_secs(21600));
                    let job_runner = ru41::runtime::mail_password::MailPasswordJob::new(
                        service,
                        ru41::app::mail_password::MailPasswordOptions::default(),
                        interval.as_secs(),
                    );
                    ru41::ingress::schedule::run_periodic(
                        &job,
                        interval,
                        || ru41::ingress::schedule::PollJob::poll_json(&job_runner),
                        shutdown_channel()?,
                    )
                    .await?;
                    return Ok(());
                }
                let Some(tracker) = tracker_job(&config, store, &job)? else {
                    anyhow::bail!("unknown scheduled job: {job} (see `ru41 schedule list`)");
                };
                let interval = interval_secs
                    .map(Duration::from_secs)
                    .unwrap_or_else(|| tracker.job_interval());
                ru41::ingress::schedule::run_periodic(
                    &job,
                    interval,
                    || tracker.poll_json(),
                    shutdown_channel()?,
                )
                .await?;
                return Ok(());
            }
        },
        Command::Knowledge { command } => {
            let knowledge = build_knowledge(&config, &store_config.1)?;
            match command {
                KnowledgeCommand::Index { vault } => {
                    let vault = vault
                        .or_else(|| config.obsidian.vault_path.as_ref().map(PathBuf::from))
                        .context("vault path required: --vault 或 [obsidian].vault_path")?;
                    serde_json::to_value(
                        tokio::task::spawn_blocking(move || knowledge.index_vault(&vault))
                            .await??,
                    )?
                }
                KnowledgeCommand::Search { query, limit } => serde_json::to_value(
                    tokio::task::spawn_blocking(move || knowledge.search(&query, limit)).await??,
                )?,
            }
        }
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

/// 知识库服务：embedding 模型缓存与向量库都落在 state.db 旁边的衍生文件。
fn build_knowledge(
    config: &Config,
    state_db: &std::path::Path,
) -> Result<ru41::app::knowledge::KnowledgeService> {
    let (db, cache) = config.knowledge.resolved(state_db);
    let embedder = Arc::new(ru41::adapters::embedding::fastembed::FastembedEmbedder::new(cache)?);
    ru41::app::knowledge::KnowledgeService::new(embedder, db)
}

async fn run_tracker_periodic(
    name: &str,
    job: &dyn ru41::ingress::schedule::PollJob,
) -> Result<()> {
    ru41::ingress::schedule::run_periodic(
        name,
        job.job_interval(),
        || job.poll_json(),
        shutdown_channel()?,
    )
    .await
}

/// 引擎里不由插件注册表提供的任务：名字 + 缺省间隔。
/// 插件加载失败/未安装时，这些任务仍然可用（这也是「宿主原生能力」的一部分）。
const ENGINE_BUILTIN_JOBS: &[(&str, u64)] = &[("todo-remind", 60), ("mail-password", 21600)];

/// 引擎的任务清单：从注册表挑出要跑的任务，逐个实例化成可执行 runner。
///
/// runner 解析顺序：注册表 tracker（插件的 poll_json）→ 内建 `todo-remind`。
/// 都解析不到就跳过并告警——注册表里可能有只提供 CLI、没有轮询入口的条目。
fn build_engine_jobs(
    config: &Config,
    store: Arc<dyn ru41::ports::storage::TaskStore>,
    selected: &[String],
    channel: &str,
    target: Option<&str>,
    interval_override: Option<u64>,
) -> Result<Vec<JobSpec>> {
    let registered = scheduled_jobs(config);
    let mut specs = Vec::new();
    let mut names: Vec<String> = Vec::new();

    if selected.is_empty() {
        for job in &registered {
            if job.interval_secs.is_none() {
                // 没有轮询间隔 = 由外部 cron 驱动（如 notes 之外的 CLI 型任务），
                // 引擎只跑「自己会循环」的任务。
                eprintln!("[engine] 跳过 {}（注册表未声明轮询间隔）", job.name);
                continue;
            }
            if !job.enabled {
                eprintln!(
                    "[engine] 跳过 {}（未启用：{}）",
                    job.name,
                    job.notes.as_deref().unwrap_or("配置未就绪")
                );
                continue;
            }
            names.push(job.name.clone());
        }
    } else {
        for name in selected {
            match registered.iter().find(|job| &job.name == name) {
                Some(job) => {
                    if !job.enabled {
                        eprintln!(
                            "[engine] {name} 未标记为启用（{}），按显式指定强行尝试",
                            job.notes.as_deref().unwrap_or("配置未就绪")
                        );
                    }
                }
                // 插件没加载时注册表里没有它，但仍可能是宿主内建 job
                // （`todo-remind` 就属于这种）；能否实例化在下面判断。
                None => eprintln!("[engine] {name} 不在注册表里，尝试按内建 job 解析"),
            }
            names.push(name.clone());
        }
    }

    for name in names {
        let entry = registered.iter().find(|job| job.name == name);
        let interval_secs = interval_override
            .or_else(|| entry.and_then(|job| job.interval_secs))
            .or_else(|| {
                ENGINE_BUILTIN_JOBS
                    .iter()
                    .find(|(builtin, _)| *builtin == name)
                    .map(|(_, interval)| *interval)
            })
            .unwrap_or(300);
        // 单个 job 的配置/装配错误不能拖垮整个引擎（合并部署后一个坏配置
        // 会让共享进程起不来）。这里记成「每轮立即失败」的 runner：账本里
        // 如实标 error，其他任务照常调度。
        let runner =
            match engine_runner(config, store.clone(), &name, channel, target, interval_secs) {
                Ok(Some(runner)) => runner,
                Ok(None) => {
                    let message = if entry.is_none() {
                        format!("任务 {name} 不在注册表里（插件未加载或未安装？）")
                    } else {
                        format!("任务 {name} 没有可执行的轮询入口")
                    };
                    // 合并部署下「某个插件没加载」不该让整台机器停摆：记成每轮失败。
                    eprintln!("[engine] {message}，按每轮失败处理、不阻断其他任务");
                    engine::runner_fn(move || {
                        let message = message.clone();
                        async move { Err(anyhow::anyhow!("{message}")) }
                    })
                }
                Err(error) => {
                    let message = format!("{error:#}");
                    eprintln!(
                        "[engine] {name} 装配失败，按每轮失败处理、不阻断其他任务：{message}"
                    );
                    engine::runner_fn(move || {
                        let message = message.clone();
                        async move { Err(anyhow::anyhow!("{message}")) }
                    })
                }
            };
        specs.push(JobSpec::new(name, interval_secs, runner));
    }
    Ok(specs)
}

/// 单个任务的 runner：插件 tracker 优先，其次宿主内建 job。
fn engine_runner(
    config: &Config,
    store: Arc<dyn ru41::ports::storage::TaskStore>,
    name: &str,
    channel: &str,
    target: Option<&str>,
    interval_secs: u64,
) -> Result<Option<Arc<dyn engine::JobRunner>>> {
    if let Some(tracker) = tracker_job(config, store.clone(), name)? {
        return Ok(Some(Arc::new(ru41::ingress::schedule::PollJobRunner(
            tracker,
        ))));
    }
    if name == "todo-remind" {
        let options = config.todo.options()?;
        // 旧部署里 todo 容器用 `--target $RU41_TODO_NOTIFY_TARGET`；合并进 engine
        // 之后保持这个环境变量约定（显式 --target 优先）。
        let env_target = std::env::var("RU41_TODO_NOTIFY_TARGET")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let target = target.map(str::to_owned).or(env_target);
        let route = todo_notify_route(config, channel.to_owned(), target)?;
        let deliverer = Arc::new(ru41::bootstrap::assembly::proactive_dispatcher(
            config,
            store.clone(),
        )?);
        let service = TodoService::new(store, options);
        return Ok(Some(Arc::new(ru41::ingress::schedule::PollJobRunner(
            Box::new(TodoRemindJob::new(
                service,
                deliverer,
                route,
                options,
                interval_secs,
            )),
        ))));
    }
    if name == "mail-password" {
        #[cfg(feature = "mail")]
        {
            let service =
                ru41::app::mail_password::MailPasswordService::from_config(config, store.clone())?;
            return Ok(Some(Arc::new(ru41::ingress::schedule::PollJobRunner(
                Box::new(ru41::runtime::mail_password::MailPasswordJob::new(
                    service,
                    ru41::app::mail_password::MailPasswordOptions::default(),
                    interval_secs,
                )),
            ))));
        }
        #[cfg(not(feature = "mail"))]
        anyhow::bail!("当前构建未启用 mail feature，不支持 mail-password");
    }
    Ok(None)
}

/// serve 内嵌 QQ 网关所需的装配（与 `ru41 qq run` 同构，单测不触网）。
fn build_qq_runtime(
    config: &Config,
    store: Arc<dyn ru41::ports::storage::TaskStore>,
) -> Result<(Arc<QqBot>, NotifyDispatcher)> {
    let base_backend = config.agent.default_backend().to_owned();
    let backend = ru41::bootstrap::agents::chat_backend(&config.agent, Some(base_backend.clone()));
    // `ru41 qq run` 的凭证由 clap 从 env 读取；serve --qq 不走 clap，
    // 这里补同样的环境变量兜底，容器里换 serve 后行为不变。
    let env = |key: &str| std::env::var(key).ok().filter(|v| !v.trim().is_empty());
    let api = Arc::new(qq_api(
        &ru41::ingress::cli::QqCredentials {
            app_id: config
                .channel
                .qq
                .app_id
                .clone()
                .or_else(|| env("RU41_QQ_APP_ID")),
            app_secret: config
                .channel
                .qq
                .app_secret
                .clone()
                .or_else(|| env("RU41_QQ_APP_SECRET")),
        },
        config,
    )?);
    let command_handlers = channel_command_handlers(config, &base_backend)?;
    let image_consumers = qq_image_consumers(config)?;
    let sequencer = Arc::new(ReplySequencer::default());
    let pricing = ru41::app::usage_report::Pricing::from_config(&config.pricing);
    let ingress: Arc<dyn ru41::ports::ingress::ChatIngress> = Arc::new(
        ru41::app::chat_ingress::TaskIngress::new(store.clone(), backend),
    );
    let bot = Arc::new(QqBot {
        api: api.clone(),
        store: store.clone(),
        ingress,
        bind_secret: config
            .channel
            .qq
            .bind_secret
            .clone()
            .or_else(|| env("RU41_QQ_BIND_SECRET")),
        command_handlers,
        image_consumers,
        sequencer: sequencer.clone(),
        typing_sent_at: Mutex::new(HashMap::new()),
        coalesce: Arc::new(Mutex::new(CoalesceState::default())),
        pricing,
    });
    // QQ 模式的通知派发要带 QQ 序号器，保证被动回复 seq 不撞车。
    let channels = notify_channels(config, store.clone(), Some(api), Some(sequencer))?;
    let dispatcher = NotifyDispatcher {
        store,
        channels,
        batch: 20,
        interval: Duration::from_secs(2),
        silent_sources: config.notify.silent_sources.clone().unwrap_or_default(),
        fanout: config.notify.fanout.clone().unwrap_or_default(),
    };
    Ok((bot, dispatcher))
}

/// `ru41 service ...`：用户级服务安装/卸载/状态（不读配置、不加载插件）。
fn handle_service(command: &ServiceCommand) -> Result<serde_json::Value> {
    use ru41::app::service::{self, Roots, ServiceOptions, SystemRunner};
    let platform = service::current_platform()
        .context("当前平台不支持 service 安装（支持 Linux/macOS/Windows）")?;
    let roots = Roots::from_env()?;
    let runner = SystemRunner;
    let value = match command {
        ServiceCommand::Install {
            name,
            exe,
            config,
            db,
            jobs,
            args,
            workdir,
            no_start,
            dry_run,
        } => {
            let mut options = ServiceOptions::with_defaults(name.clone())?;
            if let Some(exe) = exe {
                options.exe = exe.clone();
            }
            options.config = config.clone();
            options.db = db.clone();
            options.jobs = jobs.clone();
            options.args = args
                .as_deref()
                .map(|raw| raw.split_whitespace().map(str::to_owned).collect())
                .unwrap_or_default();
            options.workdir = workdir.clone();
            options.start = !no_start;
            options.dry_run = *dry_run;
            serde_json::to_value(service::install(platform, &roots, &options, &runner)?)?
        }
        ServiceCommand::Uninstall { name, dry_run } => {
            let name = name.clone().unwrap_or_else(|| "ru41-engine".into());
            serde_json::to_value(service::uninstall(
                platform, &roots, &name, *dry_run, &runner,
            )?)?
        }
        ServiceCommand::Status { name } => {
            let name = name.clone().unwrap_or_else(|| "ru41-engine".into());
            serde_json::to_value(service::status(platform, &roots, &name, &runner)?)?
        }
    };
    Ok(value)
}

/// 附属追踪器的统一 CLI 执行：Poll 跑一轮并返回报告，Run 常驻至收到退出信号。
/// Run 分支在退出信号后已无事可做，直接以 0 退出，避免调用方把「正常关停」
/// 当成缺报告的错误（tracker_or_exit 只服务于 Poll 分支）。
async fn tracker_cli(
    name: &str,
    command: TrackerCommand,
    config: &Config,
    store_options: &ru41::bootstrap::store::StoreOptions,
) -> Result<Option<serde_json::Value>> {
    let job = tracker_job(config, open_store(store_options)?, name)?
        .with_context(|| format!("unknown tracker job: {name}"))?;
    match command {
        TrackerCommand::Poll => Ok(Some(job.poll_json().await?)),
        TrackerCommand::Run => {
            run_tracker_periodic(name, job.as_ref()).await?;
            std::process::exit(0);
        }
    }
}

/// Run 常驻至退出信号，没有可打印的报告；此时 main 直接结束。
fn tracker_or_exit(report: Option<serde_json::Value>) -> Result<serde_json::Value> {
    report.context("tracker run exited")
}

async fn run_todo_remind_loop(
    config: &Config,
    service: &TodoService,
    interval_secs: u64,
    channel: String,
    target: Option<String>,
) -> Result<()> {
    let options = config.todo.options()?;
    let route = todo_notify_route(config, channel, target)?;
    // 主动推送投递器：主渠道 + fanout 渠道（提醒类消息也要双投）。
    let deliverer =
        ru41::bootstrap::assembly::proactive_dispatcher(config, service.store().clone())?;

    // 启动补发：进程停机期间错过的课程提醒，合并成一条消息发出。
    // 本地日程提醒默认开启（学习通只是云端日程库）；临时关闭：RU41_LOCAL_SCHEDULE_REMINDERS=0。
    if ru41::app::schedule::local_schedule_reminders_enabled() {
        let events = ScheduleService::new(service.store().clone(), options);
        match ru41::app::schedule::send_missed_class_reminders(&events, &deliverer, &route, options)
            .await
        {
            Ok((count, sent)) if sent => {
                println!(
                    "{}",
                    serde_json::to_string(&serde_json::json!({"missed_classes": count}))?
                );
            }
            Ok(_) => {}
            Err(error) => eprintln!("[todo-remind] missed-class catch-up failed: {error:#}"),
        }
    }

    // 到点提醒循环：只发 todo 到点。课程提醒走独立的 class-remind 任务（schedule run class-remind）。
    let service_ref = service;
    let deliverer_ref = deliverer;
    ru41::ingress::schedule::run_periodic(
        "todo-remind",
        Duration::from_secs(interval_secs),
        move || {
            let service = service_ref;
            let deliverer = deliverer_ref.clone();
            let route = route.clone();
            async move {
                let todo_report =
                    ru41::app::todo::send_due_reminders(service, &deliverer, &route, options)
                        .await?;
                Ok(serde_json::json!({"todo": todo_report}))
            }
        },
        shutdown_channel()?,
    )
    .await
}

/// SIGINT/SIGTERM 触发的优雅关闭信号。
async fn open_run_events_logged(
    options: &ru41::bootstrap::store::StoreOptions,
) -> Option<std::sync::Arc<dyn ru41::ports::run_events::RunEventStore>> {
    let mut last_error = None;
    for attempt in 1..=5 {
        match open_run_events(options) {
            Ok(store) => return Some(store),
            Err(error) => {
                eprintln!("[stream] open_run_events failed (attempt {attempt}/5): {error:#}");
                last_error = Some(error);
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
    eprintln!(
        "[stream] run_events disabled; /tasks/{{id}}/stream will be 503: {:#}",
        last_error.expect("at least one attempt")
    );
    None
}

fn shutdown_channel() -> Result<watch::Receiver<bool>> {
    let (shutdown, receiver) = watch::channel(false);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! { r = tokio::signal::ctrl_c() => { r?; }, _ = terminate.recv() => {} }
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await?;
        let _ = shutdown.send(true);
        Ok::<_, std::io::Error>(())
    });
    Ok(receiver)
}

/// `qq send` 的目标端。
enum SendTarget<'a> {
    Group(&'a str),
    User(&'a str),
}

/// 文本或富媒体发送；媒体类型显式指定优先，否则按扩展名猜，猜不中按文件。
async fn qq_send(
    api: &ru41::channels::qq::api::QqApiClient,
    target: SendTarget<'_>,
    text: &str,
    media: Option<String>,
    kind: Option<String>,
) -> Result<serde_json::Value> {
    use ru41::ports::channel::{MediaKind, MediaRef};
    if let Some(source) = media {
        let kind = match kind.as_deref().map(str::to_lowercase).as_deref() {
            Some("image") => MediaKind::Image,
            Some("video") => MediaKind::Video,
            Some("voice") => MediaKind::Voice,
            Some("file") => MediaKind::File,
            Some(other) => anyhow::bail!("未知媒体类型 {other}（可选 image|video|voice|file）"),
            None => guess_media_kind(&source),
        };
        let media = MediaRef::new(kind, source);
        return Ok(match target {
            SendTarget::Group(group) => api.send_group_media(group, text, &media, None, 1).await?,
            SendTarget::User(user) => api.send_c2c_media(user, text, &media, None, 1).await?,
        });
    }
    anyhow::ensure!(!text.trim().is_empty(), "文本与 --media 至少给一样");
    Ok(match target {
        SendTarget::Group(group) => api.send_group_text(group, text, None, 1).await?,
        SendTarget::User(user) => api.send_c2c_text(user, text, None, 1).await?,
    })
}

fn guess_media_kind(source: &str) -> ru41::ports::channel::MediaKind {
    use ru41::ports::channel::MediaKind;
    let ext = source
        .rsplit(['/', '.'])
        .next()
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" => MediaKind::Image,
        "mp4" | "mov" | "avi" | "mkv" | "webm" => MediaKind::Video,
        "silk" | "amr" | "mp3" | "wav" | "m4a" | "ogg" => MediaKind::Voice,
        _ => MediaKind::File,
    }
}
