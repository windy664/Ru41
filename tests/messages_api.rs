#![cfg(feature = "http")]

use anyhow::Result;
use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use ru41::{
    adapters::{agent::codex::CodexAgent, database::sqlite::SqliteTaskStore},
    app::media::MediaRegistry,
    app::messages::MessageService,
    ingress::http::{ApiState, router},
    ports::{
        agent::BackendRegistry,
        messaging::{
            Conversation, ConversationKind, ConversationMember, ConversationMessage, HistoryPage,
            MediaAttachment, MediaPayload, MediaRef, MessageKind, MessageMedia, MessagePerson,
            MessagingBackend, MessagingCapabilities, paginate_messages,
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
        let mut caps = MessagingCapabilities::chat_only();
        caps.people_search = true;
        caps
    }

    fn search_people(&self, query: &str) -> Result<Vec<MessagePerson>> {
        let people = vec![
            MessagePerson {
                platform: "fake".into(),
                id: "PKaQP6z7ra".into(),
                native_id: None,
                name: "何毅".into(),
                nick: Some("在何之洲".into()),
                avatar: None,
                sources: vec!["c1".into()],
                direct: true,
                email: None,
            },
            MessagePerson {
                platform: "fake".into(),
                id: "u2".into(),
                native_id: None,
                name: "张三".into(),
                nick: None,
                avatar: None,
                sources: vec![],
                direct: false,
                email: None,
            },
        ];
        Ok(people
            .into_iter()
            .filter(|p| ru41::ports::messaging::person_match_rank(p, query).is_some())
            .collect())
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
            nick: None,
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
                    media: None,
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
                    media: None,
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
            media: None,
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

/// 带媒体的假平台：历史登记附件，download_media 返回固定 JPEG。
struct MediaFake {
    registry: Arc<MediaRegistry>,
}

const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10];

impl MessagingBackend for MediaFake {
    fn platform(&self) -> &str {
        "mediafake"
    }
    fn display_name(&self) -> &str {
        "媒体测试"
    }
    fn capabilities(&self) -> MessagingCapabilities {
        MessagingCapabilities::chat_only()
    }
    fn list_conversations(&self) -> Result<Vec<Conversation>> {
        Ok(Vec::new())
    }
    fn list_members(&self, _conversation_id: &str) -> Result<Vec<ConversationMember>> {
        Ok(Vec::new())
    }
    fn history(
        &self,
        conversation_id: &str,
        _days: i64,
        limit: usize,
        before_id: Option<&str>,
    ) -> Result<HistoryPage> {
        let id = self.registry.register(
            "mediafake",
            MessageKind::Image,
            MediaAttachment {
                url: "https://cdn.example.com/a.jpg".into(),
                secret: None,
                name: Some("a.jpg".into()),
                size: Some(JPEG.len() as u64),
                mime: Some("image/jpeg".into()),
            },
        );
        Ok(paginate_messages(
            vec![ConversationMessage {
                platform: "mediafake".into(),
                id: "img1".into(),
                conversation_id: conversation_id.into(),
                sender_id: "u1".into(),
                sender_name: None,
                timestamp: 1,
                text: "[图片]".into(),
                kind: MessageKind::Image,
                media: Some(MessageMedia {
                    id,
                    name: Some("a.jpg".into()),
                    size: Some(JPEG.len() as u64),
                    mime: Some("image/jpeg".into()),
                }),
            }],
            limit,
            before_id,
        ))
    }
    fn send_text(&self, _conversation_id: &str, _text: &str) -> Result<ConversationMessage> {
        anyhow::bail!("unsupported")
    }
    fn recall(&self, _conversation_id: &str, _message_id: &str) -> Result<()> {
        Ok(())
    }
    fn download_media(&self, reference: &MediaRef) -> Result<MediaPayload> {
        assert_eq!(reference.attachment.url, "https://cdn.example.com/a.jpg");
        Ok(MediaPayload {
            content_type: "jpg".into(), // 上游裸 MIME，服务端要归一化
            bytes: JPEG.to_vec(),
        })
    }
}

fn setup_media() -> axum::Router {
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let mut backends = BackendRegistry::default();
    backends.register(CodexAgent::default()).unwrap();
    let mut messages = MessageService::new();
    messages.register(Arc::new(MediaFake {
        registry: messages.media_registry(),
    }));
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

#[tokio::test]
async fn media_id_roundtrip_and_unknown_404() {
    let app = setup_media();
    let (status, body) = request(
        &app,
        "GET",
        "/api/v1/messages/mediafake/conversations/c1/history",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    let media_id = value["messages"][0]["media"]["id"].as_str().unwrap();
    assert!(media_id.starts_with("m_"));
    // JSON 里不允许出现上游直链。
    assert!(!body.contains("cdn.example.com"));

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/messages/media/{media_id}"))
                .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/jpeg"
    );
    let disposition = response
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(disposition.starts_with("inline"));
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(bytes.as_ref(), JPEG);

    let (status, _) = request(&app, "GET", "/api/v1/messages/media/m_unknown", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn people_search_axes_and_platform_filter() {
    let app = setup();
    let (status, body) = request(&app, "GET", "/api/v1/messages/people?q=何毅", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("何毅"));
    assert!(!body.contains("张三"));

    let (status, body) = request(&app, "GET", "/api/v1/messages/people?q=PKaQ", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("PKaQP6z7ra"));

    let (status, body) = request(&app, "GET", "/api/v1/messages/people?q=之洲", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("在何之洲"));

    let (status, body) = request(&app, "GET", "/api/v1/messages/people", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("张三"));

    let (status, _) = request(&app, "GET", "/api/v1/messages/people?platform=nope", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
