//! 刷课轮次日志：brush_log.json 的读写与「这一轮干了什么」的结论。
//!
//! 与旧 `brush_log.py` 完全对齐（serde_json 保留字段顺序）：
//! - generated_at 是 UTC naive 串 `YYYY-MM-DD HH:MM:SS`
//! - outcome: brushed / nothing_to_do / failed
//! - 原子写（先 .tmp 再 rename）
use std::path::Path;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};

use crate::py_truthy;

pub const OUTCOME_BRUSHED: &str = "brushed";
pub const OUTCOME_NOTHING: &str = "nothing_to_do";
pub const OUTCOME_FAILED: &str = "failed";
pub const OUTCOMES: [&str; 3] = [OUTCOME_BRUSHED, OUTCOME_NOTHING, OUTCOME_FAILED];

pub fn utc_stamp(now: Option<DateTime<Utc>>) -> String {
    now.unwrap_or_else(Utc::now)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

fn scalar_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

pub fn write_round(
    path: &Path,
    results: Option<&[Value]>,
    outcome: &str,
    reason: Option<&str>,
    targets_generated_at: Option<&str>,
    now: Option<DateTime<Utc>>,
) -> Result<Value> {
    if !OUTCOMES.contains(&outcome) {
        anyhow::bail!("未知的 outcome: {outcome}(只能是 {OUTCOMES:?})");
    }
    let payload = json!({
        "generated_at": utc_stamp(now),
        "outcome": outcome,
        "reason": reason,
        "targets_generated_at": targets_generated_at,
        "results": results.map(|r| r.to_vec()).unwrap_or_default(),
    });
    let tmp = format!("{}.tmp", path.display());
    let text = serde_json::to_string_pretty(&payload)?;
    std::fs::write(&tmp, text).with_context(|| format!("写 {tmp} 失败"))?;
    std::fs::rename(&tmp, path).with_context(|| format!("重命名 {tmp} 失败"))?;
    Ok(payload)
}

/// 读一轮日志；文件不存在/坏了都当空（Value::Object 空）。
pub fn read_round(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| Value::Object(Map::new()))
}

/// 这一轮的结论。老日志没有 outcome 字段 ⇒ 按 results 推断。
pub fn round_outcome(log: Option<&Value>) -> &'static str {
    let Some(log) = log else {
        return OUTCOME_NOTHING;
    };
    if let Some(outcome) = log.get("outcome").and_then(|v| v.as_str()).map(str::trim)
        && OUTCOMES.contains(&outcome)
    {
        return match outcome {
            OUTCOME_BRUSHED => OUTCOME_BRUSHED,
            OUTCOME_NOTHING => OUTCOME_NOTHING,
            _ => OUTCOME_FAILED,
        };
    }
    if log
        .get("results")
        .and_then(|v| v.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false)
    {
        OUTCOME_BRUSHED
    } else {
        OUTCOME_NOTHING
    }
}

fn array_len(value: Option<&Value>) -> usize {
    match value {
        Some(Value::Array(a)) => a.len(),
        Some(Value::String(s)) if !s.is_empty() => 1,
        Some(Value::Object(o)) if !o.is_empty() => 1,
        Some(v)
            if py_truthy(v)
                && !matches!(v, Value::Array(_) | Value::String(_) | Value::Object(_)) =>
        {
            1
        }
        _ => 0,
    }
}

/// 按本轮的结果判定 (outcome, reason)。
pub fn classify_results(results: Option<&[Value]>) -> (String, Option<String>) {
    let items: Vec<&Value> = results
        .unwrap_or(&[])
        .iter()
        .filter(|r| r.is_object())
        .collect();
    let mut watched = 0usize;
    let mut browsed = 0usize;
    let mut failed = 0usize;
    for item in &items {
        watched += array_len(item.get("watched"));
        browsed += array_len(item.get("browsed"));
        failed += array_len(item.get("failed"));
    }
    let errors: Vec<&&Value> = items
        .iter()
        .filter(|r| r.get("error").map(py_truthy).unwrap_or(false))
        .collect();
    if watched > 0 || browsed > 0 {
        return (OUTCOME_BRUSHED.to_owned(), None);
    }
    if failed > 0 || !errors.is_empty() {
        let mut detail: Vec<String> = Vec::new();
        for item in errors.iter().take(3) {
            let title = match item.get("title") {
                Some(v) if py_truthy(v) => scalar_to_string(v),
                _ => "未命名".to_owned(),
            };
            let err = item
                .get("error")
                .map(scalar_to_string)
                .unwrap_or_else(|| "None".to_owned());
            let err: String = err.chars().take(80).collect();
            detail.push(format!("{title}: {err}"));
        }
        if failed > 0 {
            detail.push(format!("{failed} 个资源没刷成"));
        }
        let reason = if detail.is_empty() {
            "这一轮没刷成".to_owned()
        } else {
            detail.join("，")
        };
        return (OUTCOME_FAILED.to_owned(), Some(reason));
    }
    (
        OUTCOME_NOTHING.to_owned(),
        Some("没有需要刷的视频/文档(都已完成)".to_owned()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_outcome_fallbacks() {
        assert_eq!(round_outcome(None), OUTCOME_NOTHING);
        assert_eq!(
            round_outcome(Some(&json!({"outcome": "failed"}))),
            OUTCOME_FAILED
        );
        assert_eq!(
            round_outcome(Some(&json!({"results": [{"title": "x"}]}))),
            OUTCOME_BRUSHED
        );
        assert_eq!(
            round_outcome(Some(&json!({"results": []}))),
            OUTCOME_NOTHING
        );
    }

    #[test]
    fn classify_results_matches_python_semantics() {
        assert_eq!(
            classify_results(Some(&[json!({"watched": ["a"], "failed": ["b"]})])),
            (OUTCOME_BRUSHED.to_owned(), None)
        );
        let (outcome, reason) = classify_results(Some(&[json!({
            "title": "课", "error": "炸了", "failed": ["x"]
        })]));
        assert_eq!(outcome, OUTCOME_FAILED);
        assert!(reason.unwrap().contains("课: 炸了"));
        let (outcome, reason) = classify_results(Some(&[json!({"failed": ["x"]})]));
        assert_eq!(outcome, OUTCOME_FAILED);
        assert!(reason.unwrap().contains("1 个资源没刷成"));
        assert_eq!(
            classify_results(None),
            (
                OUTCOME_NOTHING.to_owned(),
                Some("没有需要刷的视频/文档(都已完成)".to_owned())
            )
        );
    }
}
