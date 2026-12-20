//! 跨传输一致性：同一份 SQLite 数据，HTTP 与 FFI 返回的 JSON 必须逐字段相等。

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use ru41::{
    adapters::{agent::codex::CodexAgent, database::sqlite::SqliteTaskStore},
    ingress::http::{ApiState, router},
    ports::{agent::BackendRegistry, storage::TaskStore},
};
use ru41_ffi::{Ru41Handle, ru41_call, ru41_close, ru41_free_string, ru41_open};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString, c_char},
    sync::Arc,
};
use tower::ServiceExt;

const TOKEN: &str = "test-token-0123456789abcdef";

fn ffi_call(handle: *mut Ru41Handle, method: &str, params: Value) -> (i32, Value) {
    let request = CString::new(json!({"method": method, "params": params}).to_string()).unwrap();
    let mut response: *mut c_char = std::ptr::null_mut();
    let rc = unsafe { ru41_call(handle, request.as_ptr(), &mut response) };
    assert!(!response.is_null());
    let text = unsafe { CStr::from_ptr(response) }
        .to_str()
        .unwrap()
        .to_owned();
    unsafe { ru41_free_string(response) };
    (rc, serde_json::from_str(&text).unwrap())
}

async fn http(
    router: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = router
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

#[tokio::test]
async fn http_and_ffi_return_same_json() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("state.db");
    let config_path = dir.path().join("ru41.toml");
    std::fs::write(&config_path, "").unwrap();

    let store: Arc<dyn TaskStore> = Arc::new(SqliteTaskStore::open(&db_path).unwrap());
    let mut backends = BackendRegistry::default();
    backends.register(CodexAgent::default()).unwrap();
    let state = ApiState::new(store.clone(), Arc::new(backends), TOKEN.to_owned()).unwrap();
    let app = router(state);

    let open_config = CString::new(
        json!({
            "config_path": config_path.display().to_string(),
            "db_path": db_path.display().to_string(),
        })
        .to_string(),
    )
    .unwrap();
    let mut handle: *mut Ru41Handle = std::ptr::null_mut();
    assert_eq!(unsafe { ru41_open(open_config.as_ptr(), &mut handle) }, 0);

    // 待办：HTTP 写入，两个传输各读一次。
    let (status, created) = http(
        &app,
        "POST",
        "/api/v1/todos",
        Some(json!({"title": "parity todo", "priority": "high"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let (status, http_list) = http(&app, "GET", "/api/v1/todos?view=all", None).await;
    assert_eq!(status, StatusCode::OK);
    let (rc, ffi_list) = ffi_call(handle, "todos.list", json!({"view": "all"}));
    assert_eq!(rc, 0);
    assert_eq!(http_list, ffi_list);

    let (status, http_done) = http(
        &app,
        "POST",
        &format!("/api/v1/todos/{id}/complete"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (rc, ffi_done) = ffi_call(handle, "todos.complete", json!({"id": id}));
    assert_ne!(rc, 0, "second complete should conflict");
    assert_eq!(
        http_done["status"], "completed",
        "HTTP completed the item first"
    );
    assert_eq!(ffi_done["error"]["code"], "conflict");

    // 日程：HTTP 写入，两个传输各读一次。
    let now = ru41::util::now();
    let (status, _) = http(
        &app,
        "POST",
        "/api/v1/calendar",
        Some(json!({
            "title": "parity event",
            "starts_at": now + 3600,
            "ends_at": now + 7200,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, http_events) = http(&app, "GET", "/api/v1/calendar?days=365", None).await;
    assert_eq!(status, StatusCode::OK);
    let (rc, ffi_events) = ffi_call(handle, "calendar.list", json!({"days": 365}));
    assert_eq!(rc, 0);
    assert_eq!(http_events, ffi_events);

    // 任务：HTTP 入队，两个传输各读一次。
    let (status, _) = http(
        &app,
        "POST",
        "/api/v1/tasks",
        Some(json!({"key": "parity:1", "prompt": "hello", "backend": "codex"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, http_tasks) = http(&app, "GET", "/api/v1/tasks", None).await;
    assert_eq!(status, StatusCode::OK);
    let (rc, ffi_tasks) = ffi_call(handle, "tasks.list", json!({}));
    assert_eq!(rc, 0);
    assert_eq!(http_tasks, ffi_tasks);

    // 交互：直接写库，两个传输各读一次。
    store
        .put_document(
            "interaction",
            "parity-interaction",
            None,
            &json!({"status": "pending"}),
        )
        .unwrap();
    let (status, http_interactions) = http(&app, "GET", "/api/v1/interactions", None).await;
    assert_eq!(status, StatusCode::OK);
    let (rc, ffi_interactions) = ffi_call(handle, "interactions.list", json!({}));
    assert_eq!(rc, 0);
    assert_eq!(http_interactions, ffi_interactions);

    // 错误码：同一非法输入，HTTP 与 FFI 的 code 必须一致。
    let (status, http_error) =
        http(&app, "POST", "/api/v1/todos", Some(json!({"title": ""}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (rc, ffi_error) = ffi_call(handle, "todos.create", json!({"title": ""}));
    assert_ne!(rc, 0);
    assert_eq!(http_error["error"]["code"], ffi_error["error"]["code"]);

    assert_eq!(unsafe { ru41_close(handle) }, 0);
}
