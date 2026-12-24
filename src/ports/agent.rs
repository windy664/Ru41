use crate::domain::{AgentResult, RunContract};
use anyhow::{Result, ensure};
use serde::Serialize;
use std::{collections::BTreeMap, future::Future, path::PathBuf, pin::Pin, sync::Arc};

/// 底座自己声明的任务级访问选项（原生控制点，不做跨底座统一抽象）。
#[derive(Clone, Debug, Serialize, schemars::JsonSchema)]
pub struct AccessModeOption {
    /// 稳定 id，前端用于回传/记忆。
    pub id: String,
    /// 人类可读标签。
    pub label: String,
    /// 原生控制点说明，如 `sandbox=read-only`。
    pub native: String,
}

#[derive(Clone, Debug, Serialize, schemars::JsonSchema)]
pub struct BackendDescriptor {
    /// 稳定的路由键，与底座内部选用的模型无关。
    pub id: String,
    pub model: Option<String>,
    pub contracts: Vec<RunContract>,
    /// 仅声明适配器支持的能力，不代表底层提供方的全部能力。
    pub supports_resume: bool,
    /// 是否声明了按任务切换的权限/沙箱控制点。
    ///
    /// `true` 时前端才显示权限菜单；具体控制点由底座原生能力决定，
    /// 不做跨底座统一抽象。当前 Codex 声明 sandbox，pi 尚未声明。
    #[serde(default)]
    pub supports_access_modes: bool,
    /// 底座声明的原生访问选项；空数组表示不显示菜单。
    #[serde(default)]
    pub access_modes: Vec<AccessModeOption>,
    /// `read_only` 是否是 OS 沙箱级隔离；pi 为 false（只是工具白名单）。
    #[serde(default)]
    pub plan_is_sandboxed: bool,
    /// 该底座可选的模型 id（`供应方/模型` 或裸模型）；空数组表示不可选。
    #[serde(default)]
    pub models: Vec<String>,
}

pub struct AgentRequest {
    pub context: Option<RunContext>,
    pub prompt: String,
    pub run_dir: PathBuf,
    pub contract: RunContract,
    /// 任务级访问模式（后端原生 id，如 Codex 的 read_only/workspace_write/full_access）。
    pub access_mode: Option<String>,
    /// 任务级模型覆盖（必须是 BackendDescriptor.models 里的 id）。
    pub model: Option<String>,
    /// 协作式取消：worker 在超时/取消/停机时置位，适配器收到后应走底座
    /// 原生的优雅终止（pi 的 abort 命令），而不是等 future 被 drop 后
    /// 由 kill_on_drop 直接 SIGKILL。None 时只能硬杀。
    pub cancel: Option<tokio::sync::watch::Receiver<bool>>,
}

/// 一次 agent 运行的 token 用量，类型与提取逻辑见 [`crate::domain::TokenUsage`]。
pub use crate::domain::TokenUsage;

pub struct AgentOutput {
    pub result: AgentResult,
    /// 不透明的提供方标识；不能跨底座移植。
    pub session_id: Option<String>,
    /// 本次运行消耗的 token 用量；底座未上报时为 None。
    pub usage: Option<TokenUsage>,
    /// 本次运行实际使用的模型（供应方/模型 ID，如 minimax/MiniMax-M3）。
    /// 底座带 fallback 链时这里报实际生效的那一个；未上报时为 None。
    pub model: Option<String>,
}

/// 一个运行时底座，而不仅是文本补全 API。
/// 实现负责把各自协议翻译为请求的契约。
/// 丢弃运行 future 必须停止其持有的工作；外部 API 必须说明
/// 服务端取消的限制。不做自动底座降级。
pub trait AgentBackend: Send + Sync {
    fn descriptor(&self) -> BackendDescriptor;
    fn run(
        &self,
        request: AgentRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AgentOutput>> + Send + '_>>;
}

impl<T: AgentBackend + ?Sized> AgentBackend for Arc<T> {
    fn descriptor(&self) -> BackendDescriptor {
        (**self).descriptor()
    }
    fn run(
        &self,
        request: AgentRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AgentOutput>> + Send + '_>> {
        (**self).run(request)
    }
}

/// 启动时显式装配；不是动态插件加载器。
#[derive(Default)]
pub struct BackendRegistry {
    backends: BTreeMap<String, Arc<dyn AgentBackend>>,
    pub skills: Vec<crate::skills::SkillPackage>,
}
impl BackendRegistry {
    pub fn register(&mut self, backend: impl AgentBackend + 'static) -> Result<()> {
        let descriptor = backend.descriptor();
        ensure!(!descriptor.id.trim().is_empty(), "backend ID is required");
        ensure!(
            !descriptor.contracts.is_empty(),
            "backend must declare a supported contract"
        );
        ensure!(
            !self.backends.contains_key(&descriptor.id),
            "duplicate backend ID: {}",
            descriptor.id
        );
        self.backends.insert(descriptor.id, Arc::new(backend));
        Ok(())
    }
    pub fn get(&self, id: &str) -> Result<Arc<dyn AgentBackend>> {
        self.backends
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("backend is not registered: {id}"))
    }
    pub fn descriptors(&self) -> Vec<BackendDescriptor> {
        self.backends.values().map(|b| b.descriptor()).collect()
    }
}

#[derive(Clone)]
pub struct RunContext {
    pub run_id: String,
    /// 所属任务 id；交互记录写入 task_id，前端据此归属卡片。
    pub task_id: Option<i64>,
    pub interactions: Arc<dyn crate::ports::interaction::InteractionHandler>,
    pub conversation_id: Option<String>,
    pub resume_session_id: Option<String>,
    pub skills: Vec<crate::skills::SkillPackage>,
    /// 任务的通知路由：交互卡片按它发回会话；None 时交互只在 HTTP/API 可见。
    pub notify: Option<crate::domain::NotifyRoute>,
    /// 运行期存储：steer 泵（把用户插话写进运行中的 pi 进程）等底座侧
    /// 数据通道用；None 时该能力关闭（测试与一次性运行）。
    pub store: Option<Arc<dyn crate::ports::storage::TaskStore>>,
}
