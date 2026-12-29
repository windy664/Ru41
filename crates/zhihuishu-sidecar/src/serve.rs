//! sidecar HTTP 服务：给 ru41 插件提供 `/health` `/status` `/brush` `/targets/refresh`。
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, extract::DefaultBodyLimit};
use chrono::{DateTime, FixedOffset, Timelike};
use serde_json::{Map, Value, json};
use tokio::process::Command;

use crate::brush_log::{OUTCOME_FAILED, OUTCOME_NOTHING, round_outcome};
use crate::timeutil::{cst_stamp, local_now, local_tz_name, parse_generated_at};

fn env_i64(name: &str, default: i64) -> i64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(default)
}

fn read_json(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .unwrap_or_else(|| json!({}))
}

fn seq_len(v: Option<&Value>) -> usize {
    match v {
        Some(Value::Array(a)) => a.len(),
        Some(Value::String(s)) => s.chars().count(),
        Some(Value::Object(o)) => o.len(),
        _ => 0,
    }
}

fn course_summary(targets: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(courses) = targets.get("courses").and_then(|v| v.as_array()) else {
        return out;
    };
    for course in courses {
        let get = |k: &str| course.get(k).cloned().unwrap_or(Value::Null);
        let mut obj = Map::new();
        obj.insert("title".into(), get("title"));
        obj.insert("engine".into(), get("engine"));
        obj.insert("progress".into(), get("progress"));
        obj.insert("url".into(), get("url"));
        out.push(Value::Object(obj));
    }
    out
}

pub fn due_decision_values(
    round_log: &Value,
    targets: Option<&Value>,
    busy: bool,
    now: DateTime<FixedOffset>,
    daily_hour: i64,
    cutoff_hour: i64,
) -> (bool, String) {
    if busy {
        return (false, "上一轮还没跑完".to_owned());
    }
    let last = parse_generated_at(round_log.get("generated_at").and_then(|v| v.as_str()));
    let outcome = round_outcome(Some(round_log));
    let last_targets = round_log
        .get("targets_generated_at")
        .and_then(|v| v.as_str());
    let current_targets = targets
        .and_then(|t| t.get("generated_at"))
        .and_then(|v| v.as_str());

    if let Some(last) = last
        && last.date_naive() == now.date_naive()
        && last.hour() as i64 >= cutoff_hour
    {
        let stamp = last.format("%m-%d %H:%M");
        if outcome == OUTCOME_FAILED {
            return (true, format!("上一轮没跑成（{stamp}），该重试"));
        }
        if outcome == OUTCOME_NOTHING {
            if let (Some(cur), Some(last_t)) = (current_targets, last_targets)
                && !cur.is_empty()
                && !last_t.is_empty()
                && cur != last_t
            {
                return (true, format!("目标清单有更新（{cur}），该刷"));
            }
            return (false, format!("今天已经查过：没有要刷的课（{stamp}）"));
        }
        return (false, format!("今天已经刷过一轮（{stamp}）"));
    }
    if (now.hour() as i64) < daily_hour {
        return (
            false,
            format!(
                "还没到开工点（{daily_hour} 点，现在 {}）",
                now.format("%H:%M")
            ),
        );
    }
    if let Some(last) = last {
        if last.date_naive() == now.date_naive() {
            return (
                true,
                format!("凌晨 {} 那轮不算今天，今天该刷", last.format("%m-%d %H:%M")),
            );
        }
        return (
            true,
            format!("上次是 {}，今天该刷", last.format("%m-%d %H:%M")),
        );
    }
    (true, "还没刷过，今天该刷".to_owned())
}

pub fn due_decision(round_log: &Value, targets: Option<&Value>, busy: bool) -> (bool, String) {
    due_decision_values(
        round_log,
        targets,
        busy,
        local_now(),
        env_i64("SIDECAR_DAILY_HOUR", 19),
        env_i64("SIDECAR_LATE_NIGHT_CUTOFF_HOUR", 6),
    )
}

pub fn round_view(round_log: &Value) -> Value {
    let outcome = round_outcome(Some(round_log));
    let parsed = parse_generated_at(round_log.get("generated_at").and_then(|v| v.as_str()));
    let results: Vec<Value> = round_log
        .get("results")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .map(|r| {
                    let mut obj = Map::new();
                    obj.insert(
                        "title".into(),
                        r.get("title").cloned().unwrap_or(Value::Null),
                    );
                    obj.insert("watched".into(), json!(seq_len(r.get("watched"))));
                    obj.insert("browsed".into(), json!(seq_len(r.get("browsed"))));
                    obj.insert("failed".into(), json!(seq_len(r.get("failed"))));
                    obj.insert(
                        "error".into(),
                        r.get("error").cloned().unwrap_or(Value::Null),
                    );
                    obj.insert(
                        "progress_after".into(),
                        r.get("progress_after").cloned().unwrap_or(Value::Null),
                    );
                    Value::Object(obj)
                })
                .collect()
        })
        .unwrap_or_default();
    let mut obj = Map::new();
    obj.insert(
        "generated_at".into(),
        cst_stamp(round_log.get("generated_at").and_then(|v| v.as_str()))
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    obj.insert(
        "round_date".into(),
        parsed
            .map(|d| Value::String(d.format("%Y-%m-%d").to_string()))
            .unwrap_or(Value::Null),
    );
    obj.insert("outcome".into(), Value::String(outcome.to_owned()));
    obj.insert("skipped".into(), Value::Bool(outcome == OUTCOME_NOTHING));
    obj.insert(
        "reason".into(),
        round_log.get("reason").cloned().unwrap_or(Value::Null),
    );
    obj.insert(
        "targets_generated_at".into(),
        round_log
            .get("targets_generated_at")
            .cloned()
            .unwrap_or(Value::Null),
    );
    obj.insert("results".into(), Value::Array(results));
    Value::Object(obj)
}

fn report_courses(report: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let Some(courses) = report.get("courses").and_then(|v| v.as_array()) else {
        return out;
    };
    for course in courses {
        if !course.is_object() {
            continue;
        }
        let get = |k: &str| course.get(k).cloned().unwrap_or(Value::Null);
        let mut obj = Map::new();
        obj.insert("title".into(), get("title"));
        obj.insert("platform".into(), get("platform"));
        obj.insert("progress".into(), get("progress"));
        obj.insert("content_published".into(), get("content_published"));
        out.push(Value::Object(obj));
    }
    out
}

pub fn status_payload_at(
    data_dir: &Path,
    busy: bool,
    now: DateTime<FixedOffset>,
    daily_hour: i64,
    cutoff_hour: i64,
) -> Value {
    let targets = read_json(&data_dir.join("targets.json"));
    let brush_log_data = read_json(&data_dir.join("brush_log.json"));
    let report = read_json(&data_dir.join("report.json"));
    let courses = report
        .get("courses")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let ready: Vec<Value> = courses
        .iter()
        .filter(|c| c.get("content_published") == Some(&Value::Bool(true)))
        .map(|c| c.get("title").cloned().unwrap_or(Value::Null))
        .collect();
    let (due, due_reason) = due_decision_values(
        &brush_log_data,
        Some(&targets),
        busy,
        now,
        daily_hour,
        cutoff_hour,
    );
    let mut obj = Map::new();
    obj.insert("ok".into(), Value::Bool(true));
    obj.insert("busy".into(), Value::Bool(busy));
    obj.insert(
        "now_local".into(),
        Value::String(now.format("%Y-%m-%d %H:%M:%S").to_string()),
    );
    obj.insert("timezone".into(), Value::String(local_tz_name()));
    obj.insert("due".into(), Value::Bool(due));
    obj.insert("due_reason".into(), Value::String(due_reason));
    obj.insert("daily_hour".into(), json!(daily_hour));
    obj.insert(
        "generated_at".into(),
        cst_stamp(brush_log_data.get("generated_at").and_then(|v| v.as_str()))
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    obj.insert(
        "targets_generated_at".into(),
        targets.get("generated_at").cloned().unwrap_or(Value::Null),
    );
    obj.insert("courses".into(), Value::Array(course_summary(&targets)));
    obj.insert("last_round".into(), round_view(&brush_log_data));
    let tasks_len = report
        .get("tasks")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let report_view = json!({
        "generated_at": report.get("generated_at").cloned().unwrap_or(Value::Null),
        "login_ok": report.get("login_ok").cloned().unwrap_or(Value::Null),
        "courses": courses.len(),
        "tasks": tasks_len,
        "content_ready": ready,
        "course_states": report_courses(&report),
    });
    obj.insert("report".into(), report_view);
    Value::Object(obj)
}

#[derive(Clone)]
pub struct AppState {
    pub data_dir: PathBuf,
    pub brush_bin: PathBuf,
    pub busy: Arc<AtomicBool>,
    pub daily_hour: i64,
    pub cutoff_hour: i64,
}

impl AppState {
    pub fn new(data_dir: PathBuf, brush_bin: PathBuf) -> Self {
        Self {
            data_dir,
            brush_bin,
            busy: Arc::new(AtomicBool::new(false)),
            daily_hour: env_i64("SIDECAR_DAILY_HOUR", 19),
            cutoff_hour: env_i64("SIDECAR_LATE_NIGHT_CUTOFF_HOUR", 6),
        }
    }

    pub fn status_payload(&self) -> Value {
        status_payload_at(
            &self.data_dir,
            self.busy.load(Ordering::SeqCst),
            local_now(),
            self.daily_hour,
            self.cutoff_hour,
        )
    }
}

fn json_resp(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

async fn log_middleware(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let resp = next.run(req).await;
    crate::log_line(
        "serve",
        &format!(
            "http \"{} {} HTTP/1.1\" {} -",
            method,
            path,
            resp.status().as_u16()
        ),
    );
    resp
}

async fn get_root(State(state): State<AppState>) -> Response {
    json_resp(
        StatusCode::OK,
        json!({"ok": true, "busy": state.busy.load(Ordering::SeqCst)}),
    )
}

async fn get_status(State(state): State<AppState>) -> Response {
    json_resp(StatusCode::OK, state.status_payload())
}

fn body_int(body: &Value, key: &str, default: i64) -> i64 {
    let v = body.get(key).unwrap_or(&Value::Null);
    if !crate::py_truthy(v) {
        return default;
    }
    match v {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Value::String(s) => s.trim().parse::<i64>().unwrap_or(default),
        Value::Bool(b) => {
            if *b {
                1
            } else {
                default
            }
        }
        _ => default,
    }
}

fn work_dir() -> PathBuf {
    if Path::new("/app").is_dir() {
        PathBuf::from("/app")
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    }
}

fn tail_chars(s: &str, n: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= n {
        s.to_owned()
    } else {
        chars[chars.len() - n..].iter().collect()
    }
}

fn head_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

async fn run_brush(state: &AppState, total_minutes: i64, max_courses: i64) -> Value {
    let started = Instant::now();
    let per_course = env_i64("SIDECAR_PER_COURSE_MINUTES", 30);
    let cookies = state.data_dir.join("cookies.json");
    let targets = state.data_dir.join("targets.json");
    let log_path = state.data_dir.join("brush_log.json");
    let cmd_desc = format!(
        "{:?} --cookies {} brush-targets --targets {} --log {} --total-minutes {} --max-courses {} --limit-min {}",
        state.brush_bin,
        cookies.display(),
        targets.display(),
        log_path.display(),
        total_minutes,
        max_courses,
        per_course
    );
    crate::log_line("serve", &format!("开始刷课(Rust): {cmd_desc}"));
    let timeout_secs = std::cmp::max(900, total_minutes * 60 + 900);
    let mut cmd = Command::new(&state.brush_bin);
    cmd.arg("--cookies")
        .arg(&cookies)
        .arg("brush-targets")
        .arg("--targets")
        .arg(&targets)
        .arg("--log")
        .arg(&log_path)
        .arg("--total-minutes")
        .arg(total_minutes.to_string())
        .arg("--max-courses")
        .arg(max_courses.to_string())
        .arg("--limit-min")
        .arg(per_course.to_string())
        .current_dir(work_dir())
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let result = tokio::time::timeout(Duration::from_secs(timeout_secs as u64), cmd.output()).await;
    match result {
        Ok(Ok(output)) => {
            let elapsed = started.elapsed().as_secs() as i64;
            let code = output.status.code().unwrap_or(-1);
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let combined = format!("{stdout}{stderr}");
            let tail = tail_chars(&combined, 1200);
            crate::log_line(
                "serve",
                &format!("刷课结束, 退出码 {code}, 用时 {elapsed} 秒; {tail}"),
            );
            let mut obj = Map::new();
            obj.insert("ok".into(), Value::Bool(code == 0));
            obj.insert("exit_code".into(), json!(code));
            obj.insert("elapsed_secs".into(), json!(elapsed));
            if code != 0 {
                obj.insert("error".into(), Value::String(head_chars(&tail, 300)));
            }
            Value::Object(obj)
        }
        Ok(Err(err)) => {
            let msg = format!("刷课异常: {err}");
            crate::log_line("serve", &msg);
            json!({"ok": false, "error": head_chars(&err.to_string(), 300)})
        }
        Err(_) => {
            let msg = format!("刷课超时（{timeout_secs} 秒）");
            crate::log_line("serve", &msg);
            json!({"ok": false, "error": msg})
        }
    }
}

async fn post_brush(State(state): State<AppState>, body: Bytes) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({}));
    let body = if parsed.is_object() {
        parsed
    } else {
        json!({})
    };
    if state
        .busy
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return json_resp(
            StatusCode::CONFLICT,
            json!({"ok": false, "error": "上一轮还没跑完"}),
        );
    }
    let total_minutes = body_int(&body, "total_minutes", 120);
    let max_courses = body_int(&body, "max_courses", 0);
    let mut result = run_brush(&state, total_minutes, max_courses).await;
    state.busy.store(false, Ordering::SeqCst);
    let ok = result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    if let Some(obj) = result.as_object_mut() {
        obj.insert("status".into(), state.status_payload());
    }
    json_resp(
        if ok {
            StatusCode::OK
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        },
        result,
    )
}

async fn refresh_targets() -> Value {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(err) => return json!({"ok": false, "error": head_chars(&err.to_string(), 300)}),
    };
    let started = Instant::now();
    let mut cmd = Command::new(exe);
    cmd.arg("plan-targets")
        .current_dir(work_dir())
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let result = tokio::time::timeout(Duration::from_secs(600), cmd.output()).await;
    match result {
        Ok(Ok(output)) => {
            let code = output.status.code().unwrap_or(-1);
            crate::log_line("serve", &format!("plan_targets 退出码 {code}"));
            let stdout = String::from_utf8_lossy(&output.stdout);
            let tail = tail_chars(&stdout, 800);
            json!({"ok": code == 0, "output": tail})
        }
        Ok(Err(err)) => {
            let msg = format!("plan_targets 异常: {err}");
            crate::log_line("serve", &msg);
            json!({"ok": false, "error": head_chars(&err.to_string(), 300)})
        }
        Err(_) => {
            let msg = format!(
                "plan_targets 超时（{} 秒）",
                started.elapsed().as_secs().max(600)
            );
            crate::log_line("serve", &msg);
            json!({"ok": false, "error": msg})
        }
    }
}

async fn post_refresh(State(state): State<AppState>) -> Response {
    let mut result = refresh_targets().await;
    let ok = result.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
    if let Some(obj) = result.as_object_mut() {
        obj.insert("status".into(), state.status_payload());
    }
    json_resp(
        if ok {
            StatusCode::OK
        } else {
            StatusCode::INTERNAL_SERVER_ERROR
        },
        result,
    )
}

async fn fallback(uri: axum::http::Uri) -> Response {
    let path = uri.path().trim_end_matches('/');
    let path = if path.is_empty() { "/" } else { path };
    json_resp(
        StatusCode::NOT_FOUND,
        json!({"ok": false, "error": format!("未知路径 {path}")}),
    )
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(get_root))
        .route("/health", get(get_root))
        .route("/status", get(get_status))
        .route("/brush", post(post_brush))
        .route("/targets/refresh", post(post_refresh))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(middleware::from_fn(log_middleware))
        .fallback(fallback)
        .with_state(state)
}

pub async fn run(host: &str, port: u16, data_dir: PathBuf, brush_bin: PathBuf) -> Result<()> {
    let state = AppState::new(data_dir.clone(), brush_bin);
    let app = router(state);
    let listener = tokio::net::TcpListener::bind((host, port))
        .await
        .with_context(|| format!("监听 {host}:{port} 失败"))?;
    crate::log_line("serve", &format!("sidecar 服务启动: http://{host}:{port}"));
    crate::log_line("serve", &format!("数据目录: {}", data_dir.display()));
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
            crate::log_line("serve", "收到中断, 退出");
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn cst_dt(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<FixedOffset> {
        crate::timeutil::cst()
            .with_ymd_and_hms(y, m, d, h, min, 0)
            .single()
            .unwrap()
    }

    fn utc_stamp_for(now: DateTime<FixedOffset>) -> String {
        now.with_timezone(&chrono::Utc)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    }

    #[test]
    fn cst_stamp_conversions() {
        assert_eq!(
            cst_stamp(Some("2026-11-26 12:49:00")).as_deref(),
            Some("2026-11-26 20:49:00")
        );
        assert_eq!(
            cst_stamp(Some("2026-11-26 16:52:00")).as_deref(),
            Some("2026-11-27 00:52:00")
        );
        assert_eq!(cst_stamp(None), None);
        assert_eq!(cst_stamp(Some("")).as_deref(), Some(""));
        assert_eq!(cst_stamp(Some("不是时间")).as_deref(), Some("不是时间"));
    }

    #[test]
    fn due_decision_cases() {
        let now = cst_dt(2026, 11, 27, 19, 0);
        let call = |now, log: Value, targets: Option<Value>| {
            due_decision_values(&log, targets.as_ref(), false, now, 19, 6)
        };
        let (due, _) = call(now, json!({"generated_at": "2026-11-26 16:52:00"}), None);
        assert!(due);
        let (due, _) = call(now, json!({"generated_at": "2026-11-26 07:10:00"}), None);
        assert!(due);
        let (due, _) = call(
            now,
            json!({"generated_at": "2026-11-27 07:10:00", "outcome": "brushed"}),
            None,
        );
        assert!(!due);
        let (due, _) = call(
            cst_dt(2026, 11, 27, 10, 0),
            json!({"generated_at": "2026-11-27 07:10:00", "outcome": "brushed"}),
            None,
        );
        assert!(!due);
        let (due, _) = call(now, json!({"generated_at": ""}), None);
        assert!(due);
        let (due, reason) = call(
            cst_dt(2026, 11, 27, 20, 0),
            json!({"generated_at": "2026-11-27 11:05:00", "outcome": "nothing_to_do"}),
            None,
        );
        assert!(!due);
        assert!(reason.contains("没有要刷的课"));
        let (due, _) = call(
            cst_dt(2026, 11, 27, 20, 0),
            json!({"generated_at": "2026-11-27 11:05:00", "outcome": "failed"}),
            None,
        );
        assert!(due);
    }

    #[test]
    fn status_payload_round_trip() {
        let dir = std::env::temp_dir().join(format!("serve-status-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = cst_dt(2026, 11, 27, 20, 0);
        let write = |name: &str, v: Value| {
            std::fs::write(dir.join(name), serde_json::to_string(&v).unwrap()).unwrap();
        };
        write(
            "brush_log.json",
            json!({
                "generated_at": utc_stamp_for(now),
                "outcome": "nothing_to_do",
                "reason": "没有要刷的课(targets.json 里没有带引擎的条目)",
                "targets_generated_at": "2026-11-30 04:34:21",
                "results": [],
            }),
        );
        write(
            "targets.json",
            json!({"generated_at": "2026-11-30 04:34:21", "courses": []}),
        );
        write(
            "report.json",
            json!({
                "generated_at": "2026-11-30 19:20:11",
                "login_ok": true,
                "courses": [],
                "tasks": [],
            }),
        );
        let payload = status_payload_at(&dir, false, now, 19, 6);
        let rv = &payload["last_round"];
        assert_eq!(rv["outcome"], json!("nothing_to_do"));
        assert_eq!(rv["skipped"], json!(true));
        assert_eq!(rv["round_date"], json!(now.format("%Y-%m-%d").to_string()));
        assert!(rv["reason"].is_string());
        assert_eq!(rv["targets_generated_at"], json!("2026-11-30 04:34:21"));
        assert_eq!(payload["due"], json!(false));
        assert!(
            payload["due_reason"]
                .as_str()
                .unwrap()
                .contains("没有要刷的课")
        );

        write(
            "targets.json",
            json!({"generated_at": "2026-11-30 19:20:11", "courses": []}),
        );
        let log: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("brush_log.json")).unwrap())
                .unwrap();
        let targets: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("targets.json")).unwrap())
                .unwrap();
        let (due, reason) = due_decision_values(&log, Some(&targets), false, now, 19, 6);
        assert!(due);
        assert!(reason.contains("目标清单有更新"));

        write(
            "brush_log.json",
            json!({
                "generated_at": utc_stamp_for(now),
                "outcome": "failed",
                "reason": "刷课异常: cookies 失效",
                "results": [],
            }),
        );
        let log: Value =
            serde_json::from_str(&std::fs::read_to_string(dir.join("brush_log.json")).unwrap())
                .unwrap();
        let (due, reason) = due_decision_values(&log, Some(&targets), false, now, 19, 6);
        assert!(due);
        assert!(reason.contains("没跑成"));

        write(
            "brush_log.json",
            json!({
                "generated_at": utc_stamp_for(now),
                "outcome": "brushed",
                "results": [{"title": "程序设计基础", "watched": ["a"], "browsed": ["b", "c"]}],
            }),
        );
        let payload = status_payload_at(&dir, false, now, 19, 6);
        assert_eq!(payload["due"], json!(false));
        assert!(
            payload["due_reason"]
                .as_str()
                .unwrap()
                .contains("今天已经刷过一轮")
        );
        assert_eq!(payload["last_round"]["results"][0]["browsed"], json!(2));
        assert_eq!(payload["last_round"]["results"][0]["watched"], json!(1));

        write(
            "brush_log.json",
            json!({
                "generated_at": utc_stamp_for(now - chrono::Duration::days(2)),
                "outcome": "brushed",
                "results": [{"title": "程序设计基础"}],
            }),
        );
        let payload = status_payload_at(&dir, false, now, 19, 6);
        assert_eq!(payload["due"], json!(true));
        assert_eq!(
            payload["last_round"]["round_date"],
            json!(
                (now - chrono::Duration::days(2))
                    .format("%Y-%m-%d")
                    .to_string()
            )
        );

        write(
            "report.json",
            json!({
                "generated_at": "2026-11-30 19:20:11",
                "login_ok": true,
                "tasks": [],
                "courses": [
                    {"title": "程序设计基础", "platform": "polymas", "progress": 100, "content_published": true},
                    {"title": "军事理论", "platform": "wenda", "progress": null, "content_published": null},
                ],
            }),
        );
        let payload = status_payload_at(&dir, false, now, 19, 6);
        let states = payload["report"]["course_states"].as_array().unwrap();
        assert_eq!(states.len(), 2);
        assert_eq!(states[0]["progress"], json!(100));
        assert_eq!(states[0]["content_published"], json!(true));
        assert_eq!(states[1]["progress"], Value::Null);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
