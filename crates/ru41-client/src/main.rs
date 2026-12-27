//! Ru41 单进程静态客户端。
//!
//! 这是「去 Docker 化」的运行形态实样：一个普通可执行文件，插件在**编译期**
//! 以 rlib 编进来（`register_static`，不经 `dlopen`），调度用
//! `runtime::engine::run`，数据落本地 SQLite。
//!
//! 无 daemon、无端口、无 `.so` 目录、无环境变量凭据要求。桌面托盘 / systemd /
//! launchd / 计划任务只是外面那层监督（见 `deploy/units/`），与本程序无关。
//!
//! ```bash
//! ru41-client --config ./ru41.toml --db ./state.db --list
//! ru41-client --config ./ru41.toml --db ./state.db --jobs obsidian --once
//! ru41-client --config ./ru41.toml --db ./state.db --status
//! ```

use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use ru41::runtime::engine::{self, EngineConfig, JobSpec};

/// 编译期编入的插件清单。加插件 = 这里加一行 + Cargo.toml 加一条 rlib 依赖，
/// 不需要插件目录、ABI 握手或 .so 热更。
static PLUGINS: &[&ru41::modules::ModuleDef] = &[
    &ru41_plugin_obsidian::DEF,
    &ru41_plugin_jobs::DEF,
    &ru41_plugin_events::DEF,
];

/// 客户端内建（非插件）任务：与宿主 `ru41 engine` 一致。
const BUILTIN_JOBS: &[(&str, u64)] = &[("todo-remind", 60)];

#[tokio::main]
async fn main() -> Result<()> {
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

    let (config, config_path) = ru41::bootstrap::config::Config::load(args.config.as_deref())?;
    eprintln!(
        "[client] 配置 {}",
        config_path
            .as_deref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<none>".into())
    );

    let store_config =
        ru41::bootstrap::store::resolve(Some("sqlite".to_owned()), args.db.clone(), None, &config);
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

    let specs = build_jobs(&config, store.clone(), &args.jobs, args.interval_secs)?;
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
    };
    eprintln!(
        "[client] 启动 {} 个任务（once={}，并发 {}，超时 {}s）",
        specs.len(),
        args.once,
        args.concurrency,
        args.timeout_secs
    );

    let report = engine::run(specs, store, engine_config, shutdown_channel()?).await?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    if args.once && !report.all_ok() {
        std::process::exit(1);
    }
    Ok(())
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
}

impl Args {
    fn parse() -> Result<Self> {
        let mut args = Self {
            concurrency: 4,
            timeout_secs: 1_800,
            ..Self::default()
        };
        let mut raw = std::env::args().skip(1);
        while let Some(arg) = raw.next() {
            let mut value = |name: &str| -> Result<String> {
                raw.next().with_context(|| format!("{name} 需要一个参数值"))
            };
            match arg.as_str() {
                "--config" | "-c" => args.config = Some(PathBuf::from(value("--config")?)),
                "--db" => args.db = Some(PathBuf::from(value("--db")?)),
                "--jobs" | "-j" => {
                    let raw = value("--jobs")?;
                    args.jobs.extend(
                        raw.split(',')
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(str::to_owned),
                    );
                }
                "--once" => args.once = true,
                "--watch" => args.once = false,
                "--max-runs" => args.max_runs = Some(value("--max-runs")?.parse()?),
                "--concurrency" => args.concurrency = value("--concurrency")?.parse()?,
                "--timeout-secs" => args.timeout_secs = value("--timeout-secs")?.parse()?,
                "--interval-secs" => args.interval_secs = Some(value("--interval-secs")?.parse()?),
                "--no-jitter" => args.no_jitter = true,
                "--list" => args.list = true,
                "--status" => args.status = true,
                "--help" | "-h" => args.help = true,
                other => anyhow::bail!("未知参数 {other}（--help 查看用法）"),
            }
        }
        Ok(args)
    }
}

fn print_help() {
    println!(
        "ru41-client — 单进程静态客户端（插件编译期内编，无 Docker / 无 dlopen / 无 HTTP）\n\n\
         用法：ru41-client [--config PATH] [--db PATH] [选项]\n\n\
         选项：\n\
           --jobs a,b          要运行的任务（缺省 = 注册表里全部 enabled）\n\
           --once              每个任务跑一轮后退出（默认是常驻 --watch）\n\
           --max-runs N        每个任务跑 N 轮后退出（自检用）\n\
           --concurrency N     同时执行的任务上限（默认 4）\n\
           --timeout-secs N    单轮超时（默认 1800）\n\
           --interval-secs N   覆盖轮询间隔（调试用）\n\
           --no-jitter         关闭首次运行抖动\n\
           --list              列出注册表里的任务\n\
           --status            打印调度账本（上次/下次/成败）\n\
           --help              本帮助"
    );
}
