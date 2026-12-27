//! `/api/v1/affairs`：ehall 办事大厅页签、卡片、表单 schema/提交、附件与 launch 入口。

use super::{ApiError, ApiState};
use crate::adapters::bpm_form::MAX_ATTACHMENT_SIZE;
use crate::app::affairs::{AffairsService, FormError};
use axum::{
    Json,
    extract::{Multipart, Path, Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::Map;
use serde_json::Value;

#[derive(Default, Deserialize)]
pub(super) struct ListQuery {
    #[serde(default)]
    tab: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    page: Option<usize>,
    #[serde(default)]
    size: Option<usize>,
    /// 前端旧约定：limit 等价于 size。
    #[serde(default)]
    limit: Option<usize>,
}

fn service(s: &ApiState) -> Result<&std::sync::Arc<AffairsService>, ApiError> {
    s.affairs.as_ref().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "affairs_unavailable: [sources.jwxt] CAS 凭证未配置",
        )
    })
}

pub(super) async fn tabs(State(s): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let service = service(&s)?;
    let tabs = service
        .tabs()
        .await
        .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, error.to_string()))?;
    Ok(Json(serde_json::to_value(tabs).expect("tabs serialize")))
}

pub(super) async fn list(
    State(s): State<ApiState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, ApiError> {
    let service = service(&s)?;
    let page = query.page.unwrap_or(1);
    let size = query.limit.or(query.size).unwrap_or(100);
    let list = service
        .list(query.tab.as_deref(), query.q.as_deref(), page, size)
        .await
        .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, error.to_string()))?;
    Ok(Json(serde_json::to_value(list).expect("affairs serialize")))
}

pub(super) async fn launch(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let service = service(&s)?;
    let launch = service
        .launch(&id)
        .await
        .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, error.to_string()))?
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "affair_not_found"))?;
    Ok(Json(
        serde_json::to_value(launch).expect("launch serialize"),
    ))
}

#[derive(Default, Deserialize)]
pub(super) struct SubmitBody {
    #[serde(default)]
    values: Map<String, Value>,
}

pub(super) async fn form(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let service = service(&s)?;
    match service.form(&id).await {
        Ok(schema) => Ok(Json(serde_json::to_value(schema).expect("form serialize"))),
        Err(FormError::NotFound) => Err(ApiError::new(StatusCode::NOT_FOUND, "affair_not_found")),
        Err(FormError::NotForm) => Err(ApiError::new(StatusCode::BAD_REQUEST, "affair_not_form")),
        Err(FormError::Upstream(error)) => {
            eprintln!("[affairs] form {id} failed: {error:#}");
            Err(ApiError::new(StatusCode::BAD_GATEWAY, error.to_string()))
        }
    }
}

pub(super) async fn submit(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(body): Json<SubmitBody>,
) -> Result<Json<Value>, ApiError> {
    let service = service(&s)?;
    let result = service.submit(&id, &body.values).await;
    Ok(Json(
        serde_json::to_value(result).expect("submit serialize"),
    ))
}

pub(super) async fn upload_attachment(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    let service = service(&s)?;
    let mut field_key: Option<String> = None;
    let mut filename: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut data: Option<Vec<u8>> = None;
    let mut too_large = false;
    loop {
        let mut field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => {
                return Ok(Json(serde_json::json!({
                    "ok": false,
                    "message": format!("上传解析失败：{error}")
                })));
            }
        };
        let name = field.name().unwrap_or_default().to_owned();
        let file_name = field.file_name().map(str::to_owned);
        let mime = field.content_type().map(str::to_owned);
        if name == "field_key" {
            field_key = field.text().await.ok().map(|text| text.trim().to_owned());
            continue;
        }
        if name == "file" || file_name.is_some() {
            filename = file_name.or(filename);
            content_type = mime;
            let mut buf = Vec::new();
            loop {
                match field.chunk().await {
                    Ok(Some(chunk)) => {
                        buf.extend_from_slice(&chunk);
                        if buf.len() as u64 > MAX_ATTACHMENT_SIZE {
                            too_large = true;
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        return Ok(Json(serde_json::json!({
                            "ok": false,
                            "message": format!("读取文件失败：{error}")
                        })));
                    }
                }
            }
            if too_large {
                break;
            }
            data = Some(buf);
            continue;
        }
        let _ = field.bytes().await;
    }
    if too_large {
        return Ok(Json(serde_json::json!({
            "ok": false,
            "message": "文件超过 10MB"
        })));
    }
    let Some(field_key) = field_key.filter(|key| !key.is_empty()) else {
        return Ok(Json(serde_json::json!({
            "ok": false,
            "message": "缺少 field_key"
        })));
    };
    let Some(data) = data else {
        return Ok(Json(serde_json::json!({
            "ok": false,
            "message": "缺少文件"
        })));
    };
    let result = service
        .upload_attachment(
            &id,
            &field_key,
            filename.as_deref().unwrap_or_default(),
            content_type.as_deref(),
            data,
        )
        .await;
    Ok(Json(
        serde_json::to_value(result).expect("attachment upload serialize"),
    ))
}
