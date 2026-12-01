//! 从 Vault 里解析出「课表课程名」对应的真实课程目录。
//!
//! 为什么要在**入队前**解析：整理笔记的 prompt 原本只给到课程根，
//! 目录名让 agent 自己去 ls/grep 找——光这一步就多花 2~4 轮工具调用
//! （每轮 10~50 秒）。2026-11-30 晚实测：MiniMax 配额耗尽后切到备用模型，
//! 那条路径多跑 4 轮、总耗时超过 300 秒预算 ⇒ 任务被判超时失败。
//! 入队前解析好，agent 拿到的就是**绝对路径**，直接写。
//!
//! 解析器**不猜**目录名：查不到就返回 `None`，由调用方保留
//! 「让 agent 自己找」的兜底文案——猜错目录比多跑两轮更伤。

use std::path::{Path, PathBuf};

/// 课程总览文件名（学期目录下的对照表）。
const OVERVIEW_FILE: &str = "课程总览.md";

/// 解析课表课程名对应的课程目录。
///
/// 返回值**相对课程根**（如 `2026-Fall-大一上/程序设计基础`）——调用方拿它
/// 拼绝对路径（`{vault_root}/{vault_dir}/{返回值}`）。查不到返回 `None`。
pub fn resolve_course_dir(course_root: &Path, course: &str) -> Option<PathBuf> {
    let course = course.trim();
    if course.is_empty() {
        return None;
    }
    // ① 对照表（权威）：「课程目录 | 课表课程」两列一一对应。
    //    从最近的学期往回找：同一门课跨学期出现时，最新学期的目录才对。
    for name in semester_names(course_root).into_iter().rev() {
        let semester = course_root.join(&name);
        let Some(dir) = lookup_in_overview(&semester.join(OVERVIEW_FILE), course) else {
            continue;
        };
        if semester.join(&dir).is_dir() {
            return Some(PathBuf::from(name).join(dir));
        }
    }
    // ② 同名目录兜底：对照表没登记（或结构变了），但目录名与课表课程名一致。
    for name in semester_names(course_root).into_iter().rev() {
        let candidate = course_root.join(&name).join(course);
        if candidate.is_dir() {
            return Some(PathBuf::from(name).join(course));
        }
    }
    None
}

/// 课程根下的学期目录名（第一层子目录）。
fn semester_names(course_root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(course_root) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    // 学期名带年份（2026-Fall-大一上），字典序≈时间序。
    names.sort();
    names
}

/// 在「课程总览.md」的对照表里按课表课程名查目录名。
fn lookup_in_overview(overview: &Path, course: &str) -> Option<String> {
    let text = std::fs::read_to_string(overview).ok()?;
    for line in text.lines() {
        let Some((dir, listed)) = parse_overview_row(line) else {
            continue;
        };
        if listed == course {
            return Some(dir);
        }
    }
    None
}

/// 解析一行对照表 ⇒ (课程目录, 课表课程)。
///
/// 表格行长这样：
/// `| [程序设计基础](程序设计基础/课程索引.md) | 程序设计基础 | (2026-2027-1)-NN1021-11 | … |`
/// 第一列是 Markdown 链接（取方括号里的显示文本），第二列是课表课程名。
fn parse_overview_row(line: &str) -> Option<(String, String)> {
    let line = line.trim();
    if !line.starts_with('|') {
        return None;
    }
    let cells: Vec<&str> = line.trim_matches('|').split('|').map(str::trim).collect();
    if cells.len() < 2 {
        return None;
    }
    let dir = link_label(cells[0])?;
    let listed = cells[1].trim();
    if listed.is_empty() {
        return None;
    }
    Some((dir, listed.to_owned()))
}

/// 取 Markdown 链接的显示文本：`[程序设计基础](…/课程索引.md)` ⇒ `程序设计基础`。
fn link_label(cell: &str) -> Option<String> {
    let rest = cell.strip_prefix('[')?;
    let end = rest.find(']')?;
    let label = rest[..end].trim();
    if label.is_empty() {
        None
    } else {
        Some(label.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个课程根：学期目录 + 课程总览对照表 + 课程目录。
    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let semester = dir.path().join("2026-Fall-大一上");
        std::fs::create_dir_all(semester.join("程序设计基础")).unwrap();
        std::fs::create_dir_all(semester.join("高等数学I(理)")).unwrap();
        std::fs::write(
            semester.join(OVERVIEW_FILE),
            "# 课程总览\n\n\
             | 课程目录 | 课表课程 | 课程号 | 教师 | 上课时间 | 周次 |\n\
             | --- | --- | --- | --- | --- | --- |\n\
             | [程序设计基础](程序设计基础/课程索引.md) | 程序设计基础 | NN1021 | 丘宏俊 | 周五 | 10-18周 |\n\
             | [高等数学I(理)](高等数学I(理)/课程索引.md) | 高等数学I(理) | GE1031 | 张晓婷 | 周二 | 7-18周 |\n",
        )
        .unwrap();
        dir
    }

    /// 对照表登记的课 ⇒ 解析出真实目录（相对课程根）。
    #[test]
    fn resolves_from_the_overview_table() {
        let dir = fixture();
        let resolved = resolve_course_dir(dir.path(), "程序设计基础").unwrap();
        assert_eq!(
            resolved,
            PathBuf::from("2026-Fall-大一上").join("程序设计基础")
        );
    }

    /// 目录名带括号、罗马数字这类字符时不能被截断。
    #[test]
    fn keeps_parentheses_in_the_directory_name() {
        let dir = fixture();
        let resolved = resolve_course_dir(dir.path(), "高等数学I(理)").unwrap();
        assert!(resolved.ends_with("高等数学I(理)"), "{resolved:?}");
    }

    /// 对照表没登记，但存在同名目录 ⇒ 兜底能解析出来。
    #[test]
    fn falls_back_to_a_same_named_directory() {
        let dir = fixture();
        std::fs::create_dir_all(dir.path().join("2026-Fall-大一上").join("形势与政策 I")).unwrap();
        let resolved = resolve_course_dir(dir.path(), "形势与政策 I").unwrap();
        assert!(resolved.ends_with("形势与政策 I"), "{resolved:?}");
    }

    /// 查不到就返回 None：调用方据此保留「让 agent 自己找」的兜底文案。
    /// 解析器不猜目录名——猜错目录比多跑两轮更伤。
    #[test]
    fn unknown_course_resolves_to_none() {
        let dir = fixture();
        assert!(resolve_course_dir(dir.path(), "不存在的课").is_none());
    }

    /// 课程根不存在时不能炸（Vault 没挂载、路径写错）。
    #[test]
    fn missing_course_root_resolves_to_none() {
        assert!(
            resolve_course_dir(Path::new("/nonexistent/vault/courses"), "程序设计基础").is_none()
        );
    }

    /// 空课程名（课表没匹配上）直接不解析。
    #[test]
    fn blank_course_resolves_to_none() {
        let dir = fixture();
        assert!(resolve_course_dir(dir.path(), "  ").is_none());
    }

    /// 对照表行解析：取第一列链接的显示文本 + 第二列课表课程名。
    #[test]
    fn parses_a_table_row() {
        let (dir, listed) = parse_overview_row(
            "| [程序设计基础](程序设计基础/课程索引.md) | 程序设计基础 | NN1021 |",
        )
        .unwrap();
        assert_eq!(dir, "程序设计基础");
        assert_eq!(listed, "程序设计基础");
    }

    /// 表头/分隔行不是数据行。
    #[test]
    fn ignores_non_table_lines() {
        assert!(parse_overview_row("| --- | --- |").is_none());
        assert!(parse_overview_row("# 课程总览").is_none());
    }
}
