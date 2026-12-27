//! goose / oi-kit 底座（可选 feature `goose`）。
//!
//! 现状：**依赖已落地、编译与「脚本模型 + 工具执行」已在桌面/Android 验证**，
//! 但 `AgentBackend::run` 还没接线——这里先给出一个可注册、可出现在
//! `/api/v1/backends`、但明确拒绝执行的骨架，避免被误当成可用底座。
//!
//! 接线顺序（见 docs/cross-platform-client.md）：
//!   1. 用 `oi-kit-providers` 按配置构造 provider；
//!   2. 用 `oi-kit-agent` 的 `StateMachine`（`InferenceRunner` + 工具 Operation）跑一轮；
//!   3. 把 `AgentEvent` 写成 `run_dir/events.jsonl`（`ActivityStreamer` 的格式）；
//!   4. 回填 `AgentOutput`：summary / usage / model / session_id；
//!   5. `AgentRequest::cancel` 映射到 `CancellationToken`。
//!
//! 配置暂走环境变量（`RU41_GOOSE_MODEL` / `RU41_GOOSE_PROVIDER`），
//! `[agent.goose]` 配置段要和插件 ABI（layout stamp）一起在完整链发版时再加。

pub use oi_kit_agent as oi_kit_agent_crate;
pub use oi_kit_provider_types as oi_kit_provider_types_crate;
pub use oi_kit_providers as oi_kit_providers_crate;

use crate::domain::RunContract;
use crate::ports::agent::{AgentBackend, AgentOutput, AgentRequest, BackendDescriptor};
use anyhow::{Result, bail};
use std::{future::Future, pin::Pin};

#[derive(Clone, Debug, Default)]
pub struct GooseOptions {
    /// 供应方 id（Anthropic / OpenAI / openai-compatible …），缺省由实现决定。
    pub provider: Option<String>,
    /// 模型 id；没有它就视为未启用。
    pub model: Option<String>,
}

pub struct GooseAgent {
    pub options: GooseOptions,
}

impl GooseAgent {
    /// 只有显式给了模型才注册：避免空壳后端出现在生产 `/backends` 里被误选。
    pub fn from_env() -> Option<Self> {
        let model = std::env::var("RU41_GOOSE_MODEL").ok()?.trim().to_owned();
        if model.is_empty() {
            return None;
        }
        let provider = std::env::var("RU41_GOOSE_PROVIDER")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        Some(Self {
            options: GooseOptions {
                provider,
                model: Some(model),
            },
        })
    }
}

impl AgentBackend for GooseAgent {
    fn descriptor(&self) -> BackendDescriptor {
        BackendDescriptor {
            id: "goose".into(),
            model: self.options.model.clone(),
            contracts: vec![RunContract::AnalysisV1],
            // 引擎具备持久化会话能力，但接线完成前不对外承诺。
            supports_resume: false,
            supports_access_modes: false,
            access_modes: Vec::new(),
            plan_is_sandboxed: false,
            models: Vec::new(),
        }
    }

    fn run(
        &self,
        _request: AgentRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AgentOutput>> + Send + '_>> {
        Box::pin(async move {
            bail!(
                "goose 底座已编入但尚未接线（feature = goose）：AgentBackend::run 待实现，当前请继续使用 pi"
            )
        })
    }
}
