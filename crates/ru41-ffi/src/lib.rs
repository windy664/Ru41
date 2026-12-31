//! Ru41 瘦核心 C ABI（C ABI + JSON）。
//!
//! 契约见 `docs/ffi-api.md`。这里只做边界转换：JSON → `ru41::api::Ru41` →
//! JSON；不复制业务逻辑，不加载插件，不启动 HTTP/worker。

mod dispatch;
mod error;

pub use error::*;

use ru41::{
    api::{ApiError, ApiErrorKind, Ru41},
    bootstrap::{config::Config, store},
};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_void},
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::Duration,
};

/// 当前 ABI 版本；任何破坏性变更 +1。
pub const ABI_VERSION: u32 = 2;

/// `ru41_take_changes` 位掩码。
pub const CHANGE_TODOS: u32 = 1 << 0;
pub const CHANGE_CALENDAR: u32 = 1 << 1;
pub const CHANGE_TASKS: u32 = 1 << 2;
pub const CHANGE_INTERACTIONS: u32 = 1 << 3;

const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

type EventCallback = Option<extern "C" fn(*mut c_void)>;

struct Subscription {
    callback: EventCallback,
    user_data: *mut c_void,
}

// 回调由前端提供，指针生命周期由前端保证；回调可从任意线程触发。
unsafe impl Send for Subscription {}
unsafe impl Sync for Subscription {}

pub struct HandleState {
    ru41: Ru41,
    db_path: PathBuf,
    config_path: Option<PathBuf>,
    store_options: ru41::bootstrap::store::StoreOptions,
    todo_offset_minutes: i64,
    default_backend: String,
    /// 进程内本地栈（`local.start` 起、`local.stop` 停）；未启动时 None。
    local: std::sync::Mutex<Option<ru41::runtime::local::LocalStack>>,
    /// 后台一次运行是否在进行（平台调度器可能并发触发）。
    engine_running: AtomicBool,
    subscriptions: RwLock<HashMap<u64, Subscription>>,
    next_subscription: AtomicU64,
    changes: AtomicU32,
    in_call: AtomicBool,
    poisoned: AtomicBool,
    closed: AtomicBool,
}

impl HandleState {
    /// 重新加载配置（与 `ru41_open` 同一套覆盖：SQLite 路径、时区、默认底座）。
    ///
    /// `Config` 不是 `Clone`，`local.start` 需要一份自己的配置，所以按路径重读
    /// 再套用打开时的覆盖项——不缓存第二份可变配置。
    fn reload_config(&self) -> Result<Config, FfiError> {
        let mut config = match &self.config_path {
            Some(path) => Config::load(Some(path))
                .map(|(config, _)| config)
                .map_err(|error| FfiError::invalid_argument(format!("load config: {error:#}")))?,
            None => Config::default(),
        };
        config.plugins.enabled = Some(false);
        config.store.kind = Some("sqlite".to_owned());
        config.store.path = Some(self.db_path.clone());
        config.store.url = None;
        config.todo.utc_offset_minutes = Some(self.todo_offset_minutes);
        config.agent.default_backend = Some(self.default_backend.clone());
        Ok(config)
    }

    fn emit(&self, kind: &str) {
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let bit = match kind {
            "todos.changed" => CHANGE_TODOS,
            "calendar.changed" => CHANGE_CALENDAR,
            "tasks.changed" => CHANGE_TASKS,
            "interactions.changed" => CHANGE_INTERACTIONS,
            _ => return,
        };
        self.changes.fetch_or(bit, Ordering::SeqCst);
        // 回调只做唤醒：不带任何借用载荷，Dart 的 NativeCallable.listener
        // 异步投递也不存在 use-after-free。
        let subscriptions = self
            .subscriptions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for subscription in subscriptions.values() {
            let Some(callback) = subscription.callback else {
                continue;
            };
            let user_data = subscription.user_data;
            let _ = catch_unwind(AssertUnwindSafe(|| {
                callback(user_data);
            }));
        }
    }
}

pub struct Ru41Handle {
    state: Arc<HandleState>,
}

static OPEN: AtomicBool = AtomicBool::new(false);

fn compare_open() -> Result<(), FfiError> {
    if OPEN
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(FfiError::busy("another Ru41 handle is already open"));
    }
    Ok(())
}

fn release_open() {
    OPEN.store(false, Ordering::SeqCst);
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct OpenConfig {
    config_path: Option<PathBuf>,
    db_path: Option<PathBuf>,
    todo_offset_minutes: Option<i64>,
    default_backend: Option<String>,
}

fn open_state(config_json: Option<&str>) -> Result<Arc<HandleState>, FfiError> {
    let text = config_json.unwrap_or("").trim();
    if text.len() > MAX_REQUEST_BYTES {
        return Err(FfiError::request_too_large(text.len()));
    }
    let input: OpenConfig = if text.is_empty() {
        OpenConfig::default()
    } else {
        serde_json::from_str(text).map_err(|error| FfiError::invalid_json(error.to_string()))?
    };
    if let Some(path) = &input.db_path
        && !path.is_absolute()
    {
        return Err(FfiError::invalid_argument(
            "db_path must be an absolute path",
        ));
    }

    let (mut config, config_path) = match &input.config_path {
        Some(path) => {
            let (config, located) = Config::load(Some(path))
                .map_err(|error| FfiError::invalid_argument(format!("load config: {error:#}")))?;
            (config, located)
        }
        None => (Config::default(), None),
    };
    config.plugins.enabled = Some(false);
    if let Some(db_path) = input.db_path {
        config.store.kind = Some("sqlite".to_owned());
        config.store.path = Some(db_path);
        config.store.url = None;
    }
    if let Some(minutes) = input.todo_offset_minutes {
        config.todo.utc_offset_minutes = Some(minutes);
    }
    if let Some(backend) = input.default_backend {
        config.agent.default_backend = Some(backend);
    }

    let todo_options = config
        .todo
        .options()
        .map_err(|error| FfiError::invalid_argument(format!("todo options: {error:#}")))?;
    let store_options = store::resolve(None, None, None, &config);
    if store_options.0 != "sqlite" {
        return Err(FfiError::unavailable(
            "ru41-ffi v1 only supports SQLite; HTTP/Postgres stays in ru41 serve",
        ));
    }
    let db_path = store_options.1.clone();
    let todo_offset_minutes = i64::from(todo_options.offset_seconds) / 60;
    let default_backend = config.agent.default_backend().to_owned();

    // 移动端静态插件：不走 dlopen（iOS 不允许），rlib 直接编进来。
    #[cfg(feature = "static-plugins")]
    {
        let registered = ru41::plugins::register_static(&[
            &ru41_plugin_obsidian::DEF,
            &ru41_plugin_jobs::DEF,
            &ru41_plugin_events::DEF,
            &ru41_plugin_papers::DEF,
            &ru41_plugin_rss::DEF,
            &ru41_plugin_jwxt::DEF,
            &ru41_plugin_chaoxing::DEF,
            &ru41_plugin_zhihuishu::DEF,
            &ru41_plugin_homework::DEF,
            &ru41_plugin_ecard::DEF,
            &ru41_plugin_library::DEF,
            &ru41_plugin_competitions::DEF,
            &ru41_plugin_notices::DEF,
        ]);
        eprintln!("[ffi] 静态插件 {registered} 个已注册");
    }

    let ru41 = Ru41::builder()
        .config(config)
        .config_path(config_path.clone())
        .todo_options(todo_options)
        .load_plugins(false)
        .build()
        .map_err(open_error)?;
    Ok(Arc::new(HandleState {
        ru41,
        db_path,
        config_path,
        store_options,
        todo_offset_minutes,
        default_backend,
        local: std::sync::Mutex::new(None),
        engine_running: AtomicBool::new(false),
        subscriptions: RwLock::new(HashMap::new()),
        next_subscription: AtomicU64::new(1),
        changes: AtomicU32::new(0),
        in_call: AtomicBool::new(false),
        poisoned: AtomicBool::new(false),
        closed: AtomicBool::new(false),
    }))
}

fn open_error(error: ApiError) -> FfiError {
    let kind = error.kind();
    let message = format!("{error:#}");
    match kind {
        ApiErrorKind::Config => FfiError::invalid_argument(message),
        ApiErrorKind::Store => {
            if message.to_lowercase().contains("locked") {
                FfiError::busy(message)
            } else {
                FfiError::internal(message)
            }
        }
        _ => FfiError::internal(message),
    }
}

fn handle_state<'a>(handle: *mut Ru41Handle) -> Result<&'a Arc<HandleState>, FfiError> {
    if handle.is_null() {
        return Err(FfiError::invalid_argument("handle is NULL"));
    }
    let handle = unsafe { &*handle };
    if handle.state.closed.load(Ordering::SeqCst) {
        return Err(FfiError::invalid_argument("handle is closed"));
    }
    Ok(&handle.state)
}

fn write_c_string(out: *mut *mut c_char, text: &str) -> Result<(), FfiError> {
    if out.is_null() {
        return Err(FfiError::invalid_argument("out pointer is NULL"));
    }
    let cstring =
        CString::new(text).map_err(|_| FfiError::internal("response contains an interior NUL"))?;
    unsafe {
        *out = cstring.into_raw();
    }
    Ok(())
}

fn write_value(out: *mut *mut c_char, value: &Value) -> Result<(), FfiError> {
    let text = serde_json::to_string(value)
        .map_err(|error| FfiError::internal(format!("serialize response: {error}")))?;
    if text.len() > MAX_RESPONSE_BYTES {
        return Err(FfiError::response_too_large(text.len()));
    }
    write_c_string(out, &text)
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "panic in FFI entry".to_owned()
    }
}

fn call_timeout() -> FfiError {
    FfiError::busy("ru41_call exceeded 10s; handle is poisoned until the call returns")
}

#[unsafe(no_mangle)]
pub extern "C" fn ru41_abi_version() -> u32 {
    ABI_VERSION
}

/// # Safety
/// `out_handle` must be a valid writable pointer; `config_json` must be NULL or a
/// valid NUL-terminated UTF-8 string that stays alive for the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ru41_open(
    config_json: *const c_char,
    out_handle: *mut *mut Ru41Handle,
) -> i32 {
    if out_handle.is_null() {
        return RC_INVALID_ARGUMENT;
    }
    unsafe {
        *out_handle = std::ptr::null_mut();
    }
    if let Err(error) = compare_open() {
        return error.rc;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let text = if config_json.is_null() {
            None
        } else {
            Some(
                unsafe { CStr::from_ptr(config_json) }
                    .to_str()
                    .map_err(|error| FfiError::invalid_json(error.to_string()))?,
            )
        };
        open_state(text)
    }));
    match result {
        Ok(Ok(state)) => {
            let handle = Box::into_raw(Box::new(Ru41Handle { state }));
            unsafe {
                *out_handle = handle;
            }
            RC_OK
        }
        Ok(Err(error)) => {
            release_open();
            error.rc
        }
        Err(payload) => {
            release_open();
            let _ = panic_message(payload);
            RC_PANIC
        }
    }
}

/// # Safety
/// `handle` must come from `ru41_open`; `request_json` must be a valid
/// NUL-terminated UTF-8 string; `out_resp` must be a valid writable pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ru41_call(
    handle: *mut Ru41Handle,
    request_json: *const c_char,
    out_resp: *mut *mut c_char,
) -> i32 {
    if out_resp.is_null() {
        return RC_INVALID_ARGUMENT;
    }
    unsafe {
        *out_resp = std::ptr::null_mut();
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let state = handle_state(handle)?.clone();
        if state.closed.load(Ordering::SeqCst) {
            return Err(FfiError::invalid_argument("handle is closed"));
        }
        if request_json.is_null() {
            return Err(FfiError::invalid_argument("request_json is NULL"));
        }
        let request = unsafe { CStr::from_ptr(request_json) }
            .to_str()
            .map_err(|error| FfiError::invalid_json(error.to_string()))?
            .to_owned();
        if request.len() > MAX_REQUEST_BYTES {
            return Err(FfiError::request_too_large(request.len()));
        }
        if state.poisoned.load(Ordering::SeqCst)
            || state
                .in_call
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
        {
            return Err(FfiError::busy("another call is in flight"));
        }

        let (sender, receiver) = std::sync::mpsc::channel();
        let thread_state = state.clone();
        let spawn = std::thread::Builder::new()
            .name("ru41-ffi-call".to_owned())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    dispatch::dispatch(&thread_state, &request)
                }))
                .unwrap_or_else(|payload| Err(FfiError::panic(panic_message(payload))));
                thread_state.in_call.store(false, Ordering::SeqCst);
                thread_state.poisoned.store(false, Ordering::SeqCst);
                let _ = sender.send(result);
            });
        if let Err(error) = spawn {
            state.in_call.store(false, Ordering::SeqCst);
            return Err(FfiError::internal(format!("spawn call thread: {error}")));
        }

        match receiver.recv_timeout(CALL_TIMEOUT) {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(error),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                state.poisoned.store(true, Ordering::SeqCst);
                Err(call_timeout())
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                state.in_call.store(false, Ordering::SeqCst);
                Err(FfiError::internal("call thread exited without a result"))
            }
        }
    }));

    match result {
        Ok(Ok(value)) => match write_value(out_resp, &value) {
            Ok(()) => RC_OK,
            Err(error) => {
                let _ = write_value(out_resp, &error.to_json());
                error.rc
            }
        },
        Ok(Err(error)) => {
            let _ = write_value(out_resp, &error.to_json());
            error.rc
        }
        Err(payload) => {
            let error = FfiError::panic(panic_message(payload));
            let _ = write_value(out_resp, &error.to_json());
            error.rc
        }
    }
}

/// # Safety
/// `handle` must come from `ru41_open` and must not be used after a successful
/// close. The caller must ensure no concurrent calls/subscriptions remain.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ru41_close(handle: *mut Ru41Handle) -> i32 {
    if handle.is_null() {
        return RC_INVALID_ARGUMENT;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let state = unsafe { &(*handle).state };
        if state.closed.load(Ordering::SeqCst) {
            return Err(FfiError::invalid_argument("handle is already closed"));
        }
        if state.in_call.load(Ordering::SeqCst) {
            return Err(FfiError::busy("a call is still in flight"));
        }
        let subscriptions = state
            .subscriptions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !subscriptions.is_empty() {
            return Err(FfiError::busy("unsubscribe before closing the handle"));
        }
        drop(subscriptions);
        state.closed.store(true, Ordering::SeqCst);
        release_open();
        unsafe {
            drop(Box::from_raw(handle));
        }
        Ok(())
    }));
    match result {
        Ok(Ok(())) => RC_OK,
        Ok(Err(error)) => error.rc,
        Err(_) => RC_PANIC,
    }
}

/// # Safety
/// `value` must be a pointer previously returned by `ru41_call`/`ru41_open`
/// (or NULL), and must not be freed twice.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ru41_free_string(value: *mut c_char) {
    if value.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
        drop(CString::from_raw(value));
    }));
}

/// 取出并清零变更位掩码；回调只负责唤醒，前端在这里拿具体变化。
///
/// # Safety
/// `handle` must come from `ru41_open`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ru41_take_changes(handle: *mut Ru41Handle) -> u32 {
    match catch_unwind(AssertUnwindSafe(|| {
        let state = handle_state(handle)?;
        Ok::<u32, FfiError>(state.changes.swap(0, Ordering::SeqCst))
    })) {
        Ok(Ok(changes)) => changes,
        _ => 0,
    }
}

/// # Safety
/// `handle` must come from `ru41_open`; `out_sub_id` must be writable;
/// `user_data` must stay valid until `ru41_unsubscribe`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ru41_subscribe(
    handle: *mut Ru41Handle,
    callback: EventCallback,
    user_data: *mut c_void,
    out_sub_id: *mut u64,
) -> i32 {
    if out_sub_id.is_null() {
        return RC_INVALID_ARGUMENT;
    }
    unsafe {
        *out_sub_id = 0;
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let state = handle_state(handle)?;
        let Some(callback) = callback else {
            return Err(FfiError::invalid_argument("callback is NULL"));
        };
        let id = state.next_subscription.fetch_add(1, Ordering::SeqCst);
        let mut subscriptions = state
            .subscriptions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subscriptions.insert(
            id,
            Subscription {
                callback: Some(callback),
                user_data,
            },
        );
        drop(subscriptions);
        unsafe {
            *out_sub_id = id;
        }
        Ok(())
    }));
    match result {
        Ok(Ok(())) => RC_OK,
        Ok(Err(error)) => error.rc,
        Err(_) => RC_PANIC,
    }
}

/// # Safety
/// `handle` must come from `ru41_open`; the subscription must not be in use
/// concurrently by another thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ru41_unsubscribe(handle: *mut Ru41Handle, sub_id: u64) -> i32 {
    let result = catch_unwind(AssertUnwindSafe(|| {
        let state = handle_state(handle)?;
        let mut subscriptions = state
            .subscriptions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        subscriptions
            .remove(&sub_id)
            .map(|_| ())
            .ok_or_else(|| FfiError::not_found(format!("subscription {sub_id} not found")))
    }));
    match result {
        Ok(Ok(())) => RC_OK,
        Ok(Err(error)) => error.rc,
        Err(_) => RC_PANIC,
    }
}

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RunOnceRequest {
    /// 要跑哪些 job；空 = 全部 enabled + 内建 todo-remind。
    jobs: Vec<String>,
    /// 单轮超时（秒），默认 240；平台后台一般给 120–600。
    timeout_secs: Option<u64>,
    concurrency: Option<usize>,
    interval_secs: Option<u64>,
    /// 新鲜度守卫（秒）：上次结束不到这么久就跳过；默认 60，0 = 不守卫。
    min_gap_secs: Option<u64>,
}

/// # Safety
/// `handle` must come from `ru41_open`; `request_json` must be NULL or a valid
/// NUL-terminated UTF-8 string; `out_resp` must be a valid writable pointer.
///
/// 平台后台的入口：**同步跑一轮引擎**（任务抓取 + 到点提醒），返回账本摘要。
/// 不走 `ru41_call`，因为它有自己的 10 秒看门狗——后台抓取经常要几十秒。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn ru41_engine_run_once(
    handle: *mut Ru41Handle,
    request_json: *const c_char,
    out_resp: *mut *mut c_char,
) -> i32 {
    if out_resp.is_null() {
        return RC_INVALID_ARGUMENT;
    }
    unsafe {
        *out_resp = std::ptr::null_mut();
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        let state = handle_state(handle)?.clone();
        if state.closed.load(Ordering::SeqCst) {
            return Err(FfiError::invalid_argument("handle is closed"));
        }
        let request = if request_json.is_null() {
            RunOnceRequest::default()
        } else {
            let text = unsafe { CStr::from_ptr(request_json) }
                .to_str()
                .map_err(|error| FfiError::invalid_json(error.to_string()))?;
            if text.trim().is_empty() {
                RunOnceRequest::default()
            } else {
                serde_json::from_str(text)
                    .map_err(|error| FfiError::invalid_json(error.to_string()))?
            }
        };
        if state
            .engine_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(FfiError::busy("engine run_once is already in flight"));
        }
        let guard = EngineGuard(&state.engine_running);
        let output = run_engine_once(&state, request);
        drop(guard);
        output
    }));

    match result {
        Ok(Ok(value)) => match write_value(out_resp, &value) {
            Ok(()) => RC_OK,
            Err(error) => {
                let _ = write_value(out_resp, &error.to_json());
                error.rc
            }
        },
        Ok(Err(error)) => {
            let _ = write_value(out_resp, &error.to_json());
            error.rc
        }
        Err(payload) => {
            let error = FfiError::panic(panic_message(payload));
            let _ = write_value(out_resp, &error.to_json());
            error.rc
        }
    }
}

struct EngineGuard<'a>(&'a AtomicBool);

impl Drop for EngineGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn run_engine_once(state: &HandleState, request: RunOnceRequest) -> Result<Value, FfiError> {
    use ru41::bootstrap::assembly;
    use ru41::runtime::{engine, local::engine_specs};

    let config = state.reload_config()?;
    let todo_options = config
        .todo
        .options()
        .map_err(|error| FfiError::invalid_argument(format!("todo options: {error:#}")))?;
    let store = state.ru41.store();
    let specs = engine_specs(
        &config,
        store.clone(),
        &request.jobs,
        request.interval_secs,
        todo_options,
    )
    .map_err(|error| FfiError::internal(format!("build jobs: {error:#}")))?;
    if specs.is_empty() {
        return Err(FfiError::invalid_argument(
            "no jobs to run（插件是否静态编入？）",
        ));
    }

    let timeout = Duration::from_secs(request.timeout_secs.unwrap_or(240));
    let engine_config = engine::EngineConfig {
        concurrency: request.concurrency.unwrap_or(4).max(1),
        timeout,
        min_interval_secs: 1,
        jitter: false,
        once: true,
        max_runs_per_job: None,
        force_due: true,
        skip_if_finished_within_secs: Some(request.min_gap_secs.unwrap_or(60)),
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("ru41-ffi-engine")
        .build()
        .map_err(|error| FfiError::internal(format!("build runtime: {error}")))?;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let report = runtime
        .block_on(engine::run(specs, store.clone(), engine_config, rx))
        .map_err(|error| FfiError::internal(format!("engine: {error:#}")))?;

    let registry = assembly::engine_registry(&config);
    let rows = engine::status(store.as_ref(), &registry, engine::unix_now())
        .map_err(FfiError::from_anyhow)?;
    let next_due_in_secs = rows
        .iter()
        .filter_map(|row| row.due_in_secs)
        .filter(|secs| *secs >= 0)
        .min();

    Ok(serde_json::json!({
        "jobs": report.jobs,
        "all_ok": report.all_ok(),
        "elapsed_ms": report.elapsed_ms,
        "next_due_in_secs": next_due_in_secs,
    }))
}
