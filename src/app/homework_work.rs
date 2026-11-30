//! 作业监控跨平台共享件：学习通/微助教/智慧树三个作业 tracker 原本各自
//! 抄了一份的渲染与时间解析函数。平台差异用参数吸收（平台名、截止串、
//! 防重名 id、状态文案、页脚），不引入 trait 抽象。
//! （整体插件化后，多个作业插件共享此件，必须留在 lib 层。）

use crate::ports::{storage::TaskStore, vault::VaultTaskDirs};
use anyhow::Result;

/// 用户时区（固定偏移，容器安全）的 "%Y-%m-%d %H:%M" 时间戳。
pub fn local_stamp(now: i64, offset_seconds: i32) -> String {
    use chrono::TimeZone;
    chrono::FixedOffset::east_opt(offset_seconds)
        .and_then(|tz| tz.timestamp_opt(now, 0).single())
        .map(|dt| dt.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// 平台截止时间的常见形态：带秒优先，其次不带秒。
///
/// 智慧树的 `end_at` 一律带秒（`"%Y-%m-%d %H:%M:%S"`，采集器 `normalize_time`
/// 的契约格式），学习通/微助教有的只到分钟。chrono 的 `parse_from_str` 要求
/// **整串消费完**，多出来的 `:00` 会让它直接返回 Err——只给一种格式时，另一平台的
/// 那一半会被静默判成「没有截止时间」（2026-11-27 实测：Vault 作业总表里
/// 智慧树的行因此永远不带「⚠️已过期」，同一份数据在 QQ `/作业` 里是有的）。
///
/// 收成一处共享常量：两个出口（QQ `/作业` 与 Vault 作业总表）曾经各写各的格式表，
/// 分叉出来的就是上面这个 bug。
pub const DEADLINE_FORMATS: &[&str] = &["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"];

/// 平台时间串 → 本机固定偏移时间戳：按给定格式表逐个宽容尝试，
/// 第一个解析成功的格式生效。各平台的格式表留在调用侧。
pub fn platform_ts(raw: &str, offset_seconds: i32, formats: &[&str]) -> Option<i64> {
    use chrono::TimeZone;
    let raw = raw.trim();
    for fmt in formats {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, fmt) {
            return chrono::FixedOffset::east_opt(offset_seconds)?
                .from_local_datetime(&naive)
                .single()
                .map(|dt| dt.timestamp());
        }
    }
    None
}

/// 文件系统不友好字符替换为全角「－」（作业名/附件名共用）。
pub fn sanitize_title(title: &str) -> String {
    title
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
                '－'
            } else {
                c
            }
        })
        .collect()
}

/// 作业文件夹名：`YYYY.MM.DD_作业名`（日期取 date_source 前 10 位）。
/// 缺日期时用 id_fallback 前缀防重名（微助教传 h_id），再缺省只留作业名。
pub fn work_folder_name(
    title: &str,
    date_source: Option<&str>,
    id_fallback: Option<i64>,
) -> String {
    let date = date_source
        .and_then(|s| s.get(..10))
        .map(|d| d.replace('-', "."));
    let title = sanitize_title(title);
    match (date, id_fallback) {
        (Some(d), _) => format!("{d}_{title}"),
        (None, Some(id)) => format!("{id}_{title}"),
        (None, None) => title,
    }
}

/// 作业索引行：建目录的作业双链到作业文件夹；substantive 策略下已交作业
/// 没有目录，降级为纯文本行，避免 Obsidian 里挂着空链接。
pub fn work_line_item(
    title: &str,
    deadline: Option<&str>,
    dirs: VaultTaskDirs,
    done: bool,
    id_fallback: Option<i64>,
) -> String {
    let checked = if done { "x" } else { " " };
    let date = deadline.unwrap_or("未知");
    if dirs == VaultTaskDirs::All || !done {
        let folder = work_folder_name(title, deadline, id_fallback);
        format!("- [{checked}] [[{folder}/作业说明|{title}]] 📅 {date}\n")
    } else {
        format!("- [{checked}] {title} 📅 {date}\n")
    }
}

/// 课程索引渲染所需的作业行（平台无关快照）。
pub struct WorkNoteItem {
    pub title: String,
    pub deadline: Option<String>,
    pub open: bool,
    /// 无截止日时文件夹名的防重名前缀（微助教用 h_id）。
    pub id_fallback: Option<i64>,
}

/// 课程级索引：`{平台}作业.md`（未完成/已完成清单，各平台同构）。
pub fn render_work_course_note(
    course: &str,
    platform: &str,
    items: &[WorkNoteItem],
    _now: i64,
    _offset_seconds: i32,
    dirs: VaultTaskDirs,
) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("course: {course}\n"));
    out.push_str(&format!("platform: {platform}\n"));
    out.push_str(&format!("tags:\n  - 课程\n  - {platform}\n---\n\n"));
    out.push_str(&format!("# {course} · {platform}作业\n\n"));
    out.push_str("> 由 Ru41 每轮轮询自动覆写，请勿手改；截止时间为平台北京时间。\n\n");
    let open: Vec<_> = items.iter().filter(|it| it.open).collect();
    let done: Vec<_> = items.iter().filter(|it| !it.open).collect();
    out.push_str(&format!("## 未完成（{}）\n\n", open.len()));
    if open.is_empty() {
        out.push_str("当前没有未完成作业 🎉\n");
    }
    for item in &open {
        out.push_str(&work_line_item(
            &item.title,
            item.deadline.as_deref(),
            dirs,
            false,
            item.id_fallback,
        ));
    }
    if !done.is_empty() {
        out.push_str(&format!("\n## 已完成（{}）\n\n", done.len()));
        for item in &done {
            out.push_str(&work_line_item(
                &item.title,
                item.deadline.as_deref(),
                dirs,
                true,
                item.id_fallback,
            ));
        }
    }
    out
}

/// 作业说明页：元信息 frontmatter + 平台链接（正文 v1 不抓取）。
/// 状态文案与页脚由各平台给定（微助教附微信服务号指引）。
#[allow(clippy::too_many_arguments)]
pub fn render_work_task_note(
    course: &str,
    platform: &str,
    title: &str,
    status_label: &str,
    open: bool,
    deadline: Option<&str>,
    url: &str,
    body: Option<&str>,
    footer: &str,
    _now: i64,
    _offset_seconds: i32,
) -> String {
    let status = if open { "open" } else { "done" };
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("course: {course}\n"));
    out.push_str(&format!("task: {title}\n"));
    if let Some(end) = deadline {
        out.push_str(&format!("due: \"{end}\"\n"));
    }
    out.push_str(&format!("status: {status}\n"));
    out.push_str(&format!(
        "tags:\n  - 课程\n  - {platform}\n  - 作业\n---\n\n"
    ));
    out.push_str(&format!("# {title}\n\n"));
    out.push_str(&format!("- 课程：{course}\n"));
    if let Some(end) = deadline {
        out.push_str(&format!("- 截止：{end}（北京时间）\n"));
    }
    out.push_str(&format!("- 状态：{status_label}\n"));
    // 作业正文：题干文字与配图（图片已落到作业目录的「附件」下，这里相对引用）。
    if let Some(body) = body {
        let body = body.trim();
        if !body.is_empty() {
            out.push_str("\n## 作业内容\n\n");
            out.push_str(body);
            out.push('\n');
        }
    }
    out.push_str(&format!("\n[平台作业页]({url})\n\n> {footer}\n"));
    out
}

pub fn str_field(value: &serde_json::Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// 跨平台作业总表：从 records 快照聚合（学习通 + 智慧树 + 微助教），
/// 由 chaoxing 作业轮询在写课程索引后顺带覆写学期级 `作业总表.md`。
pub fn render_homework_dashboard(
    store: &dyn TaskStore,
    now: i64,
    offset_seconds: i32,
) -> Result<String> {
    let mut rows: Vec<(Option<String>, String, String, String, String, bool)> = Vec::new();
    // (end_at, platform, course_dir, course, title, open)
    for doc in store.documents("chaoxing_work", 500)? {
        let course = str_field(&doc.value, "course").unwrap_or_default();
        let title = str_field(&doc.value, "title").unwrap_or_default();
        let status = str_field(&doc.value, "status").unwrap_or_default();
        let end_at = str_field(&doc.value, "end_at");
        let open = status.contains('未');
        rows.push((end_at, "学习通".into(), course.clone(), course, title, open));
    }
    for doc in store.documents("zhihuishu_task", 500)? {
        let course = str_field(&doc.value, "course").unwrap_or_default();
        let title = str_field(&doc.value, "title").unwrap_or_default();
        let end_at = str_field(&doc.value, "end_at");
        let completed = doc
            .value
            .get("completed")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        // 已归档的快照（平台换 id / 删除作业后的旧 key）不再计入清单——
        // 与 QQ `/作业` 同一口径（见 plugins/homework/src/qq_command.rs）。
        // 不过滤的话，僵尸作业会在总表里一直挂着「未完成」（2026-11-27 实测多挂 3 条）。
        let archived = doc
            .value
            .get("archived")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if archived {
            continue;
        }
        rows.push((
            end_at,
            "智慧树".into(),
            course.clone(),
            course,
            title,
            !completed,
        ));
    }
    // 微助教：快照字段与学习通对齐（course/title/end_at），status 为状态数字
    for doc in store.documents("teachermate_work", 500)? {
        let course = str_field(&doc.value, "course").unwrap_or_default();
        let title = str_field(&doc.value, "title").unwrap_or_default();
        let end_at = str_field(&doc.value, "end_at");
        let status = doc
            .value
            .get("status")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        rows.push((
            end_at,
            "微助教".into(),
            course.clone(),
            course,
            title,
            homework_status_open(status),
        ));
    }
    // 未完成在前按截止升序（空截止垫底），已完成按截止降序
    rows.sort_by(|a, b| b.5.cmp(&a.5).then(a.0.cmp(&b.0)));

    let mut out = String::new();
    out.push_str("---\n");
    out.push_str("tags:\n  - 作业\n  - 作业总表\n");
    out.push_str("---\n\n");
    out.push_str("# 作业总表\n\n");
    out.push_str("> 由 Ru41 跨平台聚合自动覆写（学习通 + 智慧树 + 微助教）；请勿手改。\n\n");
    let open: Vec<_> = rows.iter().filter(|r| r.5).collect();
    let done: Vec<_> = rows.iter().filter(|r| !r.5).collect();
    out.push_str(&format!("## 未完成（{}）\n\n", open.len()));
    if open.is_empty() {
        out.push_str("当前没有未完成作业 🎉\n");
    }
    for (end_at, platform, dir, course, title, _) in &open {
        let overdue = end_at
            .as_deref()
            .and_then(|s| platform_ts(s, offset_seconds, DEADLINE_FORMATS))
            .is_some_and(|ts| ts < now);
        let mark = if overdue { "⚠️已过期 " } else { "" };
        out.push_str(&format!(
            "- [ ] {mark}{platform}｜{course}｜{title} 📅 {}\n",
            end_at.as_deref().unwrap_or("未知")
        ));
        let _ = dir;
    }
    if !done.is_empty() {
        out.push_str(&format!("\n## 已完成（{}）\n\n", done.len()));
        for (end_at, platform, _, course, title, _) in &done {
            out.push_str(&format!(
                "- [x] {platform}｜{course}｜{title} 📅 {}\n",
                end_at
                    .as_deref()
                    .map(|s| s.get(..10).unwrap_or(s))
                    .unwrap_or("未知")
            ));
        }
    }
    Ok(out)
}

/// 需要动作的作业状态（微助教口径）：1 未完成 / 2 被打回 / 7 补交中。
/// 其余（已超时/已提交/评分中/已公布/已批阅）视为收敛。
pub fn homework_status_open(status: i64) -> bool {
    matches!(status, 1 | 2 | 7)
}

// ---------------------------------------------------------------------------
// 临期作业提醒：**纯消息通知**，没有交互卡片、没有按钮。
//
// 为什么不再发确认卡片（2026-11-30 用户要求：消息提醒不需要提醒按钮）：
// 提醒只需要「告知」—— 用户点任何按钮都不能代表他交了，完成与否由**平台
// 状态**决定（回勾待办只走平台的「未交 → 已交」判定）。既然没有按钮，也就没有
// 「点一下就不再提醒」这个停止条件 ⇒ 临期改成**每天最多一条**的通知，别刷屏。
//
// 各插件自己拼那一条人话文本（课程｜作业｜截止｜还剩多久）；核心只提供
// remaining_phrase 这种小工具，不替插件决定提醒策略。

/// 截止前还剩多久的人话短语（「还剩约 1 天」/「还剩约 3 小时」）。
///
/// 只在**还没到期**时给短语；已过期的返回空串（过期有自己那条提醒）。
pub fn remaining_phrase(deadline_ts: i64, now: i64) -> String {
    let left = deadline_ts - now;
    if left <= 0 {
        return String::new();
    }
    let hours = left / 3600;
    let text = if hours >= 24 {
        format!("约 {} 天", hours / 24)
    } else if hours >= 1 {
        format!("约 {} 小时", hours)
    } else {
        format!("约 {} 分钟", left / 60)
    };
    format!("还剩{text}")
}

#[cfg(test)]
mod dashboard_tests {
    use super::*;
    use crate::adapters::database::sqlite::SqliteTaskStore;
    use serde_json::json;
    use std::sync::Arc;

    fn store() -> (tempfile::TempDir, Arc<dyn TaskStore>) {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteTaskStore::open(&dir.path().join("state.db")).unwrap();
        (dir, Arc::new(store) as Arc<dyn TaskStore>)
    }

    /// 2026-11-27 00:00:00（UTC+8）的 epoch。
    const DEADLINE_11_27: i64 = 1_795_708_800;

    /// 智慧树的 end_at 带秒；总表必须能判出「已过期」。
    /// 旧实现只认 "%Y-%m-%d %H:%M"，chrono 整串消费要求不满足 → 静默返回 None
    /// → 智慧树的行在总表里永远不带「⚠️已过期」（2026-11-27 实测）。
    #[test]
    fn zhihuishu_deadline_with_seconds_marks_overdue() {
        let (_dir, store) = store();
        store
            .put_document(
                "zhihuishu_task",
                "思政#T1",
                None,
                &json!({
                    "course": "思想道德与法治",
                    "title": "实践作业",
                    "end_at": "2026-11-27 00:00:00",
                    "completed": false,
                }),
            )
            .unwrap();
        // now = 截止后 1 小时
        let text = render_homework_dashboard(&store, DEADLINE_11_27 + 3600, 8 * 3600).unwrap();
        assert!(
            text.contains("⚠️已过期 智慧树｜思想道德与法治｜实践作业"),
            "{text}"
        );
        assert!(text.contains("## 未完成（1）"), "{text}");
    }

    /// 已归档的僵尸快照不进总表（与 QQ `/作业` 同一口径）。
    /// 不过滤的话，平台换 id / 删除作业留下的旧 key 会在总表里长期挂着「未完成」
    /// （2026-11-27 生产实测多挂 3 条）。
    #[test]
    fn archived_zhihuishu_snapshot_is_hidden() {
        let (_dir, store) = store();
        store
            .put_document(
                "zhihuishu_task",
                "思政#LIVE",
                None,
                &json!({
                    "course": "思想道德与法治",
                    "title": "活着的作业",
                    "end_at": "2026-12-01 00:00:00",
                    "completed": false,
                }),
            )
            .unwrap();
        store
            .put_document(
                "zhihuishu_task",
                "思政#ZOMBIE",
                None,
                &json!({
                    "course": "思想道德与法治",
                    "title": "僵尸作业",
                    "end_at": "2026-11-08 00:00:00",
                    "completed": false,
                    "archived": true,
                }),
            )
            .unwrap();
        let text = render_homework_dashboard(&store, DEADLINE_11_27 + 3600, 8 * 3600).unwrap();
        assert!(text.contains("活着的作业"), "{text}");
        assert!(!text.contains("僵尸作业"), "{text}");
        assert!(text.contains("## 未完成（1）"), "{text}");
    }

    /// 截止时间格式表两处出口共用，避免再次分叉。
    #[test]
    fn deadline_formats_cover_both_platform_shapes() {
        assert_eq!(DEADLINE_FORMATS, &["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"]);
        for raw in ["2026-11-27 00:00:00", "2026-11-27 00:00"] {
            assert!(
                platform_ts(raw, 8 * 3600, DEADLINE_FORMATS).is_some(),
                "{raw} 应能解析"
            );
        }
    }
}

#[cfg(test)]
mod remaining_phrase_tests {
    use super::*;

    /// 临期提醒那一条文本里的「还剩多久」：人话，且**过期后不再给短语**
    /// （过期有自己那条提醒，别出现「还剩约 -1 天」这种鬼话）。
    #[test]
    fn phrase_is_human_readable_and_stops_when_overdue() {
        let now = 1_000_000;
        assert_eq!(remaining_phrase(now + 86_400, now), "还剩约 1 天");
        assert_eq!(
            remaining_phrase(now + 2 * 86_400 + 3600, now),
            "还剩约 2 天"
        );
        assert_eq!(remaining_phrase(now + 3 * 3600, now), "还剩约 3 小时");
        assert_eq!(remaining_phrase(now + 30 * 60, now), "还剩约 30 分钟");
        assert_eq!(remaining_phrase(now, now), "");
        assert_eq!(remaining_phrase(now - 3600, now), "");
    }
}
