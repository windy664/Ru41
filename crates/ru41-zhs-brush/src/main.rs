use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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
    /// 从 targets.json 批量刷课（sidecar /brush 使用）
    BrushTargets {
        /// targets.json 路径
        #[arg(long, default_value = "/app/data/targets.json")]
        targets: PathBuf,
        /// brush_log.json 输出路径
        #[arg(long, default_value = "/app/data/brush_log.json")]
        log: PathBuf,
        /// 整轮预算（分钟），0 = 不限
        #[arg(long, default_value_t = 120)]
        total_minutes: u64,
        /// 最多刷几门（0 = 全部）
        #[arg(long, default_value_t = 0)]
        max_courses: usize,
        /// 单课预算（分钟），0 = 默认 30
        #[arg(long, default_value_t = 0)]
        limit_min: u64,
    },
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

fn load_cookies(path: &Path) -> Result<Vec<StoredCookie>> {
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

async fn open_session(cookies_path: &Path) -> Result<Arc<ZhsSession>> {
    let cookies = load_cookies(cookies_path)?;
    let session = Arc::new(ZhsSession::new()?);
    session.import_cookies(json!(cookies))?;
    if !session.is_logged_in() {
        eprintln!("[warn] cookies 里没有可用的智慧树登录态（缺 CASLOGC/uuid），请求可能返回未登录");
    }
    Ok(session)
}

#[derive(Default, serde::Serialize)]
struct CourseResult {
    title: String,
    watched: Vec<String>,
    browsed: Vec<String>,
    failed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    progress_after: Option<i64>,
}

fn target_kind(engine: &str, url: &str) -> Result<(Kind, String, Option<String>)> {
    let segs: Vec<&str> = url.split('/').filter(|s| !s.is_empty()).collect();
    match engine {
        "polymas" => {
            if let Some(pos) = segs.iter().position(|s| *s == "agent-course-full") {
                let id = segs.get(pos + 1).context("polymas URL 缺 courseId")?;
                return Ok((Kind::Hike, (*id).to_owned(), None));
            }
            anyhow::bail!("polymas URL 不认识: {url}")
        }
        "aismart" => {
            if let Some(pos) = segs.iter().position(|s| *s == "knowledgeStudy") {
                let course = segs.get(pos + 1).context("aismart URL 缺 courseId")?;
                let class = segs.get(pos + 2).context("aismart URL 缺 classId")?;
                return Ok((Kind::Ai, (*course).to_owned(), Some((*class).to_owned())));
            }
            anyhow::bail!("aismart URL 不认识: {url}")
        }
        "autovisor" => anyhow::bail!("autovisor 引擎暂未迁移到 Rust（该课跳过）"),
        other => anyhow::bail!("未知 engine: {other}"),
    }
}

fn utc_stamp() -> String {
    chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn write_log(
    path: &std::path::Path,
    targets_at: Option<&str>,
    results: &[CourseResult],
) -> Result<()> {
    let watched: usize = results.iter().map(|r| r.watched.len()).sum();
    let browsed: usize = results.iter().map(|r| r.browsed.len()).sum();
    let failed: usize = results.iter().map(|r| r.failed.len()).sum();
    let errors: Vec<&CourseResult> = results.iter().filter(|r| r.error.is_some()).collect();
    let (outcome, reason) = if watched > 0 || browsed > 0 {
        ("brushed", None)
    } else if failed > 0 || !errors.is_empty() {
        let mut detail = Vec::new();
        for e in errors.iter().take(3) {
            detail.push(format!("{}: {}", e.title, e.error.as_deref().unwrap_or("")));
        }
        if failed > 0 {
            detail.push(format!("{failed} 个资源没刷成"));
        }
        ("failed", Some(detail.join("，")))
    } else {
        (
            "nothing_to_do",
            Some("没有需要刷的视频/文档(都已完成)".to_owned()),
        )
    };
    let payload = json!({
        "generated_at": utc_stamp(),
        "outcome": outcome,
        "reason": reason,
        "targets_generated_at": targets_at,
        "results": results,
    });
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&payload)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

async fn run_targets(
    cookies: &Path,
    targets_path: &Path,
    log_path: &Path,
    total_minutes: u64,
    max_courses: usize,
    limit_min: u64,
) -> Result<()> {
    let raw = std::fs::read_to_string(targets_path)
        .with_context(|| format!("读取 targets 失败: {}", targets_path.display()))?;
    let targets: Value = serde_json::from_str(&raw).context("targets.json 不是合法 JSON")?;
    let generated_at = targets
        .get("generated_at")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let courses = targets
        .get("courses")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let selected: Vec<&Value> = courses
        .iter()
        .take(if max_courses > 0 {
            max_courses
        } else {
            usize::MAX
        })
        .collect();
    let session = open_session(cookies).await?;
    let stop = StopHandle::new();
    let sig_stop = stop.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("[stop] 收到 Ctrl-C，停止刷课");
            sig_stop.stop();
        }
    });
    let deadline = if total_minutes > 0 {
        Some(Instant::now() + Duration::from_secs(total_minutes * 60))
    } else {
        None
    };
    let per_course = if limit_min > 0 { limit_min } else { 30 };
    let mut results: Vec<CourseResult> = Vec::new();
    for course in selected {
        let title = course
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("未命名")
            .to_owned();
        let engine = course.get("engine").and_then(|v| v.as_str()).unwrap_or("");
        let url = course.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let mut limit = per_course;
        if let Some(d) = deadline {
            let left = d.saturating_duration_since(Instant::now()).as_secs() / 60;
            if left == 0 {
                eprintln!("[brush] 整轮预算用完，停止");
                break;
            }
            limit = limit.min(left.max(1));
        }
        let mut res = CourseResult {
            title: title.clone(),
            ..Default::default()
        };
        let outcome = match target_kind(engine, url) {
            Ok((kind, id, class_id)) => {
                let counter = Arc::new(Mutex::new(Vec::<String>::new()));
                let failed_counter = Arc::new(Mutex::new(Vec::<String>::new()));
                let done_counter = counter.clone();
                let fail_counter = failed_counter.clone();
                let emit = Emitter::new(Arc::new(move |ev: CourseEvent| match ev {
                    CourseEvent::VideoDone { name, .. } => {
                        done_counter.lock().unwrap().push(name);
                    }
                    CourseEvent::Failed { msg, .. } => {
                        fail_counter.lock().unwrap().push(msg);
                    }
                    _ => {}
                }));
                let stop_token = stop.token();
                let pause = PauseFlag::new();
                let pause_token = pause.token();
                let outcome = match kind {
                    Kind::Hike => {
                        let mut r = HikeRunner::new(
                            session.clone(),
                            0.0,
                            0.91,
                            limit,
                            stop_token,
                            pause_token,
                        );
                        r.run_course(&id, &emit).await.map_err(Into::into)
                    }
                    Kind::Ai => match class_id {
                        Some(class) => {
                            let mut r = AiCourseRunner::new(
                                session.clone(),
                                0.0,
                                limit,
                                stop_token,
                                pause_token,
                                id,
                                class,
                            );
                            r.run_course(&emit).await.map_err(Into::into)
                        }
                        None => Err(anyhow::anyhow!("AI 课程缺 classId")),
                    },
                    Kind::Zhidao => Err(anyhow::anyhow!("targets 里不应出现 zhidao")),
                };
                res.watched = counter.lock().unwrap().clone();
                res.failed = failed_counter.lock().unwrap().clone();
                outcome
            }
            Err(e) => Err(e),
        };
        if let Err(e) = outcome {
            res.error = Some(format!("{e:#}"));
            eprintln!("[brush] {title}: {e:#}");
        }
        results.push(res);
    }
    write_log(log_path, generated_at.as_deref(), &results)?;
    let watched: usize = results.iter().map(|r| r.watched.len()).sum();
    let failed: usize = results.iter().map(|r| r.failed.len()).sum();
    println!(
        "{}",
        json!({"ok": true, "courses": results.len(), "watched": watched, "failed": failed})
    );
    Ok(())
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
        Cmd::BrushTargets {
            targets,
            log,
            total_minutes,
            max_courses,
            limit_min,
        } => {
            run_targets(
                &cli.cookies,
                &targets,
                &log,
                total_minutes,
                max_courses,
                limit_min,
            )
            .await?;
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
