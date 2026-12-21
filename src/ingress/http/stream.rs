//! `/api/v1/tasks/{id}/stream`：按任务的运行事件流（run.delta/thinking/tool）。

use super::{ApiError, ApiState, blocking};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use serde::Deserialize;
use std::{convert::Infallible, time::Duration};

#[derive(Default, Deserialize)]
pub(super) struct Cursor {
    #[serde(default)]
    after: Option<i64>,
}

pub(super) async fn stream(
    State(state): State<ApiState>,
    Path(task_id): Path<i64>,
    Query(query): Query<Cursor>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let Some(run_events) = state.run_events.clone() else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "run_stream_unavailable",
        ));
    };
    let store = state.store.clone();
    let exists = blocking(move || store.get(task_id)).await?;
    if exists.is_none() {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "task_not_found"));
    }
    let after = match headers.get("last-event-id") {
        Some(value) => value
            .to_str()
            .ok()
            .and_then(|raw| raw.parse::<i64>().ok())
            .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "invalid_run_cursor"))?,
        None => query.after.unwrap_or(0),
    };
    if after < 0 {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_run_cursor"));
    }

    let stream = futures_util::stream::unfold(
        (
            state.store,
            run_events,
            task_id,
            after,
            Duration::from_millis(200),
        ),
        |(store, run_events, task_id, cursor, delay)| async move {
            let reader = run_events.clone();
            match tokio::task::spawn_blocking(move || reader.run_events_after(task_id, cursor, 100))
                .await
            {
                Ok(Ok(batch)) if !batch.is_empty() => {
                    // 一次返回一条，保证 SSE id 严格递增、可断线续传。
                    let event = batch.into_iter().next().expect("non-empty batch");
                    let next_cursor = event.seq;
                    let frame = Event::default()
                        .id(event.seq.to_string())
                        .event(&event.kind)
                        .data(serde_json::to_string(&event).expect("run event serializes"));
                    Some((
                        Ok::<_, Infallible>(frame),
                        (
                            store,
                            run_events,
                            task_id,
                            next_cursor,
                            Duration::from_millis(200),
                        ),
                    ))
                }
                Ok(Ok(_)) => {
                    let task_store = store.clone();
                    let terminal = tokio::task::spawn_blocking(move || {
                        task_store.get(task_id).ok().flatten().is_none_or(|task| {
                            matches!(
                                task.status,
                                crate::domain::TaskStatus::Succeeded
                                    | crate::domain::TaskStatus::Failed
                                    | crate::domain::TaskStatus::Cancelled
                            )
                        })
                    })
                    .await
                    .unwrap_or(true);
                    if terminal {
                        None
                    } else {
                        tokio::time::sleep(delay).await;
                        Some((
                            Ok::<_, Infallible>(Event::default().event("run.keepalive").data("{}")),
                            (
                                store,
                                run_events,
                                task_id,
                                cursor,
                                (delay * 2).min(Duration::from_secs(2)),
                            ),
                        ))
                    }
                }
                _ => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    Some((
                        Ok::<_, Infallible>(Event::default().event("run.stream_error").data("{}")),
                        (store, run_events, task_id, cursor, delay),
                    ))
                }
            }
        },
    );
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    Ok(response)
}
