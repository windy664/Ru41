//! 学习通云端日程：作为日程的规范来源，同时提供本地缓存的读写辅助。
//!
//! 架构（2026-12-25 起）：
//! - **写入**：所有用户可见的日程入口（CLI/HTTP/SDK/QQ/通知识别）先落本地缓存，
//!   再立即写穿学习通；云端失败时缓存仍在，`chaoxing-schedule` 后台镜像会补推。
//! - **读取**：`/api/v1/calendar`、FFI、提醒优先读本地缓存（`kind=event`），
//!   缓存由反向镜像持续从学习通补齐；需要更新鲜的结果时用 `occurrences_between`。
//! - **提醒**：仍由 Ru41 从本地缓存发，学习通 App 自己的提醒是另一条通道。
//!
//! 凭证复用 `[sources.chaoxing]` 的 phone/password/cookie_path
//! （环境变量 `RU41_XXT_PHONE` / `RU41_XXT_PASSWORD` 优先），
//! 不新增核心配置段。

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::{
    adapters::chaoxing::calendar::{
        ChaoxingCalendarClient, OfficeEvent, format_local, parse_local,
    },
    bootstrap::config::Config,
    domain::{
        records::Document,
        schedule::{
            EVENT_KIND, EventItem, EventOccurrence, EventRecurrence, EventSource, EventStatus,
        },
        todo::TodoOptions,
    },
    ports::storage::TaskStore,
};

/// 默认镜像窗口（天）：与 `[sources.chaoxing].schedule_horizon_days` 缺省一致。
pub const DEFAULT_HORIZON_DAYS: i64 = 14;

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
    schedule_horizon_days: Option<i64>,
}

/// 从配置解析出的**纯数据**云端日程参数；可在异步上下文中安全构造。
///
/// 真正的 `reqwest::blocking::Client` 只由 [`Self::service`] 创建——那一步必须
/// 在阻塞线程（`spawn_blocking` / 普通线程 / 同步 SDK 调用）里做。
#[derive(Clone, Debug)]
pub struct CalendarCloudOptions {
    phone: Option<String>,
    password: Option<String>,
    cookie_path: PathBuf,
    offset_seconds: i32,
    horizon_days: i64,
}

impl CalendarCloudOptions {
    /// 从配置构建；没有凭证且没有 cookie 缓存时返回 `None`。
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
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                crate::bootstrap::config::Config::resolve_data_dir().join("chaoxing/cookies.json")
            });
        // 不在这里构造阻塞 HTTP client（异步上下文会 panic）。
        if !cookie_path.exists() && (phone.is_none() || password.is_none()) {
            return Ok(None);
        }
        Ok(Some(Self {
            phone,
            password,
            cookie_path,
            offset_seconds: options.offset_seconds,
            horizon_days: section
                .schedule_horizon_days
                .filter(|days| *days > 0)
                .unwrap_or(DEFAULT_HORIZON_DAYS),
        }))
    }

    /// 在阻塞线程里创建云端服务。
    pub fn service(&self) -> CalendarCloudService {
        CalendarCloudService {
            client: ChaoxingCalendarClient::new(
                self.phone.clone(),
                self.password.clone(),
                self.cookie_path.clone(),
            ),
            offset_seconds: self.offset_seconds,
            horizon_days: self.horizon_days,
        }
    }

    pub fn horizon_days(&self) -> i64 {
        self.horizon_days
    }

    pub fn offset_seconds(&self) -> i32 {
        self.offset_seconds
    }
}

/// 学习通云端日程服务。
pub struct CalendarCloudService {
    client: ChaoxingCalendarClient,
    offset_seconds: i32,
    horizon_days: i64,
}

impl CalendarCloudService {
    /// 从配置构建；没有凭证且没有 cookie 缓存时返回 `None`（不阻断本地缓存）。
    ///
    /// ⚠️ 会创建阻塞 HTTP client，**不能在 tokio 异步上下文直接调用**；
    /// 异步入口请用 [`CalendarCloudOptions::from_config`] + `spawn_blocking`。
    pub fn from_config(config: &Config, options: TodoOptions) -> Result<Option<Self>> {
        Ok(CalendarCloudOptions::from_config(config, options)?.map(|opts| opts.service()))
    }

    pub fn offset_seconds(&self) -> i32 {
        self.offset_seconds
    }

    pub fn horizon_days(&self) -> i64 {
        self.horizon_days
    }

    fn enrich(&self, events: Vec<OfficeEvent>) -> Vec<CloudEvent> {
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

    /// 云端日程 → 本地发生（occurrence）形态。
    pub fn occurrences_between(
        &self,
        starts_at: i64,
        ends_at: i64,
    ) -> Result<Vec<EventOccurrence>> {
        Ok(self
            .list_range(starts_at, ends_at)?
            .into_iter()
            .filter_map(|event| cloud_occurrence(&event))
            .collect())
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

    /// 把一条本地事件（含每周重复）推到云端；按 `(标题, 开始时间)` 幂等。
    ///
    /// 学习通没有周期事件模型，所以周期事件会按镜像窗口展开成多条。
    /// 返回本轮新建的条数；已存在的不重复创建。
    pub fn push_event(&self, item: &EventItem, now: i64) -> Result<usize> {
        if item.status != EventStatus::Active {
            return Ok(0);
        }
        // 反向镜像来源不回流，防止成环。
        if item
            .source
            .as_ref()
            .is_some_and(|source| source.channel == "chaoxing")
        {
            return Ok(0);
        }
        let window_start = now - 86_400;
        let window_end = now + self.horizon_days.max(1) * 86_400;
        let occurrences = item.occurrences_between(window_start, window_end, self.offset_seconds);
        if occurrences.is_empty() {
            return Ok(0);
        }

        self.client.ensure_session()?;
        let existing = self
            .client
            .list_range(window_start, window_end, self.offset_seconds)?;
        let mut existing_ids: Vec<String> = existing.iter().map(|event| event.id.clone()).collect();
        let mut existing_keys: HashSet<(String, String)> = existing
            .into_iter()
            .map(|event| (event.title, event.start_time))
            .collect();

        let mut created = 0;
        for occurrence in occurrences {
            let title = title_with_location(&occurrence.title, occurrence.location.as_deref());
            let Some(start) = format_local(occurrence.starts_at, self.offset_seconds) else {
                continue;
            };
            let Some(end) = format_local(occurrence.ends_at, self.offset_seconds) else {
                continue;
            };
            if existing_keys.contains(&(title.clone(), start.clone())) {
                continue;
            }
            let event = self.client.create(&title, &start, &end, &existing_ids)?;
            existing_ids.push(event.id.clone());
            existing_keys.insert((title, start));
            created += 1;
        }
        Ok(created)
    }

    /// 从云端删除一条本地事件对应的未来日程（按 `(标题, 开始时间)` 匹配）。
    ///
    /// 只处理镜像窗口内的未来发生；历史条目保留，和 `chaoxing-schedule` 的
    /// 删除策略一致（过去只删映射，不抹历史）。
    pub fn remove_event(&self, item: &EventItem, now: i64) -> Result<usize> {
        let window_start = now - 86_400;
        let window_end = now + self.horizon_days.max(1) * 86_400;
        let wanted: HashSet<(String, String)> = item
            .occurrences_between(window_start, window_end, self.offset_seconds)
            .into_iter()
            .filter_map(|occurrence| {
                Some((
                    title_with_location(&occurrence.title, occurrence.location.as_deref()),
                    format_local(occurrence.starts_at, self.offset_seconds)?,
                ))
            })
            .collect();
        if wanted.is_empty() {
            return Ok(0);
        }
        self.client.ensure_session()?;
        let existing = self
            .client
            .list_range(window_start, window_end, self.offset_seconds)?;
        let mut removed = 0;
        for event in existing {
            if wanted.contains(&(event.title, event.start_time)) {
                self.client.delete(&event.id)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// 云端标题约定：`标题 @地点`（学习通日程没有地点字段）。
pub fn title_with_location(title: &str, location: Option<&str>) -> String {
    match location.map(str::trim) {
        Some(location) if !location.is_empty() => format!("{title} @{location}"),
        _ => title.to_owned(),
    }
}

/// 反向解析 `标题 @地点`；没有地点时返回原标题。
pub fn split_title_location(raw: &str) -> (String, Option<String>) {
    if let Some((title, location)) = raw.rsplit_once(" @") {
        let location = location.trim();
        if !location.is_empty() {
            return (title.trim().to_owned(), Some(location.to_owned()));
        }
    }
    (raw.to_owned(), None)
}

fn cloud_occurrence(event: &CloudEvent) -> Option<EventOccurrence> {
    let (title, location) = split_title_location(&event.title);
    Some(EventOccurrence {
        event_id: format!("evt_cx_{}", event.id),
        title,
        location,
        starts_at: event.starts_at,
        ends_at: event.ends_at,
        recurring: false,
    })
}

/// 合并本地缓存与云端最新结果；同一 `(标题, 地点, 开始时间)` 只保留一条
/// （优先本地缓存，保留 `recurring` 等语义）。
pub fn merge_occurrences(
    mut local: Vec<EventOccurrence>,
    cloud: Vec<EventOccurrence>,
) -> Vec<EventOccurrence> {
    let mut seen: BTreeSet<(String, String, i64)> = local
        .iter()
        .map(|occurrence| {
            (
                occurrence.title.clone(),
                occurrence.location.clone().unwrap_or_default(),
                occurrence.starts_at,
            )
        })
        .collect();
    for occurrence in cloud {
        let key = (
            occurrence.title.clone(),
            occurrence.location.clone().unwrap_or_default(),
            occurrence.starts_at,
        );
        if seen.insert(key) {
            local.push(occurrence);
        }
    }
    local.sort_by_key(|occurrence| {
        (
            occurrence.starts_at,
            occurrence.title.clone(),
            occurrence.event_id.clone(),
        )
    });
    local
}

/// 把读到的云端最新条目补进本地缓存，保证「刚在别处建的日程」也能被
/// `/日程`、`todo-remind`、`/取消日程` 立即看到/处理。
///
/// - 已有本地事件（jwxt 课表、本地行程）与之同 `(标题, 地点, 开始时间)` 时
///   不重复建镜像；云端课表条目不会被抄成第二份。
/// - 同一 `evt_cx_<id>` 用 CAS 更新，保留 `created_at` / `reminded_starts`。
/// - 缓存写入失败只跳过该条，不阻断读取。
pub fn cache_cloud_occurrences(
    store: &Arc<dyn TaskStore>,
    occurrences: &[EventOccurrence],
    offset_seconds: i32,
    now: i64,
) -> usize {
    if occurrences.is_empty() {
        return 0;
    }
    let window_start = occurrences
        .iter()
        .map(|occurrence| occurrence.starts_at)
        .min()
        .unwrap_or(now);
    let window_end = occurrences
        .iter()
        .map(|occurrence| occurrence.ends_at)
        .max()
        .unwrap_or(now + 1);
    let class_keys =
        crate::domain::timetable::timetable_keys(store, window_start, window_end, offset_seconds)
            .unwrap_or_default();
    let mut local_keys: HashSet<(String, String, i64)> = HashSet::new();
    let mut mirrors: HashMap<String, (Document, EventItem)> = HashMap::new();
    let Ok(documents) = store.documents(EVENT_KIND, 10_000) else {
        return 0;
    };
    for document in documents {
        let Ok(item) = serde_json::from_value::<EventItem>(document.value.clone()) else {
            continue;
        };
        let is_mirror = item
            .source
            .as_ref()
            .is_some_and(|source| source.channel == "chaoxing");
        if is_mirror {
            mirrors.insert(item.id.clone(), (document, item));
        } else if item.status == EventStatus::Active {
            local_keys.insert((
                item.title.clone(),
                item.location.clone().unwrap_or_default(),
                item.starts_at,
            ));
        }
    }

    let mut changed = 0;
    for occurrence in occurrences {
        let key = (
            occurrence.title.clone(),
            occurrence.location.clone().unwrap_or_default(),
            occurrence.starts_at,
        );
        let old = mirrors.get(&occurrence.event_id);
        let class_key = (
            title_with_location(&occurrence.title, occurrence.location.as_deref()),
            occurrence.starts_at,
        );
        if local_keys.contains(&key) || class_keys.contains(&class_key) {
            // 已有本地事件（jwxt 课表 / 本地行程）代表这一条：不建镜像；
            // 旧的课表镜像如果还活着，顺手取消，避免重复提醒。
            if let Some((document, item)) = old
                && item.status == EventStatus::Active
            {
                let mut cancelled = item.clone();
                cancelled.status = EventStatus::Cancelled;
                cancelled.updated_at = now;
                if let Ok(value) = serde_json::to_value(&cancelled)
                    && store
                        .put_document(EVENT_KIND, &cancelled.id, Some(document.revision), &value)
                        .unwrap_or(false)
                {
                    changed += 1;
                }
            }
            continue;
        }
        if let Some((_, item)) = old
            && item.status == EventStatus::Active
            && item.title == occurrence.title
            && item.location == occurrence.location
            && item.starts_at == occurrence.starts_at
            && item.ends_at == occurrence.ends_at
        {
            continue;
        }
        let external_id = occurrence
            .event_id
            .strip_prefix("evt_cx_")
            .unwrap_or(&occurrence.event_id)
            .to_owned();
        let (revision, created_at, reminded_starts) = match old {
            Some((document, item)) => (
                Some(document.revision),
                item.created_at,
                item.reminded_starts.clone(),
            ),
            None => (None, now, Vec::new()),
        };
        let item = EventItem {
            id: occurrence.event_id.clone(),
            title: occurrence.title.clone(),
            status: EventStatus::Active,
            starts_at: occurrence.starts_at,
            ends_at: occurrence.ends_at,
            location: occurrence.location.clone(),
            recurrence: EventRecurrence::None,
            reminded_starts,
            created_at,
            updated_at: now,
            source: Some(EventSource {
                channel: "chaoxing".into(),
                source_id: Some(external_id),
            }),
        };
        let Ok(value) = serde_json::to_value(&item) else {
            continue;
        };
        if store
            .put_document(EVENT_KIND, &item.id, revision, &value)
            .unwrap_or(false)
        {
            changed += 1;
        }
    }
    changed
}

/// 异步入入口的写穿：本地已写完后，在后台线程推学习通（失败只记日志）。
pub fn spawn_push_event(options: CalendarCloudOptions, item: EventItem, now: i64) {
    std::thread::spawn(move || {
        let service = options.service();
        if let Err(error) = service.push_event(&item, now) {
            eprintln!("[calendar] 学习通日程写入失败（本地缓存已保留）: {error:#}");
        }
    });
}

/// 异步入入口的删除：在后台线程删学习通对应条目（失败只记日志）。
pub fn spawn_remove_event(options: CalendarCloudOptions, item: EventItem, now: i64) {
    std::thread::spawn(move || {
        let service = options.service();
        if let Err(error) = service.remove_event(&item, now) {
            eprintln!("[calendar] 学习通日程删除失败（等镜像重试）: {error:#}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::schedule::{EventInput, EventRecurrence};

    fn occurrence(title: &str, location: Option<&str>, starts_at: i64) -> EventOccurrence {
        EventOccurrence {
            event_id: format!("evt_{starts_at}"),
            title: title.into(),
            location: location.map(str::to_owned),
            starts_at,
            ends_at: starts_at + 3600,
            recurring: false,
        }
    }

    #[test]
    fn title_location_round_trip() {
        assert_eq!(title_with_location("组会", Some("线上")), "组会 @线上");
        assert_eq!(title_with_location("组会", None), "组会");
        assert_eq!(
            split_title_location("组会 @线上"),
            ("组会".into(), Some("线上".into()))
        );
        assert_eq!(split_title_location("组会"), ("组会".into(), None));
    }

    #[test]
    fn merge_prefers_local_and_dedupes() {
        let local = vec![occurrence("组会", Some("线上"), 100)];
        let cloud = vec![
            occurrence("组会", Some("线上"), 100),
            occurrence("面试", None, 50),
        ];
        let merged = merge_occurrences(local, cloud);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].title, "面试");
        assert_eq!(merged[1].title, "组会");
        assert!(merged[1].event_id.starts_with("evt_"));
    }

    #[test]
    fn cache_skips_local_duplicates_and_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let store = std::sync::Arc::new(
            crate::adapters::database::sqlite::SqliteTaskStore::open(&dir.path().join("state.db"))
                .unwrap(),
        ) as Arc<dyn crate::ports::storage::TaskStore>;
        let options = TodoOptions::default();
        crate::app::schedule::ScheduleService::new(store.clone(), options)
            .add(
                EventInput {
                    title: "程序设计基础".into(),
                    starts_at: 1_800_000_000,
                    ends_at: 1_800_003_600,
                    location: Some("G102".into()),
                    recurrence: EventRecurrence::None,
                    source: None,
                },
                1_799_000_000,
            )
            .unwrap();

        // 旧版本留下的课表镜像（已取消）不能因为再读到云端就复活。
        let cancelled = EventItem {
            id: "evt_cx_class".into(),
            title: "程序设计基础".into(),
            status: EventStatus::Cancelled,
            starts_at: 1_800_000_000,
            ends_at: 1_800_003_600,
            location: Some("G102".into()),
            recurrence: EventRecurrence::None,
            reminded_starts: Vec::new(),
            created_at: 0,
            updated_at: 0,
            source: Some(EventSource {
                channel: "chaoxing".into(),
                source_id: Some("class".into()),
            }),
        };
        store
            .put_document(
                EVENT_KIND,
                "evt_cx_class",
                None,
                &serde_json::to_value(&cancelled).unwrap(),
            )
            .unwrap();

        let mut class_duplicate = occurrence("程序设计基础", Some("G102"), 1_800_000_000);
        class_duplicate.event_id = "evt_cx_class".into();
        let mut cloud_only = occurrence("组会", Some("线上"), 1_800_100_000);
        cloud_only.event_id = "evt_cx_1800100000".into();
        let cloud = vec![
            // 与本地课表事件重复：不抄镜像、也不复活旧镜像。
            class_duplicate,
            // 云端独有：补进缓存。
            cloud_only,
        ];
        assert_eq!(cache_cloud_occurrences(&store, &cloud, 0, 1_800_000_000), 1);
        assert_eq!(cache_cloud_occurrences(&store, &cloud, 0, 1_800_000_000), 0);
        let old: EventItem = serde_json::from_value(
            store
                .document(EVENT_KIND, "evt_cx_class")
                .unwrap()
                .unwrap()
                .value,
        )
        .unwrap();
        assert_eq!(old.status, EventStatus::Cancelled);
        let mirror = store
            .document(EVENT_KIND, "evt_cx_1800100000")
            .unwrap()
            .expect("云端独有条目应写入缓存");
        let item: EventItem = serde_json::from_value(mirror.value).unwrap();
        assert_eq!(item.title, "组会");
        assert_eq!(item.location.as_deref(), Some("线上"));
        assert_eq!(item.source.unwrap().channel, "chaoxing");
    }

    #[test]
    fn weekly_occurrence_expands_for_push_window() {
        let item = EventItem {
            id: "evt_weekly".into(),
            title: "例会".into(),
            status: EventStatus::Active,
            starts_at: 1_800_000_000,
            ends_at: 1_800_003_600,
            location: None,
            recurrence: EventRecurrence::Weekly {
                weekday_mask: 0b111_1111,
            },
            reminded_starts: Vec::new(),
            created_at: 0,
            updated_at: 0,
            source: None,
        };
        let occurrences = item.occurrences_between(1_800_000_000, 1_800_000_000 + 8 * 86_400, 0);
        assert!(occurrences.len() >= 2);
    }
}
