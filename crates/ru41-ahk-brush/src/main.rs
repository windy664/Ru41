//! 知途好课（gzus.aihaoke.net）Rust 刷课。
//!
//! 流程与 scripts/brush_ahk.py 对齐：
//! 1. 用 jwxt 的 CAS TGT 当 CASTGC 注入浏览器，登录 passport 拿 haoke-token；
//! 2. `/api/learn/task/listTask` 拉任务，只处理 taskType=10 且 progress<100；
//! 3. 从任务列表点「To learn」进播放页，真实播放（muted + playbackRate），
//!    每 5 秒检查 ended 并补设倍速。
//!
//! 浏览器不是自己起的：连接 browserd 的 headed 实例（RU41_BROWSER_CDP_URL）。

use anyhow::{Context, Result, bail};
use chromiumoxide::Page;
use chromiumoxide::browser::Browser;
use chromiumoxide::cdp::browser_protocol::network::{CookieParam, SetCookiesParams};
use clap::Parser;
use futures::StreamExt;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const API: &str = "https://gzus.aihaoke.net";
const LOGIN: &str =
    "https://passport.aihaoke.net/auth/login?tenantSiteUrl=https://gzus.aihaoke.net&locale=en-US";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
const TASK_TYPE_VIDEO: i64 = 10;

#[derive(Parser, Debug)]
#[command(about = "知途好课 Rust 刷课（CDP + HTTP）")]
struct Cli {
    #[arg(long, env = "CAS_TGT")]
    cas_tgt: String,
    #[arg(
        long,
        env = "RU41_BROWSER_CDP_URL",
        default_value = "ws://ru41-browser:3000/chromium?headed=1"
    )]
    cdp_url: String,
    #[arg(long, env = "AHK_CLASS_ID", default_value_t = 29668)]
    class_id: i64,
    #[arg(long, env = "AHK_COLUMN_ID", default_value_t = 708120)]
    column_id: i64,
    #[arg(long, env = "AHK_INSTANCE_ID", default_value_t = 11187)]
    instance_id: i64,
    #[arg(long, default_value_t = 1.5)]
    speed: f64,
    #[arg(long, default_value_t = 3)]
    max_videos: usize,
    /// 只登录 + 列任务，不播放
    #[arg(long)]
    dry_run: bool,
}

fn log(msg: impl AsRef<str>) {
    println!("[ahk] {}", msg.as_ref());
}

async fn eval_bool(page: &Page, expr: &str) -> Result<bool> {
    let value = page
        .evaluate(expr)
        .await
        .with_context(|| format!("JS 执行失败: {expr}"))?
        .into_value::<Value>()
        .unwrap_or(Value::Bool(false));
    Ok(value.as_bool().unwrap_or(false))
}

async fn eval_value(page: &Page, expr: &str) -> Result<Value> {
    Ok(page
        .evaluate(expr)
        .await
        .with_context(|| format!("JS 执行失败: {expr}"))?
        .into_value::<Value>()
        .unwrap_or(Value::Null))
}

async fn close_dialog(page: &Page) {
    let _ = eval_bool(
        page,
        "(() => { const b = document.querySelector('.zt-system-notice-dialog .el-dialog__headerbtn') || document.querySelector('.el-dialog__headerbtn'); if (b) { b.click(); return true; } return false; })()",
    )
    .await;
}

async fn login(
    page: &Page,
    tgt: &str,
) -> Result<Vec<chromiumoxide::cdp::browser_protocol::network::Cookie>> {
    page.set_user_agent(UA).await?;
    let cookie = CookieParam::builder()
        .name("CASTGC")
        .value(tgt)
        .domain(".gzus.edu.cn")
        .path("/")
        .build()
        .map_err(|e| anyhow::anyhow!("cookie: {e}"))?;
    page.execute(SetCookiesParams::new(vec![cookie])).await?;
    let click_js = r#"(() => {
        const labels = ['去登录', 'Go to Login'];
        const els = [...document.querySelectorAll('*')].filter(
            (e) => e.children.length === 0 && labels.some((l) => (e.textContent || '').includes(l))
        );
        if (els.length) { els[0].click(); return true; }
        return false;
    })()"#;
    let mut last_url = String::new();
    for attempt in 1..=3 {
        page.goto(LOGIN).await?;
        tokio::time::sleep(Duration::from_secs(7)).await;
        let _ = eval_bool(page, click_js).await;
        tokio::time::sleep(Duration::from_secs(12)).await;
        let cookies = page.get_cookies().await?;
        if cookies.iter().any(|c| c.name == "haoke-token") {
            log("登录 ok（CASTGC → haoke-token）");
            return Ok(cookies);
        }
        last_url = page.url().await?.unwrap_or_default();
        log(format!("登录未成功（第 {attempt} 次），停在 {last_url}"));
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    bail!("没拿到 haoke-token，停在 {last_url}");
}

fn cookie_header(cookies: &[chromiumoxide::cdp::browser_protocol::network::Cookie]) -> String {
    cookies
        .iter()
        .map(|c| format!("{}={}", c.name, c.value))
        .collect::<Vec<_>>()
        .join("; ")
}

fn task_list_payload(class_id: i64, column_id: i64) -> Value {
    json!({
        "classId": class_id,
        "columnId": column_id,
        "orderType": 0,
        "page": {"pageNo": 1, "pageSize": 50},
        "searchText": "",
        "status": 0,
        "taskTypes": [],
        "requireFlag": null,
        "exemptFlag": null,
    })
}

async fn api(
    cookies: &[chromiumoxide::cdp::browser_protocol::network::Cookie],
    path: &str,
    mut payload: Value,
) -> Result<Value> {
    if payload.get("requestId").is_none() {
        payload["requestId"] = json!(uuid::Uuid::new_v4().to_string());
    }
    let client = reqwest::Client::builder().no_proxy().build()?;
    let text = client
        .post(format!("{API}{path}"))
        .header("Cookie", cookie_header(cookies))
        .header("User-Agent", "Mozilla/5.0")
        .header("Referer", "https://gzus.aihaoke.net/")
        .json(&payload)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    serde_json::from_str(&text)
        .with_context(|| format!("API 返回非 JSON: {}", &text[..text.len().min(200)]))
}

async fn list_tasks(
    cookies: &[chromiumoxide::cdp::browser_protocol::network::Cookie],
    class_id: i64,
    column_id: i64,
) -> Result<Vec<Value>> {
    let res = api(
        cookies,
        "/api/learn/task/listTask",
        task_list_payload(class_id, column_id),
    )
    .await?;
    Ok(res
        .get("data")
        .and_then(|d| d.get("rowList"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default())
}

fn course_list_url(class_id: i64, column_id: i64, instance_id: i64) -> String {
    format!(
        "{API}/student/course/{class_id}/task?instanceId={instance_id}&taskType=all-tasks&columnId={column_id}&uniqueId=column-{column_id}"
    )
}

fn video_page_url(task: &Value, class_id: i64, column_id: i64, instance_id: i64) -> Result<String> {
    let task_id = task
        .get("taskId")
        .and_then(|v| v.as_i64())
        .context("taskId 缺失")?;
    let search =
        urlencoding::encode(&task_list_payload(class_id, column_id).to_string()).into_owned();
    Ok(format!(
        "{API}/student/course/{class_id}/studyTask/{task_id}/video?taskId={task_id}&instanceId={instance_id}&taskType=all-tasks&columnId={column_id}&uniqueId=column-{column_id}&searchData={search}&taskTypeNum={TASK_TYPE_VIDEO}"
    ))
}

async fn play_video(
    page: &Page,
    task: &Value,
    class_id: i64,
    column_id: i64,
    instance_id: i64,
    speed: f64,
) -> Result<bool> {
    let name = task
        .get("taskName")
        .and_then(|v| v.as_str())
        .unwrap_or("未命名");
    let needle = serde_json::to_string(&name.chars().take(12).collect::<String>())?;
    page.goto(course_list_url(class_id, column_id, instance_id))
        .await?;
    tokio::time::sleep(Duration::from_secs(9)).await;
    close_dialog(page).await;
    let click_js = format!(
        r#"(() => {{
            const needle = {needle};
            for (const row of document.querySelectorAll('tr')) {{
                if (!(row.textContent || '').includes(needle)) continue;
                const el = [...row.querySelectorAll('*')].find(
                    (e) => e.children.length === 0 && /To learn|去学习/.test(e.textContent || '')
                );
                if (el) {{ el.click(); return true; }}
            }}
            return false;
        }})()"#
    );
    let clicked = eval_bool(page, &click_js).await.unwrap_or(false);
    if !clicked {
        log(format!("{name}: 列表里没点到 To learn，直接开播放页"));
        page.goto(video_page_url(task, class_id, column_id, instance_id)?)
            .await?;
    }
    tokio::time::sleep(Duration::from_secs(9)).await;
    close_dialog(page).await;

    let mut video = None;
    for _ in 0..8 {
        let cnt = page
            .find_elements("video")
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        if cnt > 0 {
            video = Some(());
            break;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    if video.is_none() {
        log(format!("{name}: 页面里没有 <video>"));
        return Ok(false);
    }

    let start = eval_value(
        page,
        &format!(
            "(() => {{ const v = document.querySelector('video'); if (!v) return null; v.muted = true; v.playbackRate = {speed}; v.play(); return {{duration: v.duration}}; }})()"
        ),
    )
    .await?;
    let duration = start
        .get("duration")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0);
    log(format!("{name}: 开始播（{duration:.0}s, {speed}x）"));
    let deadline =
        Instant::now() + Duration::from_secs((duration.max(120.0) * 1.15 + 240.0) as u64);
    let mut last_log = 0.0;
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let st = eval_value(
            page,
            &format!(
                "(() => {{ const v = document.querySelector('video'); if (!v) return null; if (Math.abs((v.playbackRate||1) - {speed}) > 0.05) v.playbackRate = {speed}; return {{ended: !!v.ended, current: v.currentTime, duration: v.duration, rate: v.playbackRate}}; }})()"
            ),
        )
        .await?;
        if st.is_null() {
            log(format!("{name}: <video> 消失"));
            return Ok(false);
        }
        let current = st.get("current").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if current - last_log >= 60.0 {
            last_log = current;
            log(format!(
                "{name}: {:.1}/{:.1} 分钟",
                current / 60.0,
                duration / 60.0
            ));
        }
        if st.get("ended").and_then(|v| v.as_bool()).unwrap_or(false) {
            log(format!("✓ {name}: 播完（{current:.0}s）"));
            return Ok(true);
        }
    }
    log(format!("{name}: 到时限停止"));
    Ok(false)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let (browser, handler) = Browser::connect(&cli.cdp_url)
        .await
        .with_context(|| format!("连接浏览器失败: {}", cli.cdp_url))?;
    tokio::spawn(async move {
        let mut h = handler;
        while let Some(ev) = h.next().await {
            if ev.is_err() {
                break;
            }
        }
    });
    let page = browser.new_page("about:blank").await?;
    let cookies = login(&page, &cli.cas_tgt).await?;
    let tasks = list_tasks(&cookies, cli.class_id, cli.column_id).await?;
    let pending: Vec<&Value> = tasks
        .iter()
        .filter(|t| {
            t.get("taskType").and_then(|v| v.as_i64()) == Some(TASK_TYPE_VIDEO)
                && t.get("progress").and_then(|v| v.as_f64()).unwrap_or(0.0) < 100.0
        })
        .collect();
    log(format!(
        "任务 {} 个，待学视频 {} 个",
        tasks.len(),
        pending.len()
    ));
    for t in &tasks {
        let progress = t.get("progress").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let kind = t.get("taskType").and_then(|v| v.as_i64()).unwrap_or(-1);
        let mark = if pending.iter().any(|p| p.get("taskId") == t.get("taskId")) {
            "待刷"
        } else {
            "跳过"
        };
        log(format!(
            "  {:>8} type={} progress={:.0} {} {}",
            t.get("taskId").and_then(|v| v.as_i64()).unwrap_or(0),
            kind,
            progress,
            mark,
            t.get("taskName").and_then(|v| v.as_str()).unwrap_or("")
        ));
    }
    if cli.dry_run {
        log("dry-run，不播放");
        return Ok(());
    }
    let mut done = 0;
    for t in pending.iter().take(cli.max_videos) {
        if play_video(
            &page,
            t,
            cli.class_id,
            cli.column_id,
            cli.instance_id,
            cli.speed,
        )
        .await?
        {
            done += 1;
        }
    }
    log(format!("本轮播完 {done} 个"));
    Ok(())
}
