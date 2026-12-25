#![cfg(feature = "http")]

use anyhow::Result;
use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use ru41::{
    adapters::{agent::codex::CodexAgent, database::sqlite::SqliteTaskStore},
    app::messages::MessageService,
    ingress::http::{ApiState, router},
    ports::{
        agent::BackendRegistry,
        messaging::{
            Conversation, ConversationKind, ConversationMember, ConversationMessage, HistoryPage,
            MessageKind, MessagingBackend, MessagingCapabilities, paginate_messages,
        },
        storage::TaskStore,
    },
};
use std::sync::Arc;
use tower::ServiceExt;

struct Fake;

impl MessagingBackend for Fake {
    fn platform(&self) -> &str {
        "fake"
    }

    fn display_name(&self) -> &str {
        "测试平台"
    }

    fn capabilities(&self) -> MessagingCapabilities {
        MessagingCapabilities::chat_only()
    }

    fn list_conversations(&self) -> Result<Vec<Conversation>> {
        Ok(vec![Conversation {
            platform: "fake".into(),
            id: "c1".into(),
            native_id: Some("n1".into()),
            name: "群一".into(),
            avatar: None,
            kind: ConversationKind::Group,
            member_count: None,
            disabled: false,
        }])
    }

    fn list_members(&self, _conversation_id: &str) -> Result<Vec<ConversationMember>> {
        Ok(vec![ConversationMember {
            platform: "fake".into(),
            id: "u1".into(),
            native_id: None,
            name: "甲".into(),
            avatar: None,
            role: None,
        }])
    }

    fn history(
        &self,
        conversation_id: &str,
        _days: i64,
        limit: usize,
        before_id: Option<&str>,
    ) -> Result<HistoryPage> {
        Ok(paginate_messages(
            vec![
                ConversationMessage {
                    platform: "fake".into(),
                    id: "m0".into(),
                    conversation_id: conversation_id.into(),
                    sender_id: "u1".into(),
                    sender_name: None,
                    timestamp: 1,
                    text: "older".into(),
                    kind: MessageKind::Text,
                },
                ConversationMessage {
                    platform: "fake".into(),
                    id: "m1".into(),
                    conversation_id: conversation_id.into(),
                    sender_id: "u1".into(),
                    sender_name: None,
                    timestamp: 2,
                    text: "hi".into(),
                    kind: MessageKind::Text,
                },
            ],
            limit,
            before_id,
        ))
    }

    fn send_text(&self, conversation_id: &str, text: &str) -> Result<ConversationMessage> {
        Ok(ConversationMessage {
            platform: "fake".into(),
            id: "m2".into(),
            conversation_id: conversation_id.into(),
            sender_id: "me".into(),
            sender_name: None,
            timestamp: 2,
            text: text.into(),
            kind: MessageKind::Text,
        })
    }

    fn recall(&self, _conversation_id: &str, _message_id: &str) -> Result<()> {
        Ok(())
    }
}

fn setup() -> axum::Router {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let store = Arc::new(SqliteTaskStore::open(&db_path).unwrap());
    let mut backends = BackendRegistry::default();
    backends.register(CodexAgent::default()).unwrap();
    let mut messages = MessageService::new();
    messages.register(Arc::new(Fake));
    let state = ApiState::new(
        store as Arc<dyn TaskStore>,
        Arc::new(backends),
        "test-token-0123456789abcdef".into(),
    )
    .unwrap()
    .with_messages(Some(Arc::new(messages)));
    std::mem::forget(dir);
    router(state)
}

async fn request(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef");
    if body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(
                    body.map(|b| Body::from(b.to_owned()))
                        .unwrap_or_else(Body::empty),
                )
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 128 * 1024)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn lists_platforms_and_conversations() {
    let app = setup();
    let (status, body) = request(&app, "GET", "/api/v1/messages/platforms", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"id\":\"fake\""));

    let (status, body) = request(&app, "GET", "/api/v1/messages/fake/conversations", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"name\":\"群一\""));
}

#[tokio::test]
async fn unknown_platform_is_404() {
    let app = setup();
    let (status, _) = request(&app, "GET", "/api/v1/messages/nope/conversations", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sends_text_and_rejects_unsupported_capability() {
    let app = setup();
    let (status, body) = request(
        &app,
        "POST",
        "/api/v1/messages/fake/conversations/c1/messages",
        Some(r#"{"text":"hello"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"text\":\"hello\""));

    // chat_only 没声明 create_conversation。
    let (status, _) = request(
        &app,
        "POST",
        "/api/v1/messages/fake/conversations",
        Some(r#"{"name":"新群"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn history_and_members_route_through_service() {
    let app = setup();
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/messages/fake/conversations/c1/history?days=1&limit=10",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"messages\""));
    assert!(body.contains("\"id\":\"m1\""));
    assert!(body.contains("\"has_more\""));

    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/messages/fake/conversations/c1/history?before_id=m1&limit=10",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"id\":\"m0\""));
    assert!(body.contains("\"has_more\":false"));

    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/messages/fake/conversations/c1/members",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("\"name\":\"甲\""));
}
