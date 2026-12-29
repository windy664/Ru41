//! polymas（南京大学 AI 教学中心）课程状态解析 —— 纯函数，不依赖浏览器。
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

pub const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".avi", ".mov", ".flv", ".mkv", ".wmv", ".webm", ".m4v", ".mpeg", ".mpg",
];
pub const DONE_CLASS_MARK: &str = "agent-course-form-item-checkbox success";
pub const VIDEO_ICON_MARK: &str = "686e3053e4b0a2a97a9179f9.png";

static PROGRESS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"总学习进度\s*([0-9]{1,3})\s*%").unwrap());
static COUNT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"共\s*([0-9]+)\s*个学习资源").unwrap());

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resource {
    pub name: String,
    pub done: bool,
    pub is_video: bool,
    pub icon: Option<String>,
}

/// 页面文本 → (总学习进度百分比, 资源总数)；读不到就是 None。
pub fn parse_progress(text: &str) -> (Option<i64>, Option<i64>) {
    let pm = PROGRESS_RE
        .captures(text)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok());
    let cm = COUNT_RE
        .captures(text)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok());
    (pm, cm)
}

/// 原始资源行 → 结构化资源列表。
pub fn parse_resource_rows(rows: &[Value]) -> Vec<Resource> {
    let mut out = Vec::new();
    for row in rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_owned();
        if name.is_empty() {
            continue;
        }
        let actions = obj.get("actions").and_then(|v| v.as_str()).unwrap_or("");
        let icon = obj.get("icon").and_then(|v| v.as_str()).unwrap_or("");
        let lower = name.to_lowercase();
        let is_video = VIDEO_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
            || icon.contains(VIDEO_ICON_MARK);
        out.push(Resource {
            name,
            done: actions.contains(DONE_CLASS_MARK),
            is_video,
            icon: if icon.is_empty() {
                None
            } else {
                Some(icon.to_owned())
            },
        });
    }
    out
}

/// 挑出「还没看过」的视频资源。
pub fn pick_pending_videos(resources: &[Resource]) -> Vec<Resource> {
    resources
        .iter()
        .filter(|r| r.is_video && !r.done)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_progress_cases() {
        assert_eq!(
            parse_progress("总学习进度 0%共 5 个学习资源"),
            (Some(0), Some(5))
        );
        assert_eq!(
            parse_progress("总学习进度 20%共 5 个学习资源"),
            (Some(20), Some(5))
        );
        assert_eq!(
            parse_progress("总学习进度 100%共 1 个学习资源"),
            (Some(100), Some(1))
        );
        assert_eq!(parse_progress("加载中"), (None, None));
        assert_eq!(parse_progress(""), (None, None));
        assert_eq!(parse_progress("总学习进度 0%"), (Some(0), None));
    }

    #[test]
    fn resource_rows_and_pending_videos() {
        let actions_done = r#"<!----><!----><div class="check"><!----><div class="el-checkbox-group" role="group" aria-label="checkbox-group" id="el-id-1490-43"><label class="el-checkbox is-checked agent-course-form-item-checkbox success w-full"><span class="el-checkbox__input is-checked"><input class="el-checkbox__original" type="checkbox" value="checked" tabindex="-1"><span class="el-checkbox__inner"></span></span><span class="el-checkbox__label"></span></label></div></div>"#;
        let actions_todo = actions_done.replace("success w-full", "info w-full");
        let icon_video = "https://prod-polymas.oss-cn-hangzhou.aliyuncs.com/polymas-basic-resource/YkX3ld/UugXaA_RoEV0G/686e3053e4b0a2a97a9179f9.png";
        let icon_doc = "https://prod-polymas.oss-cn-hangzhou.aliyuncs.com/polymas-basic-resource/YkX3ld/UugXaA_RoEV0G/686e307ae4b0a2a97a9179fb.png";
        let rows = vec![
            json!({"name": "《大学生国家安全教育》数字教材阅读.mp4", "icon": icon_video, "actions": actions_done}),
            json!({"name": "统筹发展和安全的科学内涵.mp4", "icon": icon_video, "actions": actions_todo}),
            json!({"name": "附件二（视频报告专用）：思想政治理论课实践教学学生视频报告模板(2)(1).doc", "icon": icon_doc, "actions": actions_todo}),
            json!({"name": "资源安全的重要性.mp4", "icon": icon_video, "actions": actions_todo}),
            json!({"name": "26-27GE1059《国家安全教育》考核作业纸.pdf", "icon": icon_doc, "actions": actions_todo}),
        ];
        let resources = parse_resource_rows(&rows);
        assert_eq!(resources.len(), 5);
        assert!(resources[0].done);
        assert!(!resources[1].done);
        assert!(resources[0].is_video);
        assert!(!resources[2].is_video);
        assert!(!resources[4].is_video);
        assert_eq!(resources[1].name, "统筹发展和安全的科学内涵.mp4");
        let pending = pick_pending_videos(&resources);
        let names: Vec<&str> = pending.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["统筹发展和安全的科学内涵.mp4", "资源安全的重要性.mp4"]
        );

        let icon_only = parse_resource_rows(&[json!({
            "name": "某视频资源", "icon": icon_video, "actions": actions_todo
        })]);
        assert!(icon_only[0].is_video);
        assert!(
            parse_resource_rows(&[json!({"name": "  ", "icon": null, "actions": ""})]).is_empty()
        );
    }
}
