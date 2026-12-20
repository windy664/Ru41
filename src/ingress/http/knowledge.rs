//! `/api/v1/knowledge/search`：知识库语义检索。
//!
//! 需要 `[knowledge].db_path` 且编译了 `local-embed`；未配置时返回 503，
//! 前端可以据此隐藏搜索入口。

use super::{ApiError, ApiState, blocking};
use crate::app::knowledge::KnowledgeHit;
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct SearchQuery {
    q: String,
    #[serde(default)]
    limit: Option<usize>,
}

pub(super) async fn search(
    State(s): State<ApiState>,
    Query(query): Query<SearchQuery>,
) -> Result<Json<Vec<KnowledgeHit>>, ApiError> {
    let Some(service) = s.knowledge.clone() else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "knowledge_not_configured",
        ));
    };
    let limit = query.limit.unwrap_or(10).clamp(1, 100);
    let hits = blocking(move || service.search(&query.q, limit)).await?;
    Ok(Json(hits))
}
