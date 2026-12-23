//! `/api/v1/calendar`：日程事件的查询、创建、取消与冲突检测。
//!
//! 复用 `app::schedule::ScheduleService`；与 `/api/v1/events`（持久化事件流 SSE）
//! 不是同一件事，路径刻意分开。
//!
//! LEGACY / 迁移期：学习通云端读写已接入 `/api/v1/calendar/cloud`；
//! 本组接口保留用于兼容与回滚，**不要删除**。

use super::{ApiError, ApiState, blocking, blocking_input};
use crate::{
    app::schedule::ScheduleService,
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
    /// 未来多少天，默认 7。
    #[serde(default)]
    days: Option<i64>,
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
    let days = query.days.unwrap_or(7).clamp(1, 365);
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let now = crate::util::now();
    let store = s.store.clone();
    let items =
        blocking(move || ScheduleService::new(store, options).upcoming(now, days, limit)).await?;
    Ok(Json(items))
}

pub(super) async fn today(
    State(s): State<ApiState>,
) -> Result<Json<Vec<EventOccurrence>>, ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let items = blocking(move || ScheduleService::new(store, options).today(now)).await?;
    Ok(Json(items))
}

pub(super) async fn conflicts(
    State(s): State<ApiState>,
    Query(query): Query<ConflictQuery>,
) -> Result<Json<Vec<EventOccurrence>>, ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let items = blocking_input(move || {
        ScheduleService::new(store, options).conflicts(query.start, query.end, now)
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
    let item = blocking_input(move || {
        ScheduleService::new(store, options).add(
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
        )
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
    let item =
        blocking_input(move || ScheduleService::new(store, options).cancel(&id, now)).await?;
    Ok(Json(item))
}
