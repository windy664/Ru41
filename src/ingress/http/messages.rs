//! `/api/v1/messages`：跨平台统一消息接口（会话 / 成员 / 历史 / 收发）。
//!
//! 平台用路径里的 `{platform}` 寻址（当前 `chaoxing`，以后 `zhihuishu`）。
//! 未注册的平台返回 404；平台不支持的能力返回 400。

use std::sync::Arc;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;

use super::{ApiError, ApiState, blocking, blocking_input};
use crate::{
    app::media::normalize_mime,
    app::messages::MessageService,
    ports::messaging::{
        Conversation, ConversationMember, ConversationMessage, HISTORY_DEFAULT_LIMIT,
        HISTORY_MAX_LIMIT, HistoryPage, MessageKind, MessagePerson, MessagePlatform,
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
pub(super) struct PeopleQuery {
    /// 关键词：id 精确/前缀、真名/昵称/email 子串；空 = 全量。
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    platform: Option<String>,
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
        blocking(move || service.history(&platform, &id, days, limit, before_id.as_deref()))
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

/// 附件下载：前端只拿不透明 id，上游直链/凭证/Referer 全在服务端。
/// id 未知或过期 → 404（前端重拉历史即可重新登记）。
pub(super) async fn media(
    State(state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let service = service(&state)?;
    let reference = service.media_ref(&id).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "media_not_found: id 未知或已过期，请重拉历史",
        )
    })?;
    let name = reference.attachment.name.clone();
    let kind = reference.kind;
    let payload = tokio::task::spawn_blocking(move || service.download_media(&reference))
        .await
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))?
        .map_err(|error| {
            eprintln!("[api] media {id}: {error:#}");
            ApiError::new(StatusCode::BAD_GATEWAY, "media_upstream_error")
        })?;
    let mime = normalize_mime(&payload.content_type, &payload.bytes, name.as_deref());
    let disposition = content_disposition(kind, name.as_deref());
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, mime),
            (header::CACHE_CONTROL, "private, max-age=3600".to_owned()),
            (header::CONTENT_DISPOSITION, disposition),
        ],
        payload.bytes,
    )
        .into_response())
}

/// 图片/音视频内联展示，文件类给下载；文件名走 RFC 5987 编码。
fn content_disposition(kind: MessageKind, name: Option<&str>) -> String {
    let mode = match kind {
        MessageKind::Image | MessageKind::Audio | MessageKind::Video => "inline",
        _ => "attachment",
    };
    let fallback = name
        .filter(|n| !n.trim().is_empty())
        .map(|n| {
            n.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || "-._".contains(c) {
                        c
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        })
        .unwrap_or_else(|| "media".to_owned());
    let encoded: String = name
        .unwrap_or("media")
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect();
    format!("{mode}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

/// 统一找人：跨平台聚合，id/真名/昵称（/email）多轴匹配。
pub(super) async fn people(
    State(state): State<ApiState>,
    Query(query): Query<PeopleQuery>,
) -> Result<Json<Vec<MessagePerson>>, ApiError> {
    let service = service(&state)?;
    if let Some(platform) = &query.platform {
        platform_service(&state, platform)?;
    }
    let q = query.q.unwrap_or_default();
    let platform = query.platform;
    Ok(Json(
        blocking(move || service.search_people(platform.as_deref(), &q)).await?,
    ))
}
