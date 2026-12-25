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

async fn status(app: &axum::Router, path: &str) -> StatusCode {
    app.clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn rejects_untrusted_avatar_host() {
    let app = setup();
    let code = status(
        &app,
        "/api/v1/messages/avatar?url=https%3A%2F%2Fevil.example.com%2Fx.jpg",
    )
    .await;
    assert_eq!(code, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn rejects_non_url_and_plain_http() {
    let app = setup();
    assert_eq!(
        status(&app, "/api/v1/messages/avatar?url=not-a-url").await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        status(
            &app,
            "/api/v1/messages/avatar?url=http%3A%2F%2Fphoto.chaoxing.com%2Fx.jpg"
        )
        .await,
        StatusCode::BAD_REQUEST
    );
}
