//! Ru41 单进程静态客户端（M1：平台路径 + OS 凭据库）。
//!
//! 「去 Docker 化」的运行形态实样：一个普通可执行文件，插件在**编译期**
//! 以 rlib 编进来（`register_static`，不经 `dlopen`），调度用
//! `runtime::engine::run`，数据落本地 SQLite。
//!
//! 与容器部署的差异（M1 已落地）：
//! - 配置/数据默认走**平台目录**（`dirs`：XDG / Application Support / AppData），
//!   不再默认 `/etc/ru41` 与 `/data`；`$RU41_HOME` 仍可用于裸机部署；
//! - 凭据默认走 **OS 凭据库**（Keychain / Credential Manager / Secret Service /
//!   内核 keyutils），环境变量保留为显式覆盖与容器兼容；
//! - 无 daemon、无端口、无 `.so` 目录；平台自启/托盘是 `deploy/units/` 的事。
//!
//! ```bash
//! ru41-client --list
//! ru41-client --jobs obsidian,jobs,papers --once
//! ru41-client --status
//! printf '%s' "$S" | ru41-client credentials set RU41_ECARD_PASSWORD
//! ru41-client --credential RU41_ECARD_PASSWORD --jobs ecard --once
//! ```

mod credentials;
mod paths;

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use credentials::{CredentialStore, Source};
use ru41::runtime::engine::{self, EngineConfig, JobSpec};

/// 编译期编入的插件清单。加插件 = 这里加一行 + Cargo.toml 加一条 rlib 依赖，
/// 不需要插件目录、ABI 握手或 .so 热更。
static PLUGINS: &[&ru41::modules::ModuleDef] = &[
    &ru41_plugin_obsidian::DEF,
    &ru41_plugin_jobs::DEF,
    &ru41_plugin_events::DEF,
    &ru41_plugin_papers::DEF,
    &ru41_plugin_rss::DEF,
    &ru41_plugin_jwxt::DEF,
    &ru41_plugin_chaoxing::DEF,
    &ru41_plugin_zhihuishu::DEF,
    &ru41_plugin_homework::DEF,
    &ru41_plugin_ecard::DEF,
    &ru41_plugin_library::DEF,
    &ru41_plugin_competitions::DEF,
    &ru41_plugin_notices::DEF,
];

/// 客户端内建（非插件）任务：与宿主 `ru41 engine` 一致。
const BUILTIN_JOBS: &[(&str, u64)] = &[("todo-remind", 60)];

fn main() -> Result<()> {
    let args = Args::parse()?;
    if args.help {
        print_help();
        return Ok(());
    }

    // 静态注册必须在读配置之前：`scheduled_jobs()` 依赖注册表。
    let registered = ru41::plugins::register_static(PLUGINS);
    eprintln!(
        "[client] {registered} 个插件已静态编入（无 dlopen）：{}",
        PLUGINS
            .iter()
            .map(|def| def.name)
            .collect::<Vec<_>>()
            .join(", ")
    );

    // 布局与凭据：都在 runtime 启动前的单线程阶段完成。
    let roots = paths::Roots::from_env()?;
    let layout = paths::resolve(&roots, args.config.as_deref(), args.db.as_deref())?;
    if args.print_paths {
        println!("{}", serde_json::to_string_pretty(&layout.as_json())?);
        return Ok(());
    }
    eprintln!(
        "[client] 布局 {}",
        serde_json::to_string(&layout.as_json())?
    );

    let creds = CredentialStore::init();
    eprintln!(
        "[client] 凭据后端：{}（环境变量优先）",
        creds.backend().as_str()
    );

    if let Some(command) = &args.credentials {
        return run_credentials_command(command, &creds);
    }

    if !args.credential.is_empty() {
        let hydrated = creds.hydrate(&args.credential)?;
        for (name, source) in &hydrated {
            eprintln!(
                "[client] 凭据 {name} ← {}",
                match source {
                    Source::Env => "环境变量（已设置，不覆盖）",
                    Source::Keyring => "OS 凭据库（已注入环境）",
                }
            );
        }
    }
    // 自检用：要求这些环境变量在 hydration 之后必须存在（不打印值）。
    for name in &args.require_env {
        anyhow::ensure!(
            std::env::var_os(name).is_some_and(|v| !v.is_empty()),
            "环境变量 {name} 未设置（凭据库也没有该条目）"
        );
    }

    let config = load_config(&layout)?;
    eprintln!(
        "[client] 配置 {}",
        layout
            .config
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<默认>".into())
    );
    paths::ensure_data_dir(&layout)?;

    // `--serve`：进程内本地栈（回环 HTTP + 引擎），桌面客户端的单进程后端。
    // 它自己建 runtime，所以必须在下面这个 runtime 之前返回。
    if args.serve {
        return run_local_server(args, config, layout.db);
    }

    // hydrate 已完成；从这里开始是多线程 runtime。
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    runtime.block_on(run(args, config, layout.db, creds.backend().as_str()))
}

async fn run(
    args: Args,
    config: ru41::bootstrap::config::Config,
    db: PathBuf,
    credential_backend: &'static str,
) -> Result<()> {
    let store_config =
        ru41::bootstrap::store::resolve(Some("sqlite".to_owned()), Some(db.clone()), None, &config);
    let store = ru41::bootstrap::store::open_store(&store_config)?;

    if args.status {
        let mut registered: Vec<(String, u64)> = ru41::bootstrap::assembly::scheduled_jobs(&config)
            .into_iter()
            .map(|job| (job.name, job.interval_secs.unwrap_or(300)))
            .collect();
        for (name, interval) in BUILTIN_JOBS {
            if !registered.iter().any(|(known, _)| known == name) {
                registered.push(((*name).to_owned(), *interval));
            }
        }
        let rows = engine::status(store.as_ref(), &registered, engine::unix_now())?;
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }

    if args.list {
        let jobs: Vec<serde_json::Value> = ru41::bootstrap::assembly::scheduled_jobs(&config)
            .into_iter()
            .map(|job| {
                serde_json::json!({
                    "name": job.name,
                    "interval_secs": job.interval_secs,
                    "enabled": job.enabled,
                    "notes": job.notes,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&jobs)?);
        return Ok(());
    }

    if let Some(prompt) = args.chat.clone() {
        return run_chat(&config, store, &args, prompt, &db).await;
    }

    // 插件 tracker 内部会构造 `reqwest::blocking::Client`，**不能在 tokio runtime 里**
    // 建（会 panic）。放到普通线程上装配，和 `ru41 serve` 的阻塞服务同一口径。
    let specs = std::thread::scope(|scope| {
        let store = store.clone();
        let jobs = args.jobs.clone();
        scope
            .spawn(move || build_jobs(&config, store, &jobs, args.interval_secs))
            .join()
            .expect("装配任务线程失败")
    })?;
    anyhow::ensure!(
        !specs.is_empty(),
        "没有可运行的任务：用 --list 查看注册表，用 --jobs a,b 显式指定"
    );

    let engine_config = EngineConfig {
        concurrency: args.concurrency,
        timeout: Duration::from_secs(args.timeout_secs),
        min_interval_secs: if args.once {
            1
        } else {
            engine::MIN_INTERVAL_SECS
        },
        jitter: !args.no_jitter && !args.once,
        once: args.once,
        max_runs_per_job: args.max_runs,
        force_due: false,
        skip_if_finished_within_secs: None,
    };
    eprintln!(
        "[client] 启动 {} 个任务（once={}，并发 {}，超时 {}s，凭据 {}）",
        specs.len(),
        args.once,
        args.concurrency,
        args.timeout_secs,
        credential_backend
    );

    let report = engine::run(specs, store, engine_config, shutdown_channel()?).await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    if args.once && !report.all_ok() {
        std::process::exit(1);
    }
    Ok(())
}

/// 在客户端进程内跑一条 Agent 任务：入库 → DirectChat 认领执行 → 打印终态。
///
/// 全程不经过 HTTP、不经过服务器：底座（goose/pi/codex）由客户端自己拉起，
/// 直连上游模型端点，和 codex 在本地跑是一个道理。
async fn run_chat(
    config: &ru41::bootstrap::config::Config,
    store: std::sync::Arc<dyn ru41::ports::storage::TaskStore>,
    args: &Args,
    prompt: String,
    db: &PathBuf,
) -> Result<()> {
    let backend = args
        .backend
        .clone()
        .unwrap_or_else(|| config.agent.default_backend().to_owned());
    let key = format!(
        "client:chat:{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis()
    );
    eprintln!("[client] chat backend={backend} key={key}");

    let enqueued = store.enqueue_for(
        &key,
        &prompt,
        &backend,
        ru41::domain::RunContract::AnalysisV1,
    )?;
    let task_id = enqueued.task.id;

    let backends = std::sync::Arc::new(ru41::bootstrap::agents::registry(
        &config.agent,
        ru41::bootstrap::agents::AgentOverrides {
            app_store: Some(store.clone()),
            todo_options: Some(config.todo.options()?),
            ..Default::default()
        },
    )?);
    let runs_dir = db.with_file_name("runs");
    std::fs::create_dir_all(&runs_dir)?;
    let chat = ru41::runtime::worker::DirectChat {
        store: store.clone(),
        backends,
        sanitizer: std::sync::Arc::new(ru41::privacy::NoopSanitizer),
        knowledge: None,
        silent_sources: Vec::new(),
        run_events: None,
        config: ru41::runtime::worker::WorkerConfig {
            worker_id: format!("client-{}", std::process::id()),
            runs_dir,
            timeout: Duration::from_secs(args.timeout_secs),
            lease_secs: 120,
            retry_delay_secs: 30,
            deferred_retry_delay_secs: 600,
        },
    };
    chat.run_task(task_id).await?;

    let task = store.get(task_id)?.context("任务不见了")?;
    let summary = task
        .result
        .as_ref()
        .map(|result| result.summary.clone())
        .unwrap_or_default();
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "task_id": task_id,
            "status": task.status,
            "summary": summary,
            "error": task.last_error,
        }))?
    );
    Ok(())
}

/// 桌面客户端的单进程后端：同进程里跑 API + 引擎，前台等待 Ctrl-C。
fn run_local_server(
    args: Args,
    config: ru41::bootstrap::config::Config,
    db: PathBuf,
) -> Result<()> {
    let store_options =
        ru41::bootstrap::store::resolve(Some("sqlite".to_owned()), Some(db), None, &config);
    let store = ru41::bootstrap::store::open_store(&store_options)?;
    let mut options = ru41::runtime::local::LocalOptions::new(config, store, store_options);
    options.engine = !args.no_engine;
    options.port = args.port;
    options.token = args
        .token
        .clone()
        .or_else(|| std::env::var("RU41_API_TOKEN").ok())
        .filter(|token| !token.trim().is_empty());
    options.jobs = args.jobs.clone();
    options.interval_override = args.interval_secs;
    options.concurrency = args.concurrency;
    options.timeout_secs = args.timeout_secs;

    let stack = ru41::runtime::local::start(options)?;
    // 只打印连接信息（前端要用）：令牌是本次随机的，只进 stdout。
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "base_url": stack.base_url,
            "token": stack.token,
            "port": stack.port,
            "jobs": stack.jobs,
            "pid": std::process::id(),
        }))?
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(tokio::signal::ctrl_c())?;
    eprintln!("[client] 收到 Ctrl-C，停止本地栈");
    stack.stop();
    Ok(())
}

fn load_config(layout: &paths::ClientPaths) -> Result<ru41::bootstrap::config::Config> {
    let cwd = std::env::current_dir()?;
    let home = dirs::home_dir();
    match &layout.config {
        Some(path) => Ok(ru41::bootstrap::config::Config::load_from_with_plugin_root(
            Some(path),
            &cwd,
            home.as_deref(),
            Some(&layout.plugin_root),
        )?
        .0),
        None => {
            let mut config = ru41::bootstrap::config::Config::default();
            config.load_plugin_config_root(&layout.plugin_root)?;
            Ok(config)
        }
    }
}

fn run_credentials_command(command: &CredentialsCommand, creds: &CredentialStore) -> Result<()> {
    match command {
        CredentialsCommand::Status => {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "backend": creds.backend().as_str(),
                    "available": creds.available(),
                    "precedence": ["env", "keyring"],
                    "service": "ru41-client",
                }))?
            );
        }
        CredentialsCommand::Check(name) => {
            let resolved = creds.resolve(name).with_context(|| {
                format!(
                    "{name} 在环境变量和凭据库（{}）里都没有",
                    creds.backend().as_str()
                )
            })?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "name": resolved.name,
                    "source": resolved.source,
                    "backend": creds.backend().as_str(),
                    "value": "<hidden>",
                }))?
            );
        }
        CredentialsCommand::Set(name) => {
            let value = read_secret_from_stdin()?;
            creds.keyring_set(name, &value)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "name": name,
                    "stored": true,
                    "backend": creds.backend().as_str(),
                }))?
            );
        }
        CredentialsCommand::Delete(name) => {
            let removed = creds.keyring_delete(name)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "name": name,
                    "removed": removed,
                    "backend": creds.backend().as_str(),
                }))?
            );
        }
    }
    Ok(())
}

/// 值是秘密：只从 stdin 读，不进 argv / shell history。
fn read_secret_from_stdin() -> Result<String> {
    use std::io::Read;
    let mut value = String::new();
    std::io::stdin().read_to_string(&mut value)?;
    let value = value.trim_end_matches(['\n', '\r']).to_owned();
    anyhow::ensure!(!value.is_empty(), "stdin 没有内容（值不能为空）");
    Ok(value)
}

fn build_jobs(
    config: &ru41::bootstrap::config::Config,
    store: std::sync::Arc<dyn ru41::ports::storage::TaskStore>,
    selected: &[String],
    interval_override: Option<u64>,
) -> Result<Vec<JobSpec>> {
    use ru41::ingress::schedule::PollJobRunner;

    let registry = ru41::bootstrap::assembly::scheduled_jobs(config);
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
            .or_else(|| {
                BUILTIN_JOBS
                    .iter()
                    .find(|(builtin, _)| *builtin == name)
                    .map(|(_, interval)| *interval)
            })
            .unwrap_or(300);
        let Some(tracker) = ru41::bootstrap::assembly::tracker_job(config, store.clone(), &name)?
        else {
            anyhow::bail!(
                "任务 {name} 没有轮询入口（静态客户端还没为它编入插件）——检查 PLUGINS 清单"
            );
        };
        specs.push(JobSpec::new(
            name,
            interval,
            std::sync::Arc::new(PollJobRunner(tracker)),
        ));
    }
    Ok(specs)
}

fn shutdown_channel() -> Result<tokio::sync::watch::Receiver<bool>> {
    let (sender, receiver) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::select! {
                result = tokio::signal::ctrl_c() => { result?; }
                _ = terminate.recv() => {}
            }
        }
        #[cfg(not(unix))]
        tokio::signal::ctrl_c().await?;
        let _ = sender.send(true);
        Ok::<_, std::io::Error>(())
    });
    Ok(receiver)
}

#[derive(Debug)]
enum CredentialsCommand {
    Status,
    Check(String),
    Set(String),
    Delete(String),
}

#[derive(Debug, Default)]
struct Args {
    config: Option<PathBuf>,
    db: Option<PathBuf>,
    jobs: Vec<String>,
    once: bool,
    max_runs: Option<u64>,
    concurrency: usize,
    timeout_secs: u64,
    interval_secs: Option<u64>,
    no_jitter: bool,
    list: bool,
    status: bool,
    help: bool,
    print_paths: bool,
    credential: Vec<String>,
    require_env: Vec<String>,
    credentials: Option<CredentialsCommand>,
    /// 进程内跑一条 Agent 对话（不经过 HTTP / 服务器 worker）。
    chat: Option<String>,
    /// 指定底座（缺省用配置里的 `[agent].default_backend`）。
    backend: Option<String>,
    /// 进程内起本地栈（回环 HTTP + 引擎），供桌面前端直连。
    serve: bool,
    /// `--serve` 的监听端口（默认 4141，与 `ru41 serve` 一致）。
    port: u16,
    /// `--serve` 的固定令牌；缺省读 `RU41_API_TOKEN`，再缺省随机生成。
    token: Option<String>,
    /// `--serve` 时不跑调度（只提供 API）。
    no_engine: bool,
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = Self {
            concurrency: 4,
            timeout_secs: 1_800,
            port: 4141,
            ..Self::default()
        };
        let mut raw = std::env::args().skip(1).peekable();
        while let Some(arg) = raw.next() {
            let mut value = |name: &str| -> Result<String> {
                raw.next().with_context(|| format!("{name} 需要一个参数值"))
            };
            match arg.as_str() {
                "--config" | "-c" => args.config = Some(PathBuf::from(value("--config")?)),
                "--db" => args.db = Some(PathBuf::from(value("--db")?)),
                "--jobs" | "-j" => {
                    let raw = value("--jobs")?;
                    args.jobs.extend(split_list(&raw));
                }
                "--credential" => args.credential.push(value("--credential")?),
                "--require-env" => args.require_env.push(value("--require-env")?),
                "--once" => args.once = true,
                "--watch" => args.once = false,
                "--max-runs" => args.max_runs = Some(value("--max-runs")?.parse()?),
                "--concurrency" => args.concurrency = value("--concurrency")?.parse()?,
                "--timeout-secs" => args.timeout_secs = value("--timeout-secs")?.parse()?,
                "--interval-secs" => args.interval_secs = Some(value("--interval-secs")?.parse()?),
                "--no-jitter" => args.no_jitter = true,
                "--list" => args.list = true,
                "--status" => args.status = true,
                "--print-paths" => args.print_paths = true,
                "--chat" => args.chat = Some(value("--chat")?),
                "--backend" => args.backend = Some(value("--backend")?),
                "--serve" => args.serve = true,
                "--port" => args.port = value("--port")?.parse()?,
                "--token" => args.token = Some(value("--token")?),
                "--no-engine" => args.no_engine = true,
                "--help" | "-h" => args.help = true,
                "credentials" => {
                    args.credentials = Some(parse_credentials(&mut raw)?);
                }
                other => anyhow::bail!("未知参数 {other}（--help 查看用法）"),
            }
        }
        Ok(args)
    }
}

fn parse_credentials(raw: &mut impl Iterator<Item = String>) -> Result<CredentialsCommand> {
    let action = raw
        .next()
        .context("用法：credentials status|set|check|delete [NAME]")?;
    let mut name = || -> Result<String> {
        raw.next()
            .context("credentials 子命令需要 NAME（环境变量名）")
    };
    Ok(match action.as_str() {
        "status" => CredentialsCommand::Status,
        "check" => CredentialsCommand::Check(name()?),
        "set" => CredentialsCommand::Set(name()?),
        "delete" => CredentialsCommand::Delete(name()?),
        other => anyhow::bail!("未知 credentials 子命令 {other}"),
    })
}

fn split_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

fn print_help() {
    println!(
        "ru41-client — 单进程静态客户端（插件编译期内编，无 Docker / 无 dlopen / 无 HTTP）\n\n\
         用法：ru41-client [--config PATH] [--db PATH] [选项]\n\
               ru41-client credentials status|set NAME|check NAME|delete NAME\n\n\
         选项：\n\
           --jobs a,b          要运行的任务（缺省 = 注册表里全部 enabled）\n\
           --once              每个任务跑一轮后退出（默认是常驻 --watch）\n\
           --max-runs N        每个任务跑 N 轮后退出（自检用）\n\
           --concurrency N     同时执行的任务上限（默认 4）\n\
           --timeout-secs N    单轮超时（默认 1800）\n\
           --interval-secs N   覆盖轮询间隔（调试用）\n\
           --no-jitter         关闭首次运行抖动\n\
           --credential NAME   启动前从 OS 凭据库把 NAME 注入环境（环境变量优先）\n\
           --require-env NAME  hydration 之后断言该环境变量存在（不打印值）\n\
           --list              列出注册表里的任务\n\
           --status            打印调度账本（上次/下次/成败）\n\
           --print-paths       打印解析出的配置/数据/数据库路径后退出\n\
           --help              本帮助\n\n\
         配置查找顺序：--config → $RU41_CONFIG → $RU41_HOME/ru41.toml →\n\
           <config_dir>/ru41/ru41.toml → <config_dir>/ru41/config.toml → ./ru41.toml\n\
         数据目录：$RU41_HOME/data → <data_dir>/ru41（dirs 平台目录）"
    );
}
