//! `/api/v1/notifications`：本机通知（客户端形态的提醒出口）。
//!
//! 提醒类 job（`todo-remind`、课程提醒）在客户端没有 QQ/Telegram 渠道，
//! 由 `runtime::local_notify::LocalNotifier` 写进 `records(kind = "notification")`；
//! 前端拉这个列表，再用平台本地通知弹出。

use super::{ApiError, ApiState, blocking};
use axum::{
    Json,
    extract::{Path, Query, State},
};
use serde::Deserialize;

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub(super) struct ListQuery {
    limit: Option<usize>,
    /// Unix 秒；只返回该时间之后的通知（前台恢复时增量拉取）。
    since: Option<i64>,
}

pub(super) async fn list(
    State(s): State<ApiState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = s.store.clone();
    let limit = query.limit.unwrap_or(50);
    let since = query.since;
    let rows =
        blocking(move || crate::runtime::local_notify::list(store.as_ref(), limit, since)).await?;
    Ok(Json(serde_json::json!(rows)))
}

pub(super) async fn mark_read(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = s.store.clone();
    let target = id.clone();
    let updated =
        blocking(move || crate::runtime::local_notify::mark_read(store.as_ref(), &target)).await?;
    Ok(Json(
        serde_json::json!({ "id": id, "read": true, "updated": updated }),
    ))
}
