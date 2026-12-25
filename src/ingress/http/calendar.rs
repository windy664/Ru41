//! `/api/v1/calendar`：日程查询、创建、取消与冲突检测（前端主接口）。
//!
//! 2026-12-25 起学习通日程是规范来源：
//! - 读：本地缓存 + 云端最新结果合并（云端失败自动回退缓存）；
//! - 写：先落本地缓存（提醒立即可见），再写穿学习通；
//! - `/api/v1/calendar/cloud` 是运维/调试用的内部接口。
//!
//! 与 `/api/v1/events`（持久化事件流 SSE）不是同一件事，路径刻意分开。

use super::{ApiError, ApiState, blocking, blocking_input};
use crate::{
    app::{
        calendar_cloud::{cache_cloud_occurrences, merge_occurrences},
        schedule::ScheduleService,
    },
    domain::schedule::{EventInput, EventItem, EventOccurrence, EventRecurrence, EventSource},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct ListQuery {
    /// 未来多少天，默认 7；给了 from/to 时忽略。
    #[serde(default)]
    days: Option<i64>,
    /// 区间起点（Unix 秒，左闭）；与 to 同时给时走区间查询。
    #[serde(default)]
    from: Option<i64>,
    /// 区间终点（Unix 秒，右开）。
    #[serde(default)]
    to: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateEvent {
    title: String,
    /// Unix 秒。
    starts_at: i64,
    /// Unix 秒。
    ends_at: i64,
    #[serde(default)]
    location: Option<String>,
    #[serde(default = "one_off")]
    recurrence: EventRecurrence,
}

fn one_off() -> EventRecurrence {
    EventRecurrence::None
}

#[derive(Deserialize)]
pub(super) struct ConflictQuery {
    start: i64,
    end: i64,
}

pub(super) async fn list(
    State(s): State<ApiState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<EventOccurrence>>, ApiError> {
    let options = s.todo_options;
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let store = s.store.clone();
    let window = match (query.from, query.to) {
        (Some(from), Some(to)) => {
            if to <= from {
                return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_window"));
            }
            Some((from, to))
        }
        (None, None) => None,
        _ => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "invalid_window: from and to must be provided together",
            ));
        }
    };
    let cloud = s.calendar_cloud.clone();
    let cache_store = store.clone();
    let now = crate::util::now();
    let days = query.days.unwrap_or(7).clamp(1, 365);
    let (from, to) = window.unwrap_or((now, now + days * 86_400));
    let items = blocking(move || {
        let mut items =
            ScheduleService::new(store, options).occurrences_between(from, to, limit)?;
        if let Some(cloud) = cloud {
            // 云端最新结果与本地缓存合并：缓存负责周期/离线，云端负责新鲜度。
            match cloud.occurrences_between(from, to) {
                Ok(remote) => {
                    cache_cloud_occurrences(&cache_store, &remote, options.offset_seconds, now);
                    items = merge_occurrences(items, remote);
                }
                Err(error) => eprintln!("[calendar] 读取学习通日程失败，回退本地缓存: {error:#}"),
            }
        }
        items.sort_by_key(|item| item.starts_at);
        items.truncate(limit);
        Ok::<_, anyhow::Error>(items)
    })
    .await?;
    Ok(Json(items))
}

pub(super) async fn today(
    State(s): State<ApiState>,
) -> Result<Json<Vec<EventOccurrence>>, ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let cloud = s.calendar_cloud.clone();
    let cache_store = store.clone();
    let items = blocking(move || {
        let mut items = ScheduleService::new(store, options).today(now)?;
        if let Some(cloud) = cloud {
            let offset = options.offset_seconds as i64;
            let local = now - offset;
            let day_start = local - local.rem_euclid(86_400) + offset;
            match cloud.occurrences_between(day_start, day_start + 86_400) {
                Ok(remote) => {
                    cache_cloud_occurrences(&cache_store, &remote, options.offset_seconds, now);
                    items = merge_occurrences(items, remote);
                }
                Err(error) => eprintln!("[calendar] 读取学习通日程失败，回退本地缓存: {error:#}"),
            }
        }
        items.sort_by_key(|item| item.starts_at);
        Ok::<Vec<EventOccurrence>, anyhow::Error>(items)
    })
    .await?;
    Ok(Json(items))
}

pub(super) async fn conflicts(
    State(s): State<ApiState>,
    Query(query): Query<ConflictQuery>,
) -> Result<Json<Vec<EventOccurrence>>, ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let cloud = s.calendar_cloud.clone();
    let cache_store = store.clone();
    let (start, end) = (query.start, query.end);
    let items = blocking_input(move || {
        let mut items = ScheduleService::new(store, options).conflicts(start, end, now)?;
        if let Some(cloud) = cloud {
            let scan_end = end.max(now + 86_400);
            match cloud.occurrences_between(start, scan_end) {
                Ok(remote) => {
                    cache_cloud_occurrences(&cache_store, &remote, options.offset_seconds, now);
                    let remote = remote
                        .into_iter()
                        .filter(|occurrence| {
                            occurrence.starts_at < end && occurrence.ends_at > start
                        })
                        .collect();
                    items = merge_occurrences(items, remote)
                        .into_iter()
                        .filter(|occurrence| {
                            occurrence.starts_at < end && occurrence.ends_at > start
                        })
                        .collect();
                }
                Err(error) => eprintln!("[calendar] 读取学习通日程失败，回退本地缓存: {error:#}"),
            }
        }
        Ok::<Vec<EventOccurrence>, anyhow::Error>(items)
    })
    .await?;
    Ok(Json(items))
}

pub(super) async fn create(
    State(s): State<ApiState>,
    Json(input): Json<CreateEvent>,
) -> Result<(StatusCode, Json<EventItem>), ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let cloud = s.calendar_cloud.clone();
    let item = blocking_input(move || {
        let item = ScheduleService::new(store, options).add(
            EventInput {
                title: input.title,
                starts_at: input.starts_at,
                ends_at: input.ends_at,
                location: input.location,
                recurrence: input.recurrence,
                source: Some(EventSource {
                    channel: "api".into(),
                    source_id: None,
                }),
            },
            now,
        )?;
        // 学习通是规范来源；本地缓存已落盘，推送失败由镜像重试。
        if let Some(cloud) = cloud
            && let Err(error) = cloud.push_event(&item, now)
        {
            eprintln!("[calendar] 学习通日程写入失败（等镜像重试）: {error:#}");
        }
        Ok::<EventItem, anyhow::Error>(item)
    })
    .await?;
    Ok((StatusCode::CREATED, Json(item)))
}

pub(super) async fn cancel(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<EventItem>, ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let cloud = s.calendar_cloud.clone();
    let item = blocking_input(move || {
        let item = ScheduleService::new(store, options).cancel(&id, now)?;
        if let Some(cloud) = cloud
            && let Err(error) = cloud.remove_event(&item, now)
        {
            eprintln!("[calendar] 学习通日程删除失败（等镜像重试）: {error:#}");
        }
        Ok::<EventItem, anyhow::Error>(item)
    })
    .await?;
    Ok(Json(item))
}
