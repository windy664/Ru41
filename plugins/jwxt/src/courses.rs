//! 课程目录同步：以正方教务的课表快照为准，在 Vault 里为每门课建目录并写课程索引。
//!
//! 课表是课程清单的权威来源（教务系统导出，完整且准），所以课程目录直接由
//! 课表生成；智慧树/学习通等平台的作业文件由各自插件写在本课程目录下，
//! 索引只列出目录里已有的文件，不复制它们的内容。
//!
//! 目录名默认用课表里的课程名。Vault 里已有同名课程但叫法不同（课表
//! 「程序设计基础」/ 已有目录「C语言程序设计」）时，用配置里的
//! 别名表归一，避免动用户已经写好的笔记。

use anyhow::Result;
use chrono::{Duration, NaiveDate};
use ru41::domain::timetable::{
    SectionClock, StoredMeeting, TIMETABLE_DOC_KIND, TimetableSnapshot, week_of,
};
use ru41::ports::{storage::TaskStore, vault::Vault};
use serde::Serialize;
use std::{collections::BTreeMap, collections::BTreeSet, sync::Arc};

use crate::service::EXAM_DOC_KIND;
use crate::source::ExamEntry;

/// 一门课（按课表课程号聚合）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CourseEntry {
    /// Vault 课程目录名。
    pub vault_name: String,
    /// 课表里的课程名。
    pub course: String,
    /// 课程号（class_group）。
    pub class_group: Option<String>,
    pub teachers: BTreeSet<String>,
    pub rooms: BTreeSet<String>,
    pub slots: BTreeSet<String>,
    pub weekdays: BTreeSet<u8>,
    pub weeks: BTreeSet<String>,
}

impl CourseEntry {
    /// 上课时间摘要：周一 1-2节、周三 11-12节 …
    pub fn schedule_summary(&self) -> String {
        self.weekdays
            .iter()
            .map(|day| {
                let slots = self.slots.iter().cloned().collect::<Vec<_>>().join("、");
                format!("周{} {slots}", weekday_name(*day))
            })
            .collect::<Vec<_>>()
            .join("；")
    }
}

fn weekday_name(weekday: u8) -> &'static str {
    match weekday {
        1 => "一",
        2 => "二",
        3 => "三",
        4 => "四",
        5 => "五",
        6 => "六",
        7 => "日",
        _ => "?",
    }
}

/// 运行时配置。
#[derive(Debug, Clone)]
pub struct CourseSyncConfig {
    /// Vault 内课程学期目录（相对 vault 根）。
    pub vault_dir: String,
    /// 课表课程名 → Vault 目录名。
    pub aliases: BTreeMap<String, String>,
    /// 学期第一周周一；缺省时回落到缓存元数据（`jwxt_meta`）。
    pub semester_start: Option<NaiveDate>,
    /// 节次作息表；缺省时回落到缓存元数据。
    pub clock: Option<SectionClock>,
}

/// 学期根课程信息文件名（课表 + 考试安排）。
pub const COURSE_INFO_FILE: &str = "课程信息.md";

impl CourseSyncConfig {
    /// 归一课程名：别名表优先，否则用课表原名。
    pub fn canonical(&self, course: &str) -> String {
        self.aliases
            .get(course)
            .cloned()
            .unwrap_or_else(|| course.to_owned())
    }
}

/// 一轮同步的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CourseSyncReport {
    /// 课表里的课程数。
    pub courses: usize,
    /// 写入索引的课程数。
    pub indexed: usize,
    /// 新建的课程目录。
    pub created_dirs: Vec<String>,
    /// 写失败的文件。
    pub failed: Vec<String>,
}

/// 课程目录同步器。
#[derive(Clone)]
pub struct CourseSyncService {
    store: Arc<dyn TaskStore>,
    vault: Arc<dyn Vault>,
    config: CourseSyncConfig,
}

impl CourseSyncService {
    pub fn new(store: Arc<dyn TaskStore>, vault: Arc<dyn Vault>, config: CourseSyncConfig) -> Self {
        Self {
            store,
            vault,
            config,
        }
    }

    /// 按课表快照聚合课程（同一课程号的行课合并成门）。
    pub async fn collect(&self) -> Result<Vec<CourseEntry>> {
        let docs = self.store.documents(TIMETABLE_DOC_KIND, 20)?;
        let mut entries: BTreeMap<String, CourseEntry> = BTreeMap::new();
        for doc in docs {
            let Some(meetings) = doc.value.get("meetings").and_then(|m| m.as_array()) else {
                continue;
            };
            for raw in meetings {
                let Ok(meeting) = serde_json::from_value::<StoredMeeting>(raw.clone()) else {
                    continue;
                };
                let name = self.config.canonical(&meeting.course);
                let entry = entries.entry(name.clone()).or_insert_with(|| CourseEntry {
                    vault_name: name,
                    course: meeting.course.clone(),
                    ..CourseEntry::default()
                });
                if entry.class_group.is_none() && !meeting.class_group.is_empty() {
                    entry.class_group = Some(meeting.class_group.clone());
                }
                if !meeting.teacher.is_empty() {
                    entry.teachers.insert(meeting.teacher.clone());
                }
                if !meeting.classroom.is_empty() {
                    entry.rooms.insert(meeting.classroom.clone());
                }
                if !meeting.sections_raw.is_empty() {
                    entry.slots.insert(meeting.sections_raw.clone());
                }
                if !meeting.weeks_raw.is_empty() {
                    entry.weeks.insert(meeting.weeks_raw.clone());
                }
                entry.weekdays.insert(meeting.weekday);
            }
        }
        Ok(entries.into_values().collect())
    }

    /// 一轮同步：每门课写课程索引，学期根写课程总览。
    pub async fn sync(&self) -> Result<CourseSyncReport> {
        let entries = self.collect().await?;
        let mut report = CourseSyncReport {
            courses: entries.len(),
            ..CourseSyncReport::default()
        };
        let base = self.config.vault_dir.trim_end_matches('/').to_owned();
        let existing = self.existing_dirs(&base).await?;
        for entry in &entries {
            let dir = format!("{base}/{}", entry.vault_name);
            if !existing.contains(&entry.vault_name) {
                report.created_dirs.push(entry.vault_name.clone());
            }
            let files = self.course_files(&dir).await?;
            let relative = format!("{dir}/课程索引.md");
            let body = render_course_index(entry, &files);
            match self.vault.write_file(&relative, &body) {
                Ok(()) => report.indexed += 1,
                Err(error) => report.failed.push(format!("{relative}: {error:#}")),
            }
        }
        let overview = format!("{base}/课程总览.md");
        match self.vault.write_file(&overview, &render_overview(&entries)) {
            Ok(()) => {}
            Err(error) => report.failed.push(format!("{overview}: {error:#}")),
        }
        let info = format!("{base}/{COURSE_INFO_FILE}");
        match self.render_info().await {
            Ok(body) => {
                if let Err(error) = self.vault.write_file(&info, &body) {
                    report.failed.push(format!("{info}: {error:#}"));
                }
            }
            Err(error) => report.failed.push(format!("{info}: {error:#}")),
        }
        Ok(report)
    }

    /// 课程信息正文：课表只留本周与未来周次，末尾附考试安排。
    async fn render_info(&self) -> Result<String> {
        let today = chrono::Local::now().date_naive();
        let semester_start = self
            .config
            .semester_start
            .or_else(|| crate::config::meta_semester_start(&*self.store));
        let clock = self
            .config
            .clock
            .clone()
            .or_else(|| crate::config::meta_section_clock(&*self.store));
        let snapshot = self.latest_snapshot()?;
        let meetings = snapshot
            .as_ref()
            .map(|(_, snapshot)| snapshot.meetings.clone())
            .unwrap_or_default();
        let exams = self.exams_for(snapshot.as_ref().map(|(key, _)| key.as_str()))?;
        Ok(render_course_info(
            &meetings,
            &exams,
            semester_start,
            clock.as_ref(),
            today,
        ))
    }

    /// 最近一次写入的课表快照（按 updated_at 取最新，避免学期推断在跨年窗口选错）。
    fn latest_snapshot(&self) -> Result<Option<(String, TimetableSnapshot)>> {
        let docs = self.store.documents(TIMETABLE_DOC_KIND, 20)?;
        let mut best: Option<(String, TimetableSnapshot)> = None;
        for doc in docs {
            let Ok(snapshot) = serde_json::from_value::<TimetableSnapshot>(doc.value) else {
                continue;
            };
            if best
                .as_ref()
                .map(|(_, current)| snapshot.updated_at > current.updated_at)
                .unwrap_or(true)
            {
                best = Some((doc.id, snapshot));
            }
        }
        Ok(best)
    }

    /// 考试安排：优先取与课表同学期的快照，否则取最近一次写入的那份。
    fn exams_for(&self, term_key: Option<&str>) -> Result<Vec<ExamEntry>> {
        if let Some(key) = term_key
            && let Some(doc) = self.store.document(EXAM_DOC_KIND, key)?
        {
            return Ok(exam_items(&doc.value));
        }
        let docs = self.store.documents(EXAM_DOC_KIND, 20)?;
        let newest = docs.into_iter().max_by_key(|doc| {
            doc.value
                .get("updated_at")
                .and_then(|v| v.as_i64())
                .unwrap_or(0)
        });
        Ok(newest.map(|doc| exam_items(&doc.value)).unwrap_or_default())
    }

    /// 学期目录下已有的课程目录名。
    async fn existing_dirs(&self, base: &str) -> Result<BTreeSet<String>> {
        let head = self.vault.remote_head()?;
        let files = self.vault.list_files(&head, &format!("{base}/"))?;
        Ok(files
            .into_iter()
            .filter_map(|file| {
                file.strip_prefix(&format!("{base}/"))
                    .and_then(|rest| rest.split_once('/'))
                    .map(|(dir, _)| dir.to_owned())
            })
            .collect())
    }

    /// 课程目录下已有的文件（笔记、平台作业文件等）。
    async fn course_files(&self, dir: &str) -> Result<Vec<String>> {
        let head = self.vault.remote_head()?;
        let files = self.vault.list_files(&head, &format!("{dir}/"))?;
        let mut names: Vec<String> = files
            .into_iter()
            .filter_map(|file| file.strip_prefix(&format!("{dir}/")).map(str::to_owned))
            .filter(|name| !name.is_empty() && !name.contains('/'))
            .filter(|name| name != "课程索引.md")
            .collect();
        names.sort();
        Ok(names)
    }
}

/// 单门课的索引正文。
pub fn render_course_index(entry: &CourseEntry, files: &[String]) -> String {
    let mut lines = vec![format!("# {} 课程索引", entry.vault_name), String::new()];
    lines.push("> 由 jwxt（教务课表）自动生成；手动改动会被下次同步覆盖。".to_owned());
    lines.push(String::new());
    lines.push("## 课表".to_owned());
    if let Some(group) = &entry.class_group {
        lines.push(format!("- 课程号：{group}"));
    }
    lines.push(format!("- 上课时间：{}", entry.schedule_summary()));
    if !entry.teachers.is_empty() {
        lines.push(format!(
            "- 教师：{}",
            entry
                .teachers
                .iter()
                .cloned()
                .collect::<Vec<_>>()
                .join("、")
        ));
    }
    if !entry.weeks.is_empty() {
        lines.push(format!(
            "- 周次：{}",
            entry.weeks.iter().cloned().collect::<Vec<_>>().join("、")
        ));
    }
    if !entry.rooms.is_empty() {
        lines.push(format!(
            "- 教室：{}",
            entry.rooms.iter().cloned().collect::<Vec<_>>().join("、")
        ));
    }
    lines.push(String::new());
    lines.push("## 本目录文件".to_owned());
    if files.is_empty() {
        lines.push("- 暂无（课堂笔记、平台作业等会出现在这里）".to_owned());
    } else {
        for file in files {
            lines.push(format!("- [{file}]({file})"));
        }
    }
    lines.join("\n")
}

/// 学期根的课程总览。
pub fn render_overview(entries: &[CourseEntry]) -> String {
    let mut lines = vec!["# 课程总览".to_owned(), String::new()];
    lines.push("> 由 jwxt（教务课表）自动生成：课表里的课程就是全部课程。".to_owned());
    lines.push(String::new());
    lines.push("| 课程目录 | 课表课程 | 课程号 | 教师 | 上课时间 | 周次 |".to_owned());
    lines.push("| --- | --- | --- | --- | --- | --- |".to_owned());
    for entry in entries {
        let group = entry.class_group.clone().unwrap_or_else(|| "—".to_owned());
        let teacher = entry
            .teachers
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("、");
        let weeks = entry.weeks.iter().cloned().collect::<Vec<_>>().join("、");
        lines.push(format!(
            "| [{}]({}/课程索引.md) | {} | {group} | {teacher} | {} | {weeks} |",
            entry.vault_name,
            entry.vault_name,
            entry.course,
            entry.schedule_summary()
        ));
    }
    lines.join("\n")
}

/// 考试快照文档 → 条目（字段缺失/坏行跳过）。
fn exam_items(value: &serde_json::Value) -> Vec<ExamEntry> {
    value
        .get("items")
        .and_then(|items| items.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<ExamEntry>(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// 周次紧凑写法：`[4,5,6,8,10,11]` → `4-6、8、10-11`。
pub fn compact_weeks(weeks: &[u32]) -> String {
    let mut sorted = weeks.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut parts: Vec<String> = Vec::new();
    let mut start: Option<u32> = None;
    let mut prev: Option<u32> = None;
    for week in sorted {
        match prev {
            Some(last) if week == last + 1 => prev = Some(week),
            Some(last) => {
                let begin = start.unwrap_or(last);
                parts.push(range_label(begin, last));
                start = Some(week);
                prev = Some(week);
            }
            None => {
                start = Some(week);
                prev = Some(week);
            }
        }
    }
    if let Some(last) = prev {
        parts.push(range_label(start.unwrap_or(last), last));
    }
    parts.join("、")
}

fn range_label(start: u32, end: u32) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    }
}

/// 行课条目的节次范围（start..=end）；节次缺失返回 None。
fn meeting_span(meeting: &StoredMeeting) -> Option<(u8, u8)> {
    let start = meeting.start_section?;
    Some((start, meeting.end_section.unwrap_or(start).max(start)))
}

/// 课表单元格正文：**课程** / 教室 · 教师。
fn meeting_cell(meeting: &StoredMeeting) -> String {
    let mut detail: Vec<String> = Vec::new();
    if !meeting.classroom.trim().is_empty() {
        detail.push(cell(&meeting.classroom));
    }
    if !meeting.teacher.trim().is_empty() {
        detail.push(cell(&meeting.teacher));
    }
    if detail.is_empty() {
        format!("**{}**", cell(&meeting.course))
    } else {
        format!("**{}**<br>{}", cell(&meeting.course), detail.join(" · "))
    }
}

/// 表格单元格转义（竖线会截断 Markdown 表格）。
fn cell(text: &str) -> String {
    let text = text.trim().replace('|', "\\|").replace('\n', " ");
    if text.is_empty() {
        "—".to_owned()
    } else {
        text
    }
}

/// `2027-01-12(15:00-16:30)` → (`2027-01-12`, `15:00-16:30`)。
fn exam_parts(raw: &str) -> (String, String) {
    match raw.split_once('(') {
        Some((date, rest)) => (
            date.trim().to_owned(),
            rest.trim_end_matches(')').trim().to_owned(),
        ),
        None => (raw.trim().to_owned(), String::new()),
    }
}

fn exam_date(raw: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(exam_parts(raw).0.split_whitespace().next()?, "%Y-%m-%d").ok()
}

/// 学期根的课程信息正文：课表（只留本周与未来周次）+ 考试安排。
pub fn render_course_info(
    meetings: &[StoredMeeting],
    exams: &[ExamEntry],
    semester_start: Option<NaiveDate>,
    clock: Option<&SectionClock>,
    today: NaiveDate,
) -> String {
    let current_week = semester_start.map(|start| week_of(start, today));
    let mut lines = vec!["# 学期课程信息".to_owned(), String::new()];
    lines.push("> 由 jwxt（教务课表）自动生成；手动改动会被下次同步覆盖。".to_owned());
    lines.push(
        "> 课表按周列出本周与未来周次的课；没课的周次不显示，过去一周会自动移除。".to_owned(),
    );
    lines.push(String::new());

    let mut rows: Vec<&StoredMeeting> = meetings
        .iter()
        .filter(|meeting| match current_week {
            Some(week) if week >= 1 => {
                meeting.weeks.is_empty() || meeting.weeks.iter().any(|value| *value as i64 >= week)
            }
            _ => true,
        })
        .collect();
    rows.sort_by_key(|meeting| {
        (
            meeting.weekday,
            meeting.start_section.unwrap_or(u8::MAX),
            meeting.course.clone(),
        )
    });

    lines.push("## 课程表".to_owned());
    lines.push(String::new());
    match (semester_start, current_week) {
        (Some(start), Some(week)) if week >= 1 => {
            lines.push(format!("当前第 {week} 周（学期起点 {start}）。"));
        }
        (Some(start), _) => {
            lines.push(format!("学期尚未开始（起点 {start}），以下为全部周次。"));
        }
        _ => {
            lines.push("未配置学期起点，以下为全部周次。".to_owned());
        }
    }
    lines.push(String::new());
    if rows.is_empty() {
        lines.push("- 暂无课表快照或本学期课程已全部结束。".to_owned());
    } else {
        // 按周延续：每个有课的周一张横排网格（节次 × 星期），
        // 只列该周实际要上的课；没课的周次不显示，过去周次自动消失。
        let mut weeks: Vec<u32> = Vec::new();
        for meeting in &rows {
            weeks.extend(meeting.weeks.iter().copied());
        }
        if let Some(current) = current_week {
            weeks.retain(|week| *week as i64 >= current);
        }
        weeks.sort_unstable();
        weeks.dedup();
        let mut unknown: Vec<&StoredMeeting> = rows
            .iter()
            .copied()
            .filter(|meeting| meeting.weeks.is_empty())
            .collect();
        unknown.sort_by_key(|meeting| {
            (
                meeting.weekday,
                meeting.start_section.unwrap_or(u8::MAX),
                meeting.course.clone(),
            )
        });

        if weeks.is_empty() && unknown.is_empty() {
            lines.push("- 暂无课表快照或本学期课程已全部结束。".to_owned());
        }
        for week in weeks {
            let items: Vec<&StoredMeeting> = rows
                .iter()
                .copied()
                .filter(|meeting| meeting.weeks.contains(&week))
                .collect();
            if items.is_empty() {
                continue;
            }
            let mut heading = format!("### 第 {week} 周");
            if let Some(start) = semester_start {
                let monday = start + Duration::days((week as i64 - 1) * 7);
                let sunday = monday + Duration::days(6);
                heading.push_str(&format!(
                    "（{} ~ {}）",
                    monday.format("%m-%d"),
                    sunday.format("%m-%d")
                ));
            }
            if current_week == Some(week as i64) {
                heading.push_str(" · 本周");
            }
            lines.push(heading);
            lines.push(String::new());
            if render_week_grid(&items, clock, &mut lines) {
                lines.push(String::new());
                lines.push("> ↳ 表示该节是上一节课程的延续。".to_owned());
            }
            lines.push(String::new());
        }
        if !unknown.is_empty() {
            lines.push("### 周次未注明".to_owned());
            lines.push(String::new());
            if render_week_grid(&unknown, clock, &mut lines) {
                lines.push(String::new());
                lines.push("> ↳ 表示该节是上一节课程的延续。".to_owned());
            }
            lines.push(String::new());
        }
    }
    lines.push(String::new());

    let mut upcoming: Vec<&ExamEntry> = exams
        .iter()
        .filter(|exam| exam_date(&exam.time).is_none_or(|date| date >= today))
        .collect();
    upcoming.sort_by_key(|exam| {
        let (date, time) = exam_parts(&exam.time);
        (date, time, exam.course.clone())
    });
    lines.push("## 考试安排".to_owned());
    lines.push(String::new());
    if upcoming.is_empty() {
        lines.push("- 暂无考试安排（教务尚未发布，或本学期考试已结束）。".to_owned());
    } else {
        lines.push("| 日期 | 时间 | 课程 | 考场 | 座位 | 方式 |".to_owned());
        lines.push("| --- | --- | --- | --- | --- | --- |".to_owned());
        for exam in upcoming {
            let (date, time) = exam_parts(&exam.time);
            lines.push(format!(
                "| {} | {} | {} | {} | {} | {} |",
                cell(&date),
                cell(&time),
                cell(&exam.course),
                cell(&exam.room),
                cell(&exam.seat),
                cell(&exam.method),
            ));
        }
    }
    lines.join("\n")
}

/// 一周的横排网格（节次 × 周一到周日）；返回是否出现 ↳ 延续标记。
///
/// 行边界由该周课程的实际节次范围智能推导：全是 1-2、3-4 这种对齐的
/// 连续大节时保持大节不拆；只有单节、跨大节或互相重叠时才细分。
fn render_week_grid(
    meetings: &[&StoredMeeting],
    clock: Option<&SectionClock>,
    lines: &mut Vec<String>,
) -> bool {
    let mut boundaries: Vec<u16> = Vec::new();
    for meeting in meetings {
        let Some(start) = meeting.start_section else {
            continue;
        };
        let end = meeting.end_section.unwrap_or(start).max(start);
        boundaries.push(start as u16);
        boundaries.push(end as u16 + 1);
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    let intervals: Vec<(u8, u8)> = boundaries
        .windows(2)
        .filter_map(|pair| {
            let start: u8 = pair[0].try_into().ok()?;
            let end: u8 = (pair[1] - 1).try_into().ok()?;
            Some((start, end))
        })
        .collect();

    lines.push("| 节次 | 时间 | 周一 | 周二 | 周三 | 周四 | 周五 | 周六 | 周日 |".to_owned());
    lines.push("| --- | --- | --- | --- | --- | --- | --- | --- | --- |".to_owned());
    let mut has_continuation = false;
    for (start, end) in intervals {
        let time = clock
            .and_then(|clock| clock.range_label(Some(start), Some(end)))
            .unwrap_or_default();
        let label = if start == end {
            format!("{start}节")
        } else {
            format!("{start}-{end}节")
        };
        let mut line = format!("| {} | {}", label, cell(&time));
        for day in 1..=7u8 {
            let mut items: Vec<(bool, &StoredMeeting)> = meetings
                .iter()
                .copied()
                .filter(|meeting| {
                    meeting.weekday == day
                        && meeting_span(meeting)
                            .map(|(s, e)| s <= end && e >= start)
                            .unwrap_or(false)
                })
                .map(|meeting| (meeting.start_section == Some(start), meeting))
                .collect();
            items.sort_by(|(left_start, left), (right_start, right)| {
                right_start
                    .cmp(left_start)
                    .then(left.course.cmp(&right.course))
            });
            let rendered: Vec<String> = items
                .into_iter()
                .map(|(is_start, meeting)| {
                    if is_start {
                        meeting_cell(meeting)
                    } else {
                        has_continuation = true;
                        "↳".to_owned()
                    }
                })
                .collect();
            line.push_str(&format!(" | {}", rendered.join("<br><br>")));
        }
        line.push_str(" |");
        lines.push(line);
    }

    // 无法解析出节次的条目：按原始节次文本分块。
    let mut labels: Vec<String> = meetings
        .iter()
        .filter(|meeting| meeting.start_section.is_none())
        .map(|meeting| meeting.sections_raw.clone())
        .collect();
    labels.sort();
    labels.dedup();
    for label in labels {
        let mut line = format!("| {} | —", cell(&label));
        for day in 1..=7u8 {
            let mut items: Vec<&StoredMeeting> = meetings
                .iter()
                .copied()
                .filter(|meeting| {
                    meeting.weekday == day
                        && meeting.start_section.is_none()
                        && meeting.sections_raw == label
                })
                .collect();
            items.sort_by(|left, right| left.course.cmp(&right.course));
            let rendered: Vec<String> = items.into_iter().map(meeting_cell).collect();
            line.push_str(&format!(" | {}", rendered.join("<br><br>")));
        }
        line.push_str(" |");
        lines.push(line);
    }
    has_continuation
}

/// 轮询任务接口：课程目录同步每小时跑一次。
impl ru41::ingress::schedule::SimplePollJob for CourseSyncService {
    type Report = CourseSyncReport;

    fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(3_600)
    }

    async fn poll(&self) -> anyhow::Result<Self::Report> {
        self.sync().await
    }
}
