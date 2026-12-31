//! 方法分发：C ABI 的 JSON 请求 → `ru41::api::Ru41` 服务。

use crate::{HandleState, error::FfiError};
use ru41::{
    app::{interactions::InteractionService, task::TaskService},
    bootstrap::assembly,
    domain::{
        Task,
        schedule::{EventInput, EventRecurrence, EventSource},
        todo::{TodoInput, TodoPriority, TodoSource, TodoView},
    },
    runtime::{
        engine,
        local::{LocalOptions, LocalStack},
    },
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

const TODO_LIMIT_MAX: usize = 500;
const TASK_LIMIT_MAX: u32 = 1000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallRequest {
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct EmptyParams {}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct TodoListParams {
    view: Option<TodoView>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateTodoParams {
    title: String,
    #[serde(default)]
    priority: Option<TodoPriority>,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    due_at: Option<i64>,
    #[serde(default)]
    remind_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoIdParams {
    id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PostponeTodoParams {
    id: String,
    due: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenameTodoParams {
    id: String,
    title: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct CalendarListParams {
    days: Option<i64>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateEventParams {
    title: String,
    starts_at: i64,
    ends_at: i64,
    #[serde(default)]
    location: Option<String>,
    #[serde(default = "one_off")]
    recurrence: EventRecurrence,
}

fn one_off() -> EventRecurrence {
    EventRecurrence::None
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConflictParams {
    start: i64,
    end: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventIdParams {
    id: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct TaskListParams {
    limit: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskIdParams {
    id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskEnqueueParams {
    key: String,
    prompt: String,
    #[serde(default)]
    backend: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InteractionReplyParams {
    id: String,
    response: Value,
}

#[derive(Serialize)]
struct TaskSummaryDto {
    id: i64,
    backend: String,
    status: ru41::domain::TaskStatus,
    summary: Option<String>,
}

impl From<Task> for TaskSummaryDto {
    fn from(task: Task) -> Self {
        Self {
            id: task.id,
            backend: task.backend_id,
            status: task.status,
            summary: task.result.map(|result| result.summary),
        }
    }
}

#[derive(Serialize)]
struct TaskDto {
    id: i64,
    backend: String,
    status: ru41::domain::TaskStatus,
    prompt: String,
    summary: Option<String>,
}

impl From<Task> for TaskDto {
    fn from(task: Task) -> Self {
        Self {
            id: task.id,
            backend: task.backend_id,
            status: task.status,
            prompt: task.prompt,
            summary: task.result.map(|result| result.summary),
        }
    }
}

pub fn dispatch(state: &HandleState, request_json: &str) -> Result<Value, FfiError> {
    let request: CallRequest = serde_json::from_str(request_json)
        .map_err(|error| FfiError::invalid_json(error.to_string()))?;
    let params = request.params;
    match request.method.as_str() {
        "meta.status" => meta_status(state, parse(params)?),
        "todos.list" => todos_list(state, parse(params)?),
        "todos.overview" => todos_overview(state, parse(params)?),
        "todos.create" => todos_create(state, parse(params)?),
        "todos.complete" => todos_transition(state, parse(params)?, TodoTransition::Complete),
        "todos.cancel" => todos_transition(state, parse(params)?, TodoTransition::Cancel),
        "todos.restore" => todos_transition(state, parse(params)?, TodoTransition::Restore),
        "todos.postpone" => todos_postpone(state, parse(params)?),
        "todos.rename" => todos_rename(state, parse(params)?),
        "calendar.list" => calendar_list(state, parse(params)?),
        "calendar.today" => calendar_today(state, parse(params)?),
        "calendar.conflicts" => calendar_conflicts(state, parse(params)?),
        "calendar.create" => calendar_create(state, parse(params)?),
        "calendar.cancel" => calendar_cancel(state, parse(params)?),
        "tasks.list" => tasks_list(state, parse(params)?),
        "tasks.get" => tasks_get(state, parse(params)?),
        "tasks.enqueue" => tasks_enqueue(state, parse(params)?),
        "tasks.cancel" => tasks_cancel(state, parse(params)?),
        "tasks.retry" => tasks_retry(state, parse(params)?),
        "interactions.list" => interactions_list(state, parse(params)?),
        "interactions.reply" => interactions_reply(state, parse(params)?),
        "local.start" => local_start(state, parse(params)?),
        "local.status" => local_status(state),
        "local.stop" => local_stop(state),
        "engine.status" => engine_status(state, parse(params)?),
        "notifications.list" => notifications_list(state, parse(params)?),
        "notifications.read" => notifications_read(state, parse(params)?),
        other => Err(FfiError::unknown_method(other)),
    }
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, FfiError> {
    let params = if params.is_null() {
        Value::Object(Default::default())
    } else {
        params
    };
    serde_json::from_value(params).map_err(|error| FfiError::invalid_argument(error.to_string()))
}

fn todo_limit(raw: Option<usize>) -> usize {
    raw.unwrap_or(100).clamp(1, TODO_LIMIT_MAX)
}

fn meta_status(state: &HandleState, _: EmptyParams) -> Result<Value, FfiError> {
    let running = worker_active(&state.db_path, state.ru41.now());
    Ok(json!({
        "abi_version": crate::ABI_VERSION,
        "db_path": state.db_path.display().to_string(),
        "todo_offset_minutes": state.todo_offset_minutes,
        "default_backend": state.default_backend,
        "worker_active": running,
        "task_running": running,
    }))
}

fn worker_active(path: &std::path::Path, now: i64) -> bool {
    let Ok(connection) =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    let _ = connection.busy_timeout(Duration::from_millis(1000));
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE status='running' AND lease_until > ?1)",
            [now],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
}

fn todos_list(state: &HandleState, params: TodoListParams) -> Result<Value, FfiError> {
    let view = params.view.unwrap_or(TodoView::All);
    let limit = todo_limit(params.limit);
    let items = state
        .ru41
        .todos()
        .list(view, state.ru41.now(), limit)
        .map_err(FfiError::from_anyhow)?;
    serde_json::to_value(items).map_err(json_error)
}

fn todos_overview(state: &HandleState, params: TodoListParams) -> Result<Value, FfiError> {
    let limit = todo_limit(params.limit);
    let overview = state
        .ru41
        .todos()
        .overview(state.ru41.now(), limit)
        .map_err(FfiError::from_anyhow)?;
    serde_json::to_value(overview).map_err(json_error)
}

fn todos_create(state: &HandleState, params: CreateTodoParams) -> Result<Value, FfiError> {
    let item = state
        .ru41
        .todos()
        .add(
            TodoInput {
                title: params.title,
                priority: params.priority.unwrap_or(TodoPriority::Normal),
                labels: params.labels,
                due_at: params.due_at,
                remind_at: params.remind_at,
                source: Some(TodoSource {
                    channel: "api".into(),
                    source_id: None,
                }),
            },
            state.ru41.now(),
        )
        .map_err(FfiError::from_anyhow)?;
    state.emit("todos.changed");
    serde_json::to_value(item).map_err(json_error)
}

enum TodoTransition {
    Complete,
    Cancel,
    Restore,
}

fn todos_transition(
    state: &HandleState,
    params: TodoIdParams,
    transition: TodoTransition,
) -> Result<Value, FfiError> {
    let service = state.ru41.todos();
    let item = match transition {
        TodoTransition::Complete => service.complete(&params.id, state.ru41.now()),
        TodoTransition::Cancel => service.cancel(&params.id, state.ru41.now()),
        TodoTransition::Restore => service.restore(&params.id, state.ru41.now()),
    }
    .map_err(FfiError::from_anyhow)?;
    state.emit("todos.changed");
    serde_json::to_value(item).map_err(json_error)
}

fn todos_postpone(state: &HandleState, params: PostponeTodoParams) -> Result<Value, FfiError> {
    let item = state
        .ru41
        .todos()
        .postpone(&params.id, &params.due, state.ru41.now())
        .map_err(FfiError::from_anyhow)?;
    state.emit("todos.changed");
    serde_json::to_value(item).map_err(json_error)
}

fn todos_rename(state: &HandleState, params: RenameTodoParams) -> Result<Value, FfiError> {
    let item = state
        .ru41
        .todos()
        .rename(&params.id, &params.title, state.ru41.now())
        .map_err(FfiError::from_anyhow)?;
    state.emit("todos.changed");
    serde_json::to_value(item).map_err(json_error)
}

fn calendar_list(state: &HandleState, params: CalendarListParams) -> Result<Value, FfiError> {
    let days = params.days.unwrap_or(7).clamp(1, 365);
    let limit = params.limit.unwrap_or(100).clamp(1, TODO_LIMIT_MAX);
    let items = state
        .ru41
        .events()
        .upcoming(state.ru41.now(), days, limit)
        .map_err(FfiError::from_anyhow)?;
    serde_json::to_value(items).map_err(json_error)
}

fn calendar_today(state: &HandleState, _: EmptyParams) -> Result<Value, FfiError> {
    let items = state
        .ru41
        .events()
        .today(state.ru41.now())
        .map_err(FfiError::from_anyhow)?;
    serde_json::to_value(items).map_err(json_error)
}

fn calendar_conflicts(state: &HandleState, params: ConflictParams) -> Result<Value, FfiError> {
    let items = state
        .ru41
        .events()
        .conflicts(params.start, params.end, state.ru41.now())
        .map_err(FfiError::from_anyhow)?;
    serde_json::to_value(items).map_err(json_error)
}

fn calendar_create(state: &HandleState, params: CreateEventParams) -> Result<Value, FfiError> {
    let item = state
        .ru41
        .events()
        .add(
            EventInput {
                title: params.title,
                starts_at: params.starts_at,
                ends_at: params.ends_at,
                location: params.location,
                recurrence: params.recurrence,
                source: Some(EventSource {
                    channel: "api".into(),
                    source_id: None,
                }),
            },
            state.ru41.now(),
        )
        .map_err(FfiError::from_anyhow)?;
    state.emit("calendar.changed");
    serde_json::to_value(item).map_err(json_error)
}

fn calendar_cancel(state: &HandleState, params: EventIdParams) -> Result<Value, FfiError> {
    let item = state
        .ru41
        .events()
        .cancel(&params.id, state.ru41.now())
        .map_err(FfiError::from_anyhow)?;
    state.emit("calendar.changed");
    serde_json::to_value(item).map_err(json_error)
}

fn tasks_list(state: &HandleState, params: TaskListParams) -> Result<Value, FfiError> {
    let limit = params.limit.unwrap_or(20);
    if !(1..=TASK_LIMIT_MAX).contains(&limit) {
        return Err(FfiError::invalid_argument(
            "limit must be between 1 and 1000",
        ));
    }
    let tasks = state
        .ru41
        .tasks()
        .list(limit)
        .map_err(FfiError::from_anyhow)?;
    let tasks: Vec<TaskSummaryDto> = tasks.into_iter().map(TaskSummaryDto::from).collect();
    serde_json::to_value(tasks).map_err(json_error)
}

fn tasks_get(state: &HandleState, params: TaskIdParams) -> Result<Value, FfiError> {
    let task = state
        .ru41
        .tasks()
        .get(params.id)
        .map_err(FfiError::from_anyhow)?;
    serde_json::to_value(TaskDto::from(task)).map_err(json_error)
}

fn tasks_enqueue(state: &HandleState, params: TaskEnqueueParams) -> Result<Value, FfiError> {
    let backend = params
        .backend
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| state.default_backend.clone());
    let mut service = TaskService::new(state.ru41.store());
    let result = service
        .enqueue_for(&params.key, &params.prompt, &backend)
        .map_err(FfiError::from_anyhow)?;
    state.emit("tasks.changed");
    serde_json::to_value(TaskDto::from(result.task)).map_err(json_error)
}

fn tasks_cancel(state: &HandleState, params: TaskIdParams) -> Result<Value, FfiError> {
    let mut service = TaskService::new(state.ru41.store());
    let task = service.cancel(params.id).map_err(FfiError::from_anyhow)?;
    state.emit("tasks.changed");
    serde_json::to_value(TaskDto::from(task)).map_err(json_error)
}

fn tasks_retry(state: &HandleState, params: TaskIdParams) -> Result<Value, FfiError> {
    let mut service = TaskService::new(state.ru41.store());
    let task = service.retry(params.id).map_err(FfiError::from_anyhow)?;
    state.emit("tasks.changed");
    serde_json::to_value(TaskDto::from(task)).map_err(json_error)
}

fn interactions_list(state: &HandleState, _: EmptyParams) -> Result<Value, FfiError> {
    let documents = state
        .ru41
        .store()
        .documents("interaction", 100)
        .map_err(FfiError::from_anyhow)?;
    serde_json::to_value(documents).map_err(json_error)
}

fn interactions_reply(
    state: &HandleState,
    params: InteractionReplyParams,
) -> Result<Value, FfiError> {
    InteractionService {
        store: state.ru41.store(),
    }
    .reply(&params.id, params.response)
    .map_err(FfiError::from_anyhow)?;
    state.emit("interactions.changed");
    Ok(json!({}))
}

fn json_error(error: serde_json::Error) -> FfiError {
    FfiError::internal(format!("serialize response: {error}"))
}

// ── 进程内本地栈（C1）───────────────────────────────────────────────────

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct LocalStartParams {
    port: Option<u16>,
    token: Option<String>,
    engine: Option<bool>,
    jobs: Option<Vec<String>>,
    once: Option<bool>,
    interval_secs: Option<u64>,
    concurrency: Option<usize>,
    timeout_secs: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
struct NotificationsListParams {
    limit: Option<usize>,
    since: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NotificationIdParams {
    id: String,
}

fn notifications_list(
    state: &HandleState,
    params: NotificationsListParams,
) -> Result<Value, FfiError> {
    let rows = ru41::runtime::local_notify::list(
        state.ru41.store().as_ref(),
        params.limit.unwrap_or(50),
        params.since,
    )
    .map_err(FfiError::from_anyhow)?;
    Ok(json!(rows))
}

fn notifications_read(
    state: &HandleState,
    params: NotificationIdParams,
) -> Result<Value, FfiError> {
    let updated = ru41::runtime::local_notify::mark_read(state.ru41.store().as_ref(), &params.id)
        .map_err(FfiError::from_anyhow)?;
    Ok(json!({ "id": params.id, "read": true, "updated": updated }))
}

fn local_info(stack: &LocalStack) -> Value {
    json!({
        "running": stack.is_running(),
        "base_url": stack.base_url,
        "token": stack.token,
        "port": stack.port,
        "jobs": stack.jobs,
    })
}

/// 起进程内 HTTP + Agent 执行器（+ 可选调度引擎）。
///
/// 幂等：已经在跑就返回现有端口与令牌，不重复监听。
fn local_start(state: &HandleState, params: LocalStartParams) -> Result<Value, FfiError> {
    let mut guard = state
        .local
        .lock()
        .map_err(|_| FfiError::internal("local stack lock poisoned"))?;
    if let Some(stack) = guard.as_ref() {
        return Ok(local_info(stack));
    }

    let config = state.reload_config()?;
    let mut options = LocalOptions::new(config, state.ru41.store(), state.store_options.clone());
    options.port = params.port.unwrap_or(0);
    options.token = params.token;
    options.engine = params.engine.unwrap_or(false);
    options.jobs = params.jobs.unwrap_or_default();
    options.once = params.once.unwrap_or(false);
    options.interval_override = params.interval_secs;
    options.concurrency = params.concurrency.unwrap_or(4);
    options.timeout_secs = params.timeout_secs.unwrap_or(1_800);

    let stack = ru41::runtime::local::start(options)
        .map_err(|error| FfiError::internal(format!("local stack: {error:#}")))?;
    let info = local_info(&stack);
    *guard = Some(stack);
    Ok(info)
}

fn local_status(state: &HandleState) -> Result<Value, FfiError> {
    let guard = state
        .local
        .lock()
        .map_err(|_| FfiError::internal("local stack lock poisoned"))?;
    match guard.as_ref() {
        Some(stack) => Ok(local_info(stack)),
        None => Ok(json!({ "running": false })),
    }
}

fn local_stop(state: &HandleState) -> Result<Value, FfiError> {
    let mut guard = state
        .local
        .lock()
        .map_err(|_| FfiError::internal("local stack lock poisoned"))?;
    let stopped = guard.take().is_some();
    Ok(json!({ "stopped": stopped, "running": false }))
}

/// 调度账本视图（平台后台调度器按 `due_in_secs` 决定下一次唤醒）。
fn engine_status(state: &HandleState, _: EmptyParams) -> Result<Value, FfiError> {
    let config = state.reload_config()?;
    let registered = assembly::engine_registry(&config);
    let rows = engine::status(state.ru41.store().as_ref(), &registered, engine::unix_now())
        .map_err(FfiError::from_anyhow)?;
    serde_json::to_value(rows).map_err(json_error)
}
