//! `/api/v1/calendar/cloud`：学习通云端日程的读写。
//!
//! 与 `/api/v1/calendar`（本地 `event`）并列，迁移期先提供云端接口；
//! 未配置 `[sources.chaoxing]` 的凭证/Cookie 时返回 503。
//!
//! 注意：这里的方法内部是阻塞 HTTP，已用 `spawn_blocking` 包住；
//! 一次请求最多拉 2-3 个月的 office 数据，别在这个接口上做高频轮询。

use super::{ApiError, ApiState, blocking, blocking_input};
use crate::app::calendar_cloud::CloudEvent;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct ListCloudQuery {
    /// 未来多少天（与 year/month 二选一），默认 7。
    #[serde(default)]
    days: Option<i64>,
    /// 指定月（需同时给 month）；office 的 load 会返回一个窗口，调用方自行过滤。
    #[serde(default)]
    year: Option<i32>,
    #[serde(default)]
    month: Option<u32>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateCloudEvent {
    title: String,
    /// Unix 秒。
    starts_at: i64,
    /// Unix 秒。
    ends_at: i64,
}

fn not_configured() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "calendar_cloud_not_configured",
    )
}

pub(super) async fn list(
    State(s): State<ApiState>,
    Query(query): Query<ListCloudQuery>,
) -> Result<Json<Vec<CloudEvent>>, ApiError> {
    let service = s.calendar_cloud.clone().ok_or_else(not_configured)?;
    let limit = query.limit.unwrap_or(200).clamp(1, 500);
    let mut events = match (query.year, query.month) {
        (Some(year), Some(month)) => blocking(move || service.list_month(year, month)).await?,
        _ => {
            let days = query.days.unwrap_or(7).clamp(1, 365);
            let now = crate::util::now();
            blocking(move || service.list_range(now, now + days * 86400)).await?
        }
    };
    events.truncate(limit);
    Ok(Json(events))
}

pub(super) async fn create(
    State(s): State<ApiState>,
    Json(input): Json<CreateCloudEvent>,
) -> Result<(StatusCode, Json<CloudEvent>), ApiError> {
    let service = s.calendar_cloud.clone().ok_or_else(not_configured)?;
    let item = blocking_input(move || service.create(&input.title, input.starts_at, input.ends_at))
        .await?;
    Ok((StatusCode::CREATED, Json(item)))
}

pub(super) async fn cancel(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = s.calendar_cloud.clone().ok_or_else(not_configured)?;
    blocking_input(move || {
        service.delete(&id)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}
