//! 刷课目标生成器：从采集报告推出「今晚刷哪些课」，写进 config.ini 的 [course-url]
//! 与 data/targets.json。
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::LazyLock;

use anyhow::{Context, Result};
use clap::Args as ClapArgs;
use regex::Regex;
use serde_json::{Map, Value, json};
use url::Url;

use crate::no_video_courses::{self, excluded_urls};
use crate::py_truthy;

static URL_OPTION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*URL[0-9]+\s*=").unwrap());
static SECTION_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\[([^\]]+)\]\s*$").unwrap());

pub const ENGINE_AUTOVISOR: &str = "autovisor";
pub const ENGINE_POLYMAS: &str = "polymas";
pub const ENGINE_AISMART: &str = "aismart";

const POLYMAS_HOSTS: &[&str] = &["hike-teaching-center.polymas.com"];
const AISMART_HOSTS: &[&str] = &["ai-smart-course"];

pub fn classify_engine(course: &Value) -> Option<&'static str> {
    if course.get("catalog").map(py_truthy).unwrap_or(false) {
        return Some(ENGINE_AUTOVISOR);
    }
    let url = course
        .get("course_home_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let host = Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_lowercase))
        .unwrap_or_default();
    if AISMART_HOSTS.iter().any(|h| host.contains(h)) {
        return Some(ENGINE_AISMART);
    }
    if POLYMAS_HOSTS.iter().any(|h| host.contains(h)) {
        return Some(ENGINE_POLYMAS);
    }
    None
}

fn section_name(line: &str) -> Option<String> {
    SECTION_RE
        .captures(line)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim().to_owned())
}

pub fn is_bare_homepage(url: &str) -> bool {
    match Url::parse(url) {
        Ok(u) => {
            let path = u.path();
            path.is_empty() || path == "/"
        }
        Err(_) => true,
    }
}

/// 从 config.ini 文本里取出 [course-url] 段已有的 URL（剔除裸首页占位）。
pub fn read_manual_urls(text: &str) -> Vec<String> {
    let mut urls = Vec::new();
    let mut in_section = false;
    for line in text.lines() {
        if let Some(name) = section_name(line) {
            in_section = name == "course-url";
            continue;
        }
        if in_section && URL_OPTION_RE.is_match(line) {
            let value = line.split_once('=').map(|(_, v)| v.trim()).unwrap_or("");
            if !value.is_empty() && !is_bare_homepage(value) {
                urls.push(value.to_owned());
            }
        }
    }
    urls
}

/// 只替换 [course-url] 段的选项行，其余内容（注释、其它段）原样保留。
pub fn write_course_urls(text: &str, urls: &[String]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_section = false;
    let mut inserted = false;
    for line in text.lines() {
        if let Some(name) = section_name(line) {
            in_section = name == "course-url";
            out.push(line.to_owned());
            if in_section && !inserted {
                for (i, url) in urls.iter().enumerate() {
                    out.push(format!("URL{}={url}", i + 1));
                }
                inserted = true;
            }
            continue;
        }
        if in_section && URL_OPTION_RE.is_match(line) {
            continue;
        }
        out.push(line.to_owned());
    }
    if !inserted {
        if out.last().map(|l| !l.trim().is_empty()).unwrap_or(false) {
            out.push(String::new());
        }
        out.push("[course-url]".to_owned());
        for (i, url) in urls.iter().enumerate() {
            out.push(format!("URL{}={url}", i + 1));
        }
    }
    format!("{}\n", out.join("\n"))
}

pub fn pick_courses(
    report: &Value,
    threshold: i64,
    limit: usize,
    excluded_urls: Option<&HashSet<String>>,
) -> Vec<Value> {
    let excluded = excluded_urls;
    let mut picked: Vec<Value> = Vec::new();
    let Some(courses) = report.get("courses").and_then(|v| v.as_array()) else {
        return picked;
    };
    for course in courses {
        if !course.is_object() {
            continue;
        }
        let published = course.get("content_published");
        if published != Some(&Value::Bool(true)) {
            continue;
        }
        let url = course
            .get("course_home_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if url.is_empty() {
            continue;
        }
        if excluded.map(|s| s.contains(url)).unwrap_or(false) {
            continue;
        }
        let progress = course.get("progress").cloned().unwrap_or(Value::Null);
        if let Some(p) = progress.as_i64()
            && p >= threshold
        {
            continue;
        }
        let Some(engine) = classify_engine(course) else {
            continue;
        };
        picked.push(json!({
            "title": course.get("title").and_then(|v| v.as_str()).unwrap_or(""),
            "url": url,
            "progress": progress,
            "platform": course.get("platform").cloned().unwrap_or(Value::Null),
            "engine": engine,
        }));
    }
    picked.sort_by(|a, b| {
        let pa = a.get("progress").and_then(|v| v.as_i64());
        let pb = b.get("progress").and_then(|v| v.as_i64());
        (pa.is_some(), pa.unwrap_or(0)).cmp(&(pb.is_some(), pb.unwrap_or(0)))
    });
    picked.truncate(limit);
    picked
}

#[derive(ClapArgs, Debug, Clone)]
pub struct PlanTargetsArgs {
    /// 报告路径
    #[arg(long, default_value = "data/report.json")]
    pub report: PathBuf,
    /// Autovisor 配置路径
    #[arg(long, default_value = "config.ini")]
    pub config: PathBuf,
    /// 目标清单输出
    #[arg(long, default_value = "data/targets.json")]
    pub out: PathBuf,
    /// 进度低于多少算「还没刷完」
    #[arg(long, default_value_t = 100)]
    pub threshold: i64,
    /// 每晚最多刷几门
    #[arg(long, default_value_t = 5)]
    pub max: usize,
    /// 「没有视频资源」的记忆文件
    #[arg(long, default_value = "data/no_video_courses.json")]
    pub no_video: PathBuf,
    /// 清掉 config.ini 里人工维护的 URL
    #[arg(long)]
    pub replace: bool,
    /// 只报告不改文件
    #[arg(long)]
    pub dry_run: bool,
}

pub fn run(args: PlanTargetsArgs) -> Result<()> {
    let report_text = std::fs::read_to_string(&args.report)
        .with_context(|| format!("[targets] 读不到报告 {}: ", args.report.display()))?;
    let report: Value = serde_json::from_str(&report_text).with_context(|| {
        format!(
            "[targets] 读不到报告 {}: 不是合法 JSON",
            args.report.display()
        )
    })?;

    let now_ts = chrono::Utc::now().timestamp();
    let excluded = excluded_urls(&args.no_video, now_ts, no_video_courses::DEFAULT_TTL_DAYS);
    if !excluded.is_empty() {
        println!(
            "[targets] 排除 {} 门「没有视频资源」的课(刷课器探过的)",
            excluded.len()
        );
    }
    let picked = pick_courses(&report, args.threshold, args.max, Some(&excluded));

    let mut config_text = String::new();
    if args.config.exists() {
        config_text = std::fs::read_to_string(&args.config).unwrap_or_default();
    }
    let manual: Vec<String> = if args.replace {
        Vec::new()
    } else {
        read_manual_urls(&config_text)
    };
    let auto_for_autovisor: Vec<&Value> = picked
        .iter()
        .filter(|c| c["engine"] == ENGINE_AUTOVISOR)
        .collect();
    let mut urls: Vec<String> = Vec::new();
    for url in manual.iter().cloned().chain(
        auto_for_autovisor
            .iter()
            .filter_map(|c| c.get("url").and_then(|v| v.as_str()).map(str::to_owned)),
    ) {
        if !urls.contains(&url) {
            urls.push(url);
        }
    }

    let courses_for_count = report
        .get("courses")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    println!(
        "[targets] 报告 {}: {} 门课",
        args.report.display(),
        courses_for_count.len()
    );
    for course in &courses_for_count {
        if !course.is_object() {
            continue;
        }
        let engine = classify_engine(course);
        let title = course.get("title").and_then(|v| v.as_str()).unwrap_or("?");
        let title: String = title.chars().take(28).collect();
        let content = value_display(course.get("content_published").unwrap_or(&Value::Null));
        let progress = value_display(course.get("progress").unwrap_or(&Value::Null));
        let why = if course.get("content_published") != Some(&Value::Bool(true)) {
            "无内容/判断不了".to_owned()
        } else if engine.is_none() {
            "没有刷课器认得它".to_owned()
        } else if course.get("progress").and_then(|v| v.as_i64()) == Some(100) {
            "已刷完".to_owned()
        } else {
            "→ 选中".to_owned()
        };
        println!(
            "  - {:<28} content={:<5} progress={:<5} engine={:<9} {}",
            title,
            content,
            progress,
            engine.unwrap_or("-"),
            why
        );
    }
    let picked_titles: Vec<(String, String)> = picked
        .iter()
        .map(|c| {
            (
                c["title"].as_str().unwrap_or("").to_owned(),
                c["engine"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    println!(
        "[targets] 本轮自动选中 {} 门: {:?}",
        picked.len(),
        picked_titles
    );
    println!(
        "[targets] 其中给 Autovisor {} 门 → config.ini [course-url] 共 {} 条",
        auto_for_autovisor.len(),
        urls.len()
    );
    if picked.len() > auto_for_autovisor.len() {
        println!(
            "[targets] 另外 {} 门走自研引擎 (记在 {}, 不进 config.ini)",
            picked.len() - auto_for_autovisor.len(),
            args.out.display()
        );
    }
    if args.dry_run {
        println!("[targets] dry-run, 未改文件");
        return Ok(());
    }

    let new_text = write_course_urls(&config_text, &urls);
    std::fs::write(&args.config, new_text)
        .with_context(|| format!("[targets] 写入 {} 失败", args.config.display()))?;
    println!(
        "[targets] 已更新 {} 的 [course-url] 段",
        args.config.display()
    );

    let auto_titles: Vec<String> = picked
        .iter()
        .map(|c| c["title"].as_str().unwrap_or("").to_owned())
        .collect();
    let courses_json: Vec<Value> = picked
        .iter()
        .map(|c| {
            let url = c["url"].as_str().unwrap_or("");
            let mut obj = Map::new();
            obj.insert("title".into(), c["title"].clone());
            obj.insert("url".into(), c["url"].clone());
            obj.insert("progress".into(), c["progress"].clone());
            obj.insert("platform".into(), c["platform"].clone());
            obj.insert("engine".into(), c["engine"].clone());
            obj.insert(
                "source".into(),
                json!(if manual.iter().any(|m| m == url) {
                    "manual"
                } else {
                    "auto"
                }),
            );
            Value::Object(obj)
        })
        .collect();
    let targets = json!({
        "generated_at": report.get("generated_at").cloned().unwrap_or(Value::Null),
        "threshold": args.threshold,
        "max": args.max,
        "manual": manual,
        "auto": auto_titles,
        "courses": courses_json,
    });
    if let Some(parent) = args.out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).ok();
    }
    let text = serde_json::to_string_pretty(&targets)?;
    std::fs::write(&args.out, text)
        .with_context(|| format!("[targets] 写入 {} 失败", args.out.display()))?;
    println!("[targets] 已写 {}", args.out.display());
    Ok(())
}

fn value_display(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_owned(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 便于 serve `/targets/refresh` 之外的测试/调用：返回解析后的目标清单。
pub fn plan_direct(
    report: &Value,
    threshold: i64,
    limit: usize,
    excluded: Option<&HashSet<String>>,
) -> Vec<Value> {
    pick_courses(report, threshold, limit, excluded)
}

#[cfg(test)]
mod tests {
    use super::*;

    const WISDOM: &str =
        "https://ai-smart-course-student-pro.zhihuishu.com/singleCourse/knowledgeStudy/1/2";
    const POLY: &str =
        "https://hike-teaching-center.polymas.com/agent-course-full/xxx/stu/course-home";

    fn sample_report() -> Value {
        let wisdom_a = format!("{WISDOM}a");
        let wisdom_b = format!("{WISDOM}b");
        let wisdom_c = format!("{WISDOM}c");
        let poly_a = format!("{POLY}a");
        let poly_b = format!("{POLY}b");
        let poly_c = format!("{POLY}c");
        json!({
            "generated_at": "2026-11-21 00:30:00",
            "login_ok": true,
            "courses": [
                {"title": "程序设计基础", "course_home_url": wisdom_a, "content_published": true, "progress": 40, "catalog": "wisdom"},
                {"title": "军事理论", "course_home_url": wisdom_b, "content_published": true, "progress": 100, "catalog": "wisdom"},
                {"title": "高等数学I(理)", "course_home_url": wisdom_c, "content_published": true, "progress": null, "catalog": "wisdom"},
                {"title": "国家安全教育", "course_home_url": poly_a, "content_published": false, "progress": 0},
                {"title": "形势与政策", "course_home_url": poly_b, "content_published": null, "progress": null},
                {"title": "无链接课", "course_home_url": "", "content_published": true, "progress": 10},
                {"title": "思想道德与法治", "course_home_url": poly_c, "content_published": true, "progress": 0, "catalog": null},
                {"title": "来路不明的课", "course_home_url": "https://unknown.example.com/x", "content_published": true, "progress": 0},
            ]
        })
    }

    #[test]
    fn engine_split_and_pick_rules() {
        let report = sample_report();
        let courses = report["courses"].as_array().unwrap();
        assert_eq!(classify_engine(&courses[0]), Some("autovisor"));
        assert_eq!(classify_engine(&courses[6]), Some("polymas"));
        assert_eq!(classify_engine(&courses[7]), None);

        let picked = pick_courses(&report, 100, 10, None);
        let titles: Vec<String> = picked
            .iter()
            .map(|c| c["title"].as_str().unwrap().to_owned())
            .collect();
        assert!(titles.contains(&"程序设计基础".to_owned()));
        assert!(titles.contains(&"高等数学I(理)".to_owned()));
        assert!(titles.contains(&"思想道德与法治".to_owned()));
        for absent in [
            "军事理论",
            "国家安全教育",
            "形势与政策",
            "无链接课",
            "来路不明的课",
        ] {
            assert!(!titles.contains(&absent.to_owned()), "unexpected {absent}");
        }
        let picked90 = pick_courses(&report, 90, 10, None);
        let titles90: Vec<&str> = picked90
            .iter()
            .map(|c| c["title"].as_str().unwrap())
            .collect();
        assert!(!titles90.contains(&"军事理论"));
        assert!(titles90.contains(&"程序设计基础"));
        assert!(titles90.contains(&"高等数学I(理)"));
        assert_eq!(pick_courses(&report, 100, 1, None).len(), 1);
        assert!(picked[0]["progress"].is_null());
    }

    #[test]
    fn config_urls_rewrite_and_idempotent() {
        let config = r#"# 智慧树配置(手改, 别让工具覆盖注释)
[user-account]
username = 1xxxxxxxxxx
password = xxxxxxxxxx

[browser-option]
driver = Chrome
EXE_PATH = /usr/local/bin/zhihuishu-chromium

[script-option]
enableAutoCaptcha = True
# 是否自动隐藏浏览器窗口(默认:False) —— Windows 专用, Linux 容器无效
enableHideWindow = False

[course-option]
# 限制每门课程刷课时长/min (不限制:0) —— 不 24h 挂机, 防人机验证
limitMaxTime = 30
limitSpeed = 1.0

[course-url]
URL1=https://manual.example/keepme
"#;
        assert_eq!(
            read_manual_urls(config),
            vec!["https://manual.example/keepme"]
        );
        let placeholder = r#"[course-url]
;URL1 = https://www.zhihuishu.com  ← 临时占位，仅用于登录测试
URL1 = https://www.zhihuishu.com
URL2 = https://www.zhihuishu.com/
URL3 = https://www.zhihuishu.com/course/realone
"#;
        assert_eq!(
            read_manual_urls(placeholder),
            vec!["https://www.zhihuishu.com/course/realone"]
        );
        let urls = vec![
            "https://manual.example/keepme".to_owned(),
            "https://x/1".to_owned(),
            "https://x/3".to_owned(),
        ];
        let new_text = write_course_urls(config, &urls);
        assert!(new_text.contains("limitMaxTime = 30"));
        assert!(new_text.contains("不 24h 挂机, 防人机验证"));
        assert!(new_text.contains("enableHideWindow = False"));
        assert!(new_text.contains("password = xxxxxxxxxx"));
        assert!(new_text.contains("URL1=https://manual.example/keepme"));
        assert!(new_text.contains("URL2=https://x/1"));
        assert!(new_text.contains("URL3=https://x/3"));
        assert_eq!(new_text.matches("[course-url]").count(), 1);
        let no_section = "[user-account]\nusername = 1\n";
        let added = write_course_urls(no_section, &["https://x/9".to_owned()]);
        assert!(added.contains("[course-url]"));
        assert!(added.contains("URL1=https://x/9"));
        assert_eq!(read_manual_urls(&added), vec!["https://x/9"]);
        assert_eq!(write_course_urls(&new_text, &urls), new_text);
    }

    #[test]
    fn end_to_end_files() {
        let dir = std::env::temp_dir().join(format!("plan-targets-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let report_path = dir.join("report.json");
        let config_path = dir.join("config.ini");
        let out_path = dir.join("targets.json");
        std::fs::write(
            &report_path,
            serde_json::to_string(&sample_report()).unwrap(),
        )
        .unwrap();
        std::fs::write(&config_path, "[course-option]\nlimitMaxTime = 30\n[course-url]\nURL1=https://manual.example/keepme\n").unwrap();
        let args = PlanTargetsArgs {
            report: report_path,
            config: config_path.clone(),
            out: out_path.clone(),
            threshold: 100,
            max: 3,
            no_video: dir.join("no_video_courses.json"),
            replace: false,
            dry_run: false,
        };
        run(args).unwrap();
        let written = std::fs::read_to_string(&config_path).unwrap();
        let urls = read_manual_urls(&written);
        assert_eq!(urls[0], "https://manual.example/keepme");
        assert!(urls.iter().all(|u| !u.contains("polymas")));
        assert_eq!(urls.len(), 3);
        let targets: Value =
            serde_json::from_str(&std::fs::read_to_string(&out_path).unwrap()).unwrap();
        assert!(!targets["auto"].as_array().unwrap().is_empty());
        assert_eq!(targets["manual"], json!(["https://manual.example/keepme"]));
        let engines: Vec<(&str, &str)> = targets["courses"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| (c["title"].as_str().unwrap(), c["engine"].as_str().unwrap()))
            .collect();
        assert!(engines.contains(&("思想道德与法治", "polymas")));
        assert!(engines.contains(&("程序设计基础", "autovisor")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pick_courses_skips_no_video_courses() {
        let report = json!({"courses": [
            {"title": "思想道德与法治", "course_home_url": "https://hike-teaching-center.polymas.com/agent-course-full/aaa/stu/course-home", "platform": "polymas", "content_published": true, "progress": 0},
            {"title": "职业生涯规划", "course_home_url": "https://hike-teaching-center.polymas.com/x/stu/course-home", "platform": "polymas", "content_published": true, "progress": 0},
            {"title": "国家安全教育", "course_home_url": "https://hike-teaching-center.polymas.com/agent-course-full/bbb/stu/course-home", "platform": "polymas", "content_published": true, "progress": 60},
            {"title": "程序设计基础", "course_home_url": "https://ai-smart-course-student-pro.zhihuishu.com/singleCourse/knowledgeStudy/1/2", "platform": "polymas", "content_published": true, "progress": 2},
        ]});
        let excluded: HashSet<String> = HashSet::from([
            "https://hike-teaching-center.polymas.com/agent-course-full/aaa/stu/course-home"
                .to_owned(),
            "https://hike-teaching-center.polymas.com/x/stu/course-home".to_owned(),
        ]);
        let picked = pick_courses(&report, 100, 3, Some(&excluded));
        let titles: Vec<&str> = picked
            .iter()
            .map(|c| c["title"].as_str().unwrap())
            .collect();
        assert!(titles.contains(&"国家安全教育"));
        assert!(!titles.contains(&"思想道德与法治"));
        assert!(!titles.contains(&"职业生涯规划"));
        assert!(titles.contains(&"程序设计基础"));
        let picked2 = pick_courses(&report, 100, 3, None);
        let titles2: Vec<&str> = picked2
            .iter()
            .map(|c| c["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            titles2,
            vec!["思想道德与法治", "职业生涯规划", "程序设计基础"]
        );
    }
}
