use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use serde::Deserialize;
use serde_json::{Value, json};

use ru41_zhs_brush::ai_course::{AiCourseRunner, get_ai_course_list};
use ru41_zhs_brush::cookies::StoredCookie;
use ru41_zhs_brush::events::{CourseEvent, Emitter, PauseFlag, StopHandle};
use ru41_zhs_brush::hike::{HikeRunner, get_hike_list};
use ru41_zhs_brush::session::ZhsSession;
use ru41_zhs_brush::zhidao::{ZhidaoRunner, get_zhidao_list};

#[derive(Parser, Debug)]
#[command(
    name = "ru41-zhs-brush",
    about = "智慧树刷课（纯 Rust 协议，复用 cookies.json）"
)]
struct Cli {
    /// Playwright storage_state cookies.json（sidecar 的 data/cookies.json）
    #[arg(long, default_value = "/app/data/cookies.json")]
    cookies: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 列出知到共享课
    List,
    /// 列出校内学分课（hike）
    HikeList,
    /// 列出 AI 智慧课程
    AiList,
    /// 刷课
    Brush {
        #[arg(value_enum)]
        kind: Kind,
        /// 课程 id：知到 = recruitAndCourseId；hike = courseId；AI = courseId
        #[arg(long)]
        id: String,
        /// AI 课必填：classId
        #[arg(long)]
        class_id: Option<String>,
        /// 倍速；0 = 平台默认（知到 1.5 / hike 1.25 / AI 1.0）
        #[arg(long, default_value_t = 0.0)]
        speed: f64,
        /// 单课时限（分钟），0 = 不限
        #[arg(long, default_value_t = 0)]
        limit_min: u64,
        /// 完成阈值（0.91 = 播到 91% 算完成）
        #[arg(long, default_value_t = 0.91)]
        end_thre: f64,
    },
}

#[derive(Copy, Clone, Debug, ValueEnum)]
enum Kind {
    Zhidao,
    Hike,
    Ai,
}

#[derive(Debug, Deserialize)]
struct PwCookie {
    name: String,
    value: String,
    #[serde(default)]
    domain: String,
    #[serde(default = "default_path")]
    path: String,
    #[serde(default)]
    secure: bool,
    #[serde(default)]
    expires: Option<f64>,
}

fn default_path() -> String {
    "/".into()
}

fn load_cookies(path: &PathBuf) -> Result<Vec<StoredCookie>> {
    let raw =
        std::fs::read(path).with_context(|| format!("读取 cookies 失败: {}", path.display()))?;
    let v: Value = serde_json::from_slice(&raw).context("cookies 不是合法 JSON")?;
    let arr = v
        .as_array()
        .cloned()
        .or_else(|| v.get("cookies").and_then(|c| c.as_array()).cloned())
        .context("cookies 结构不认识（期望数组或 {cookies:[...]}）")?;
    let mut out = Vec::new();
    for c in arr {
        let c: PwCookie = serde_json::from_value(c).context("cookie 字段不合法")?;
        if c.name.is_empty() || c.domain.is_empty() {
            continue;
        }
        let host_only = !c.domain.starts_with('.');
        out.push(StoredCookie {
            name: c.name,
            value: c.value,
            domain: c.domain.trim_start_matches('.').to_lowercase(),
            host_only,
            path: c.path,
            secure: c.secure,
            expires: c.expires.filter(|e| *e > 0.0).map(|e| e as i64),
        });
    }
    Ok(out)
}

fn emitter() -> Emitter {
    Emitter::new(Arc::new(|ev: CourseEvent| {
        println!(
            "{}",
            serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into())
        );
    }))
}

async fn open_session(cookies_path: &PathBuf) -> Result<Arc<ZhsSession>> {
    let cookies = load_cookies(cookies_path)?;
    let session = Arc::new(ZhsSession::new()?);
    session.import_cookies(json!(cookies))?;
    if !session.is_logged_in() {
        eprintln!("[warn] cookies 里没有可用的智慧树登录态（缺 CASLOGC/uuid），请求可能返回未登录");
    }
    Ok(session)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let session = open_session(&cli.cookies).await?;
    let emit = emitter();
    match cli.cmd {
        Cmd::List => {
            for (name, id) in get_zhidao_list(&session).await? {
                println!("{}", json!({"kind":"zhidao","name":name,"id":id}));
            }
        }
        Cmd::HikeList => {
            for (name, id) in get_hike_list(&session).await? {
                println!("{}", json!({"kind":"hike","name":name,"id":id}));
            }
        }
        Cmd::AiList => {
            for c in get_ai_course_list(&session).await? {
                println!("{c}");
            }
        }
        Cmd::Brush {
            kind,
            id,
            class_id,
            speed,
            limit_min,
            end_thre,
        } => {
            let stop = StopHandle::new();
            let pause = PauseFlag::new();
            let stop_token = stop.token();
            let pause_token = pause.token();
            tokio::spawn(async move {
                if tokio::signal::ctrl_c().await.is_ok() {
                    eprintln!("[stop] 收到 Ctrl-C，停止刷课");
                    stop.stop();
                }
            });
            match kind {
                Kind::Zhidao => {
                    let mut runner = ZhidaoRunner::new(
                        session,
                        speed,
                        end_thre,
                        limit_min,
                        stop_token,
                        pause_token,
                    );
                    runner.run_course(&id, &emit).await?;
                }
                Kind::Hike => {
                    let mut runner = HikeRunner::new(
                        session,
                        speed,
                        end_thre,
                        limit_min,
                        stop_token,
                        pause_token,
                    );
                    runner.run_course(&id, &emit).await?;
                }
                Kind::Ai => {
                    let class_id = class_id.context("AI 课程需要 --class-id")?;
                    let mut runner = AiCourseRunner::new(
                        session,
                        speed,
                        limit_min,
                        stop_token,
                        pause_token,
                        id,
                        class_id,
                    );
                    runner.run_course(&emit).await?;
                }
            }
        }
    }
    Ok(())
}
