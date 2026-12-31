#![cfg(feature = "http")]

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use chrono::Datelike;
use futures_util::StreamExt;
use ru41::{
    adapters::{agent::codex::CodexAgent, database::sqlite::SqliteTaskStore},
    ingress::http::{ApiState, router},
    ports::{agent::BackendRegistry, events::EventStore, storage::TaskStore},
};
use std::sync::Arc;
use tower::ServiceExt;

fn setup() -> (router_type::Router, Arc<SqliteTaskStore>) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let store = Arc::new(SqliteTaskStore::open(&db_path).unwrap());
    let mut backends = BackendRegistry::default();
    backends.register(CodexAgent::default()).unwrap();
    let state = ApiState::new(
        store.clone() as Arc<dyn TaskStore>,
        Arc::new(backends),
        "test-token-0123456789abcdef".into(),
    )
    .unwrap()
    .with_db_path(db_path);
    std::mem::forget(dir);
    (router(state), store)
}
mod router_type {
    pub type Router = axum::Router;
}

async fn get(router: &router_type::Router, path: &str) -> (StatusCode, String) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef")
                .body(Body::empty())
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
async fn requests_without_valid_token_are_rejected() {
    let (router, _) = setup();
    let response = router
        .oneshot(
            Request::builder()
                .uri("/api/v1/tasks")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], "unauthorized");
    assert_eq!(body["error"]["retryable"], false);
}

#[tokio::test]
async fn task_lifecycle_over_http() {
    let (router, store) = setup();
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/tasks")
                .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"key":"api:e1","prompt":"你好","backend":"codex"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["status"], "queued");

    let (status, body) = get(&router, "/api/v1/tasks?limit=5").await;
    assert_eq!(status, StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert!(
        list[0].get("prompt").is_none(),
        "list must not include full prompt: {list}"
    );
    assert_eq!(list[0]["summary"], serde_json::Value::Null);

    let id = body_list_id(&list);
    let (status, body) = get(&router, &format!("/api/v1/tasks/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("queued"));
    assert!(body.contains("\"prompt\":\"你好\""), "{body}");
    // 存储侧同样可见：HTTP 与 CLI/QQ 共用同一应用服务。
    assert!(store.get(id).unwrap().is_some());

    // 未知底座被拒绝。
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/tasks")
                .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"key":"api:e2","prompt":"x","backend":"nope"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

fn body_list_id(list: &serde_json::Value) -> i64 {
    list[0]["id"].as_i64().unwrap()
}

#[tokio::test]
async fn backends_and_openapi_are_served() {
    let (router, _) = setup();
    let (status, body) = get(&router, "/api/v1/backends").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("codex"));
    assert!(body.contains("supports_access_modes"));
    let backends: serde_json::Value = serde_json::from_str(&body).unwrap();
    let codex = backends
        .as_array()
        .unwrap()
        .iter()
        .find(|backend| backend["id"] == "codex")
        .unwrap();
    assert_eq!(codex["supports_access_modes"], true);
    let modes = codex["access_modes"].as_array().unwrap();
    assert_eq!(modes.len(), 3);
    assert_eq!(modes[0]["id"], "read_only");
    assert_eq!(modes[1]["id"], "workspace_write");
    assert_eq!(modes[2]["id"], "full_access");
    let (status, body) = get(&router, "/api/v1/openapi.json").await;
    assert_eq!(status, StatusCode::OK);
    let spec: serde_json::Value = serde_json::from_str(&body).unwrap();
    // 契约必须覆盖全部核心路由与 schema（schema 由 schemars 从类型生成）。
    for path in [
        "/tasks",
        "/tasks/{id}",
        "/tasks/{id}/cancel",
        "/tasks/{id}/retry",
        "/tasks/{id}/stream",
        "/backends",
        "/runs",
        "/interactions",
        "/interactions/{id}/reply",
        "/events",
        "/events/cursor",
        "/status",
        "/timetable",
        "/openapi.json",
    ] {
        assert!(spec["paths"][path].is_object(), "missing path {path}");
    }
    for schema in [
        "Task",
        "TaskStatus",
        "CreateTaskRequest",
        "Backend",
        "Record",
        "Interaction",
        "Error",
    ] {
        assert!(
            spec["components"]["schemas"][schema].is_object(),
            "missing schema {schema}"
        );
    }
    // TaskStatus 枚举与领域类型一致，防 schema 与实现漂移。
    let statuses: Vec<&str> = spec["components"]["schemas"]["TaskStatus"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(
        statuses,
        vec![
            "queued",
            "running",
            "retry_scheduled",
            "succeeded",
            "failed",
            "cancelled"
        ]
    );
}

#[tokio::test]
async fn replying_unknown_interaction_conflicts() {
    let (router, _) = setup();
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/interactions/missing/reply")
                .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"decision":"accept"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
}

#[tokio::test]
async fn openapi_references_resolve_and_match_authenticated_record_routes() {
    let (router, store) = setup();
    store
        .put_document(
            "interaction",
            "contract-example",
            None,
            &serde_json::json!({"status":"pending"}),
        )
        .unwrap();
    let (_, body) = get(&router, "/api/v1/openapi.json").await;
    let spec: serde_json::Value = serde_json::from_str(&body).unwrap();
    fn check(value: &serde_json::Value, root: &serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                if let Some(reference) = fields.get("$ref").and_then(|v| v.as_str()) {
                    assert!(reference.starts_with("#/"), "unexpected external reference");
                    assert!(
                        root.pointer(&reference[1..]).is_some(),
                        "unresolved reference: {reference}"
                    );
                }
                for child in fields.values() {
                    check(child, root);
                }
            }
            serde_json::Value::Array(items) => {
                for child in items {
                    check(child, root);
                }
            }
            _ => {}
        }
    }
    check(&spec, &spec);
    assert_eq!(spec["servers"][0]["url"], "/api/v1");
    assert!(
        spec["paths"]["/openapi.json"]["get"]
            .get("security")
            .is_none()
    );
    assert_eq!(
        spec["paths"]["/interactions"]["get"]["responses"]["200"]["content"]["application/json"]["schema"]
            ["items"]["$ref"],
        "#/components/schemas/Record"
    );
    let (_, body) = get(&router, "/api/v1/interactions").await;
    let records: serde_json::Value = serde_json::from_str(&body).unwrap();
    for field in ["id", "revision", "value"] {
        assert!(records[0].get(field).is_some());
        assert!(
            spec["components"]["schemas"]["Record"]["properties"]
                .get(field)
                .is_some()
        );
    }
}

#[tokio::test]
async fn consumer_inspection_and_explicit_retry_are_authenticated() {
    use ru41::{
        domain::consumers::{ConsumerSpec, DeliveryFailure},
        ports::consumers::ConsumerStore,
    };
    let (app, store) = setup();
    store.enqueue("consume", "private").unwrap();
    store
        .register_consumer(&ConsumerSpec {
            name: "test.consumer".into(),
            start_after: 0,
            max_attempts: 1,
        })
        .unwrap();
    let delivery = store
        .claim_event("test.consumer", 100, 30)
        .unwrap()
        .unwrap();
    store
        .fail_event(&delivery, 101, 110, DeliveryFailure::Handler)
        .unwrap();
    let (status, body) = get(&app, "/api/v1/consumers/test.consumer").await;
    assert_eq!(status, StatusCode::OK);
    let state: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(state["blocked"], true);
    assert_eq!(state["cursor"], 0);
    assert_eq!(
        get(&app, "/api/v1/consumers/missing").await.0,
        StatusCode::NOT_FOUND
    );
    for path in [
        "/api/v1/consumers/test.consumer",
        "/api/v1/consumers/test.consumer/retry",
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(if path.ends_with("retry") {
                        "POST"
                    } else {
                        "GET"
                    })
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    for expected in [StatusCode::NO_CONTENT, StatusCode::CONFLICT] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v1/consumers/test.consumer/retry")
                    .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    let state = store.consumer("test.consumer").unwrap().unwrap();
    assert!(!state.blocked);
    assert_eq!(state.cursor, 0);
    assert_eq!(state.active_event_id, Some(delivery.event.id));
}

async fn post_json(router: &router_type::Router, path: &str, body: &str) -> (StatusCode, String) {
    request_json(router, "POST", path, body).await
}

async fn request_json(
    router: &router_type::Router,
    method: &str,
    path: &str,
    body: &str,
) -> (StatusCode, String) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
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
async fn todo_lifecycle_over_http() {
    let (router, _store) = setup();
    let (status, body) = post_json(&router, "/api/v1/todos", r#"{"title":"写周报"}"#).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let item: serde_json::Value = serde_json::from_str(&body).unwrap();
    let id = item["id"].as_str().unwrap().to_owned();
    assert_eq!(item["title"], "写周报");

    let (status, body) = get(&router, "/api/v1/todos?view=all").await;
    assert_eq!(status, StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);

    let (status, body) = get(&router, &format!("/api/v1/todos/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let single: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(single["title"], "写周报");

    let (status, body) = request_json(
        &router,
        "PATCH",
        &format!("/api/v1/todos/{id}"),
        r#"{"priority":"high","labels":["工作"],"due_at":1767000000,"remind_at":1766990000}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let patched: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(patched["priority"], "high");
    assert_eq!(patched["due_at"], 1767000000);

    let (status, body) = request_json(
        &router,
        "PATCH",
        &format!("/api/v1/todos/{id}"),
        r#"{"due_at":null}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let cleared: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(cleared["due_at"], serde_json::Value::Null);

    let (status, body) = post_json(&router, &format!("/api/v1/todos/{id}/complete"), "{}").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(item["status"], "completed");

    let (status, body) = get(&router, "/api/v1/todos/overview").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let overview: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert!(overview["today"].is_array());
}

#[tokio::test]
async fn todo_completed_view_lists_recently_finished_first() {
    let (router, store) = setup();

    // 两条已完成：甲、乙。
    let mut done = Vec::new();
    for title in ["甲", "乙"] {
        let (status, body) = post_json(
            &router,
            "/api/v1/todos",
            &format!(r#"{{"title":"{title}"}}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let item: serde_json::Value = serde_json::from_str(&body).unwrap();
        let id = item["id"].as_str().unwrap().to_owned();
        let (status, body) =
            post_json(&router, &format!("/api/v1/todos/{id}/complete"), "{}").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        done.push(id);
    }

    // 两条不该出现的：一条未完成、一条已取消。
    let (_, body) = post_json(&router, "/api/v1/todos", r#"{"title":"未完成"}"#).await;
    let active_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (_, body) = post_json(&router, "/api/v1/todos", r#"{"title":"已取消"}"#).await;
    let cancelled_id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let (status, body) = post_json(
        &router,
        &format!("/api/v1/todos/{cancelled_id}/cancel"),
        "{}",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let _ = active_id;

    // 直接改库把完成时间拉开：排序必须按 completed_at，而不是 due_at/created_at。
    for (id, completed_at) in [(&done[0], 1_700_000_000_i64), (&done[1], 1_700_086_400_i64)] {
        let doc = store.document("todo_item", id).unwrap().unwrap();
        let mut value = doc.value.clone();
        value["completed_at"] = serde_json::json!(completed_at);
        assert!(
            store
                .put_document("todo_item", id, Some(doc.revision), &value)
                .unwrap()
        );
    }

    let (status, body) = get(&router, "/api/v1/todos?view=completed&limit=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["title"], "乙");
    assert_eq!(list[0]["status"], "completed");

    // 全部已完成都在，未完成/已取消不在。
    let (status, body) = get(&router, "/api/v1/todos?view=completed&limit=10").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["title"], "乙");
    assert_eq!(list[1]["title"], "甲");
}

#[tokio::test]
async fn calendar_lifecycle_over_http() {
    let (router, _store) = setup();
    let now = ru41::util::now();
    let (status, body) = post_json(
        &router,
        "/api/v1/calendar",
        &format!(
            r#"{{"title":"组会","starts_at":{},"ends_at":{},"location":"线上"}}"#,
            now + 3600,
            now + 7200
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let item: serde_json::Value = serde_json::from_str(&body).unwrap();
    let id = item["id"].as_str().unwrap().to_owned();

    let (status, body) = get(&router, "/api/v1/calendar?days=1").await;
    assert_eq!(status, StatusCode::OK);
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["title"], "组会");

    // from/to 区间：左闭右开，可往前查。
    let (status, body) = get(
        &router,
        &format!("/api/v1/calendar?from={}&to={}", now - 86400, now + 86400),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let list: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);

    let (status, body) = get(
        &router,
        &format!("/api/v1/calendar?from={}&to={}", now, now),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("invalid_window"), "{body}");

    let (status, body) = get(&router, &format!("/api/v1/calendar?from={now}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("invalid_window"), "{body}");

    let (status, body) = get(&router, "/api/v1/calendar/today").await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = post_json(&router, &format!("/api/v1/calendar/{id}/cancel"), "{}").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let item: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(item["status"], "cancelled");
}

#[tokio::test]
async fn invalid_todo_returns_readable_error() {
    let (router, _store) = setup();
    let (status, body) = post_json(&router, "/api/v1/todos", r#"{"title":""}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("title"), "{body}");
}

#[tokio::test]
async fn knowledge_search_without_config_is_503() {
    let (router, _store) = setup();
    let (status, body) = get(&router, "/api/v1/knowledge/search?q=test").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("knowledge_not_configured"), "{body}");
}

#[tokio::test]
async fn status_reports_worker_and_cursor() {
    let (router, store) = setup();
    store.enqueue("status:1", "x").unwrap();
    let (status, body) = get(&router, "/api/v1/status").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["worker_active"], false);
    assert_eq!(
        value["event_cursor"].as_i64().unwrap(),
        store.event_cursor().unwrap()
    );
}

#[tokio::test]
async fn timetable_reads_cached_snapshot() {
    use ru41::domain::timetable::{TIMETABLE_DOC_KIND, infer_term};
    let (router, store) = setup();
    let today = chrono::Local::now().date_naive();
    let semester_start = today - chrono::Duration::days(7 * 3);
    let (xnm, xqm) = infer_term(today);
    let weekday = today.weekday().number_from_monday();
    store
        .put_document(
            TIMETABLE_DOC_KIND,
            &format!("{xnm}#{xqm}"),
            None,
            &serde_json::json!({
                "xnm": xnm,
                "xqm": xqm,
                "hash": 1,
                "updated_at": 0,
                "meetings": [{
                    "course": "高等数学",
                    "course_id": "MATH1",
                    "teacher": "张老师",
                    "classroom": "U102",
                    "weekday": weekday,
                    "sections_raw": "1-2节",
                    "start_section": 1,
                    "end_section": 2,
                    "weeks_raw": "1-16",
                    "weeks": [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
                    "class_type": "必修",
                    "class_group": "1班"
                }]
            }),
        )
        .unwrap();
    store
        .put_document(
            "jwxt_meta",
            "reader",
            None,
            &serde_json::json!({"semester_start": semester_start.format("%Y-%m-%d").to_string()}),
        )
        .unwrap();

    let (status, body) = get(
        &router,
        &format!("/api/v1/timetable?date={}", today.format("%Y-%m-%d")),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["days"][0]["meetings"][0]["course"], "高等数学");
}

#[tokio::test]
async fn timetable_without_snapshot_is_503() {
    let (router, _store) = setup();
    let (status, body) = get(&router, "/api/v1/timetable").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("timetable_not_synced"), "{body}");
}

#[tokio::test]
async fn task_run_stream_emits_events_and_resumes_after_cursor() {
    use ru41::ports::run_events::{NewRunEvent, RunEventStore};
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let task = store.enqueue("stream:1", "hello").unwrap().task;
    store
        .append_run_events(&[
            NewRunEvent {
                task_id: task.id,
                attempt_id: Some(1),
                run_id: "run-1-1".into(),
                kind: "run.delta".into(),
                payload: Some(serde_json::json!({"text":"你"})),
            },
            NewRunEvent {
                task_id: task.id,
                attempt_id: Some(1),
                run_id: "run-1-1".into(),
                kind: "run.delta".into(),
                payload: Some(serde_json::json!({"text":"好"})),
            },
        ])
        .unwrap();
    let state = ApiState::new(
        store.clone() as Arc<dyn TaskStore>,
        Arc::new(BackendRegistry::default()),
        "test-token-0123456789abcdef".into(),
    )
    .unwrap()
    .with_run_events(Some(store.clone() as Arc<dyn RunEventStore>));
    let router = router(state);

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/tasks/{}/stream?after=1", task.id))
                .header(header::AUTHORIZATION, "Bearer test-token-0123456789abcdef")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    let data = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = String::from_utf8(data.to_vec()).unwrap();
    assert!(text.contains("event: run.delta"), "{text}");
    assert!(text.contains("\"text\":\"好\""), "{text}");
    assert!(text.contains("id: 2"), "{text}");
}

#[tokio::test]
async fn task_run_stream_without_store_is_503() {
    let (router, _store) = setup();
    let (status, body) = get(&router, "/api/v1/tasks/1/stream").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.contains("run_stream_unavailable"), "{body}");
}

#[tokio::test]
async fn task_access_mode_is_validated_and_persisted() {
    let (router, store) = setup();
    let (status, body) = post_json(
        &router,
        "/api/v1/tasks",
        r#"{"key":"mode:1","prompt":"x","backend":"codex","access_mode":"read_only"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    let id = value["id"].as_i64().unwrap();
    let mode = store
        .document("task_access_mode", &id.to_string())
        .unwrap()
        .unwrap();
    assert_eq!(mode.value["mode"], "read_only");

    let (status, body) = post_json(
        &router,
        "/api/v1/tasks",
        r#"{"key":"mode:2","prompt":"x","backend":"codex","access_mode":"auto"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("unsupported_access_mode"), "{body}");
}

#[tokio::test]
async fn affairs_without_config_is_503() {
    let (router, _store) = setup();
    for path in [
        "/api/v1/affairs",
        "/api/v1/affairs/tabs",
        "/api/v1/affairs/x/form",
    ] {
        let (status, body) = get(&router, path).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
        assert!(body.contains("affairs_unavailable"), "{body}");
    }
    for path in ["/api/v1/affairs/x/launch", "/api/v1/affairs/x/submit"] {
        let (status, body) = post_json(&router, path, "{}").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}: {body}");
        assert!(body.contains("affairs_unavailable"), "{body}");
    }
}
