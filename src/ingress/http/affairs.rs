//! `/api/v1/affairs`：ehall 办事大厅页签、卡片与 launch 入口。

use super::{ApiError, ApiState};
use crate::app::affairs::{AffairsService, FormError};
use axum::{
    Json,
    extract::{Path, Query, State},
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
