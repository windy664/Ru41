//! 学习通云端日程服务：把 office 日程当作外部日历来读写。
//!
//! 与本地 `app::schedule::ScheduleService` 并列：
//! - 本地服务保留（legacy），负责现有 `event` 记录与提醒；
//! - 本服务只读写学习通云端，供 HTTP/SDK 在迁移期先用；
//! - 后续把 `/api/v1/calendar` 切到云端时，本地服务降级为回滚路径。
//!
//! 凭证复用 `[sources.chaoxing]` 的 phone/password/cookie_path
//! （环境变量 `RU41_XXT_PHONE` / `RU41_XXT_PASSWORD` 优先），
//! 不新增核心配置段。

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    adapters::chaoxing::calendar::{ChaoxingCalendarClient, format_local, parse_local},
    bootstrap::config::Config,
    domain::todo::TodoOptions,
};

/// 学习通云端日程（时间字段同时给原始墙钟与 Unix 秒，方便不同调用方）。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CloudEvent {
    pub id: String,
    pub title: String,
    /// `YYYY-MM-DD HH:mm:ss`（本地墙钟，平台原样）。
    pub start_time: String,
    /// `YYYY-MM-DD HH:mm:ss`（本地墙钟，平台原样）。
    pub end_time: String,
    /// Unix 秒。
    pub starts_at: i64,
    /// Unix 秒。
    pub ends_at: i64,
}

/// `[sources.chaoxing]` 里本服务关心的字段；其余插件字段忽略。
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ChaoxingSection {
    phone: Option<String>,
    password: Option<String>,
    cookie_path: Option<String>,
}

/// 学习通云端日程服务。
pub struct CalendarCloudService {
    client: ChaoxingCalendarClient,
    offset_seconds: i32,
}

impl CalendarCloudService {
    /// 从配置构建；没有凭证且没有 cookie 缓存时返回 `None`（不阻断本地日程）。
    pub fn from_config(config: &Config, options: TodoOptions) -> Result<Option<Self>> {
        let section: ChaoxingSection = config
            .sources
            .get("chaoxing")
            .context("解析 [sources.chaoxing] 失败")?;
        let phone = std::env::var("RU41_XXT_PHONE")
            .ok()
            .or(section.phone)
            .filter(|v| !v.trim().is_empty());
        let password = std::env::var("RU41_XXT_PASSWORD")
            .ok()
            .or(section.password)
            .filter(|v| !v.trim().is_empty());
        let cookie_path = section
            .cookie_path
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| ".ru41/chaoxing/cookies.json".to_owned());
        let client = ChaoxingCalendarClient::new(phone, password, cookie_path);
        if !client.can_open() {
            return Ok(None);
        }
        Ok(Some(Self {
            client,
            offset_seconds: options.offset_seconds,
        }))
    }

    pub fn offset_seconds(&self) -> i32 {
        self.offset_seconds
    }

    fn enrich(
        &self,
        events: Vec<crate::adapters::chaoxing::calendar::OfficeEvent>,
    ) -> Vec<CloudEvent> {
        events
            .into_iter()
            .filter_map(|event| {
                let starts_at = parse_local(&event.start_time, self.offset_seconds)?;
                let ends_at = parse_local(&event.end_time, self.offset_seconds)?;
                Some(CloudEvent {
                    id: event.id,
                    title: event.title,
                    start_time: event.start_time,
                    end_time: event.end_time,
                    starts_at,
                    ends_at,
                })
            })
            .collect()
    }

    /// 读取某月（office 的 load 可能返回一个窗口，调用方按时间过滤）。
    pub fn list_month(&self, year: i32, month: u32) -> Result<Vec<CloudEvent>> {
        self.client.ensure_session()?;
        Ok(self.enrich(self.client.list_month(year, month)?))
    }

    /// 读取 [starts_at, ends_at) 内的云端日程，按开始时间升序。
    pub fn list_range(&self, starts_at: i64, ends_at: i64) -> Result<Vec<CloudEvent>> {
        self.client.ensure_session()?;
        let mut events = self.enrich(self.client.list_range(
            starts_at,
            ends_at,
            self.offset_seconds,
        )?);
        events.sort_by_key(|e| (e.starts_at, e.id.clone()));
        Ok(events)
    }

    /// 新建云端日程；返回带云端 id 的记录。
    pub fn create(&self, title: &str, starts_at: i64, ends_at: i64) -> Result<CloudEvent> {
        anyhow::ensure!(ends_at > starts_at, "日程结束时间必须晚于开始时间");
        self.client.ensure_session()?;
        let start_time = format_local(starts_at, self.offset_seconds).context("非法开始时间")?;
        let end_time = format_local(ends_at, self.offset_seconds).context("非法结束时间")?;
        let year = start_time
            .get(..4)
            .and_then(|v| v.parse::<i32>().ok())
            .context("非法开始时间")?;
        let month = start_time
            .get(5..7)
            .and_then(|v| v.parse::<u32>().ok())
            .context("非法开始时间")?;
        let existing_ids: Vec<String> = self
            .client
            .list_month(year, month)?
            .into_iter()
            .map(|e| e.id)
            .collect();
        let event = self
            .client
            .create(title, &start_time, &end_time, &existing_ids)?;
        let starts_at = parse_local(&event.start_time, self.offset_seconds)
            .context("平台返回的开始时间无法解析")?;
        let ends_at = parse_local(&event.end_time, self.offset_seconds)
            .context("平台返回的结束时间无法解析")?;
        Ok(CloudEvent {
            id: event.id,
            title: event.title,
            start_time: event.start_time,
            end_time: event.end_time,
            starts_at,
            ends_at,
        })
    }

    /// 删除云端日程。
    pub fn delete(&self, id: &str) -> Result<()> {
        self.client.ensure_session()?;
        self.client.delete(id)
    }
}
