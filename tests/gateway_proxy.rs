#![cfg(feature = "http")]

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use ru41::{
    adapters::{agent::codex::CodexAgent, database::sqlite::SqliteTaskStore},
    ingress::http::{ApiState, router},
    ports::{agent::BackendRegistry, storage::TaskStore},
};
use std::sync::Arc;
use tower::ServiceExt;

fn setup() -> axum::Router {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let store = Arc::new(SqliteTaskStore::open(&db_path).unwrap());
    let mut backends = BackendRegistry::default();
    backends.register(CodexAgent::default()).unwrap();
    let state = ApiState::new(
        store as Arc<dyn TaskStore>,
        Arc::new(backends),
        "test-token-0123456789abcdef".into(),
    )
    .unwrap();
    std::mem::forget(dir);
    router(state)
}

async fn get(app: &axum::Router, path: &str, token: Option<&str>) -> StatusCode {
    let mut builder = Request::builder().uri(path);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    app.clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn v1_requires_ru41_token() {
    let app = setup();
    assert_eq!(
        get(&app, "/v1/models", None).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn v1_reports_not_configured_without_gateway() {
    let app = setup();
    assert_eq!(
        get(&app, "/v1/models", Some("test-token-0123456789abcdef")).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
}
