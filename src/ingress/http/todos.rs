//! `/api/v1/todos`：待办的增删改查与状态流转。
//!
//! 复用 `app::todo::TodoService`，与 CLI/QQ 共用同一套校验与持久化。

use super::{ApiError, ApiState, blocking, blocking_input};
use crate::{
    app::todo::{TodoEdit, TodoService},
    domain::todo::{TodoInput, TodoItem, TodoOverview, TodoPriority, TodoSource, TodoView},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde::{Deserialize, Deserializer};

#[derive(Deserialize)]
pub(super) struct ListQuery {
    #[serde(default)]
    view: Option<TodoView>,
    #[serde(default)]
    limit: Option<usize>,
}

fn limit(raw: Option<usize>) -> usize {
    raw.unwrap_or(100).clamp(1, 500)
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct CreateTodo {
    title: String,
    #[serde(default)]
    priority: Option<TodoPriority>,
    #[serde(default)]
    labels: Vec<String>,
    /// Unix 秒；全天日期由前端按本地时区换算好再传。
    #[serde(default)]
    due_at: Option<i64>,
    #[serde(default)]
    remind_at: Option<i64>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PostponeTodo {
    /// 与 CLI `todo postpone` 同一套文本解析（今天/明天/N天后/YYYY-MM-DD…）。
    due: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct RenameTodo {
    title: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct EditTodo {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    priority: Option<TodoPriority>,
    #[serde(default)]
    labels: Option<Vec<String>>,
    /// null 表示清空截止时间；缺省表示不改。
    #[serde(default, deserialize_with = "double_option")]
    due_at: Option<Option<i64>>,
    /// null 表示清空提醒时间；缺省表示不改。
    #[serde(default, deserialize_with = "double_option")]
    remind_at: Option<Option<i64>>,
}

fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

pub(super) async fn get_todo(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<TodoItem>, ApiError> {
    let options = s.todo_options;
    let store = s.store.clone();
    let item = blocking(move || TodoService::new(store, options).get(&id)).await?;
    Ok(Json(item))
}

pub(super) async fn edit(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(input): Json<EditTodo>,
) -> Result<Json<TodoItem>, ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let item = blocking_input(move || {
        TodoService::new(store, options).edit(
            &id,
            TodoEdit {
                title: input.title,
                priority: input.priority,
                labels: input.labels,
                due_at: input.due_at,
                remind_at: input.remind_at,
            },
            now,
        )
    })
    .await?;
    Ok(Json(item))
}

pub(super) async fn list(
    State(s): State<ApiState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<TodoItem>>, ApiError> {
    let options = s.todo_options;
    let view = query.view.unwrap_or(TodoView::All);
    let limit = limit(query.limit);
    let now = crate::util::now();
    let store = s.store.clone();
    let items = blocking(move || TodoService::new(store, options).list(view, now, limit)).await?;
    Ok(Json(items))
}

pub(super) async fn overview(
    State(s): State<ApiState>,
    Query(query): Query<ListQuery>,
) -> Result<Json<TodoOverview>, ApiError> {
    let options = s.todo_options;
    let limit = limit(query.limit);
    let now = crate::util::now();
    let store = s.store.clone();
    let overview = blocking(move || TodoService::new(store, options).overview(now, limit)).await?;
    Ok(Json(overview))
}

pub(super) async fn create(
    State(s): State<ApiState>,
    Json(input): Json<CreateTodo>,
) -> Result<(StatusCode, Json<TodoItem>), ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let item = blocking_input(move || {
        TodoService::new(store, options).add(
            TodoInput {
                title: input.title,
                priority: input.priority.unwrap_or(TodoPriority::Normal),
                labels: input.labels,
                due_at: input.due_at,
                remind_at: input.remind_at,
                source: Some(TodoSource {
                    channel: "api".into(),
                    source_id: None,
                }),
            },
            now,
        )
    })
    .await?;
    Ok((StatusCode::CREATED, Json(item)))
}

pub(super) async fn complete(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<TodoItem>, ApiError> {
    transition(s, id, Transition::Complete).await
}

pub(super) async fn cancel(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<TodoItem>, ApiError> {
    transition(s, id, Transition::Cancel).await
}

pub(super) async fn restore(
    State(s): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<TodoItem>, ApiError> {
    transition(s, id, Transition::Restore).await
}

pub(super) async fn postpone(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(input): Json<PostponeTodo>,
) -> Result<Json<TodoItem>, ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let item =
        blocking_input(move || TodoService::new(store, options).postpone(&id, &input.due, now))
            .await?;
    Ok(Json(item))
}

pub(super) async fn rename(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(input): Json<RenameTodo>,
) -> Result<Json<TodoItem>, ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let item =
        blocking_input(move || TodoService::new(store, options).rename(&id, &input.title, now))
            .await?;
    Ok(Json(item))
}

enum Transition {
    Complete,
    Cancel,
    Restore,
}

async fn transition(
    s: ApiState,
    id: String,
    transition: Transition,
) -> Result<Json<TodoItem>, ApiError> {
    let options = s.todo_options;
    let now = crate::util::now();
    let store = s.store.clone();
    let item = blocking_input(move || {
        let service = TodoService::new(store, options);
        match transition {
            Transition::Complete => service.complete(&id, now),
            Transition::Cancel => service.cancel(&id, now),
            Transition::Restore => service.restore(&id, now),
        }
    })
    .await?;
    Ok(Json(item))
}
