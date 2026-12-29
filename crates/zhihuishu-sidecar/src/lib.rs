pub mod brush_log;
pub mod collector;
pub mod course_state;
pub mod login;
pub mod no_video_courses;
pub mod plan_targets;
pub mod polymas_state;
pub mod serve;
pub mod timeutil;

use std::io::Write;

/// 统一的日志输出（与旧 Python sidecar 的 `print(..., flush=True)` 对齐）。
pub fn log_line(prefix: &str, message: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(
        out,
        "[{prefix}] {} {}",
        timeutil::local_now().format("%Y-%m-%d %H:%M:%S"),
        message
    );
    let _ = out.flush();
}

pub fn log(message: &str) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{message}");
    let _ = out.flush();
}

/// Python 真值语义（`if value:` / `value or default`）。
pub fn py_truthy(value: &serde_json::Value) -> bool {
    use serde_json::Value;
    match value {
        Value::Null => false,
        Value::Bool(v) => *v,
        Value::Number(n) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn py_or<'a>(
    left: &'a serde_json::Value,
    right: &'a serde_json::Value,
) -> &'a serde_json::Value {
    if py_truthy(left) { left } else { right }
}
