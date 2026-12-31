mod affairs;
mod avatar;
mod calendar;
mod calendar_cloud;
mod chaoxing_groups;
mod consumers;
mod events;
mod gateway;
pub use gateway::GatewayProxy;
mod stream;
use events::events;
mod knowledge;
mod messages;
mod notifications;
mod openapi;
mod timetable;
mod todos;
mod zhihuishu_login;
use crate::{
    app::calendar_cloud::CalendarCloudService,
    app::chaoxing_group::ChaoxingGroupService,
    app::interactions::InteractionService,
    app::knowledge::KnowledgeService,
    app::messages::MessageService,
    app::task::TaskService,
    domain::todo::TodoOptions,
    ports::{agent::BackendRegistry, storage::TaskStore},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use openapi::openapi_spec;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone)]
/// HTTP 入口的共享状态：存储、底座注册表与 Bearer 令牌。
pub struct ApiState {
    pub store: Arc<dyn TaskStore>,
    pub backends: Arc<BackendRegistry>,
    /// 请求体不写 backend 时用的默认底座（配置里的统一入口）。
    pub default_backend: String,
    /// 前端聊天（`ui:conv:`）改用的会话底座（如 pi-session）；未启用会话时为 None。
    pub chat_session_backend: Option<String>,
    /// 待办/日程的时区与视图窗口。
    pub todo_options: TodoOptions,
    /// 知识库服务；未配置时为 None（检索接口返回 503）。
    pub knowledge: Option<Arc<KnowledgeService>>,
    /// 学习通云端日程；未配置 chaoxing 凭证/Cookie 时为 None。
    pub calendar_cloud: Option<Arc<CalendarCloudService>>,
    /// 学习通群聊；未配置 chaoxing 凭证/Cookie 时为 None。
    pub chaoxing_groups: Option<Arc<ChaoxingGroupService>>,
    /// 统一消息服务（chaoxing 等平台）；未装配时为 None。
    pub messages: Option<Arc<MessageService>>,
    /// 内嵌课程 AI 网关代理；未启用时为 None。
    pub gateway: Option<Arc<gateway::GatewayProxy>>,
    /// 学习通头像代理缓存。
    pub avatar_cache: Arc<avatar::AvatarCache>,
    /// SQLite 路径：`/status` 用它判断是否有 worker 持有租约。
    pub db_path: Option<std::path::PathBuf>,
    /// 按任务的运行事件流；None 时 `/tasks/{id}/stream` 返回 503。
    pub run_events: Option<Arc<dyn crate::ports::run_events::RunEventStore>>,
    /// ehall 办事卡片；None 时 `/affairs` 返回 503。
    pub affairs: Option<Arc<crate::app::affairs::AffairsService>>,
    /// 前端交互聊天直连执行器；None 时退回任务队列（兼容旧部署）。
    pub direct_chat: Option<Arc<crate::runtime::worker::DirectChat>>,
    /// 调度注册表（插件 job + 内建 todo-remind），`/engine/status` 用它拼账本视图。
    pub engine_jobs: Vec<(String, u64)>,
    token: Arc<str>,
}
impl ApiState {
    /// 构造 API 状态；令牌至少 24 字节，防弱令牌误配。
    pub fn new(
        store: Arc<dyn TaskStore>,
        backends: Arc<BackendRegistry>,
        token: String,
    ) -> anyhow::Result<Self> {
        Self::with_default_backend(store, backends, token, "goose".to_owned())
    }

    /// 同上，但显式给出默认底座。
    pub fn with_default_backend(
        store: Arc<dyn TaskStore>,
        backends: Arc<BackendRegistry>,
        token: String,
        default_backend: String,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            token.len() >= 24,
            "API token must contain at least 24 bytes"
        );
        Ok(Self {
            store,
            backends,
            default_backend,
            chat_session_backend: None,
            todo_options: TodoOptions::default(),
            knowledge: None,
            calendar_cloud: None,
            chaoxing_groups: None,
            messages: None,
            gateway: None,
            avatar_cache: Arc::new(avatar::AvatarCache::new()),
            db_path: None,
            run_events: None,
            affairs: None,
            direct_chat: None,
            engine_jobs: vec![("todo-remind".to_owned(), 60)],
            token: token.into(),
        })
    }

    /// 前端聊天改用的会话底座（`ru41 serve` 在 `[agent.pi].session = true` 时注入）。
    pub fn with_chat_session_backend(mut self, backend: Option<String>) -> Self {
        self.chat_session_backend = backend;
        self
    }

    /// 覆盖待办/日程时区与窗口（`ru41 serve` 从 `[todo]` 配置注入）。
    pub fn with_todo_options(mut self, options: TodoOptions) -> Self {
        self.todo_options = options;
        self
    }

    /// 挂载知识库服务（`ru41 serve` 从 `[knowledge]` 配置注入）。
    pub fn with_knowledge(mut self, knowledge: Option<Arc<KnowledgeService>>) -> Self {
        self.knowledge = knowledge;
        self
    }

    /// 挂载学习通云端日程（`ru41 serve` 从 `[sources.chaoxing]` 注入）。
    pub fn with_calendar_cloud(
        mut self,
        calendar_cloud: Option<Arc<CalendarCloudService>>,
    ) -> Self {
        self.calendar_cloud = calendar_cloud;
        self
    }

    /// 挂载学习通群聊（`ru41 serve` 从 `[sources.chaoxing]` 注入）。
    pub fn with_chaoxing_groups(
        mut self,
        chaoxing_groups: Option<Arc<ChaoxingGroupService>>,
    ) -> Self {
        self.chaoxing_groups = chaoxing_groups;
        self
    }

    /// 挂载内嵌课程 AI 网关代理（`/v1/*`）。
    pub fn with_gateway(mut self, gateway: Option<Arc<gateway::GatewayProxy>>) -> Self {
        self.gateway = gateway;
        self
    }

    /// 挂载统一消息服务（`ru41 serve` 从配置注册各平台）。
    pub fn with_messages(mut self, messages: Option<Arc<MessageService>>) -> Self {
        self.messages = messages;
        self
    }

    /// 指定 SQLite 路径（`/status` 的 worker_active 判定用）。
    pub fn with_db_path(mut self, db_path: std::path::PathBuf) -> Self {
        self.db_path = Some(db_path);
        self
    }

    /// 挂载运行事件流存储（`/tasks/{id}/stream`）。
    pub fn with_run_events(
        mut self,
        run_events: Option<Arc<dyn crate::ports::run_events::RunEventStore>>,
    ) -> Self {
        self.run_events = run_events;
        self
    }

    pub fn with_affairs(
        mut self,
        affairs: Option<Arc<crate::app::affairs::AffairsService>>,
    ) -> Self {
        self.affairs = affairs;
        self
    }

    /// 注入调度注册表（`runtime::local` / `ru41 serve` 用同一份清单）。
    pub fn with_engine_jobs(mut self, jobs: Vec<(String, u64)>) -> Self {
        self.engine_jobs = jobs;
        self
    }

    /// 挂载前端交互聊天直连执行器（`ru41 serve` 注入）。
    pub fn with_direct_chat(
        mut self,
        direct_chat: Option<Arc<crate::runtime::worker::DirectChat>>,
    ) -> Self {
        self.direct_chat = direct_chat;
        self
    }
}
/// 构建 `/api/v1` 路由：任务 CRUD、底座、运行、交互回复、SSE、OpenAPI。
/// 全部经 Bearer 认证；与 CLI/QQ 共用同一应用服务。
pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/api/v1/tasks", get(list_tasks).post(create_task))
        .route("/api/v1/tasks/{id}", get(get_task))
        .route("/api/v1/tasks/{id}/cancel", post(cancel_task))
        .route("/api/v1/tasks/{id}/retry", post(retry_task))
        .route("/api/v1/tasks/{id}/stream", get(stream::stream))
        .route("/api/v1/status", get(status))
        .route("/api/v1/engine/status", get(engine_status))
        .route(
            "/api/v1/zhihuishu/login/status",
            get(zhihuishu_login::status),
        )
        .route("/api/v1/zhihuishu/login/qr", post(zhihuishu_login::start))
        .route(
            "/api/v1/zhihuishu/login/qr/{session_id}",
            get(zhihuishu_login::poll),
        )
        .route(
            "/api/v1/zhihuishu/login/qr/{session_id}/cancel",
            post(zhihuishu_login::cancel),
        )
        .route("/api/v1/backends", get(backends))
        .route("/api/v1/runs", get(runs))
        .route("/api/v1/interactions", get(interactions))
        .route("/api/v1/interactions/{id}/reply", post(reply))
        .route("/api/v1/notifications", get(notifications::list))
        .route(
            "/api/v1/notifications/{id}/read",
            post(notifications::mark_read),
        )
        .route("/api/v1/events", get(events))
        .route("/api/v1/events/cursor", get(events::cursor))
        .route("/api/v1/todos", get(todos::list).post(todos::create))
        .route("/api/v1/todos/overview", get(todos::overview))
        .route(
            "/api/v1/todos/{id}",
            get(todos::get_todo).patch(todos::edit),
        )
        .route("/api/v1/todos/{id}/complete", post(todos::complete))
        .route("/api/v1/todos/{id}/cancel", post(todos::cancel))
        .route("/api/v1/todos/{id}/restore", post(todos::restore))
        .route("/api/v1/todos/{id}/postpone", post(todos::postpone))
        .route("/api/v1/todos/{id}/rename", post(todos::rename))
        .route(
            "/api/v1/calendar",
            get(calendar::list).post(calendar::create),
        )
        .route("/api/v1/calendar/today", get(calendar::today))
        .route("/api/v1/calendar/conflicts", get(calendar::conflicts))
        .route("/api/v1/calendar/{id}/cancel", post(calendar::cancel))
        .route(
            "/api/v1/calendar/cloud",
            get(calendar_cloud::list).post(calendar_cloud::create),
        )
        .route(
            "/api/v1/calendar/cloud/{id}/cancel",
            post(calendar_cloud::cancel),
        )
        .route(
            "/api/v1/chaoxing/groups",
            get(chaoxing_groups::list).post(chaoxing_groups::create),
        )
        .route(
            "/api/v1/chaoxing/groups/{id}/members",
            get(chaoxing_groups::members),
        )
        .route(
            "/api/v1/chaoxing/groups/{id}/rename",
            post(chaoxing_groups::rename),
        )
        .route(
            "/api/v1/chaoxing/groups/{id}/history",
            get(chaoxing_groups::history),
        )
        .route(
            "/api/v1/chaoxing/groups/{id}/dissolve",
            post(chaoxing_groups::dissolve),
        )
        .route(
            "/api/v1/chaoxing/groups/{id}/messages",
            post(chaoxing_groups::send_text),
        )
        .route(
            "/api/v1/chaoxing/groups/{id}/messages/{message_id}/recall",
            post(chaoxing_groups::recall),
        )
        .route(
            "/api/v1/chaoxing/groups/{id}/members/add",
            post(chaoxing_groups::add_members),
        )
        .route(
            "/api/v1/chaoxing/groups/{id}/members/remove",
            post(chaoxing_groups::remove_member),
        )
        .route("/api/v1/messages/avatar", get(avatar::proxy))
        .route("/api/v1/messages/media/{id}", get(messages::media))
        .route("/v1", any(gateway::proxy))
        .route("/v1/{*path}", any(gateway::proxy))
        .route("/api/v1/messages/people", get(messages::people))
        .route("/api/v1/messages/platforms", get(messages::platforms))
        .route(
            "/api/v1/messages/{platform}/conversations",
            get(messages::conversations).post(messages::create_conversation),
        )
        .route(
            "/api/v1/messages/{platform}/conversations/{id}/members",
            get(messages::members),
        )
        .route(
            "/api/v1/messages/{platform}/conversations/{id}/members/add",
            post(messages::add_members),
        )
        .route(
            "/api/v1/messages/{platform}/conversations/{id}/members/remove",
            post(messages::remove_member),
        )
        .route(
            "/api/v1/messages/{platform}/conversations/{id}/history",
            get(messages::history),
        )
        .route(
            "/api/v1/messages/{platform}/conversations/{id}/rename",
            post(messages::rename),
        )
        .route(
            "/api/v1/messages/{platform}/conversations/{id}/dissolve",
            post(messages::dissolve),
        )
        .route(
            "/api/v1/messages/{platform}/conversations/{id}/messages",
            post(messages::send_text),
        )
        .route(
            "/api/v1/messages/{platform}/conversations/{id}/messages/{message_id}/recall",
            post(messages::recall),
        )
        .route("/api/v1/knowledge/search", get(knowledge::search))
        .route("/api/v1/timetable", get(timetable::show))
        .route("/api/v1/affairs/tabs", get(affairs::tabs))
        .route("/api/v1/affairs", get(affairs::list))
        .route("/api/v1/affairs/{id}/form", get(affairs::form))
        .route(
            "/api/v1/affairs/{id}/attachments",
            post(affairs::upload_attachment).layer(DefaultBodyLimit::max(12 * 1024 * 1024)),
        )
        .route("/api/v1/affairs/{id}/submit", post(affairs::submit))
        .route("/api/v1/affairs/{id}/launch", post(affairs::launch))
        .route("/api/v1/consumers/{name}", get(consumers::get_consumer))
        .route(
            "/api/v1/consumers/{name}/retry",
            post(consumers::retry_consumer),
        )
        .route("/api/v1/openapi.json", get(openapi))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .with_state(state)
}
async fn authenticate(State(state): State<ApiState>, request: Request, next: Next) -> Response {
    let supplied = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let mismatch = state
        .token
        .as_bytes()
        .iter()
        .zip(supplied.as_bytes())
        .fold(0_u8, |v, (a, b)| v | (a ^ b));
    if supplied.len() != state.token.len() || mismatch != 0 {
        return ApiError::new(StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    next.run(request).await
}
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retryable: bool,
}
impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        let (code, retryable) = code_for_status(status);
        Self {
            status,
            code,
            message: message.into(),
            retryable,
        }
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({
                "error": {
                    "code": self.code,
                    "message": self.message,
                    "retryable": self.retryable,
                }
            })),
        )
            .into_response()
    }
}
fn code_for_status(status: StatusCode) -> (&'static str, bool) {
    match status.as_u16() {
        400 => ("invalid_argument", false),
        401 => ("unauthorized", false),
        403 => ("forbidden", false),
        404 => ("not_found", false),
        409 => ("conflict", false),
        413 => ("request_too_large", false),
        422 => ("invalid_argument", false),
        429 => ("rate_limited", true),
        500 => ("internal", false),
        503 => ("unavailable", false),
        504 => ("timeout", true),
        _ => ("internal", false),
    }
}
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))?
        .map_err(|e| {
            eprintln!("[api] {e:#}");
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error")
        })
}

/// 输入类操作的阻塞执行：业务错误按 400 返回原文，便于前端提示；
/// 内部错误也带原文（本地 API，日志同时保留）。
async fn blocking_input<T: Send + 'static>(
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))?
        .map_err(|e| {
            eprintln!("[api] {e:#}");
            ApiError::new(StatusCode::BAD_REQUEST, e.to_string())
        })
}
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateTask {
    key: String,
    prompt: String,
    /// 不写就用配置的默认底座（[agent].default_backend）。
    #[serde(default)]
    backend: Option<String>,
    /// 底座原生访问模式 id（见 `/backends[].access_modes`）；不写用后端默认。
    #[serde(default)]
    access_mode: Option<String>,
    /// 模型 id（见 `/backends[].models`）；不写用后端默认模型。
    #[serde(default)]
    model: Option<String>,
}
#[derive(Serialize, schemars::JsonSchema)]
struct TaskDto {
    id: i64,
    backend: String,
    status: crate::domain::TaskStatus,
    /// 原始提示词：前端可用它从 tasks.list 重建对话历史。
    prompt: String,
    summary: Option<String>,
}
#[derive(Serialize, schemars::JsonSchema)]
struct TaskSummaryDto {
    id: i64,
    backend: String,
    status: crate::domain::TaskStatus,
    summary: Option<String>,
}
impl From<crate::domain::Task> for TaskSummaryDto {
    fn from(t: crate::domain::Task) -> Self {
        Self {
            id: t.id,
            backend: t.backend_id,
            status: t.status,
            summary: t.result.map(|r| r.summary),
        }
    }
}

impl From<crate::domain::Task> for TaskDto {
    fn from(t: crate::domain::Task) -> Self {
        Self {
            id: t.id,
            backend: t.backend_id,
            status: t.status,
            prompt: t.prompt,
            summary: t.result.map(|r| r.summary),
        }
    }
}
/// 前端聊天（`request_key = ui:conv:<会话 id>:msg:<n>`）在启用会话底座时改用它：
/// 同一条会话的多轮消息由底座原生续接；后端任务与显式指定别的底座不受影响。
fn chat_backend_for_key(key: &str, requested: String, session: Option<&str>) -> String {
    if key.starts_with("ui:conv:")
        && requested == "pi"
        && let Some(session) = session
    {
        return session.to_owned();
    }
    requested
}

async fn create_task(
    State(s): State<ApiState>,
    Json(input): Json<CreateTask>,
) -> Result<(StatusCode, Json<TaskDto>), ApiError> {
    if input.key.trim().is_empty()
        || input.key.len() > 512
        || input.prompt.trim().is_empty()
        || input.prompt.len() > 65536
    {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    let requested = input.backend.unwrap_or_else(|| s.default_backend.clone());
    let mut backend =
        chat_backend_for_key(&input.key, requested, s.chat_session_backend.as_deref());
    // pi 已弃用（2026-12-29）：旧前端本地还缓存着 backend=pi/pi-session，
    // 旧插件配置也可能写着 pi。若这两个 id 没有注册，就回落到默认底座（goose），
    // 让旧客户端不再因为「Pi 不存在」而整条聊天失败。
    let mut legacy_pi_fallback = false;
    if matches!(backend.as_str(), "pi" | "pi-session") && s.backends.get(&backend).is_err() {
        legacy_pi_fallback = true;
        backend = s.default_backend.clone();
        eprintln!(
            "[api] legacy backend pi/pi-session -> {} (pi 已弃用)",
            backend
        );
    }
    let descriptor = s
        .backends
        .get(&backend)
        .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "unknown_backend"))?
        .descriptor();
    // 旧前端在 pi 时代保存过 standard / Codex 的三种模式；Goose 现在是原生
    // Auto/Approve/SmartApprove，做一次兼容映射，避免老客户端被 400 拦住。
    let mut access_mode = input.access_mode.clone();
    if backend == "goose"
        && let Some(mode) = access_mode.as_deref()
    {
        let mapped = match mode {
            "standard" => Some("auto"),
            "read_only" | "workspace_write" => Some("smart_approve"),
            "full_access" => Some("auto"),
            _ => None,
        };
        if let Some(mapped) = mapped {
            eprintln!("[api] legacy access_mode {mode} -> {mapped}（Goose）");
            access_mode = Some(mapped.to_owned());
        }
    }
    if !legacy_pi_fallback
        && !descriptor.access_modes.is_empty()
        && let Some(mode) = &access_mode
        && !descriptor
            .access_modes
            .iter()
            .any(|option| option.id == *mode)
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "unsupported_access_mode",
        ));
    }
    if access_mode.is_some() && descriptor.access_modes.is_empty() {
        eprintln!("[api] access_mode 已忽略：后端 {} 未声明权限模式", backend);
    }
    // 旧 pi 客户端还会带 pi 的模型 id（如 polymas/xxx）；goose 只有固定模型，
    // 回落时忽略这个选择，不把「过期的模型选择」变成新的失败点。
    let model = if legacy_pi_fallback {
        if input.model.is_some() {
            eprintln!("[api] legacy pi 模型选择已忽略（后端 goose 使用默认模型）");
        }
        None
    } else {
        if let Some(model) = &input.model
            && !descriptor.models.iter().any(|option| option == model)
        {
            return Err(ApiError::new(StatusCode::BAD_REQUEST, "unsupported_model"));
        }
        input.model.clone()
    };
    let store = s.store.clone();
    let mode = if legacy_pi_fallback || descriptor.access_modes.is_empty() {
        None
    } else {
        access_mode.clone()
    };
    let direct_chat = s.direct_chat.clone();
    let (key, prompt) = (input.key, input.prompt);
    let interactive = key.starts_with("ui:conv:");
    let result = blocking(move || {
        let result = TaskService::new(store.clone()).enqueue_for(&key, &prompt, &backend)?;
        if let Some(mode) = mode {
            store.put_document(
                "task_access_mode",
                &result.task.id.to_string(),
                None,
                &json!({"mode": mode}),
            )?;
        }
        if let Some(model) = model {
            store.put_document(
                "task_model",
                &result.task.id.to_string(),
                None,
                &json!({"model": model}),
            )?;
        }
        Ok(result)
    })
    .await?;
    // 前端交互不走后台 worker：在 API 进程内就地认领并执行，流式事件仍写
    // 同一份 run_events，前端照旧轮询 /tasks/{id} 或 /stream。
    if interactive && let Some(chat) = direct_chat {
        let task_id = result.task.id;
        tokio::spawn(async move {
            if let Err(error) = chat.run_task(task_id).await {
                eprintln!("[api] direct chat task {task_id} failed: {error:#}");
            }
        });
    }
    Ok((
        if result.created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(result.task.into()),
    ))
}
#[derive(Deserialize)]
struct Page {
    #[serde(default = "default_limit")]
    limit: u32,
}
fn default_limit() -> u32 {
    20
}
async fn list_tasks(
    State(s): State<ApiState>,
    Query(page): Query<Page>,
) -> Result<Json<Vec<TaskSummaryDto>>, ApiError> {
    if !(1..=1000).contains(&page.limit) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_limit"));
    }
    Ok(Json(
        blocking(move || TaskService::new(s.store).list(page.limit))
            .await?
            .into_iter()
            .map(Into::into)
            .collect(),
    ))
}
async fn get_task(
    State(s): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<TaskDto>, ApiError> {
    let task = blocking(move || s.store.get(id))
        .await?
        .ok_or(ApiError::new(StatusCode::NOT_FOUND, "task_not_found"))?;
    Ok(Json(task.into()))
}
async fn cancel_task(
    State(s): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<TaskDto>, ApiError> {
    Ok(Json(
        blocking(move || TaskService::new(s.store).cancel(id))
            .await?
            .into(),
    ))
}
async fn retry_task(
    State(s): State<ApiState>,
    Path(id): Path<i64>,
) -> Result<Json<TaskDto>, ApiError> {
    Ok(Json(
        blocking(move || TaskService::new(s.store).retry(id))
            .await?
            .into(),
    ))
}
async fn status(State(s): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let store = s.store.clone();
    let cursor = blocking(move || store.event_cursor()).await?;
    let worker_active = s
        .db_path
        .as_ref()
        .map(|path| worker_active(path, crate::util::now()))
        .unwrap_or(false);
    Ok(Json(json!({
        // worker_active 保留兼容；它实际表示「当前有任务在跑」，不是执行器存活。
        "worker_active": worker_active,
        "task_running": worker_active,
        "event_cursor": cursor,
        "default_backend": s.default_backend,
        "store": if s.db_path.is_some() { "sqlite" } else { "unknown" },
    })))
}

/// 调度账本：`next_due` / `due_in_secs`，平台后台与前端「下次刷新」共用。
async fn engine_status(State(s): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let store = s.store.clone();
    let jobs = s.engine_jobs.clone();
    let rows = blocking(move || {
        crate::runtime::engine::status(store.as_ref(), &jobs, crate::runtime::engine::unix_now())
    })
    .await?;
    Ok(Json(json!(rows)))
}

fn worker_active(path: &std::path::Path, now: i64) -> bool {
    use rusqlite::OpenFlags;
    let Ok(connection) =
        rusqlite::Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    let _ = connection.busy_timeout(std::time::Duration::from_millis(1000));
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE status='running' AND lease_until > ?1)",
            [now],
            |row| row.get::<_, bool>(0),
        )
        .unwrap_or(false)
}

async fn backends(State(s): State<ApiState>) -> Json<Value> {
    Json(json!(s.backends.descriptors()))
}
async fn runs(State(s): State<ApiState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!(
        blocking(move || s.store.documents("run", 100)).await?
    )))
}
async fn interactions(State(s): State<ApiState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!(
        blocking(move || s.store.documents("interaction", 100)).await?
    )))
}
async fn reply(
    State(s): State<ApiState>,
    Path(id): Path<String>,
    Json(response): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let result = tokio::task::spawn_blocking(move || {
        InteractionService { store: s.store }.reply(&id, response)
    })
    .await
    .map_err(|_| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error"))?;
    result.map_err(|_| ApiError::new(StatusCode::CONFLICT, "invalid_or_stale_interaction"))?;
    Ok(Json(json!({})))
}
/// OpenAPI 契约：schema 由 schemars 从 DTO 类型生成（单一事实来源），
/// paths 在此集中维护。
async fn openapi() -> Json<Value> {
    Json(openapi_spec())
}

#[cfg(test)]
mod tests {
    use super::chat_backend_for_key;

    #[test]
    fn ui_chat_uses_the_session_backend_only_when_enabled() {
        assert_eq!(
            chat_backend_for_key("ui:conv:c1:msg:2", "pi".into(), Some("pi-session")),
            "pi-session"
        );
        assert_eq!(
            chat_backend_for_key("ui:conv:c1:msg:2", "pi".into(), None),
            "pi"
        );
        // 显式要求其它底座不改写；非前端会话也不改写。
        assert_eq!(
            chat_backend_for_key("ui:conv:c1:msg:2", "codex".into(), Some("pi-session")),
            "codex"
        );
        assert_eq!(
            chat_backend_for_key("arxiv:digest:1", "pi".into(), Some("pi-session")),
            "pi"
        );
        assert_eq!(
            chat_backend_for_key("ui:1700000000", "pi".into(), Some("pi-session")),
            "pi"
        );
    }
}
