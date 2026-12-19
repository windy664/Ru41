use ru41::domain::timetable::{SectionClock, StoredMeeting};
use ru41_plugin_jwxt::courses::{
    CourseEntry, CourseSyncConfig, compact_weeks, render_course_index, render_course_info,
    render_overview,
};
use ru41_plugin_jwxt::source::ExamEntry;
use std::collections::{BTreeMap, BTreeSet};

fn config() -> CourseSyncConfig {
    let mut aliases = BTreeMap::new();
    aliases.insert("程序设计基础".to_owned(), "C语言程序设计".to_owned());
    CourseSyncConfig {
        vault_dir: "01-Courses-课程/2026-Fall-大一上".to_owned(),
        aliases,
        semester_start: None,
        clock: None,
    }
}

fn entry(course: &str, vault_name: &str) -> CourseEntry {
    CourseEntry {
        vault_name: vault_name.to_owned(),
        course: course.to_owned(),
        class_group: Some("(2026-2027-1)-GE1050-02".to_owned()),
        teachers: BTreeSet::from(["曾尧冰".to_owned()]),
        rooms: BTreeSet::from(["B101".to_owned()]),
        slots: BTreeSet::from(["1-2节".to_owned(), "13-14节".to_owned()]),
        weekdays: BTreeSet::from([1_u8, 3_u8]),
        weeks: BTreeSet::from(["5-18周".to_owned()]),
    }
}

#[test]
fn alias_maps_timetable_name_to_existing_vault_dir() {
    let config = config();
    assert_eq!(config.canonical("程序设计基础"), "C语言程序设计");
    // 没配别名的课按课表原名建目录。
    assert_eq!(config.canonical("办公软件"), "办公软件");
}

#[test]
fn course_index_lists_schedule_and_directory_files() {
    let entry = entry("程序设计基础", "C语言程序设计");
    let text = render_course_index(
        &entry,
        &["课堂笔记.md".to_owned(), "智慧树作业.md".to_owned()],
    );
    assert!(text.contains("# C语言程序设计 课程索引"), "{text}");
    assert!(text.contains("GE1050-02"), "{text}");
    assert!(text.contains("曾尧冰"), "{text}");
    assert!(text.contains("周"), "{text}");
    assert!(text.contains("课堂笔记.md"), "{text}");
    assert!(text.contains("智慧树作业.md"), "{text}");
}

#[test]
fn overview_lists_all_courses_with_course_number() {
    let entries = vec![
        entry("高等数学I(理)", "高等数学I(理)"),
        entry("程序设计基础", "C语言程序设计"),
    ];
    let text = render_overview(&entries);
    assert!(text.contains("| 课程目录 |"), "{text}");
    assert!(text.contains("高等数学I(理)"), "{text}");
    assert!(text.contains("程序设计基础"), "{text}");
    assert!(text.contains("GE1050-02"), "{text}");
}

#[test]
fn schedule_summary_mentions_weekday_and_slot() {
    let entry = entry("高等数学I(理)", "高等数学I(理)");
    let summary = entry.schedule_summary();
    assert!(summary.contains("周一"), "{summary}");
    assert!(summary.contains("周三"), "{summary}");
    assert!(summary.contains("1-2节"), "{summary}");
}

fn meeting(course: &str, weekday: u8, weeks: Vec<u32>) -> StoredMeeting {
    meeting_with_sections(course, weekday, 1, 2, weeks)
}

fn meeting_with_sections(
    course: &str,
    weekday: u8,
    start: u8,
    end: u8,
    weeks: Vec<u32>,
) -> StoredMeeting {
    StoredMeeting {
        course: course.to_owned(),
        course_id: "GE1050".to_owned(),
        teacher: "蔡承峰".to_owned(),
        classroom: "T101".to_owned(),
        weekday,
        sections_raw: format!("{start}-{end}节"),
        start_section: Some(start),
        end_section: Some(end),
        weeks_raw: "4-19周".to_owned(),
        weeks,
        class_type: "必修".to_owned(),
        class_group: "(2026-2027-1)-GE1050-02".to_owned(),
    }
}

#[test]
fn compact_weeks_merges_consecutive_weeks() {
    assert_eq!(compact_weeks(&[4, 5, 6, 8, 10, 11]), "4-6、8、10-11");
    assert_eq!(compact_weeks(&[7]), "7");
    assert_eq!(compact_weeks(&[]), "");
}

#[test]
fn course_info_drops_past_weeks_and_appends_upcoming_exams() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 7).unwrap();
    let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(); // 第 15 周
    let clock = SectionClock {
        times: vec![
            chrono::NaiveTime::from_hms_opt(9, 0, 0).unwrap(),
            chrono::NaiveTime::from_hms_opt(9, 40, 0).unwrap(),
        ],
        duration_mins: 40,
    };
    let meetings = vec![
        meeting("高等数学I(理)", 1, (4..=19).collect()),
        meeting("已结束的课", 2, (1..=10).collect()),
    ];
    let exams = vec![
        ExamEntry {
            course: "思想道德与法治".to_owned(),
            time: "2027-01-12(15:00-16:30)".to_owned(),
            room: "T101".to_owned(),
            seat: "1".to_owned(),
            method: "笔试".to_owned(),
            ..ExamEntry::default()
        },
        ExamEntry {
            course: "已过期考试".to_owned(),
            time: "2026-12-01(09:00-10:00)".to_owned(),
            ..ExamEntry::default()
        },
    ];
    let text = render_course_info(&meetings, &exams, Some(start), Some(&clock), today);
    assert!(text.contains("当前第 15 周"), "{text}");
    assert!(
        text.contains("### 第 15 周（12-14 ~ 12-20） · 本周"),
        "{text}"
    );
    assert!(text.contains("### 第 19 周"), "未来周次也要显示：{text}");
    assert!(!text.contains("### 第 14 周"), "过去周次必须移除：{text}");
    assert_eq!(text.matches("### 第 ").count(), 5, "{text}");
    assert!(
        text.contains("| 1-2节 | 09:00-10:20 | **高等数学I(理)**<br>T101 · 蔡承峰 |"),
        "每周仍保持横排网格：{text}"
    );
    assert!(
        !text.contains("↳"),
        "全部是连续大节时不应拆分或出现延续标记：{text}"
    );
    assert!(!text.contains("已结束的课"), "整门课都过期时应移除：{text}");
    assert!(text.contains("## 考试安排"), "{text}");
    assert!(text.contains("思想道德与法治"), "{text}");
    assert!(!text.contains("已过期考试"), "过期考试应移除：{text}");
}

#[test]
fn course_info_skips_weeks_without_classes() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 7).unwrap();
    let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(); // 第 15 周
    let meetings = vec![
        meeting("高数", 1, vec![15, 17]),
        meeting("只在第十五周", 2, vec![15]),
    ];
    let text = render_course_info(&meetings, &[], Some(start), None, today);
    assert!(text.contains("### 第 15 周"), "{text}");
    assert!(text.contains("### 第 17 周"), "{text}");
    assert!(!text.contains("### 第 16 周"), "没课的周次不要显示：{text}");
    let week17 = text.split("### 第 17 周").nth(1).expect("第 17 周");
    assert!(week17.contains("高数"), "{week17}");
    assert!(!week17.contains("只在第十五周"), "{week17}");
}

#[test]
fn course_info_splits_sections_only_when_ranges_need_it() {
    let start = chrono::NaiveDate::from_ymd_opt(2026, 9, 7).unwrap();
    let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(); // 第 15 周
    let clock = SectionClock {
        times: ["09:00", "09:40", "10:40", "11:20"]
            .iter()
            .map(|t| chrono::NaiveTime::parse_from_str(t, "%H:%M").unwrap())
            .collect(),
        duration_mins: 40,
    };
    // 1-4 与 2-3 重叠：必须拆出 1 / 2-3 / 4 三行才能放得下。
    let meetings = vec![
        meeting_with_sections("高等数学I(理)", 1, 1, 4, vec![15]),
        meeting_with_sections("线性代数", 1, 2, 3, vec![15]),
    ];
    let text = render_course_info(&meetings, &[], Some(start), Some(&clock), today);
    assert!(text.contains("| 1节 |"), "{text}");
    assert!(text.contains("| 2-3节 |"), "{text}");
    assert!(text.contains("| 4节 |"), "{text}");
    assert!(
        text.contains("| 2-3节 | 09:40-11:20 | **线性代数**"),
        "{text}"
    );
    assert!(text.contains("↳"), "跨行课程应有延续标记：{text}");
    assert!(text.contains("上一节课程的延续"), "{text}");
}

#[test]
fn course_info_without_term_shows_all_weeks_and_notes() {
    let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 14).unwrap();
    let text = render_course_info(
        &[meeting("高等数学I(理)", 1, (4..=19).collect())],
        &[],
        None,
        None,
        today,
    );
    assert!(text.contains("未配置学期起点"), "{text}");
    assert!(text.contains("### 第 4 周"), "{text}");
    assert!(text.contains("### 第 19 周"), "{text}");
    assert!(text.contains("暂无考试安排"), "{text}");
}
