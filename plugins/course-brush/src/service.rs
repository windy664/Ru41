//! 自动刷课的调度器与报告。
//!
//! 一轮 poll 的形状：
//!   1. 问 sidecar「今天该不该刷」（判定在那边做，时区统一）；
//!   2. 该刷 → 同步触发一轮，等它跑完；不该刷 → 只出报告，**不发通知**（日常状态是噪音）；
//!   3. **看这一轮到底干了什么**再决定要不要通知：真刷了或出错了才发。
//!
//! 「刷」这件事本身不在插件里做：平台的「资源已完成」标记是浏览器里的前端 JS 上报的，
//! 请求体还是加密的，没有真实浏览器点不亮 —— 浏览器那一段在 sidecar 里。
//!
//! ⭐ 2026-11-30 修的失真（用户看到的原话）：
//! ```text
//! 智慧树刷课 · 2026-11-30 21:12:22
//! • 结果：✅ 跑完一轮（耗时 0 分 0 秒）
//! • 本轮：程序设计基础：看了/浏览了 0 项
//! • 平台侧内容就绪：程序设计基础、…（5 门）
//! ```
//! 三个问题叠在一起：
//!   1. 「本轮」其实是 **11-28 的旧数据** —— sidecar 那边「没课可刷」时不写日志，
//!      /status 只能返回上一轮，插件无从分辨 ⇒ 两天前的进度被当成本轮；
//!   2. 「平台侧内容就绪」= 服务端 `content_published`（内容已发布、现在可以刷），
//!      **不是「已学完」** —— 用户以为「全看完了吗」得到的是「都发布好了」；
//!   3. 每小时重跑一次、每次都通知 ⇒ 当天连发 3 条一模一样的噪音通知
//!      （21:07 / 21:12 / 22:12），而配置写的是「今天不用刷不发（噪音）」。
//!
//! 现在：sidecar 每轮都落日志并给出结论(outcome)，插件按结论决定通知，
//! 并按**日期**说清是「本轮」还是「上一轮（11-28）」。

use std::sync::Arc;

use ru41::ports::channel::NotifyChannel;

use crate::client::{BrushResult, CourseBrushClient, CourseState, RoundResult, Status};

/// 这一轮的结论（与 sidecar 的 `scripts/brush_log.py` 一致）。
const OUTCOME_BRUSHED: &str = "brushed";
/// 跑了但没东西可刷 —— 日常状态，**不是失败**，不通知。
const OUTCOME_NOTHING: &str = "nothing_to_do";
/// 这一轮没跑成 —— 要通知（用户得知道出事了）。
const OUTCOME_FAILED: &str = "failed";

/// 刷课调度器（`schedule run course-brush` 的单轮逻辑）。
#[derive(Clone)]
pub struct CourseBrushTracker {
    client: CourseBrushClient,
    notifier: Option<Arc<dyn NotifyChannel>>,
    target: String,
    max_minutes: u64,
    max_courses: u32,
    should_notify: bool,
    interval: std::time::Duration,
}

impl CourseBrushTracker {
    pub fn new(
        client: CourseBrushClient,
        notifier: Option<Arc<dyn NotifyChannel>>,
        target: String,
        max_minutes: u64,
        max_courses: u32,
        should_notify: bool,
        interval: std::time::Duration,
    ) -> Self {
        Self {
            client,
            notifier,
            target,
            max_minutes,
            max_courses,
            should_notify,
            interval,
        }
    }

    /// 发一条通知。
    ///
    /// `msg_id` 用来给**同一天重复出现的同一种情况**去重（见 poll 里失败那一条）：
    /// 登录坏了 ⇒ 每小时重试一次 ⇒ 若不去重, 用户会收到一串一模一样的报错。
    async fn notify(&self, text: &str, msg_id: Option<&str>) {
        let Some(notifier) = self.notifier.clone() else {
            return;
        };
        if let Err(error) = notifier.send(&self.target, msg_id, text).await {
            eprintln!("[course-brush] 通知失败: {error:#}");
        }
    }
}

impl ru41::ingress::schedule::SimplePollJob for CourseBrushTracker {
    type Report = serde_json::Value;

    fn interval(&self) -> std::time::Duration {
        // 真正的开工时间由 sidecar 决定（每天 19:00 CST 之后且今天没刷过），
        // 这里只决定「多久问一次」。
        self.interval
    }

    async fn poll(&self) -> anyhow::Result<Self::Report> {
        let status = self
            .client
            .status()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;

        if !status.due {
            // 今天不用刷：出报告、不通知。
            return Ok(serde_json::json!({
                "action": "skip",
                "reason": status.due_reason,
                "now": status.now_local,
                "markdown": render_skip(&status),
            }));
        }

        let result = self
            .client
            .brush(self.max_minutes, self.max_courses)
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        // /brush 的响应里已经带了刷完之后的 status（sidecar 那边拼的）⇒ 不用多问一次。
        let after = result.status.clone().or(self.client.status().await.ok());
        let outcome = round_outcome(after.as_ref());
        let markdown = render_round(&status, &result, after.as_ref(), outcome.as_deref());

        // ⭐ 通知判定看的是「这一轮干了什么」，不是「调用了 brush 就发」。
        // 「今天没什么可刷」是日常状态 ⇒ 不发（配置里写明的规矩）。
        let notify = should_notify_for(outcome.as_deref(), after.as_ref());
        let mut notified = false;
        if self.should_notify && notify {
            // 失败每天只提醒一次（msg_id 按天）⇒ 登录坏了不会每小时刷屏。
            let msg_id = match outcome.as_deref() {
                Some(OUTCOME_FAILED) => {
                    today_of(&status).map(|day| format!("course-brush:fail:{day}"))
                }
                _ => None,
            };
            self.notify(&markdown, msg_id.as_deref()).await;
            notified = true;
        }

        Ok(serde_json::json!({
            "action": match outcome.as_deref() {
                Some(OUTCOME_BRUSHED) => "brushed",
                Some(OUTCOME_NOTHING) => "nothing_to_do",
                Some(OUTCOME_FAILED) => "failed",
                _ => "unknown",
            },
            "outcome": outcome,
            "notified": notified,
            "ok": result.ok,
            "exit_code": result.exit_code,
            "elapsed_secs": result.elapsed_secs,
            "error": result.error,
            "markdown": markdown,
        }))
    }
}

// ── 轮次结论 ───────────────────────────────────────────────────────────

/// 这一轮的结论。
///
/// 优先用 sidecar 给的 `outcome`；老 sidecar 没有这个字段 ⇒ 按「有没有课程记录」推断。
/// ⚠️ **只认刷完之后的状态**（`after`）：拿刷之前的状态当这一轮的结果，
/// 就是在报上一轮的旧数据 —— 那正是 2026-11-30 那条失真通知的成因。
fn round_outcome(after: Option<&Status>) -> Option<String> {
    let after = after?;
    if let Some(outcome) = after.last_round.outcome.as_deref()
        && !outcome.trim().is_empty()
    {
        return Some(outcome.to_owned());
    }
    if !after.last_round.results.is_empty() {
        return Some(OUTCOME_BRUSHED.to_owned());
    }
    Some(OUTCOME_NOTHING.to_owned())
}

/// 该不该通知。
///
/// - `nothing_to_do` ⇒ **不通知**（日常状态，噪音）；
/// - `failed` ⇒ 通知（用户得知道出事了）；
/// - `brushed` ⇒ 通知，但**只有当这一轮是今天跑的**才通知
///   （报一轮陈旧数据 = 失真）；
/// - 判不出结论 ⇒ 通知（宁可多发一次，别把失败吞掉）。
fn should_notify_for(outcome: Option<&str>, after: Option<&Status>) -> bool {
    if outcome == Some(OUTCOME_NOTHING) {
        return false;
    }
    if outcome == Some(OUTCOME_FAILED) {
        return true;
    }
    // brushed / 判不出来的结论: 只有当这一轮是**今天跑的**才通知 ——
    // 报一轮陈旧数据就是失真(2026-11-30 那条通知就是这么来的)。
    after.map(round_is_fresh).unwrap_or(true)
}

// ── 日期 ───────────────────────────────────────────────────────────────

/// 今天（sidecar 给的本地时间串的前 10 位）。
fn today_of(status: &Status) -> Option<String> {
    status
        .now_local
        .as_deref()
        .and_then(|value| value.get(0..10))
        .map(str::to_owned)
}

/// 这一轮的日期。优先用 sidecar 给的 `round_date`，否则从 `generated_at` 前 10 位取。
fn round_date(status: &Status) -> Option<String> {
    status.last_round.round_date.clone().or_else(|| {
        status
            .last_round
            .generated_at
            .as_deref()
            .and_then(|value| value.get(0..10))
            .map(str::to_owned)
    })
}

/// 这一轮是不是今天跑的。判不出来时按「是」处理（不据此压掉通知）。
fn round_is_fresh(status: &Status) -> bool {
    let Some(today) = today_of(status) else {
        return true;
    };
    let Some(date) = round_date(status) else {
        return true;
    };
    date == today
}

/// 「2026-11-28」→ 「11-28」。
fn short_date(date: &str) -> String {
    if date.len() >= 10 {
        date[5..10].to_owned()
    } else {
        date.to_owned()
    }
}

/// 「本轮」还是「上一轮（11-28）」。
fn round_label(status: &Status) -> String {
    match (round_date(status), today_of(status)) {
        (Some(date), Some(today)) if date != today => format!("上一轮（{}）", short_date(&date)),
        (Some(_), Some(_)) => "本轮".to_owned(),
        _ => "最近一轮".to_owned(),
    }
}

// ── 渲染 ───────────────────────────────────────────────────────────────

fn course_lines(status: &Status) -> Vec<String> {
    status
        .courses
        .iter()
        .map(|course| {
            format!(
                "  · {}（{}引擎，进度 {}）",
                course.title.as_deref().unwrap_or("未命名"),
                course.engine.as_deref().unwrap_or("?"),
                course
                    .progress
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "未知".to_owned()),
            )
        })
        .collect()
}

/// 平台侧每门课的状态 → 分组后的行。
///
/// ⭐ 这一段回答用户真正关心的问题「**全看完了吗**」：
/// 「已学完」看的是平台报的总学习进度(100%)，跟「内容有没有发布」是两回事
/// —— 以前通知里只有「平台侧内容就绪」，看着像「都学完了」，其实只是「都发布好了」。
fn course_state_lines(states: &[CourseState]) -> Vec<String> {
    let mut done: Vec<String> = Vec::new();
    let mut todo: Vec<String> = Vec::new();
    let mut unpublished: Vec<String> = Vec::new();
    let mut unknown: Vec<String> = Vec::new();
    for state in states {
        let title = state.title.as_deref().unwrap_or("未命名").to_owned();
        if state.content_published == Some(false) {
            unpublished.push(title);
        } else if let Some(progress) = state.progress {
            if progress >= 100 {
                done.push(format!("{title}（{progress}%）"));
            } else {
                todo.push(format!("{title}（{progress}%）"));
            }
        } else {
            unknown.push(title);
        }
    }
    let mut lines = Vec::new();
    if !done.is_empty() {
        lines.push(format!("  · 已学完：{}", done.join("、")));
    }
    if !todo.is_empty() {
        lines.push(format!("  · 待学：{}", todo.join("、")));
    }
    if !unpublished.is_empty() {
        lines.push(format!("  · 内容未发布：{}", unpublished.join("、")));
    }
    if !unknown.is_empty() {
        lines.push(format!(
            "  · 进度读不到（平台没给，多为作业型课程）：{}",
            unknown.join("、")
        ));
    }
    lines
}

fn render_skip(status: &Status) -> String {
    let mut lines = vec![format!(
        "# 智慧树刷课 · 今日无需刷课（{}）",
        status.now_local.as_deref().unwrap_or("")
    )];
    lines.push(format!(
        "- 原因：{}",
        status.due_reason.as_deref().unwrap_or("未说明")
    ));
    if let Some(last) = status.last_round.generated_at.as_deref() {
        let label = round_label(status);
        let reason = status
            .last_round
            .reason
            .as_deref()
            .map(|reason| format!("（{reason}）"))
            .unwrap_or_default();
        lines.push(format!("- {label}：{last}{reason}"));
    }
    lines.join("\n")
}

/// 一轮刷课的完整报告。
fn render_round(
    before: &Status,
    result: &BrushResult,
    after: Option<&Status>,
    outcome: Option<&str>,
) -> String {
    let now = after
        .and_then(|value| value.now_local.clone())
        .or_else(|| before.now_local.clone())
        .unwrap_or_default();
    let mut lines = vec![format!("# 智慧树刷课 · {now}")];

    // ---- 结果 ----
    let secs = result.elapsed_secs.unwrap_or_default();
    let elapsed = format!("（耗时 {} 分 {} 秒）", secs / 60, secs % 60);
    match outcome {
        Some(OUTCOME_BRUSHED) => lines.push(format!("- 结果：✅ 跑完一轮{elapsed}")),
        Some(OUTCOME_NOTHING) => {
            let reason = after
                .and_then(|value| value.last_round.reason.clone())
                .or_else(|| before.last_round.reason.clone())
                .unwrap_or_else(|| "没有要刷的课".to_owned());
            lines.push(format!("- 结果：ℹ 没什么要刷的（{reason}）"));
        }
        Some(OUTCOME_FAILED) => {
            let reason = after
                .and_then(|value| value.last_round.reason.clone())
                .or_else(|| before.last_round.reason.clone())
                .or_else(|| result.error.clone())
                .unwrap_or_else(|| "这一轮没跑成".to_owned());
            lines.push(format!("- 结果：❌ 这一轮没跑成（{reason}）"));
        }
        _ => {
            let detail = result
                .error
                .clone()
                .unwrap_or_else(|| "没拿到刷完后的状态".to_owned());
            lines.push(format!("- 结果：❓ 这一轮的结果没拿到（{detail}）"));
        }
    }
    if !result.ok && !matches!(outcome, Some(OUTCOME_FAILED)) {
        let detail = result
            .error
            .clone()
            .unwrap_or_else(|| format!("退出码 {:?}", result.exit_code));
        lines.push(format!("- 注意：sidecar 报这一轮没跑成（{detail}）"));
    }

    // ---- 这一轮干了什么 ----
    let label = after
        .map(round_label)
        .unwrap_or_else(|| "最近一轮".to_owned());
    let results: &[RoundResult] = match after {
        Some(value) => &value.last_round.results,
        None => &before.last_round.results,
    };
    if results.is_empty() {
        let reason = after
            .and_then(|value| value.last_round.reason.clone())
            .or_else(|| before.last_round.reason.clone());
        match reason {
            Some(reason) => lines.push(format!("- {label}：没有要刷的课（{reason}）")),
            None => lines.push(format!("- {label}：没有课程记录")),
        }
    } else {
        lines.push(format!("- {label}："));
        for item in results {
            let title = item.title.as_deref().unwrap_or("未命名");
            let watched = item.watched.unwrap_or(0);
            let browsed = item.browsed.unwrap_or(0);
            let failed = item.failed.unwrap_or(0);
            let mut line = format!("  · {title}：");
            if watched > 0 || browsed > 0 {
                let mut parts = Vec::new();
                if watched > 0 {
                    parts.push(format!("看了 {watched} 个视频"));
                }
                if browsed > 0 {
                    parts.push(format!("浏览了 {browsed} 份文档"));
                }
                line.push_str(&parts.join("、"));
            } else {
                line.push_str("没有刷到新内容");
            }
            if failed > 0 {
                line.push_str(&format!("，失败 {failed} 项"));
            }
            if let Some(error) = item.error.as_deref() {
                line.push_str(&format!("，错误：{error}"));
            }
            if let Some(progress) = item.progress_after {
                line.push_str(&format!("，刷完进度 {progress}%"));
            }
            lines.push(line);
        }
    }

    // ---- 课程状态（回答「全看完了吗」）----
    let states = after
        .map(|value| value.report.course_states.clone())
        .unwrap_or_else(|| before.report.course_states.clone());
    let state_lines = course_state_lines(&states);
    if !state_lines.is_empty() {
        lines.push("- 课程进度（平台侧采集，「已学完」= 总学习进度 100%）：".to_owned());
        lines.extend(state_lines);
    }

    // ---- 目标清单 ----
    let courses = after
        .map(course_lines)
        .unwrap_or_else(|| course_lines(before));
    if !courses.is_empty() {
        lines.push("- 目标清单：".to_owned());
        lines.extend(courses);
    }
    lines.join("\n")
}
