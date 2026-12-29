//! sidecar HTTP 客户端：查状态、触发刷课、重算目标清单。
//!
//! sidecar 是生产机上跑着的常驻容器（`ru41-sidecar`，带 Playwright + Xvfb），
//! 通过 `ru41-net` 用容器名直接访问。

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::CourseBrushSection;

/// 一条目标课程（来自 sidecar 的 `targets.json`）。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct TargetCourse {
    pub title: Option<String>,
    pub engine: Option<String>,
    pub progress: Option<i64>,
    pub url: Option<String>,
}

/// 上一轮刷课的结果摘要。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct RoundResult {
    pub title: Option<String>,
    /// 看完的视频数。
    pub watched: Option<usize>,
    /// 浏览过的文档数(PDF/PPT 等)。
    ///
    /// ⚠️ 以前这个字段**根本没从 sidecar 暴露出来** ⇒ 一轮浏览了 7 份文档的课
    /// 被渲染成「看了/浏览了 0 项」(2026-11-30 用户看到的即是这种失真)。
    pub browsed: Option<usize>,
    pub failed: Option<usize>,
    pub error: Option<String>,
    /// 这门课刷完之后平台侧报的学习进度(0-100)。
    pub progress_after: Option<i64>,
}

/// 上一轮(最近一次刷课尝试)的摘要。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct LastRound {
    /// 这一轮跑完的时间(CST 串, sidecar 那边换算过)。
    pub generated_at: Option<String>,
    /// 这一轮的**日期**(CST, "YYYY-MM-DD")—— 用来区分「本轮」与「上一轮」。
    pub round_date: Option<String>,
    /// 这一轮的结论: `brushed` / `nothing_to_do` / `failed`。
    ///
    /// ⭐ 没有这个字段就没法判断「这一轮到底干了什么」⇒ 插件只能把上一轮
    /// 的旧数据当成本轮渲染(2026-11-30 的失真通知就是这么来的)。
    pub outcome: Option<String>,
    /// 结论的一句话说明。
    pub reason: Option<String>,
    /// 这一轮开跑时目标清单的版本(用来判断清单有没有变)。
    pub targets_generated_at: Option<String>,
    pub results: Vec<RoundResult>,
}

/// 平台侧采集到的**单门课**状态。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct CourseState {
    pub title: Option<String>,
    pub platform: Option<String>,
    /// 总学习进度(0-100); None = 平台没给(非视频课 / 读不到)。
    pub progress: Option<i64>,
    /// 内容有没有发布; None = 判断不了。
    ///
    /// ⚠️ `true` 只表示「内容已发布、现在可以刷」, **不是「已学完」**。
    pub content_published: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ReportSummary {
    pub generated_at: Option<String>,
    pub login_ok: Option<bool>,
    pub courses: Option<usize>,
    pub tasks: Option<usize>,
    pub content_ready: Vec<String>,
    /// 每门课的状态 —— 用来回答用户真正关心的「**全看完了吗**」。
    pub course_states: Vec<CourseState>,
}

/// `/status` 的响应。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Status {
    pub ok: bool,
    /// sidecar 那边是不是正在刷。
    pub busy: bool,
    /// sidecar 本地时间（CST）。
    pub now_local: Option<String>,
    pub timezone: Option<String>,
    /// **今天该不该刷** —— 判定在 sidecar 那边做（时区统一，见 `crates/zhihuishu-sidecar/src/serve.rs`）。
    pub due: bool,
    pub due_reason: Option<String>,
    pub daily_hour: Option<u32>,
    /// 上一轮刷完的时间（容器本地时区字符串）。
    pub generated_at: Option<String>,
    pub targets_generated_at: Option<String>,
    pub courses: Vec<TargetCourse>,
    pub last_round: LastRound,
    pub report: ReportSummary,
}

/// `POST /brush` 的响应。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct BrushResult {
    pub ok: bool,
    pub exit_code: Option<i32>,
    pub elapsed_secs: Option<u64>,
    pub error: Option<String>,
    pub status: Option<Status>,
}

/// 客户端错误。
#[derive(Debug)]
pub enum BrushError {
    Request(String),
    Status(String),
}

impl std::fmt::Display for BrushError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Request(message) => write!(formatter, "请求 sidecar 失败: {message}"),
            Self::Status(message) => write!(formatter, "sidecar 返回异常: {message}"),
        }
    }
}

impl std::error::Error for BrushError {}

#[derive(Clone)]
pub struct CourseBrushClient {
    base_url: String,
    client: reqwest::Client,
    brush_client: reqwest::Client,
}

impl CourseBrushClient {
    pub fn new(section: &CourseBrushSection) -> Result<Self, BrushError> {
        // ⚠️ 必须 no_proxy：sidecar 是 ru41-net 内的**容器名**地址
        // (http://ru41-sidecar:9100)。容器里注入了出站代理(HTTP_PROXY 指向 mihomo),
        // 而 NO_PROXY 只列了 localhost/127.0.0.1/ru41-browser/172.17.0.1 ——
        // 代理解析不了容器名, 请求过去拿到空响应, 报「EOF while parsing a value」。
        // 同款修法见 src/adapters/sources/competition/xfyun.rs(ru41-browser 同一个坑)。
        let client = reqwest::Client::builder()
            .timeout(section.timeout())
            .no_proxy()
            .build()
            .map_err(|error| BrushError::Request(error.to_string()))?;
        // 刷课是同步的长任务，用单独的 client + 超时。
        let brush_client = reqwest::Client::builder()
            .timeout(section.brush_timeout())
            .no_proxy()
            .build()
            .map_err(|error| BrushError::Request(error.to_string()))?;
        Ok(Self {
            base_url: section.base_url(),
            client,
            brush_client,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    /// 查当前状态（含「今天该不该刷」的判定）。
    pub async fn status(&self) -> Result<Status, BrushError> {
        let response = self
            .client
            .get(self.url("/status"))
            .send()
            .await
            .map_err(|error| BrushError::Request(error.to_string()))?;
        let text = response
            .text()
            .await
            .map_err(|error| BrushError::Request(error.to_string()))?;
        serde_json::from_str(&text).map_err(|error| BrushError::Status(format!("{error}: {text}")))
    }

    /// 触发一轮刷课（同步，等 sidecar 跑完才返回）。
    pub async fn brush(
        &self,
        total_minutes: u64,
        max_courses: u32,
    ) -> Result<BrushResult, BrushError> {
        let payload = serde_json::json!({
            "total_minutes": total_minutes,
            "max_courses": max_courses,
        });
        let response = self
            .brush_client
            .post(self.url("/brush"))
            .json(&payload)
            .send()
            .await
            .map_err(|error| BrushError::Request(error.to_string()))?;
        let text = response
            .text()
            .await
            .map_err(|error| BrushError::Request(error.to_string()))?;
        serde_json::from_str(&text).map_err(|error| BrushError::Status(format!("{error}: {text}")))
    }

    /// 让 sidecar 重算目标清单（`zhihuishu-sidecar plan-targets`）。
    pub async fn refresh_targets(&self) -> Result<BrushResult, BrushError> {
        let response = self
            .client
            .post(self.url("/targets/refresh"))
            .send()
            .await
            .map_err(|error| BrushError::Request(error.to_string()))?;
        let text = response
            .text()
            .await
            .map_err(|error| BrushError::Request(error.to_string()))?;
        serde_json::from_str(&text).map_err(|error| BrushError::Status(format!("{error}: {text}")))
    }

    /// 探活：容器在不在、网络通不通。
    pub async fn health(&self) -> Result<bool, BrushError> {
        let response = self
            .client
            .get(self.url("/health"))
            .send()
            .await
            .map_err(|error| BrushError::Request(error.to_string()))?;
        Ok(response.status().is_success())
    }
}

/// 便于测试：给一个固定超时构造 client。
pub fn test_client(base_url: &str, timeout: Duration) -> Result<CourseBrushClient, BrushError> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .no_proxy()
        .build()
        .map_err(|error| BrushError::Request(error.to_string()))?;
    Ok(CourseBrushClient {
        base_url: base_url.trim_end_matches('/').to_owned(),
        brush_client: client.clone(),
        client,
    })
}
