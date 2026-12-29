//! 课程状态 → 报告条目。
//!
//! 与旧 `course_state.py` 完全对齐：
//! 1. `content_published` 只能用资源数判断，不能用「总学习进度」；
//! 2. `build_report_entry` 是白名单式拷贝（`badge` / `api_hits` 等内部字段不进报告）。
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

static PROGRESS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"总学习进度\s*([0-9]{1,3})\s*%").unwrap());
static COUNT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"共\s*([0-9]+)\s*个学习资源").unwrap());

/// 课程页文本 → (content_published, progress_percent)。
pub fn parse_course_state(text: &str) -> (Option<bool>, Option<i64>) {
    let progress = PROGRESS_RE
        .captures(text)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok());
    if let Some(count) = COUNT_RE
        .captures(text)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
    {
        return (Some(count > 0), progress);
    }
    if text.contains("暂无") {
        return (Some(false), progress);
    }
    if text.contains("章节") || text.contains("第一章") || text.contains("第1章") {
        return (Some(true), progress);
    }
    (None, progress)
}

/// 课程采集结果 → report.json 里的课程条目（白名单拷贝）。
pub fn build_report_entry(course: &Value) -> Value {
    let get_or_null = |key: &str| course.get(key).cloned().unwrap_or(Value::Null);
    let mut entry = Map::new();
    entry.insert("title".into(), get_or_null("title"));
    entry.insert("platform".into(), get_or_null("platform"));
    entry.insert("course_home_url".into(), get_or_null("course_home_url"));
    entry.insert("tasks".into(), get_or_null("tasks"));
    entry.insert("content_published".into(), get_or_null("content_published"));
    entry.insert("progress".into(), get_or_null("progress"));
    entry.insert("catalog".into(), get_or_null("catalog"));
    Value::Object(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn report_entry_whitelist_and_progress() {
        let course = json!({
            "title": "国家安全教育",
            "platform": "polymas",
            "course_home_url": "https://hike-teaching-center.polymas.com/x/stu/course-home",
            "tasks": [{"title": "作业一", "completed": false}],
            "content_published": true,
            "progress": 0,
            "badge": "",
            "api_hits": 3,
        });
        let entry = build_report_entry(&course);
        assert_eq!(entry["progress"], json!(0));
        assert_eq!(entry["content_published"], json!(true));
        assert_eq!(entry["title"], json!("国家安全教育"));
        assert_eq!(entry["platform"], json!("polymas"));
        assert!(
            entry["course_home_url"]
                .as_str()
                .unwrap()
                .ends_with("course-home")
        );
        assert_eq!(entry["tasks"], course["tasks"]);
        assert!(entry.get("badge").is_none());
        assert!(entry.get("api_hits").is_none());

        let broken = build_report_entry(&json!({
            "title": "军事理论", "platform": "?", "course_home_url": null, "tasks": []
        }));
        assert_eq!(broken["progress"], Value::Null);
        assert_eq!(broken["content_published"], Value::Null);
        assert!(broken.as_object().unwrap().contains_key("progress"));
    }

    #[test]
    fn parse_course_state_cases() {
        assert_eq!(
            parse_course_state("总学习进度 0%共 5 个学习资源"),
            (Some(true), Some(0))
        );
        assert_eq!(
            parse_course_state("总学习进度 42%共 7 个学习资源"),
            (Some(true), Some(42))
        );
        assert_eq!(
            parse_course_state("学习资源\n共 3 个学习资源"),
            (Some(true), None)
        );
        assert_eq!(
            parse_course_state("总学习进度 0%共 0 个学习资源"),
            (Some(false), Some(0))
        );
        assert_eq!(parse_course_state("暂无学习内容"), (Some(false), None));
        assert_eq!(parse_course_state("第一章 绪论"), (Some(true), None));
        assert_eq!(parse_course_state("加载中"), (None, None));
        assert_eq!(parse_course_state("总学习进度 0%"), (None, Some(0)));
    }
}
