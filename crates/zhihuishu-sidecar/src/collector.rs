//! 智慧树作业采集器（纯 Rust + CDP，复用 ru41-browserd）。
//!
//! 行为与旧 `collector.py` 对齐：只读采集、登录态不在这里登录（由 Ru41 纯 Rust
//! SSO 写 cookies.json）、逐课采集任务并下载详情附件、全局待办合并。
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use chromiumoxide::cdp::browser_protocol::network::{
    CookieParam, CookieSameSite, EnableParams as NetworkEnableParams, EventResponseReceived,
    GetResponseBodyParams, SetCookiesParams, TimeSinceEpoch,
};
use chromiumoxide::{Browser, Page};
use clap::Args as ClapArgs;
use futures::StreamExt;
use regex::Regex;
use serde_json::{Map, Value, json};
use url::Url;

use crate::course_state;
use crate::timeutil::{cst, now_cst_stamp, round_half_even};

const PORTAL: &str = "https://onlineweb.zhihuishu.com";
const STUDY_TASK_URL: &str = "https://hike-teaching-center.polymas.com/stu-hike/studyTask";
const LIST_API: &str = "activityTask/list";
const TERM_ID: &str = "20271";
const ATTACHMENTS_DIR: &str = "attachments";
const LOGIN_URL: &str = "https://passport.zhihuishu.com/login";
const POLYMAS_API: &str = "https://cloudapi.polymas.com/user/user/v2/get-current-user-detail";
const LOGIN_HOSTS: [&str; 2] = ["login.zhihuishu.com", "passport.zhihuishu.com"];

const STEP_TIMEOUT: Duration = Duration::from_secs(30);
const COURSE_TIMEOUT: Duration = Duration::from_secs(150);
const DETAIL_TIMEOUT: Duration = Duration::from_secs(45);
const DEFAULT_CDP_URL: &str = "ws://ru41-browser:3000/chromium?headed=1";
const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

const AUTOVISOR_CATALOGS: [(&str, &str); 4] = [
    ("wisdom", ".child-info.hasvideo"),
    ("fusion", ".chapter-item"),
    ("hike", ".file-item"),
    ("legacy", ".clearfix.video"),
];

#[derive(ClapArgs, Debug, Clone)]
pub struct CollectArgs {
    /// report.json 输出路径
    #[arg(long, default_value = "/app/data/report.json")]
    pub out: PathBuf,
    /// cookies.json 路径
    #[arg(long, default_value = "/app/data/cookies.json")]
    pub cookies: PathBuf,
    /// 逗号分隔课程名；卡片识别失败时兜底
    #[arg(long, default_value = "")]
    pub courses: String,
    /// 数据根（附件落盘处）
    #[arg(long, default_value = "/app/data")]
    pub data_dir: PathBuf,
    /// ru41-browserd CDP URL
    #[arg(long, env = "RU41_BROWSER_CDP_URL", default_value = DEFAULT_CDP_URL)]
    pub cdp_url: String,
}

fn log(message: &str) {
    crate::log(message);
}

fn head_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

fn py_str_or_empty(v: &Value) -> String {
    if crate::py_truthy(v) {
        py_str(v)
    } else {
        String::new()
    }
}

fn py_strip(v: &Value) -> String {
    if crate::py_truthy(v) {
        py_str(v).trim().to_owned()
    } else {
        String::new()
    }
}

fn url_host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .unwrap_or_default()
}

fn platform_of(url: &str) -> String {
    let host = url_host(url);
    if host.contains("wenda") {
        "wenda".to_owned()
    } else if host.contains("polymas") || host.contains("ai-smart-course") {
        "polymas".to_owned()
    } else {
        "?".to_owned()
    }
}

// ---------------------------------------------------------------------------
// 纯函数（可测）
// ---------------------------------------------------------------------------

pub fn completed_state(raw: &Value) -> Value {
    for key in ["isCompleted", "completed", "isFinish", "finished"] {
        let Some(value) = raw.get(key) else {
            continue;
        };
        if value.is_null() {
            return Value::Null;
        }
        if let Some(s) = value.as_str() {
            let lower = s.trim().to_lowercase();
            let truthy = matches!(lower.as_str(), "1" | "true" | "yes" | "是" | "已完成");
            return Value::Bool(truthy);
        }
        return Value::Bool(crate::py_truthy(value));
    }
    Value::Null
}

fn norm_time_raw(value: &Value) -> Value {
    if value.is_null() {
        return Value::Null;
    }
    if let Value::Bool(b) = value {
        return Value::String(if *b { "True" } else { "False" }.to_owned());
    }
    let raw: i128;
    if let Some(n) = value.as_i64() {
        raw = n as i128;
    } else if let Some(n) = value.as_u64() {
        raw = n as i128;
    } else if let Some(f) = value.as_f64() {
        raw = f.trunc() as i128;
    } else if let Some(s) = value.as_str() {
        let text = s.trim();
        if text.is_empty() {
            return Value::Null;
        }
        if !text.chars().all(|c| c.is_ascii_digit()) {
            return Value::String(text.to_owned());
        }
        raw = match text.parse::<i128>() {
            Ok(v) => v,
            Err(_) => return Value::String(s.to_owned()),
        };
    } else {
        return Value::String(py_str(value));
    }
    const EPOCH_MIN: i128 = 1_000_000_000;
    const EPOCH_MAX: i128 = 4_102_444_800_000;
    if !(EPOCH_MIN..=EPOCH_MAX).contains(&raw) {
        return Value::String(py_str(value));
    }
    let seconds = if raw >= 100_000_000_000 {
        raw / 1000
    } else {
        raw
    } as i64;
    match chrono::DateTime::from_timestamp(seconds, 0) {
        Some(dt) => Value::String(
            dt.with_timezone(&cst())
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
        ),
        None => Value::String(py_str(value)),
    }
}

pub fn normalize_time(value: &Value) -> Value {
    norm_time_raw(value)
}

fn json_int_eq(value: Option<&Value>, n: i64) -> bool {
    value
        .and_then(|v| v.as_f64())
        .map(|f| f == n as f64)
        .unwrap_or(false)
}

pub fn to_contract(raw: &Value) -> Value {
    let exam_duration = raw.get("examDuration").cloned().unwrap_or(Value::Null);
    let invigilate = raw.get("videoInvigilate").cloned().unwrap_or(Value::Null);
    let is_exam_style = crate::py_truthy(&exam_duration) || matches!(invigilate, Value::Bool(true));
    let type_code = raw.get("type");
    let kind = if is_exam_style {
        "exam"
    } else if json_int_eq(type_code, 5) {
        "assignment"
    } else if json_int_eq(type_code, 6) {
        "group"
    } else {
        "other"
    };
    let mut start = raw.get("startTime").cloned().unwrap_or(Value::Null);
    if !crate::py_truthy(&start) {
        start = raw
            .get("classTaskTimeList")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|first| {
                if first.is_object() {
                    first.get("startTime")
                } else {
                    None
                }
            })
            .cloned()
            .unwrap_or(Value::Null);
    }
    let completed = completed_state(raw);
    let content_text = py_strip(raw.get("content").unwrap_or(&Value::Null));
    let mut obj = Map::new();
    obj.insert(
        "activity_task_id".into(),
        Value::String(py_str_or_empty(
            raw.get("activityTaskId").unwrap_or(&Value::Null),
        )),
    );
    obj.insert(
        "title".into(),
        Value::String(py_strip(raw.get("title").unwrap_or(&Value::Null))),
    );
    obj.insert("kind".into(), Value::String(kind.to_owned()));
    obj.insert(
        "course_id".into(),
        raw.get("courseId").cloned().unwrap_or(Value::Null),
    );
    obj.insert(
        "group_id".into(),
        raw.get("groupId").cloned().unwrap_or(Value::Null),
    );
    obj.insert("start_at".into(), normalize_time(&start));
    obj.insert(
        "end_at".into(),
        normalize_time(raw.get("endTime").unwrap_or(&Value::Null)),
    );
    obj.insert("completed".into(), completed);
    obj.insert(
        "total_score".into(),
        raw.get("totalScore").cloned().unwrap_or(Value::Null),
    );
    obj.insert(
        "exam_duration_minutes".into(),
        if crate::py_truthy(&exam_duration) {
            exam_duration
        } else {
            Value::Null
        },
    );
    obj.insert(
        "video_invigilate".into(),
        if crate::py_truthy(&invigilate) {
            invigilate
        } else {
            Value::Null
        },
    );
    obj.insert("late_submit".into(), Value::Null);
    obj.insert(
        "content".into(),
        if content_text.is_empty() {
            Value::Null
        } else {
            Value::String(content_text)
        },
    );
    Value::Object(obj)
}

fn detail_url_for(task: &Value) -> Option<String> {
    let course_id = task.get("course_id").filter(|v| crate::py_truthy(v))?;
    let task_id = task
        .get("activity_task_id")
        .filter(|v| crate::py_truthy(v))?;
    let mut url = format!(
        "https://hike-teaching-center.polymas.com/exam-hub/{}/stu/homework/detail/{}?termId={TERM_ID}",
        py_str(course_id),
        py_str(task_id)
    );
    if let Some(group) = task.get("group_id").filter(|v| crate::py_truthy(v)) {
        url.push_str(&format!("&groupId={}", py_str(group)));
    }
    Some(url)
}

fn find_attachments(node: &Value, found: &mut Vec<Value>) {
    match node {
        Value::Object(obj) => {
            let name = ["fileName", "name", "title"]
                .iter()
                .find_map(|k| obj.get(*k).and_then(|v| v.as_str()));
            let url = ["ossUrl", "fileUrl", "url", "fileDownloadUrl", "downUrl"]
                .iter()
                .find_map(|k| {
                    obj.get(*k)
                        .and_then(|v| v.as_str())
                        .filter(|s| s.starts_with("http"))
                });
            if let (Some(name), Some(url)) = (name, url)
                && !name.is_empty()
                && !url.is_empty()
            {
                found.push(json!({"name": name, "url": url}));
            }
            for value in obj.values() {
                find_attachments(value, found);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                find_attachments(item, found);
            }
        }
        _ => {}
    }
}

pub fn normalize_todo_item(item: &Value) -> Option<Value> {
    if !item.is_object() {
        return None;
    }
    let null = Value::Null;
    let content = item.get("content").unwrap_or(&null);
    let nested = if content.is_object() { content } else { &null };
    let course_id = crate::py_or(
        item.get("courseId").unwrap_or(&null),
        nested.get("spocCourseId").unwrap_or(&null),
    )
    .clone();
    let task_id = crate::py_or(
        item.get("activityTaskId").unwrap_or(&null),
        crate::py_or(nested.get("taskId").unwrap_or(&null), &null),
    );
    let title = py_strip(crate::py_or(
        item.get("title").unwrap_or(&null),
        nested.get("title").unwrap_or(&null),
    ));
    if title.is_empty() {
        return None;
    }
    let course_name = py_strip(crate::py_or(
        item.get("courseName").unwrap_or(&null),
        nested.get("courseName").unwrap_or(&null),
    ));
    let kind = if json_int_eq(item.get("homeworkType"), 2) {
        "exam"
    } else {
        "assignment"
    };
    let start = normalize_time(crate::py_or(
        item.get("startTime").unwrap_or(&null),
        nested.get("startTime").unwrap_or(&null),
    ));
    let end = normalize_time(crate::py_or(
        item.get("endTime").unwrap_or(&null),
        nested.get("endTime").unwrap_or(&null),
    ));
    let content_value = if content.is_object() {
        if content.as_object().map(|o| !o.is_empty()).unwrap_or(false) {
            nested.get("content").cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        }
    } else {
        content.clone()
    };
    let content_value = if crate::py_truthy(&content_value) {
        content_value
    } else {
        Value::Null
    };
    let platform = if json_int_eq(item.get("courseType"), 1) {
        "wenda"
    } else {
        "polymas"
    };
    let mut obj = Map::new();
    obj.insert("course_name".into(), Value::String(course_name));
    obj.insert(
        "activity_task_id".into(),
        Value::String(py_str_or_empty(task_id)),
    );
    obj.insert("course_id".into(), course_id);
    obj.insert("title".into(), Value::String(title));
    obj.insert("kind".into(), Value::String(kind.to_owned()));
    obj.insert("start_at".into(), start);
    obj.insert("end_at".into(), end);
    obj.insert("content".into(), content_value);
    obj.insert("platform".into(), Value::String(platform.to_owned()));
    obj.insert(
        "group_id".into(),
        item.get("groupId").cloned().unwrap_or(Value::Null),
    );
    Some(Value::Object(obj))
}

pub fn merge_global_todo(report: &mut Value, items: &[Value]) {
    let mut changes: Vec<String> = Vec::new();
    if !report.get("courses").map(|v| v.is_array()).unwrap_or(false) {
        report["courses"] = Value::Array(Vec::new());
    }
    for item in items {
        let course_name = item
            .get("course_name")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let item_platform = item.get("platform").cloned().unwrap_or(Value::Null);
        let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let item_task_id = item
            .get("activity_task_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mut course_index = report["courses"].as_array().and_then(|courses| {
            courses
                .iter()
                .position(|c| c.get("title").and_then(|v| v.as_str()) == Some(course_name))
        });
        if course_index.is_none() {
            let new_course = json!({
                "title": course_name,
                "platform": item_platform,
                "course_home_url": null,
                "content_published": null,
                "tasks": [],
            });
            if let Some(courses) = report["courses"].as_array_mut() {
                courses.push(new_course);
                course_index = Some(courses.len() - 1);
            }
            changes.push(format!(
                "新课程条目 {course_name}({})",
                item_platform.as_str().unwrap_or("")
            ));
        }
        let Some(ci) = course_index else { continue };
        let tasks = report["courses"][ci]["tasks"].as_array_mut();
        let Some(tasks) = tasks else { continue };
        let task_index = tasks.iter().position(|t| {
            t.get("activity_task_id").and_then(|v| v.as_str()) == Some(item_task_id)
                && t.get("title").and_then(|v| v.as_str()) == Some(title)
        });
        if task_index.is_none() {
            let new_task = json!({
                "activity_task_id": item.get("activity_task_id").cloned().unwrap_or(Value::Null),
                "title": title,
                "kind": item.get("kind").cloned().unwrap_or(Value::Null),
                "course_id": item.get("course_id").cloned().unwrap_or(Value::Null),
                "group_id": item.get("group_id").cloned().unwrap_or(Value::Null),
                "start_at": item.get("start_at").cloned().unwrap_or(Value::Null),
                "end_at": item.get("end_at").cloned().unwrap_or(Value::Null),
                "completed": false,
                "late_submit": null,
                "total_score": null,
                "content": item.get("content").cloned().unwrap_or(Value::Null),
                "content_published": null,
            });
            tasks.push(new_task);
            changes.push(format!("新增 {course_name}｜{title}"));
            continue;
        }
        let ti = task_index.unwrap();
        let task = &mut tasks[ti];
        let completed_is_null = task.get("completed").map(|v| v.is_null()).unwrap_or(true);
        if completed_is_null {
            task["completed"] = Value::Bool(false);
        }
        let task_end = task.get("end_at").cloned().unwrap_or(Value::Null);
        let item_end = item.get("end_at").cloned().unwrap_or(Value::Null);
        if !crate::py_truthy(&task_end) && crate::py_truthy(&item_end) {
            task["end_at"] = item_end;
        } else if crate::py_truthy(&item_end) && item_end != task_end {
            changes.push(format!(
                "截止不一致(以逐课为准) {course_name}｜{title}: 逐课 {} / 全局 {}",
                py_str(&task_end),
                py_str(&item_end)
            ));
        }
    }
    for line in changes {
        log(&format!("[collector] 全局待办: {line}"));
    }
}

fn wenda_pick(item: &Value, keys: &[&str]) -> Option<Value> {
    let obj = item.as_object()?;
    for key in keys {
        if let Some(v) = obj.get(*key) {
            if v.is_null() {
                continue;
            }
            if let Some(s) = v.as_str()
                && s.is_empty()
            {
                continue;
            }
            return Some(v.clone());
        }
    }
    None
}

pub fn wenda_completed_state(item: &Value) -> Value {
    if wenda_pick(item, &["answerScore", "homeworkAnswerScore"]).is_some() {
        return Value::Bool(true);
    }
    if let Some(show) = wenda_pick(item, &["isShowScore"]) {
        if let Some(s) = show.as_str() {
            let t = s.trim();
            return Value::Bool(t == "1" || t == "true" || t == "True");
        }
        return Value::Bool(crate::py_truthy(&show));
    }
    let Some(status) = wenda_pick(item, &["status", "completeStatus", "state"]) else {
        return Value::Null;
    };
    match &status {
        Value::String(s) => {
            let t = s.trim();
            if matches!(t, "1" | "4" | "已完成" | "finish" | "finished") {
                Value::Bool(true)
            } else if matches!(t, "0" | "未提交") {
                Value::Bool(false)
            } else {
                Value::Null
            }
        }
        Value::Bool(b) => Value::Bool(*b),
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(-1.0);
            if f == 1.0 || f == 4.0 {
                Value::Bool(true)
            } else if f == 0.0 {
                Value::Bool(false)
            } else {
                Value::Null
            }
        }
        _ => Value::Null,
    }
}

fn wenda_item_to_contract(item: &Value, kind: &str) -> Option<Value> {
    let title = wenda_pick(item, &["homeworkTitle", "examTitle", "title", "name"])?;
    if !crate::py_truthy(&title) {
        return None;
    }
    let end = wenda_pick(
        item,
        &[
            "endTime",
            "homeworkEndTime",
            "examEndTime",
            "endDate",
            "deadline",
        ],
    )
    .unwrap_or(Value::Null);
    let start = wenda_pick(
        item,
        &[
            "startTime",
            "homeworkStartTime",
            "examStartTime",
            "startDate",
        ],
    )
    .unwrap_or(Value::Null);
    let item_id = wenda_pick(item, &["homeworkId", "examId", "id", "hwId"]).unwrap_or(Value::Null);
    let total_score =
        wenda_pick(item, &["homeworkScore", "totalScore", "score"]).unwrap_or(Value::Null);
    let content =
        wenda_pick(item, &["content", "description", "requirement"]).unwrap_or(Value::Null);
    let mut obj = Map::new();
    obj.insert(
        "activity_task_id".into(),
        Value::String(py_str_or_empty(&item_id)),
    );
    obj.insert(
        "title".into(),
        Value::String(py_str(&title).trim().to_owned()),
    );
    obj.insert("kind".into(), Value::String(kind.to_owned()));
    obj.insert("course_id".into(), Value::Null);
    obj.insert("group_id".into(), Value::Null);
    obj.insert("start_at".into(), normalize_time(&start));
    obj.insert("end_at".into(), normalize_time(&end));
    obj.insert("completed".into(), wenda_completed_state(item));
    obj.insert("late_submit".into(), Value::Null);
    obj.insert("total_score".into(), total_score);
    obj.insert("content".into(), content);
    obj.insert("content_published".into(), Value::Null);
    Some(Value::Object(obj))
}

// ---------------------------------------------------------------------------
// CDP 页面辅助
// ---------------------------------------------------------------------------

async fn eval_value(page: &Page, expr: &str) -> Result<Value> {
    // userGesture=true：页面里 `window.open` / 新标签跳转需要用户手势，
    // 否则 Chromium 会拦截弹窗（Playwright 的 page.evaluate 等价行为）。
    let params = chromiumoxide::cdp::js_protocol::runtime::EvaluateParams::builder()
        .expression(expr)
        .return_by_value(true)
        .user_gesture(true)
        .build()
        .map_err(|e| anyhow!("JS 参数构建失败: {e}"))?;
    let res = page
        .evaluate(params)
        .await
        .with_context(|| format!("JS 执行失败: {}", head_chars(expr, 80)))?;
    Ok(res.into_value::<Value>().unwrap_or(Value::Null))
}

fn debug_enabled() -> bool {
    std::env::var("RU41_SIDECAR_DEBUG").is_ok()
}

async fn eval_bool_timeout(page: &Page, expr: &str, timeout: Duration) -> bool {
    match tokio::time::timeout(timeout, eval_value(page, expr)).await {
        Ok(Ok(v)) => v.as_bool().unwrap_or(false),
        Ok(Err(e)) => {
            if debug_enabled() {
                log(&format!(
                    "[debug] eval_bool error: {e} expr={}",
                    head_chars(expr, 120)
                ));
            }
            false
        }
        Err(_) => {
            if debug_enabled() {
                log(&format!(
                    "[debug] eval_bool timeout expr={}",
                    head_chars(expr, 120)
                ));
            }
            false
        }
    }
}

async fn eval_string(page: &Page, expr: &str) -> Result<String> {
    let v = eval_value(page, expr).await?;
    Ok(v.as_str().map(str::to_owned).unwrap_or_default())
}

fn js_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_owned())
}

fn click_label_js(label: &str) -> String {
    format!(
        "((label) => {{ const hit = [...document.querySelectorAll('*')].find(e => e.childElementCount === 0 && (e.textContent || '').trim() === label); if (hit) {{ hit.click(); return true; }} return false; }})({})",
        js_str(label)
    )
}

async fn click_leaf(page: &Page, label: &str) -> bool {
    let res = eval_bool_timeout(page, &click_label_js(label), STEP_TIMEOUT).await;
    if debug_enabled() {
        let url = page.url().await.ok().flatten().unwrap_or_default();
        log(&format!("[debug] click_leaf({label})={res} url={url}"));
    }
    res
}

async fn click_text_exact(page: &Page, label: &str, timeout: Duration) -> bool {
    eval_bool_timeout(page, &click_label_js(label), timeout).await
}

async fn close_popups(page: &Page) {
    for label in ["我知道了", "确定", "知道了"] {
        let ok = tokio::time::timeout(
            Duration::from_secs(3),
            eval_value(page, &click_label_js(label)),
        )
        .await;
        if ok.is_ok() {
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
    }
}

async fn goto_timeout(page: &Page, url: &str, timeout: Duration) -> Result<()> {
    match tokio::time::timeout(timeout, page.goto(url.to_owned())).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(anyhow!("{e}")),
        Err(_) => bail!("timeout"),
    }
}

async fn inner_text_slice(page: &Page, limit: usize) -> Result<String> {
    let expr = format!("document.body ? document.body.innerText.slice(0, {limit}) : ''");
    eval_string(page, &expr).await
}

fn cards_js() -> &'static str {
    r#"(() => {
  const BADGE = /^(AI智课|翻转课|图谱|共享课|SPOC)$/;
  const norm = (s) => (s || '').replace(/20\d{2}[-/年].*学期/g, '').trim();
  return [...document.querySelectorAll('.course-card')].map(card => {
    let title = '';
    const nameEl = card.querySelector('[class*="name" i], [class*="title" i]');
    if (nameEl) title = norm((nameEl.textContent || '').split('\n')[0]);
    const lines = (card.innerText || '').split('\n').map(norm).filter(Boolean);
    if (!title) {
      title = lines.find(l => !BADGE.test(l) && !l.includes('、')) || '';
    }
    const badge = lines.find(l => BADGE.test(l)) || '';
    return {title, badge};
  }).filter(c => c.title);
})()"#
}

async fn wait_for_cards(page: &Page, attempts: usize, gap_ms: u64) -> Vec<Value> {
    for _ in 0..attempts {
        let cards = eval_value(page, cards_js())
            .await
            .ok()
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        if !cards.is_empty() {
            return cards;
        }
        tokio::time::sleep(Duration::from_millis(gap_ms)).await;
    }
    Vec::new()
}

fn click_nth_card_js(index: usize) -> String {
    format!(
        "((i) => {{ const cards = document.querySelectorAll('.course-card'); if (i >= cards.length) return false; cards[i].click(); return true; }})({index})"
    )
}

async fn goto_portal(page: &Page) -> bool {
    match goto_timeout(page, PORTAL, Duration::from_secs(90)).await {
        Ok(()) => true,
        Err(e) => {
            log(&format!(
                "[courses] 打开门户失败: {}",
                head_chars(&e.to_string(), 120)
            ));
            false
        }
    }
}

// ---------------------------------------------------------------------------
// 网络响应采集
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum CaptureKind {
    Detail,
    PolymasTasks,
    WendaTasks,
    GlobalTodo,
}

#[derive(Clone, Debug)]
struct Captured {
    body: String,
    req: String,
}

struct CaptureHandle {
    captured: Arc<Mutex<Vec<Captured>>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl CaptureHandle {
    async fn start(page: &Page, kind: CaptureKind) -> Self {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        if let Err(e) = page.execute(NetworkEnableParams::default()).await {
            if debug_enabled() {
                log(&format!("[debug] Network.enable 失败: {e}"));
            }
            return Self { captured, tasks };
        }
        let mut events = match page.event_listener::<EventResponseReceived>().await {
            Ok(ev) => ev,
            Err(e) => {
                if debug_enabled() {
                    log(&format!("[debug] response listener 失败: {e}"));
                }
                return Self { captured, tasks };
            }
        };
        let page_clone = page.clone();
        let cap_clone = captured.clone();
        let task = tokio::spawn(async move {
            while let Some(ev) = events.next().await {
                let mime = ev.response.mime_type.to_lowercase();
                if debug_enabled() {
                    log(&format!(
                        "[debug] response mime={mime} url={}",
                        ev.response.url
                    ));
                }
                if !mime.contains("json") {
                    continue;
                }
                let url = ev.response.url.clone();
                let url_low = url.to_lowercase();
                let matched = match kind {
                    CaptureKind::Detail => {
                        url_low.contains("student-homework") || url_low.contains("attachment")
                    }
                    CaptureKind::PolymasTasks => url.contains(LIST_API),
                    CaptureKind::WendaTasks => ["exam", "homework", "work", "assignment"]
                        .iter()
                        .any(|k| url_low.contains(k)),
                    CaptureKind::GlobalTodo => url_low.contains("findnofinishtasktotal"),
                };
                if !matched {
                    continue;
                }
                let req = match kind {
                    CaptureKind::WendaTasks | CaptureKind::GlobalTodo => url.clone(),
                    _ => String::new(),
                };
                if let Some(body) = fetch_response_body(&page_clone, ev.request_id.clone()).await {
                    cap_clone.lock().unwrap().push(Captured { body, req });
                }
            }
        });
        tasks.push(task);
        Self { captured, tasks }
    }

    fn is_empty(&self) -> bool {
        self.captured.lock().unwrap().is_empty()
    }

    fn snapshot(&self) -> Vec<Captured> {
        self.captured.lock().unwrap().clone()
    }

    fn stop(mut self) -> Vec<Captured> {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
    }
}

async fn fetch_response_body(
    page: &Page,
    request_id: chromiumoxide::cdp::browser_protocol::network::RequestId,
) -> Option<String> {
    for attempt in 0..3 {
        if let Ok(resp) = page
            .execute(GetResponseBodyParams::new(request_id.clone()))
            .await
        {
            let body = resp.result.body;
            if resp.result.base64_encoded
                && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(body.as_bytes())
            {
                return Some(String::from_utf8_lossy(&bytes).into_owned());
            }
            return Some(body);
        }
        if attempt < 2 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    None
}

async fn scan_polymas_tasks(page: &Page) -> Result<(Vec<Value>, usize)> {
    let handle = CaptureHandle::start(page, CaptureKind::PolymasTasks).await;
    for _ in 0..3 {
        close_popups(page).await;
        if click_leaf(page, "我的任务").await {
            tokio::time::sleep(Duration::from_secs(8)).await;
        }
        if !handle.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(4)).await;
    }
    let caps = handle.stop();
    let hits = caps.len();
    let mut merged: serde_json::Map<String, Value> = serde_json::Map::new();
    for cap in &caps {
        let Ok(payload) = serde_json::from_str::<Value>(&cap.body) else {
            continue;
        };
        let Some(tasks) = payload
            .get("data")
            .and_then(|d| d.get("activityTaskList"))
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        for raw in tasks {
            let task_id = py_str_or_empty(raw.get("activityTaskId").unwrap_or(&Value::Null));
            if !task_id.is_empty() && !merged.contains_key(&task_id) {
                merged.insert(task_id, raw.clone());
            }
        }
    }
    let tasks = merged.values().map(to_contract).collect();
    Ok((tasks, hits))
}

async fn scan_wenda_tasks(page: &Page, data_dir: &Path) -> Result<(Vec<Value>, usize)> {
    let handle = CaptureHandle::start(page, CaptureKind::WendaTasks).await;
    let mut _clicked = click_leaf(page, "作业考试").await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let has_hits = |caps: &[Captured]| {
        caps.iter().any(|cap| {
            let req = cap.req.to_lowercase();
            req.contains("nowexam") || req.contains("homeworkuser")
        })
    };
    if !has_hits(&handle.snapshot()) {
        let _ = click_leaf(page, "我知道了").await;
        _clicked = click_leaf(page, "作业考试").await || _clicked;
        tokio::time::sleep(Duration::from_secs(6)).await;
    }
    let caps = handle.stop();
    let mut tasks = Vec::new();
    for cap in &caps {
        let Ok(payload) = serde_json::from_str::<Value>(&cap.body) else {
            continue;
        };
        let Some(rt) = payload.get("rt").and_then(|v| v.as_object()) else {
            continue;
        };
        let url_low = cap.req.to_lowercase();
        let kind = if url_low.contains("examl") || url_low.contains("nowexam") {
            "exam"
        } else {
            "assignment"
        };
        let Some(list) = rt.get("list").and_then(|v| v.as_array()) else {
            continue;
        };
        for item in list {
            if !item.is_object() {
                continue;
            }
            match wenda_item_to_contract(item, kind) {
                Some(task) => tasks.push(task),
                None => {
                    let path = data_dir.join("wenda_raw.jsonl");
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let line = json!({
                        "ts": crate::timeutil::local_now().format("%Y-%m-%d %H:%M:%S").to_string(),
                        "kind_hint": kind,
                        "raw": item,
                    });
                    if let Ok(mut fh) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                    {
                        use std::io::Write as _;
                        let _ = writeln!(fh, "{line}");
                    }
                }
            }
        }
    }
    Ok((tasks, caps.len()))
}

// ---------------------------------------------------------------------------
// 详情页附件
// ---------------------------------------------------------------------------

fn list_attachment_files(attach_dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(attach_dir) else {
        return Vec::new();
    };
    let mut files: Vec<String> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "detail_api.json" || name == "meta.json" {
            continue;
        }
        if entry.path().is_file() {
            files.push(name);
        }
    }
    files.sort();
    files
}

fn sanitize_attachment_name(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) { '＿' } else { c })
        .collect();
    if replaced.is_empty() {
        "attachment.bin".to_owned()
    } else {
        replaced
    }
}

async fn page_cookie_header(page: &Page) -> String {
    match page.get_cookies().await {
        Ok(cookies) => cookies
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; "),
        Err(_) => String::new(),
    }
}

async fn scrape_task_detail(page: &Page, task: &Value, data_dir: &Path) -> Result<Value> {
    let task_id = task
        .get("activity_task_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let attach_dir = data_dir.join(ATTACHMENTS_DIR).join(task_id);
    let mut result = json!({
        "attachments": null,
        "late_submit": null,
        "content_detail": null,
    });

    let existing = list_attachment_files(&attach_dir);
    if !existing.is_empty() {
        let attachments: Vec<Value> = existing
            .iter()
            .map(|f| json!({"name": f, "file": format!("{ATTACHMENTS_DIR}/{task_id}/{f}")}))
            .collect();
        result["attachments"] = Value::Array(attachments);
        let meta_path = attach_dir.join("meta.json");
        if meta_path.is_file()
            && let Ok(raw) = std::fs::read_to_string(&meta_path)
            && let Ok(meta) = serde_json::from_str::<Value>(&raw)
        {
            result["late_submit"] = meta.get("late_submit").cloned().unwrap_or(Value::Null);
            result["content_detail"] = meta.get("content_detail").cloned().unwrap_or(Value::Null);
        }
        return Ok(result);
    }

    let Some(url) = detail_url_for(task) else {
        return Ok(result);
    };

    let handle = CaptureHandle::start(page, CaptureKind::Detail).await;
    let op: Result<String> = async {
        goto_timeout(page, &url, STEP_TIMEOUT).await?;
        tokio::time::sleep(Duration::from_secs(8)).await;
        inner_text_slice(page, 3000).await
    }
    .await;
    let text = match op {
        Ok(text) => text,
        Err(e) => {
            let title: String = task
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .take(20)
                .collect();
            log(&format!(
                "[detail] {title}: 打开详情失败 {}",
                head_chars(&e.to_string(), 80)
            ));
            let _ = handle.stop();
            return Ok(result);
        }
    };
    let caps = handle.stop();

    let mut requirements: Option<String> = None;
    let mut is_delay: Option<bool> = None;
    let mut found: Vec<Value> = Vec::new();
    for cap in &caps {
        let Ok(payload) = serde_json::from_str::<Value>(&cap.body) else {
            continue;
        };
        if let Some(data) = payload.get("data").and_then(|v| v.as_object()) {
            if requirements.is_none() {
                let text_req = py_strip(data.get("requirements").unwrap_or(&Value::Null));
                let desc = py_strip(data.get("description").unwrap_or(&Value::Null));
                let req = if !text_req.is_empty() { text_req } else { desc };
                if !req.is_empty() {
                    requirements = Some(req);
                }
            }
            if is_delay.is_none()
                && let Some(delay) = data.get("isDelay")
                && !delay.is_null()
            {
                is_delay = Some(crate::py_truthy(delay));
            }
        }
        find_attachments(&payload, &mut found);
    }
    if let Some(delay) = is_delay {
        result["late_submit"] = Value::Bool(delay);
    } else if text.contains("禁止迟交") {
        result["late_submit"] = Value::Bool(false);
    } else if text.contains("允许迟交") || text.contains("可迟交") {
        result["late_submit"] = Value::Bool(true);
    }
    if let Some(req) = requirements {
        result["content_detail"] = Value::String(req);
    }

    std::fs::create_dir_all(&attach_dir).ok();
    if !caps.is_empty() {
        let bodies: Vec<Value> = caps.iter().map(|c| Value::String(c.body.clone())).collect();
        let path = attach_dir.join("detail_api.json");
        std::fs::write(&path, serde_json::to_string(&bodies)?).ok();
    }

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(STEP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()?;
    let cookie_header = page_cookie_header(page).await;
    let mut seen_urls: HashSet<String> = HashSet::new();
    for item in &found {
        let Some(url) = item.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        if !seen_urls.insert(url.to_owned()) {
            continue;
        }
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let filename = sanitize_attachment_name(name);
        let dest = attach_dir.join(&filename);
        if dest.exists() {
            continue;
        }
        let mut req = client.get(url).header("User-Agent", UA);
        if !cookie_header.is_empty() {
            req = req.header("Cookie", &cookie_header);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    if let Ok(bytes) = resp.bytes().await {
                        let _ = std::fs::write(&dest, bytes);
                    }
                } else {
                    log(&format!(
                        "[detail] 附件 HTTP {}: {}",
                        status.as_u16(),
                        head_chars(&filename, 40)
                    ));
                }
            }
            Err(e) => {
                log(&format!(
                    "[detail] 附件下载失败 {}: {}",
                    head_chars(&filename, 40),
                    head_chars(&e.to_string(), 60)
                ));
            }
        }
    }

    let meta = json!({
        "late_submit": result.get("late_submit").cloned().unwrap_or(Value::Null),
        "content_detail": result.get("content_detail").cloned().unwrap_or(Value::Null),
    });
    std::fs::write(attach_dir.join("meta.json"), serde_json::to_string(&meta)?).ok();

    let files = list_attachment_files(&attach_dir);
    if !files.is_empty() {
        let attachments: Vec<Value> = files
            .iter()
            .map(|f| json!({"name": f, "file": format!("{ATTACHMENTS_DIR}/{task_id}/{f}")}))
            .collect();
        result["attachments"] = Value::Array(attachments);
    } else {
        result["attachments"] = Value::Null;
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// 内容/目录探测
// ---------------------------------------------------------------------------

async fn detect_autovisor_catalog(page: &Page) -> Option<String> {
    for (name, selector) in AUTOVISOR_CATALOGS {
        let js = format!("document.querySelectorAll({}).length", js_str(selector));
        if let Ok(v) = eval_value(page, &js).await
            && v.as_i64().unwrap_or(0) > 0
        {
            return Some(name.to_owned());
        }
    }
    None
}

async fn detect_catalog_via_video_tab(page: &Page) -> Option<String> {
    if !click_text_exact(page, "课程视频", Duration::from_secs(8)).await {
        return None;
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    detect_autovisor_catalog(page).await
}

async fn detect_aismart_state(page: &Page) -> (Option<bool>, Option<i64>) {
    let mut progress: Option<i64> = None;
    if let Ok(text) = inner_text_slice(page, 20000).await {
        let re = Regex::new(r"学习进度\s*([0-9]+)%").unwrap();
        let pcts: Vec<i64> = re
            .captures_iter(&text)
            .filter_map(|c| c.get(1).and_then(|m| m.as_str().parse::<i64>().ok()))
            .collect();
        if !pcts.is_empty() {
            let positive = pcts.iter().filter(|p| **p > 0).count() as f64;
            progress = Some(round_half_even(100.0 * positive / pcts.len() as f64));
        }
    }
    let mut content: Option<bool> = None;
    if click_text_exact(page, "课程视频", Duration::from_secs(10)).await {
        tokio::time::sleep(Duration::from_secs(6)).await;
        let rows_js = r#"(() => {
  let n = 0;
  for (const row of document.querySelectorAll('.row')) {
    const tags = Array.from(row.querySelectorAll('.info .tag'))
      .map(t => (t.textContent || '').trim());
    if (tags.includes('视频')) n++;
  }
  return n;
})()"#;
        if let Ok(v) = eval_value(page, rows_js).await {
            content = Some(v.as_i64().unwrap_or(0) > 0);
        }
    }
    if content.is_none() {
        let click_js = "(() => { const e = document.querySelector('.item-mask') || document.querySelector('.item-content'); if (e) e.click(); return !!e; })()";
        let _ = eval_value(page, click_js).await;
        tokio::time::sleep(Duration::from_secs(10)).await;
        let pairs_js = r#"(() => {
  const out = [];
  for (const el of document.querySelectorAll('.section-item-collapse-info')) {
    const p = el.querySelector('.progress-text');
    const m = p ? (p.textContent || '').match(/必学\s*(\d+)\s*\/\s*(\d+)/) : null;
    if (m) out.push([parseInt(m[1], 10), parseInt(m[2], 10)]);
  }
  return out;
})()"#;
        if let Ok(pairs) = eval_value(page, pairs_js).await {
            let pairs = pairs.as_array().cloned().unwrap_or_default();
            if !pairs.is_empty() {
                content = Some(true);
                let mut total = 0i64;
                let mut done = 0i64;
                for pair in &pairs {
                    if let Some(arr) = pair.as_array() {
                        let d = arr.first().and_then(|v| v.as_i64()).unwrap_or(0);
                        let t = arr.get(1).and_then(|v| v.as_i64()).unwrap_or(0);
                        total += t;
                        done += d.min(t);
                    }
                }
                progress = Some(if total > 0 {
                    round_half_even(100.0 * done as f64 / total as f64)
                } else {
                    0
                });
            }
        }
    }
    (content, progress)
}

async fn detect_course_state(page: &Page) -> (Option<bool>, Option<i64>) {
    let mut clicked = false;
    for _ in 0..2 {
        if click_leaf(page, "我的学习").await {
            clicked = true;
            break;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    if !clicked {
        return (None, None);
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    let mut content: Option<bool> = None;
    let mut progress: Option<i64> = None;
    for _ in 0..6 {
        let text = match tokio::time::timeout(STEP_TIMEOUT, inner_text_slice(page, 8000)).await {
            Ok(Ok(text)) => text,
            _ => return (None, None),
        };
        let (c, p) = course_state::parse_course_state(&text);
        content = c;
        progress = p;
        if content.is_some() && progress.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
    }
    (content, progress)
}

// ---------------------------------------------------------------------------
// 全局待办
// ---------------------------------------------------------------------------

async fn scan_global_todo(page: &Page, attempts: usize) -> Result<Vec<Value>> {
    let re = Regex::new(r"待完成\(([0-9]+)\)").unwrap();
    let mut items: Vec<Value> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut expected: Option<i64> = None;
    for _ in 0..attempts {
        let handle = CaptureHandle::start(page, CaptureKind::GlobalTodo).await;
        let result: Result<String> = async {
            goto_timeout(page, STUDY_TASK_URL, Duration::from_secs(90)).await?;
            tokio::time::sleep(Duration::from_secs(7)).await;
            eval_string(page, "document.body ? document.body.innerText : ''").await
        }
        .await;
        let caps = handle.stop();
        let text = result?;
        if let Some(m) = re.captures(&text)
            && let Some(v) = m.get(1).and_then(|x| x.as_str().parse::<i64>().ok())
        {
            expected = Some(expected.unwrap_or(0).max(v));
        }
        for cap in caps {
            let Ok(payload) = serde_json::from_str::<Value>(&cap.body) else {
                continue;
            };
            let Some(list) = payload
                .get("data")
                .and_then(|d| d.get("list"))
                .and_then(|v| v.as_array())
            else {
                continue;
            };
            for raw in list {
                let Some(item) = normalize_todo_item(raw) else {
                    continue;
                };
                let key = format!(
                    "{}\u{1f}{}\u{1f}{}",
                    item.get("course_name")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    item.get("activity_task_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or(""),
                    item.get("title").and_then(|v| v.as_str()).unwrap_or("")
                );
                if !seen.insert(key) {
                    continue;
                }
                items.push(item);
            }
        }
        if let Some(exp) = expected
            && items.len() >= exp as usize
        {
            break;
        }
    }
    if let Some(exp) = expected
        && items.len() < exp as usize
    {
        log(&format!(
            "[collector] 全局待办: 警告 页面显示 {exp} 项, 实抓 {} 项 (后端不稳定仍漏抓, 建议人工核对 hike-teaching-center/stu-hike/studyTask)",
            items.len()
        ));
    }
    Ok(items)
}

// ---------------------------------------------------------------------------
// 课程采集
// ---------------------------------------------------------------------------

async fn collect_course(
    browser: &Browser,
    portal: &Page,
    index: usize,
    data_dir: &Path,
) -> Result<Option<Value>> {
    let before: HashSet<String> = browser
        .pages()
        .await?
        .iter()
        .map(|p| p.target_id().as_ref().to_owned())
        .collect();
    let cards = eval_value(portal, cards_js()).await.unwrap_or(Value::Null);
    let card_info = cards
        .as_array()
        .and_then(|a| a.get(index))
        .cloned()
        .unwrap_or_else(|| json!({"title": "", "badge": ""}));
    if debug_enabled() {
        log(&format!(
            "[debug] collect_course({index}) cards={} card={}",
            cards.as_array().map(|a| a.len()).unwrap_or(0),
            card_info
        ));
    }
    let card_title = card_info["title"].as_str().unwrap_or("").to_owned();
    let card_badge = card_info["badge"].as_str().unwrap_or("").to_owned();
    let portal_url_before = portal.url().await.ok().flatten().unwrap_or_default();
    let clicked = eval_bool_timeout(portal, &click_nth_card_js(index), STEP_TIMEOUT).await;
    if !clicked {
        if debug_enabled() {
            log(&format!("[debug] collect_course({index}) click=false"));
        }
        return Ok(None);
    }

    let mut target: Option<Page> = None;
    for round in 0..24 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if let Ok(pages) = browser.pages().await {
            if debug_enabled() && round < 4 {
                let mut infos: Vec<String> = Vec::new();
                for p in &pages {
                    infos.push(format!(
                        "{}:{}",
                        p.target_id().as_ref(),
                        p.url().await.ok().flatten().unwrap_or_default()
                    ));
                }
                log(&format!("[debug] pages round {round}: {infos:?}"));
            }
            for p in pages {
                let id = p.target_id().as_ref().to_owned();
                if before.contains(&id) {
                    continue;
                }
                let url = p.url().await.ok().flatten().unwrap_or_default();
                if url.starts_with("chrome-error") {
                    continue;
                }
                if LOGIN_HOSTS.contains(&url_host(&url).as_str()) {
                    continue;
                }
                target = Some(p);
                break;
            }
        }
        if target.is_none() {
            let portal_url = portal.url().await.ok().flatten().unwrap_or_default();
            if portal_url != portal_url_before
                && portal_url != PORTAL
                && !portal_url.contains("onlineweb")
            {
                target = Some(portal.clone());
            }
        }
        if target.is_some() {
            tokio::time::sleep(Duration::from_secs(4)).await;
            break;
        }
    }
    let Some(target) = target else {
        log(&format!("[collector] {card_title}: 点击后未检测到课程页"));
        return Ok(None);
    };
    let url = target.url().await.ok().flatten().unwrap_or_default();
    let platform = platform_of(&url);
    let mut tasks: Vec<Value> = Vec::new();
    let mut api_hits = 0usize;
    match platform.as_str() {
        "polymas" => {
            match tokio::time::timeout(COURSE_TIMEOUT, scan_polymas_tasks(&target)).await {
                Ok(Ok((t, h))) => {
                    tasks = t;
                    api_hits = h;
                }
                Ok(Err(e)) => {
                    log(&format!(
                        "[collector] {card_title} 采集异常: {}",
                        head_chars(&e.to_string(), 150)
                    ));
                }
                Err(_) => {
                    log(&format!("[collector] {card_title}: 任务采集超时"));
                }
            }
            for task in tasks.iter_mut() {
                let completed = task.get("completed").map(crate::py_truthy).unwrap_or(false);
                let kind = task.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                if completed || kind == "exam" {
                    continue;
                }
                let title: String = task
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(20)
                    .collect();
                match tokio::time::timeout(
                    DETAIL_TIMEOUT,
                    scrape_task_detail(&target, task, data_dir),
                )
                .await
                {
                    Ok(Ok(mut frag)) => {
                        let content_detail = frag
                            .as_object_mut()
                            .and_then(|o| o.remove("content_detail"))
                            .unwrap_or(Value::Null);
                        if let (Some(tobj), Some(fobj)) = (task.as_object_mut(), frag.as_object()) {
                            for (k, v) in fobj {
                                tobj.insert(k.clone(), v.clone());
                            }
                        }
                        if crate::py_truthy(&content_detail)
                            && let Some(tobj) = task.as_object_mut()
                        {
                            tobj.insert("content".into(), content_detail);
                        }
                    }
                    Ok(Err(e)) => {
                        log(&format!(
                            "[collector] 详情异常 {title}: {}",
                            head_chars(&e.to_string(), 80)
                        ));
                    }
                    Err(_) => {
                        log(&format!("[collector] 详情超时: {title}"));
                    }
                }
            }
        }
        "wenda" => {
            match tokio::time::timeout(COURSE_TIMEOUT, scan_wenda_tasks(&target, data_dir)).await {
                Ok(Ok((t, h))) => {
                    tasks = t;
                    api_hits = h;
                }
                Ok(Err(e)) => {
                    log(&format!(
                        "[collector] {card_title} 采集异常: {}",
                        head_chars(&e.to_string(), 150)
                    ));
                }
                Err(_) => {
                    log(&format!("[collector] {card_title}: 任务采集超时"));
                }
            }
        }
        _ => {
            log(&format!(
                "[collector] {card_title}: 未识别平台 {}, 跳过",
                url_host(&url)
            ));
        }
    }

    let mut content_published: Option<bool> = None;
    let mut progress: Option<i64> = None;
    let mut catalog: Option<String> = None;
    if platform == "polymas" {
        for attempt in 0..3 {
            let mut probe: Option<Page> = None;
            let probe_res: Result<()> = async {
                let p = browser.new_page("about:blank").await?;
                probe = Some(p.clone());
                goto_timeout(&p, &url, Duration::from_secs(60)).await?;
                tokio::time::sleep(Duration::from_secs(4)).await;
                close_popups(&p).await;
                let (c, pr) = if url.contains("ai-smart-course") {
                    tokio::time::timeout(Duration::from_secs(90), detect_aismart_state(&p))
                        .await
                        .map_err(|_| anyhow!("__TIMEOUT__"))?
                } else {
                    tokio::time::timeout(Duration::from_secs(45), detect_course_state(&p))
                        .await
                        .map_err(|_| anyhow!("__TIMEOUT__"))?
                };
                content_published = c;
                progress = pr;
                let mut cat = detect_autovisor_catalog(&p).await;
                if cat.is_none() {
                    cat = detect_catalog_via_video_tab(&p).await;
                }
                catalog = cat;
                log(&format!(
                    "[collector] {card_title}: 目录={}",
                    catalog.as_deref().unwrap_or("无(Autovisor 刷不了)")
                ));
                Ok(())
            }
            .await;
            if let Some(p) = probe {
                let _ = p.close().await;
            }
            if let Err(e) = probe_res {
                let msg = e.to_string();
                if msg == "__TIMEOUT__" {
                    log(&format!("[collector] {card_title}: 内容探测超时"));
                } else {
                    log(&format!(
                        "[collector] {card_title} 内容探测异常: {}",
                        head_chars(&msg, 120)
                    ));
                }
            }
            if content_published.is_some() {
                break;
            }
            if attempt == 0 {
                log(&format!("[collector] {card_title}: 探测没结果, 重试一次"));
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }
    }

    if let Ok(pages) = browser.pages().await {
        for p in pages {
            let id = p.target_id().as_ref().to_owned();
            if id == portal.target_id().as_ref() || before.contains(&id) {
                continue;
            }
            let _ = p.close().await;
        }
    }

    let mut course = Map::new();
    course.insert("title".into(), Value::String(card_title));
    course.insert("badge".into(), Value::String(card_badge));
    course.insert("platform".into(), Value::String(platform));
    course.insert("course_home_url".into(), Value::String(url));
    course.insert("tasks".into(), Value::Array(tasks));
    course.insert("api_hits".into(), json!(api_hits));
    course.insert(
        "content_published".into(),
        content_published.map(Value::Bool).unwrap_or(Value::Null),
    );
    course.insert(
        "progress".into(),
        progress.map(|v| json!(v)).unwrap_or(Value::Null),
    );
    course.insert(
        "catalog".into(),
        catalog.map(Value::String).unwrap_or(Value::Null),
    );
    Ok(Some(Value::Object(course)))
}

// ---------------------------------------------------------------------------
// 登录态（只读验活；登录由 Ru41 Rust 侧负责）
// ---------------------------------------------------------------------------

fn load_cookies(cookie_path: &Path) -> Option<Vec<Value>> {
    let raw = std::fs::read_to_string(cookie_path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    match value {
        Value::Array(arr) => Some(arr),
        Value::Object(obj) => obj.get("cookies").and_then(|v| v.as_array()).cloned(),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn polymas_session_valid(cookies: &[Value]) -> bool {
    let mut jar: Vec<(String, String)> = Vec::new();
    for item in cookies {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(name) = obj.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if name.is_empty() || jar.iter().any(|(n, _)| n == name) {
            continue;
        }
        let value = obj.get("value").map(py_str_or_empty).unwrap_or_default();
        jar.push((name.to_owned(), value));
    }
    let ai_poly = jar
        .iter()
        .find(|(n, _)| n == "ai-poly")
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    if ai_poly.is_empty() {
        return false;
    }
    let cookie_header = jar
        .iter()
        .filter(|(n, _)| n != "AI-POLY-UINFO")
        .map(|(n, v)| format!("{n}={v}"))
        .collect::<Vec<_>>()
        .join("; ");
    let uid = jar
        .iter()
        .find(|(n, _)| n == "AI-POLY-UINFO")
        .map(|(_, v)| v.clone())
        .map(|v| percent_decode(&v))
        .and_then(|v| serde_json::from_str::<Value>(&v).ok())
        .and_then(|v| v.get("userNid").cloned())
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(20))
        .build()
    else {
        return false;
    };
    let resp = client
        .post(POLYMAS_API)
        .body("{}")
        .header("Cookie", cookie_header)
        .header("Authorization", ai_poly)
        .header("Zhsuid", uid)
        .header("Content-Type", "application/json;charset=UTF-8")
        .header("Origin", "https://hike-teaching-center.polymas.com")
        .send()
        .await;
    let resp = match resp {
        Ok(r) => r,
        Err(e) => {
            log(&format!(
                "[login] polymas 验活异常: {}",
                head_chars(&e.to_string(), 120)
            ));
            return false;
        }
    };
    let text = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            log(&format!(
                "[login] polymas 验活异常: {}",
                head_chars(&e.to_string(), 120)
            ));
            return false;
        }
    };
    let payload: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(e) => {
            log(&format!(
                "[login] polymas 验活异常: {}",
                head_chars(&e.to_string(), 120)
            ));
            return false;
        }
    };
    let code = payload.get("code").cloned().unwrap_or(Value::Null);
    let code_display = match &code {
        Value::Null => "None".to_owned(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    log(&format!("[login] polymas 验活 code={code_display}"));
    code.as_f64().map(|f| f == 200.0).unwrap_or(false)
}

fn cookies_to_params(cookies: &[Value]) -> Vec<CookieParam> {
    let mut out = Vec::new();
    for item in cookies {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let name = obj.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let value = obj.get("value").map(py_str_or_empty).unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let domain = obj
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let path = obj
            .get("path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("/");
        let mut param = CookieParam::new(name, value);
        if !domain.is_empty() {
            param.domain = Some(domain.to_owned());
        }
        param.path = Some(path.to_owned());
        param.secure = Some(obj.get("secure").and_then(|v| v.as_bool()).unwrap_or(false));
        param.http_only = Some(
            obj.get("httpOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        );
        let expires = obj
            .get("expires")
            .or_else(|| obj.get("expirationDate"))
            .and_then(|v| v.as_f64());
        if let Some(exp) = expires
            && exp > 0.0
        {
            param.expires = Some(TimeSinceEpoch::new(exp));
        }
        if let Some(ss) = obj.get("sameSite").and_then(|v| v.as_str())
            && let Ok(parsed) = ss.parse::<CookieSameSite>()
        {
            param.same_site = Some(parsed);
        }
        out.push(param);
    }
    out
}

fn is_login_page(url: &str) -> bool {
    let host = url_host(url);
    if LOGIN_HOSTS.contains(&host.as_str()) {
        return true;
    }
    // 网页会话失效时 onlineweb 会经 Polymas OAuth 跳登录域；这同样不是「已登录」。
    host.contains("cloudapi.polymas.com") && url.to_lowercase().contains("/oauth/login")
}

fn write_portal_probe(cookie_path: &Path, portal_ok: bool) {
    let path = cookie_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("login_probe.json");
    let payload = json!({"ts": chrono::Utc::now().timestamp(), "portal_ok": portal_ok});
    if let Err(e) = std::fs::write(&path, serde_json::to_string(&payload).unwrap_or_default()) {
        log(&format!(
            "[login] 写门户探针失败(忽略): {}",
            head_chars(&e.to_string(), 120)
        ));
    }
}

async fn wait_for_login_complete(page: &Page, timeout: Duration) {
    let started = Instant::now();
    loop {
        let url = page.url().await.ok().flatten().unwrap_or_default();
        if !is_login_page(&url) {
            return;
        }
        if started.elapsed() >= timeout {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn ensure_login(page: &Page, cookie_path: &Path) -> bool {
    let fresh = match std::fs::read_to_string(cookie_path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Array(arr)) => Some(arr),
            Ok(Value::Object(obj)) => obj.get("cookies").and_then(|v| v.as_array()).cloned(),
            _ => None,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            log(&format!(
                "[login] 读取 cookies.json 失败: {}",
                head_chars(&e.to_string(), 120)
            ));
            return false;
        }
    };
    let Some(fresh) = fresh else {
        log("[login] polymas 会话已失效：等 Ru41 续期（ru41 zhihuishu login），本轮按未登录处理");
        return false;
    };
    if !polymas_session_valid(&fresh).await {
        log("[login] polymas 会话已失效：等 Ru41 续期（ru41 zhihuishu login），本轮按未登录处理");
        return false;
    }
    let params = cookies_to_params(&fresh);
    if let Err(e) = page.execute(SetCookiesParams::new(params)).await {
        log(&format!(
            "[login] 载入 cookies 失败: {}",
            head_chars(&e.to_string(), 120)
        ));
        return false;
    }
    if let Err(e) = goto_timeout(page, LOGIN_URL, Duration::from_secs(60)).await {
        log(&format!(
            "[login] 打开登录页失败: {}",
            head_chars(&e.to_string(), 120)
        ));
        return false;
    }
    wait_for_login_complete(page, Duration::from_secs(10)).await;
    let url = page.url().await.ok().flatten().unwrap_or_default();
    if is_login_page(&url) {
        log("[login] 登录态: 无效(仍停在登录域)");
        write_portal_probe(cookie_path, false);
        return false;
    }
    // 用真浏览器复检门户：polymas 验活有效 ≠ onlineweb 网页会话仍有效。
    let ok = match goto_timeout(page, PORTAL, Duration::from_secs(90)).await {
        Ok(()) => {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let portal_url = page.url().await.ok().flatten().unwrap_or_default();
            !is_login_page(&portal_url) && !portal_url.contains("chooseOrgan")
        }
        Err(_) => false,
    };
    log(&format!(
        "[login] 登录态: {}",
        if ok {
            "有效"
        } else {
            "无效(门户会话失效)"
        }
    ));
    write_portal_probe(cookie_path, ok);
    ok
}

// ---------------------------------------------------------------------------
// 主流程
// ---------------------------------------------------------------------------

async fn run_collect_inner(browser: &Browser, args: &CollectArgs) -> Result<()> {
    let manual_titles: Vec<String> = args
        .courses
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let started = Instant::now();
    let portal = browser.new_page("about:blank").await?;
    match load_cookies(&args.cookies) {
        Some(cookies) if !cookies.is_empty() => {
            let params = cookies_to_params(&cookies);
            match portal.execute(SetCookiesParams::new(params)).await {
                Ok(_) => log("已加载 Cookies!"),
                Err(e) => log(&format!(
                    "[ru41] 载入 Cookies 失败: {}",
                    head_chars(&e.to_string(), 120)
                )),
            }
        }
        _ => log("未找到 Cookies,将跳转至登录页."),
    }

    let login_ok = ensure_login(&portal, &args.cookies).await;
    let mut report = json!({
        "generated_at": now_cst_stamp(),
        "login_ok": login_ok,
        "courses": [],
    });
    let mut todo_items: Vec<Value> = Vec::new();
    if login_ok {
        match tokio::time::timeout(COURSE_TIMEOUT, scan_global_todo(&portal, 3)).await {
            Ok(Ok(items)) => {
                log(&format!("[collector] 全局待办: {} 项", items.len()));
                todo_items = items;
            }
            Ok(Err(e)) => {
                log(&format!(
                    "[collector] 全局待办采集失败(不影响逐课): {}",
                    head_chars(&e.to_string(), 80)
                ));
            }
            Err(_) => {
                log("[collector] 全局待办采集失败(不影响逐课): timeout");
            }
        }
    }

    if !login_ok {
        log("[collector] 未登录, 只输出空报告");
    } else {
        let mut cards: Vec<Value> = Vec::new();
        if goto_portal(&portal).await {
            tokio::time::sleep(Duration::from_secs(3)).await;
            close_popups(&portal).await;
            cards = wait_for_cards(&portal, 15, 2000).await;
        }
        if cards.is_empty() && goto_portal(&portal).await {
            log("[courses] 首次未见课程卡, 点「我的课程」导航再等");
            tokio::time::sleep(Duration::from_secs(3)).await;
            close_popups(&portal).await;
            let _ = click_leaf(&portal, "我的课程").await;
            cards = wait_for_cards(&portal, 10, 2000).await;
        }
        if cards.is_empty() && goto_portal(&portal).await {
            log("[courses] 仍未见课程卡, 回门户长等(慢网)");
            tokio::time::sleep(Duration::from_secs(3)).await;
            close_popups(&portal).await;
            cards = wait_for_cards(&portal, 20, 3000).await;
        }
        log(&format!("[courses] 门户识别 {} 张课程卡", cards.len()));
        if cards.is_empty() && !manual_titles.is_empty() {
            cards = manual_titles
                .iter()
                .map(|title| json!({"title": title, "badge": ""}))
                .collect();
        }

        if !cards.is_empty() {
            let card_rows: Vec<(String, Value)> = cards
                .iter()
                .map(|c| {
                    (
                        c["title"].as_str().unwrap_or("").to_owned(),
                        c["badge"].clone(),
                    )
                })
                .collect();
            let total_cards = card_rows.len();
            for (index, (title, badge)) in card_rows.into_iter().enumerate() {
                let course = match collect_course(browser, &portal, index, &args.data_dir).await {
                    Ok(Some(c)) => c,
                    Ok(None) => json!({
                        "title": title,
                        "badge": badge,
                        "platform": "?",
                        "course_home_url": null,
                        "tasks": [],
                        "api_hits": 0,
                    }),
                    Err(e) => {
                        log(&format!(
                            "[collector] {title} 采集异常: {}",
                            head_chars(&e.to_string(), 120)
                        ));
                        json!({
                            "title": title,
                            "badge": badge,
                            "platform": "?",
                            "course_home_url": null,
                            "tasks": [],
                            "api_hits": 0,
                        })
                    }
                };
                let entry = course_state::build_report_entry(&course);
                if let Some(courses) = report["courses"].as_array_mut() {
                    courses.push(entry);
                }
                let tasks = course
                    .get("tasks")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let pending = tasks
                    .iter()
                    .filter(|t| !t.get("completed").map(crate::py_truthy).unwrap_or(false))
                    .count();
                let platform = course
                    .get("platform")
                    .and_then(|v| v.as_str())
                    .unwrap_or("?");
                let api_hits = course.get("api_hits").and_then(|v| v.as_i64()).unwrap_or(0);
                log(&format!(
                    "[collector] {}({}): {} 任务 ({} 未完成, api={})",
                    course
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&title),
                    platform,
                    tasks.len(),
                    pending,
                    api_hits
                ));
                if index + 1 < total_cards {
                    // 新标签模式点击后门户页仍在课程卡列表，没必要再 goto 一次
                    // （反复重开门户还会撞上 SSO 跳转/慢网）；只有门户被同页
                    // 导航走（没有卡片）时才回门户重等卡片。
                    let still_cards = eval_value(&portal, cards_js())
                        .await
                        .ok()
                        .and_then(|v| v.as_array().map(|a| !a.is_empty()))
                        .unwrap_or(false);
                    if !still_cards && goto_portal(&portal).await {
                        close_popups(&portal).await;
                        wait_for_cards(&portal, 8, 2000).await;
                    }
                }
            }
        }
    }

    merge_global_todo(&mut report, &todo_items);
    let courses_len = report["courses"].as_array().map(|a| a.len()).unwrap_or(0);
    let total_tasks: usize = report["courses"]
        .as_array()
        .map(|courses| {
            courses
                .iter()
                .map(|c| {
                    c.get("tasks")
                        .and_then(|v| v.as_array())
                        .map(|a| a.len())
                        .unwrap_or(0)
                })
                .sum()
        })
        .unwrap_or(0);
    let previous_exists = args.out.is_file();
    if courses_len == 0 && previous_exists && manual_titles.is_empty() {
        log("[collector] 本轮 0 课程, 保留既有报告不覆盖 (如确需清空请手动删除 report.json)");
    } else {
        let text = serde_json::to_string_pretty(&report)?;
        std::fs::write(&args.out, text)
            .with_context(|| format!("写报告失败: {}", args.out.display()))?;
        log(&format!("[collector] 报告已写入 {}", args.out.display()));
    }
    log(&format!(
        "[collector] 完成: {courses_len} 课程 {total_tasks} 任务 (耗时 {}s)",
        started.elapsed().as_secs_f64().round() as u64
    ));
    Ok(())
}

pub async fn run(args: CollectArgs) -> Result<()> {
    let (mut browser, handler) = Browser::connect(&args.cdp_url)
        .await
        .with_context(|| format!("连接浏览器失败: {}", args.cdp_url))?;
    let handler_task = tokio::spawn(async move {
        let mut h = handler;
        while let Some(ev) = h.next().await {
            if ev.is_err() {
                break;
            }
        }
    });
    browser
        .start_incognito_context()
        .await
        .context("创建独立浏览器 context 失败")?;
    let result = run_collect_inner(&browser, &args).await;
    let _ = browser.quit_incognito_context().await;
    handler_task.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::brush_log::{OUTCOME_BRUSHED, OUTCOME_FAILED, OUTCOME_NOTHING};

    #[test]
    fn completed_states_three_valued() {
        let graded = json!({
            "homeworkId": 3939045,
            "title": "第一次线上作业",
            "homeworkScore": 100.0,
            "answerScore": 85.0,
            "status": 4,
            "isShowScore": 1,
            "isComplete": "0",
            "isHomeworkRedo": 1,
            "submitDate": 1787491902000i64,
        });
        assert_eq!(wenda_completed_state(&graded), Value::Bool(true));
        assert_eq!(
            wenda_completed_state(&json!({"homeworkId": 1, "title": "x", "status": 1})),
            Value::Bool(true)
        );
        assert_eq!(
            wenda_completed_state(&json!({"homeworkId": 2, "title": "x", "status": 0})),
            Value::Bool(false)
        );
        assert_eq!(
            wenda_completed_state(&json!({"homeworkId": 3, "title": "x"})),
            Value::Null
        );
        let mut no_clue = graded.clone();
        for key in ["answerScore", "isShowScore", "status"] {
            no_clue[key] = Value::Null;
        }
        assert_eq!(
            wenda_completed_state(&no_clue),
            Value::Null,
            "isComplete 不可信"
        );
        assert_eq!(
            completed_state(&json!({"isCompleted": true})),
            Value::Bool(true)
        );
        assert_eq!(
            completed_state(&json!({"isCompleted": false})),
            Value::Bool(false)
        );
        assert_eq!(
            completed_state(&json!({"isCompleted": "1"})),
            Value::Bool(true)
        );
        assert_eq!(completed_state(&json!({})), Value::Null);
        assert_eq!(completed_state(&json!({"isCompleted": null})), Value::Null);
    }

    #[test]
    fn normalize_time_and_todo_item() {
        let cases = [
            (json!("1794628800000"), "2026-11-14 12:00:00"),
            (json!(1794628800000i64), "2026-11-14 12:00:00"),
            (json!("1794628800"), "2026-11-14 12:00:00"),
            (json!("2026-11-14 12:00:00"), "2026-11-14 12:00:00"),
            (json!("2026-11-14 12:00"), "2026-11-14 12:00"),
            (json!("20261114"), "20261114"),
            (json!("未知"), "未知"),
        ];
        for (raw, want) in cases {
            assert_eq!(normalize_time(&raw), json!(want), "normalize_time({raw})");
        }
        assert_eq!(normalize_time(&Value::Null), Value::Null);
        assert_eq!(normalize_time(&json!("")), Value::Null);
        let item = json!({
            "courseName": "军事理论",
            "title": "第一次线上作业",
            "activityTaskId": "T-1",
            "endTime": "1794628800000",
        });
        let out = normalize_todo_item(&item).unwrap();
        assert_eq!(out["end_at"], json!("2026-11-14 12:00:00"));
        let mut iso = item.clone();
        iso["endTime"] = json!("2026-11-14 12:00:00");
        let out_iso = normalize_todo_item(&iso).unwrap();
        assert_eq!(out_iso["end_at"], json!("2026-11-14 12:00:00"));
    }

    #[test]
    fn merge_global_todo_no_false_drift() {
        let task = json!({
            "activity_task_id": "3939045",
            "title": "第一次线上作业",
            "kind": "assignment",
            "course_id": "x",
            "group_id": null,
            "start_at": null,
            "end_at": "2026-11-14 12:00:00",
            "completed": false,
            "late_submit": null,
            "score": null,
            "content": null,
            "content_published": null,
        });
        let mut report = json!({
            "generated_at": "2026-11-13 09:42:29",
            "login_ok": true,
            "courses": [{
                "title": "军事理论",
                "platform": "polymas",
                "course_home_url": null,
                "content_published": null,
                "tasks": [task.clone()],
            }],
        });
        let raw = json!({
            "courseName": "军事理论",
            "activityTaskId": "3939045",
            "spocCourseId": "x",
            "title": "第一次线上作业",
            "homeworkType": 1,
            "startTime": null,
            "endTime": "1794628800000",
            "content": {},
            "courseType": 0,
            "groupId": null,
        });
        let item = normalize_todo_item(&raw).unwrap();
        merge_global_todo(&mut report, std::slice::from_ref(&item));
        assert_eq!(
            report["courses"][0]["tasks"][0]["end_at"],
            json!("2026-11-14 12:00:00")
        );
        let mut changed = raw.clone();
        changed["endTime"] = json!("2026-11-20 23:59:00");
        let item_changed = normalize_todo_item(&changed).unwrap();
        merge_global_todo(&mut report, &[item_changed]);
        assert_eq!(
            report["courses"][0]["tasks"][0]["end_at"],
            json!("2026-11-14 12:00:00")
        );
        report["courses"][0]["tasks"][0]["completed"] = Value::Bool(true);
        merge_global_todo(&mut report, std::slice::from_ref(&item));
        assert_eq!(
            report["courses"][0]["tasks"][0]["completed"],
            Value::Bool(true)
        );
        report["courses"][0]["tasks"][0]["completed"] = Value::Null;
        merge_global_todo(&mut report, &[item]);
        assert_eq!(
            report["courses"][0]["tasks"][0]["completed"],
            Value::Bool(false)
        );
    }

    #[test]
    fn to_contract_fields() {
        let raw = json!({
            "activityTaskId": "A1",
            "title": " 作业一 ",
            "courseId": "c1",
            "startTime": "2026-10-23 00:00:00",
            "endTime": "1794628800000",
            "isCompleted": "true",
            "type": 5,
            "totalScore": 20.0,
            "content": " 描述 ",
        });
        let task = to_contract(&raw);
        assert_eq!(task["activity_task_id"], json!("A1"));
        assert_eq!(task["title"], json!("作业一"));
        assert_eq!(task["kind"], json!("assignment"));
        assert_eq!(task["end_at"], json!("2026-11-14 12:00:00"));
        assert_eq!(task["completed"], json!(true));
        assert_eq!(task["content"], json!("描述"));
        let exam =
            to_contract(&json!({"activityTaskId": "E1", "title": "考试", "examDuration": 60}));
        assert_eq!(exam["kind"], json!("exam"));
        assert_eq!(exam["exam_duration_minutes"], json!(60));
    }

    #[test]
    fn find_attachments_walks_nested() {
        let payload = json!({
            "data": {
                "requirementFileList": [
                    {"fileName": "a.docx", "ossUrl": "https://oss.example/a.docx"},
                    {"name": "b.pdf", "url": "https://oss.example/b.pdf"},
                    {"name": "noturl", "url": "ftp://x"},
                ]
            }
        });
        let mut found = Vec::new();
        find_attachments(&payload, &mut found);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0]["name"], json!("a.docx"));
    }

    #[test]
    fn platform_and_brush_outcome_constants_smoke() {
        assert_eq!(
            platform_of("https://hike-teaching-center.polymas.com/x"),
            "polymas"
        );
        assert_eq!(platform_of("https://wenda.zhihuishu.com/x"), "wenda");
        assert_eq!(platform_of("https://example.com/x"), "?");
        assert_eq!(OUTCOME_BRUSHED, "brushed");
        assert_eq!(OUTCOME_FAILED, "failed");
        assert_eq!(OUTCOME_NOTHING, "nothing_to_do");
    }
}
