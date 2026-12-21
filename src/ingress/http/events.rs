//! 持久化事件的 SSE 出口。逐批读取共享数据库，支持独立 Worker 与断线续传。
use super::{ApiError, ApiState, blocking};
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::VecDeque,
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// 缺省从「现在」开始；只有显式 `after=0` 才重放全部历史。
#[derive(Default, Deserialize)]
pub(super) struct Cursor {
    #[serde(default)]
    after: Option<String>,
}

static ACTIVE_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

struct ConnectionGuard;

impl ConnectionGuard {
    fn open() -> Self {
        let active = ACTIVE_CONNECTIONS.fetch_add(1, Ordering::SeqCst) + 1;
        eprintln!("[events] sse open active_connections={active}");
        Self
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let active = ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::SeqCst) - 1;
        eprintln!("[events] sse close active_connections={active}");
    }
}

/// Last-Event-ID 优先；没有游标时从最新事件开始，避免首次连接重放整库。
pub(super) async fn events(
    State(state): State<ApiState>,
    Query(query): Query<Cursor>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let store = state.store.clone();
    let latest = blocking(move || store.event_cursor()).await?;
    let after = match headers.get("last-event-id") {
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_event_cursor"))?,
        None => match query.after.as_deref() {
            None | Some("latest") => latest,
            Some(raw) => raw
                .parse::<i64>()
                .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "invalid_event_cursor"))?,
        },
    };
    if after < 0 || after > latest {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_event_cursor",
        ));
    }

    let guard = ConnectionGuard::open();
    let stream = futures_util::stream::unfold(
        (
            state.store,
            after,
            VecDeque::<crate::domain::events::DomainEvent>::new(),
            Duration::from_millis(200),
            guard,
        ),
        |(store, mut cursor, mut pending, mut delay, guard)| async move {
            loop {
                if let Some(event) = pending.pop_front() {
                    cursor = event.id;
                    delay = Duration::from_millis(200);
                    let frame = Event::default()
                        .id(event.id.to_string())
                        .event(&event.kind)
                        .data(
                            serde_json::to_string(&event)
                                .expect("event contains only serializable fields"),
                        );
                    return Some((
                        Ok::<_, Infallible>(frame),
                        (store, cursor, pending, delay, guard),
                    ));
                }
                let reader = store.clone();
                match tokio::task::spawn_blocking(move || reader.events_after(cursor, 100)).await {
                    Ok(Ok(batch)) if !batch.is_empty() => {
                        pending.extend(batch);
                        delay = Duration::from_millis(200);
                    }
                    Ok(Ok(_)) => {
                        // 空闲退避：活跃 200ms；静默后逐步拉到 2s，避免 N 个
                        // 连接把「每秒两次 DB 查询」放大成雪崩。
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(2));
                    }
                    _ => {
                        // 错误不推进游标；重试仍从最后一条成功输出的事件继续。
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        return Some((
                            Ok::<_, Infallible>(
                                Event::default().event("error").data("events_unavailable"),
                            ),
                            (store, cursor, pending, delay, guard),
                        ));
                    }
                }
            }
        },
    );

    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    if let Ok(value) = HeaderValue::from_str(&latest.to_string()) {
        response.headers_mut().insert("x-event-cursor", value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    Ok(response)
}

/// 当前游标：前端可在打开 SSE 前拿它作为起点。
pub(super) async fn cursor(
    State(state): State<ApiState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = Arc::clone(&state.store);
    let latest = blocking(move || store.event_cursor()).await?;
    Ok(Json(json!({ "cursor": latest })))
}
