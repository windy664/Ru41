use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};
use zhihuishu_sidecar::collector::{self, CollectArgs};
use zhihuishu_sidecar::login::{self, LoginArgs};
use zhihuishu_sidecar::plan_targets::{self, PlanTargetsArgs};
use zhihuishu_sidecar::serve;

#[derive(Parser, Debug)]
#[command(
    name = "zhihuishu-sidecar",
    about = "智慧树 sidecar（纯 Rust HTTP + CDP 采集）"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 常驻 HTTP 服务（/health /status /brush /targets/refresh）
    Serve(ServeArgs),
    /// 作业采集器（单轮，写 report.json）
    Collect(CollectArgs),
    /// 生成刷课目标（写 config.ini [course-url] 与 targets.json）
    PlanTargets(PlanTargetsArgs),
    /// 登录态维护（先验活，失效才走 zhs-sso-browser）
    Login(LoginArgs),
}

#[derive(Args, Debug, Clone)]
struct ServeArgs {
    #[arg(long, default_value = "0.0.0.0")]
    host: String,
    #[arg(long, default_value_t = 9100)]
    port: u16,
    /// sidecar 数据根（report.json / cookies.json / targets.json / brush_log.json）
    #[arg(long, env = "SIDECAR_DATA", default_value = "/app/data")]
    data_dir: PathBuf,
    /// 刷课 Rust CLI
    #[arg(
        long,
        env = "RU41_ZHS_BRUSH_BIN",
        default_value = "/scripts/ru41-zhs-brush"
    )]
    brush_bin: PathBuf,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let result = match cli.cmd {
        Cmd::Serve(args) => serve::run(&args.host, args.port, args.data_dir, args.brush_bin).await,
        Cmd::Collect(args) => collector::run(args).await,
        Cmd::PlanTargets(args) => plan_targets::run(args),
        Cmd::Login(args) => login::run(args).await,
    };
    if let Err(err) = result {
        eprintln!("{err:#}");
        std::process::exit(1);
    }
}
