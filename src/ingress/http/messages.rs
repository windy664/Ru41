//! `/api/v1/messages`：跨平台统一消息接口（会话 / 成员 / 历史 / 收发）。
//!
//! 平台用路径里的 `{platform}` 寻址（当前 `chaoxing`，以后 `zhihuishu`）。
//! 未注册的平台返回 404；平台不支持的能力返回 400。

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;

use super::{ApiError, ApiState, blocking, blocking_input};
use crate::{
    app::messages::MessageService,
    ports::messaging::{
        Conversation, ConversationMember, ConversationMessage, HISTORY_DEFAULT_LIMIT,
        HISTORY_MAX_LIMIT, HistoryPage, MessagePlatform,
    },
};

fn service(state: &ApiState) -> Result<Arc<MessageService>, ApiError> {
    state
        .messages
        .clone()
        .ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "messages_not_configured"))
}

fn platform_service(state: &ApiState, platform: &str) -> Result<Arc<MessageService>, ApiError> {
    let service = service(state)?;
    if service.backend(platform).is_err() {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            format!("unknown message platform: {platform}"),
        ));
    }
    Ok(service)
}

#[derive(Deserialize)]
pub(super) struct HistoryQuery {
    #[serde(default)]
    days: Option<i64>,
    #[serde(default)]
    limit: Option<usize>,
    /// 只要比这条更旧的消息（本页最旧一条的 id）；首屏不传。
    #[serde(default)]
    before_id: Option<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateConversation {
    pub name: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RenameConversation {
    pub name: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct AddMembers {
    pub member_ids: Vec<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RemoveMember {
    pub member_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SendText {
    pub text: String,
}

pub(super) async fn platforms(
    State(state): State<ApiState>,
) -> Result<Json<Vec<MessagePlatform>>, ApiError> {
    Ok(Json(service(&state)?.platforms()))
}

pub(super) async fn conversations(
    State(state): State<ApiState>,
    Path(platform): Path<String>,
) -> Result<Json<Vec<Conversation>>, ApiError> {
    let service = platform_service(&state, &platform)?;
    Ok(Json(
        blocking(move || service.list_conversations(&platform)).await?,
    ))
}

pub(super) async fn create_conversation(
    State(state): State<ApiState>,
    Path(platform): Path<String>,
    Json(input): Json<CreateConversation>,
) -> Result<(StatusCode, Json<Conversation>), ApiError> {
    let service = platform_service(&state, &platform)?;
    let conversation =
        blocking_input(move || service.create_conversation(&platform, &input.name)).await?;
    Ok((StatusCode::CREATED, Json(conversation)))
}

pub(super) async fn members(
    State(state): State<ApiState>,
    Path((platform, id)): Path<(String, String)>,
) -> Result<Json<Vec<ConversationMember>>, ApiError> {
    let service = platform_service(&state, &platform)?;
    Ok(Json(
        blocking(move || service.list_members(&platform, &id)).await?,
    ))
}

pub(super) async fn history(
    State(state): State<ApiState>,
    Path((platform, id)): Path<(String, String)>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<HistoryPage>, ApiError> {
    let service = platform_service(&state, &platform)?;
    let days = query.days.unwrap_or(90).clamp(1, 180);
    let limit = query
        .limit
        .unwrap_or(HISTORY_DEFAULT_LIMIT)
        .clamp(1, HISTORY_MAX_LIMIT);
    let before_id = query.before_id;
    Ok(Json(
        blocking(move || {
            service.history(&platform, &id, days, limit, before_id.as_deref())
        })
        .await?,
    ))
}

pub(super) async fn send_text(
    State(state): State<ApiState>,
    Path((platform, id)): Path<(String, String)>,
    Json(input): Json<SendText>,
) -> Result<Json<ConversationMessage>, ApiError> {
    let service = platform_service(&state, &platform)?;
    blocking_input(move || service.send_text(&platform, &id, &input.text))
        .await
        .map(Json)
}

pub(super) async fn recall(
    State(state): State<ApiState>,
    Path((platform, id, message_id)): Path<(String, String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = platform_service(&state, &platform)?;
    blocking_input(move || {
        service.recall(&platform, &id, &message_id)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}

pub(super) async fn rename(
    State(state): State<ApiState>,
    Path((platform, id)): Path<(String, String)>,
    Json(input): Json<RenameConversation>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = platform_service(&state, &platform)?;
    blocking_input(move || {
        service.rename_conversation(&platform, &id, &input.name)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}

pub(super) async fn dissolve(
    State(state): State<ApiState>,
    Path((platform, id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = platform_service(&state, &platform)?;
    blocking_input(move || {
        service.dissolve_conversation(&platform, &id)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}

pub(super) async fn add_members(
    State(state): State<ApiState>,
    Path((platform, id)): Path<(String, String)>,
    Json(input): Json<AddMembers>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = platform_service(&state, &platform)?;
    blocking_input(move || {
        service.add_members(&platform, &id, &input.member_ids)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}

pub(super) async fn remove_member(
    State(state): State<ApiState>,
    Path((platform, id)): Path<(String, String)>,
    Json(input): Json<RemoveMember>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let service = platform_service(&state, &platform)?;
    blocking_input(move || {
        service.remove_member(&platform, &id, &input.member_id)?;
        Ok(serde_json::json!({"success": true}))
    })
    .await
    .map(Json)
}
