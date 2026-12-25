//! Rust SDK façade：给其他 Rust 程序直接调用的稳定入口。
//!
//! 内部服务（`app::*`）本来就公开，但调用方需要自己拼 `Config` → `StoreOptions`
//! → `open_store` → 各 service 的构造参数。本模块把这层装配收口成
//! [`Ru41`] / [`Ru41Builder`]，并提供常用操作的便利方法。
//!
//! ## 稳定性
//!
//! 这里的公开项是 SDK 面；`app/adapters/bootstrap` 里的其余 `pub` 项仍视为
//! 内部面，可能随实现调整。插件 ABI 的稳定面是 `ru41-plugin-api`，与本模块
//! 独立演进。
//!
//! ## 示例
//!
//! ```no_run
//! use ru41::api::Ru41;
//! use ru41::domain::todo::{TodoInput, TodoPriority};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let ru41 = Ru41::open()?;
//! let item = ru41.add_todo(TodoInput {
//!     title: "写周报".into(),
//!     priority: TodoPriority::Normal,
//!     labels: vec![],
//!     due_at: None,
//!     remind_at: None,
//!     source: None,
//! })?;
//! println!("{}", item.id);
//! # Ok(())
//! # }
//! ```

pub mod error;

pub use error::{ApiError, ApiErrorKind};

use crate::{
    app::{
        calendar_cloud::{
            CalendarCloudOptions, CalendarCloudService, CloudEvent, merge_occurrences,
        },
        chaoxing_group::ChaoxingGroupService,
        interactions::InteractionService,
        knowledge::KnowledgeService,
        messages::MessageService,
        obsidian::{ObsidianSectionExt, ObsidianService},
        schedule::ScheduleService,
        secret::SecretService,
        task::TaskService,
        todo::TodoService,
    },
    bootstrap::{
        assembly,
        config::Config,
        store::{self, StoreOptions},
    },
    domain::{
        EnqueueResult, Task,
        schedule::{EventInput, EventItem, EventOccurrence},
        todo::{TodoInput, TodoItem, TodoOptions, TodoView},
    },
    ports::storage::TaskStore,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// 时间源：SDK 的便利方法用它取 `now`，测试可注入固定时钟。
pub trait Clock: Send + Sync {
    /// Unix 秒。
    fn now(&self) -> i64;
}

/// 系统时钟：与 CLI 的 `util::now()` 同义。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        crate::util::now()
    }
}

/// 固定时钟：测试与可复现脚本用。
#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub i64);

impl Clock for FixedClock {
    fn now(&self) -> i64 {
        self.0
    }
}

/// 已装配的 Ru41 实例：配置、存储与时间源。
///
/// 一个进程只应有一个实例：动态插件加载使用全局注册表（`plugins::LOADED`），
/// 第二次加载会失败。SDK 默认**不**加载插件，需要时显式
/// [`Ru41Builder::load_plugins`]。
pub struct Ru41 {
    config: Config,
    config_path: Option<PathBuf>,
    store: Arc<dyn TaskStore>,
    todo_options: TodoOptions,
    clock: Arc<dyn Clock>,
}

impl Ru41 {
    /// 按 CLI 相同的查找顺序加载配置与默认存储，并加载启用的动态插件。
    pub fn open() -> Result<Self, ApiError> {
        let (config, path) = Config::load(None).map_err(ApiError::config)?;
        Self::builder()
            .config(config)
            .config_path(path)
            .load_plugins(true)
            .build()
    }

    /// 从指定配置文件打开；插件加载规则同 [`Self::open`]。
    pub fn open_at(path: impl AsRef<Path>) -> Result<Self, ApiError> {
        let (config, located) = Config::load(Some(path.as_ref())).map_err(ApiError::config)?;
        Self::builder()
            .config(config)
            .config_path(located)
            .load_plugins(true)
            .build()
    }

    /// 显式装配入口。
    pub fn builder() -> Ru41Builder {
        Ru41Builder::default()
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    pub fn store(&self) -> Arc<dyn TaskStore> {
        self.store.clone()
    }

    pub fn todo_options(&self) -> TodoOptions {
        self.todo_options
    }

    /// 当前时间（Unix 秒），来自注入的 [`Clock`]。
    pub fn now(&self) -> i64 {
        self.clock.now()
    }

    pub fn tasks(&self) -> TaskService {
        TaskService::new(self.store.clone())
    }

    pub fn todos(&self) -> TodoService {
        TodoService::new(self.store.clone(), self.todo_options)
    }

    pub fn events(&self) -> ScheduleService {
        ScheduleService::new(self.store.clone(), self.todo_options)
    }

    /// 学习通云端日程；未配置 chaoxing 凭证/Cookie 时返回 `None`。
    ///
    /// 方法本身是阻塞 HTTP（与 SDK 的同步风格一致），适合 CLI/后台工具；
    /// HTTP 入口请走 `/api/v1/calendar/cloud`（内部 `spawn_blocking`）。
    pub fn calendar_cloud(&self) -> Result<Option<CalendarCloudService>, ApiError> {
        CalendarCloudService::from_config(&self.config, self.todo_options).map_err(ApiError::from)
    }

    /// 云端未来 `days` 天的日程；未配置云端时返回空列表。
    pub fn upcoming_cloud_events(
        &self,
        days: i64,
        limit: usize,
    ) -> Result<Vec<CloudEvent>, ApiError> {
        let Some(service) = self.calendar_cloud()? else {
            return Ok(Vec::new());
        };
        let now = self.now();
        let mut events = service
            .list_range(now, now + days * 86400)
            .map_err(ApiError::from)?;
        events.truncate(limit);
        Ok(events)
    }

    /// 学习通群聊；未配置 chaoxing 凭证/Cookie 时返回 `None`。
    pub fn chaoxing_groups(&self) -> Result<Option<ChaoxingGroupService>, ApiError> {
        ChaoxingGroupService::from_config(&self.config).map_err(ApiError::from)
    }

    /// 统一消息服务（学习通等平台）；按配置注册可用后端。
    pub fn messages(&self) -> Result<MessageService, ApiError> {
        MessageService::from_config(&self.config).map_err(ApiError::from)
    }

    pub fn secrets(&self) -> SecretService {
        SecretService::new(self.store.clone())
    }

    pub fn interactions(&self) -> InteractionService {
        InteractionService {
            store: self.store.clone(),
        }
    }

    /// 知识库服务；未配置 `knowledge.db_path` 时返回 `None`。
    pub fn knowledge(&self) -> Result<Option<Arc<KnowledgeService>>, ApiError> {
        assembly::knowledge_service(&self.config).map_err(ApiError::from)
    }

    /// Obsidian 同步服务；未配置 `[obsidian]` 时返回 `None`。
    pub fn obsidian(&self) -> Result<Option<ObsidianService>, ApiError> {
        if !self.config.obsidian.is_ready() {
            return Ok(None);
        }
        let route = assembly::source_notify(&self.config, self.config.obsidian.notify)
            .map_err(ApiError::from)?;
        let notifier = match &route {
            Some(route) => Some(
                assembly::default_notifier(&self.config, &route.channel).map_err(ApiError::from)?,
            ),
            None => None,
        };
        let resolved = self
            .config
            .obsidian
            .resolved_with_provider(route, &self.config.agent)
            .map_err(ApiError::from)?;
        let mut service = ObsidianService::new(
            self.store.clone(),
            assembly::vault_client(&resolved),
            notifier,
            resolved,
        );
        if let Ok(Some(knowledge)) = assembly::knowledge_service(&self.config) {
            service = service.with_knowledge(knowledge);
        }
        service = service.with_local_offset(self.todo_options.offset_seconds);
        service = service.with_cloud(
            CalendarCloudOptions::from_config(&self.config, self.todo_options)
                .ok()
                .flatten(),
        );
        Ok(Some(service))
    }
}

/// 常用操作的便利方法：自动带上注入的时钟。
impl Ru41 {
    pub fn add_todo(&self, input: TodoInput) -> Result<TodoItem, ApiError> {
        self.todos().add(input, self.now()).map_err(ApiError::from)
    }

    pub fn list_todos(&self, view: TodoView, limit: usize) -> Result<Vec<TodoItem>, ApiError> {
        self.todos()
            .list(view, self.now(), limit)
            .map_err(ApiError::from)
    }

    pub fn add_event(&self, input: EventInput) -> Result<EventItem, ApiError> {
        let now = self.now();
        let item = self.events().add(input, now).map_err(ApiError::from)?;
        // 学习通是规范的日程来源；本地缓存先落盘，云端失败由镜像重试。
        if let Ok(Some(options)) =
            CalendarCloudOptions::from_config(&self.config, self.todo_options)
            && let Err(error) = options.service().push_event(&item, now)
        {
            eprintln!("[calendar] 学习通日程写入失败（等镜像重试）: {error:#}");
        }
        Ok(item)
    }

    pub fn upcoming_events(
        &self,
        days: i64,
        limit: usize,
    ) -> Result<Vec<EventOccurrence>, ApiError> {
        let now = self.now();
        let mut items = self
            .events()
            .upcoming(now, days, limit)
            .map_err(ApiError::from)?;
        if let Ok(Some(options)) =
            CalendarCloudOptions::from_config(&self.config, self.todo_options)
        {
            match options
                .service()
                .occurrences_between(now, now + days * 86_400)
            {
                Ok(remote) => {
                    crate::app::calendar_cloud::cache_cloud_occurrences(
                        &self.store,
                        &remote,
                        self.todo_options.offset_seconds,
                        now,
                    );
                    items = merge_occurrences(items, remote);
                }
                Err(error) => eprintln!("[calendar] 读取学习通日程失败，回退本地缓存: {error:#}"),
            }
        }
        items.truncate(limit);
        Ok(items)
    }

    pub fn enqueue_task(&self, request_key: &str, prompt: &str) -> Result<EnqueueResult, ApiError> {
        let mut service = self.tasks();
        service
            .enqueue_for(request_key, prompt, self.config.agent.default_backend())
            .map_err(ApiError::from)
    }

    pub fn list_tasks(&self, limit: u32) -> Result<Vec<Task>, ApiError> {
        self.tasks().list(limit).map_err(ApiError::from)
    }
}

/// 装配器：显式注入配置、存储、时钟与插件加载策略。
///
/// 未设置 `store` 时按 `config.store` 打开存储（SQLite/Postgres）。
/// `load_plugins` 默认关闭，避免库调用方在不知情时触发全局 `.so` 加载。
#[derive(Default)]
pub struct Ru41Builder {
    config: Option<Config>,
    config_path: Option<PathBuf>,
    store: Option<Arc<dyn TaskStore>>,
    todo_options: Option<TodoOptions>,
    clock: Option<Arc<dyn Clock>>,
    load_plugins: bool,
    warn_unknown_source_keys: bool,
}

impl Ru41Builder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn config(mut self, config: Config) -> Self {
        self.config = Some(config);
        self
    }

    pub fn config_path(mut self, path: Option<PathBuf>) -> Self {
        self.config_path = path;
        self
    }

    /// 直接注入存储；不设时按配置自动打开。
    pub fn store(mut self, store: Arc<dyn TaskStore>) -> Self {
        self.store = Some(store);
        self
    }

    /// 覆盖待办/日程的时区与窗口设置；缺省取 `config.todo.options()`。
    pub fn todo_options(mut self, options: TodoOptions) -> Self {
        self.todo_options = Some(options);
        self
    }

    pub fn clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// 加载 `[plugins].dir` 下的动态插件（全局只能加载一次）。
    pub fn load_plugins(mut self, enabled: bool) -> Self {
        self.load_plugins = enabled;
        self
    }

    /// 加载插件后顺手做 `[sources]` 未知键告警（CLI 行为）。
    pub fn warn_unknown_source_keys(mut self, enabled: bool) -> Self {
        self.warn_unknown_source_keys = enabled;
        self
    }

    pub fn build(self) -> Result<Ru41, ApiError> {
        let config = self.config.unwrap_or_default();
        let todo_options = match self.todo_options {
            Some(options) => options,
            None => config.todo.options().map_err(ApiError::config)?,
        };
        let store = match self.store {
            Some(store) => store,
            None => {
                let options: StoreOptions = store::resolve(None, None, None, &config);
                store::open_store(&options).map_err(ApiError::store)?
            }
        };
        if self.load_plugins && config.plugins.is_enabled() {
            crate::plugins::load_all(&config.plugins.dir_or_default()).map_err(ApiError::store)?;
        }
        if self.warn_unknown_source_keys {
            crate::bootstrap::config::warn_unknown_source_keys(&config.sources);
        }
        Ok(Ru41 {
            config,
            config_path: self.config_path,
            store,
            todo_options,
            clock: self.clock.unwrap_or_else(|| Arc::new(SystemClock)),
        })
    }
}
