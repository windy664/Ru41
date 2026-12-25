//! `/api/v1/chaoxing/groups`：学习通群聊（列表 / 成员 / 建群 / 改名 / 历史 /
//! 解散 / 发消息 / 撤回 / 成员管理）。
//!
//! 发消息与撤回走环信 WebSocket（`adapters::chaoxing::im`），其余走 REST。
//! 未配置 `[sources.chaoxing]` 凭证/Cookie 时返回 503。

use super::{ApiError, ApiState, blocking, blocking_input};
use crate::adapters::chaoxing::group::{ChatGroup, ChatMessage, CreatedGroup, GroupMember};
use crate::app::chaoxing_group::ChaoxingGroupService;
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateGroup {
    pub name: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RenameGroup {
    pub name: String,
}

#[derive(Deserialize)]
pub(super) struct HistoryQuery {
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AddMembers {
    /// 群成员接口返回的 Easemob `uid`，不是 puid。
    pub uids: Vec<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RemoveMember {
    /// 群成员接口返回的 Easemob `uid`。
    pub uid: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SendText {
    pub text: String,
}

fn not_configured() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "chaoxing_groups_not_configured",
    )
}

fn service(s: &ApiState) -> Result<std::sync::Arc<ChaoxingGroupService>, ApiError> {
    s.chaoxing_groups.clone().ok_or_else(not_configured)
}

pub(super) async fn list(State(s): State<ApiState>) -> Result<Json<Vec<ChatGroup>>, ApiError> {
    let service = service(&s)?;
    Ok(Json(blocking(move || service.list_groups()).await?))
}

pub(super) async fn members(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<GroupMember>>, ApiError> {
    let service = service(&s)?;
    Ok(Json(blocking(move || service.list_members(&id)).await?))
}

pub(super) async fn create(
    State(s): State<ApiState>,
    Json(input): Json<CreateGroup>,
) -> Result<(StatusCode, Json<CreatedGroup>), ApiError> {
    let service = service(&s)?;
    let group = blocking_input(move || service.create_group(&input.name)).await?;
    Ok((StatusCode::CREATED, Json(group)))
}

pub(super) async fn rename(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(input): Json<RenameGroup>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = service(&s)?;
    blocking_input(move || {
        service.rename_group(&id, &input.name)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}

pub(super) async fn history(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Vec<ChatMessage>>, ApiError> {
    let service = service(&s)?;
    let days = query.days.unwrap_or(90).clamp(1, 180);
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    Ok(Json(
        blocking(move || service.history(&id, days, limit)).await?,
    ))
}

pub(super) async fn dissolve(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = service(&s)?;
    blocking_input(move || {
        service.dissolve_group(&id)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}

pub(super) async fn send_text(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(input): Json<SendText>,
) -> Result<Json<ChatMessage>, ApiError> {
    let service = service(&s)?;
    blocking_input(move || service.send_text(&id, &input.text))
        .await
        .map(Json)
}

pub(super) async fn recall(
    State(s): State<ApiState>,
    Path((id, message_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = service(&s)?;
    blocking_input(move || {
        service.recall_message(&id, &message_id)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}

pub(super) async fn add_members(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(input): Json<AddMembers>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = service(&s)?;
    blocking_input(move || {
        service.add_members(&id, &input.uids)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}

pub(super) async fn remove_member(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(input): Json<RemoveMember>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = service(&s)?;
    blocking_input(move || {
        service.remove_member(&id, &input.uid)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}
