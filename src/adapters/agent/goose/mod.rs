//! goose / oi-kit 底座（feature `goose`，默认启用）。
//!
//! 一轮运行的装配：
//! `SystemPrompt` + 可选工具 Operation + `InferenceRunner`
//! → `StateMachine` → 会话/效果 → `AgentOutput`。
//!
//! 供应方复用 `[agent.pi]` 的端点配置（base_url / api / api_key_env / model），
//! 换底座不需要再配一套凭证。
//!
//! 事件写 `run_dir/events.jsonl`，格式对齐 `runtime::activity`：
//! - assistant 文本 → `item.completed` / `agent_message`
//! - 工具请求 → `item.completed` / `function_call`
//! - 用量 → `usage`

use crate::domain::records::Interaction;
use crate::domain::{AgentResult, RunContract, TokenUsage};
use crate::ports::agent::{
    AccessModeOption, AgentBackend, AgentOutput, AgentRequest, BackendDescriptor,
};
use crate::ports::interaction::InteractionHandler;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use oi_kit_agent::{
    events::AgentEvent,
    inference::{InferenceEffect, InferenceRunner},
    machine::{EffectHandler, MachineSession, SessionLoader, StateMachine, Step},
    operation::{Emitter, MachineEffect, Operation},
    tool::{ToolOperation, ToolProvider},
    tool_approval::{ApprovalDecision, ToolApproval, ToolApprovalOperation},
};
use oi_kit_provider_types::{
    base::Provider,
    conversation::{
        Conversation,
        message::{Message, MessageContent, ToolRequest},
        token_usage::ProviderUsage,
    },
    model::ModelConfig,
};
use oi_kit_providers::{
    anthropic::{ANTHROPIC_API_VERSION, AnthropicProviderBuilder},
    api_client::{ApiClient, AuthMethod},
    openai_compatible::OpenAiCompatibleProvider,
};
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, ErrorData, Role, Tool};
use serde_json::json;
use std::{
    collections::BTreeMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::mpsc};
use tokio_util::sync::CancellationToken;

const SYSTEM_PROMPT: &str =
    "你是 Ru41 的助手。直接完成用户请求；最后一条助手消息就是交付给用户的完整答案。";

/// Goose 原生的三档模式（不是 OS 沙箱，是工具审批策略）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GooseAccessMode {
    Auto,
    Approve,
    SmartApprove,
}

impl GooseAccessMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "auto" => Some(Self::Auto),
            "approve" => Some(Self::Approve),
            "smart_approve" | "smartapprove" => Some(Self::SmartApprove),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Approve => "approve",
            Self::SmartApprove => "smart_approve",
        }
    }

    pub fn options() -> Vec<AccessModeOption> {
        vec![
            AccessModeOption {
                id: "auto".into(),
                label: "自动".into(),
                native: "GooseMode::Auto".into(),
            },
            AccessModeOption {
                id: "approve".into(),
                label: "全部审批".into(),
                native: "GooseMode::Approve".into(),
            },
            AccessModeOption {
                id: "smart_approve".into(),
                label: "修改审批".into(),
                native: "GooseMode::SmartApprove".into(),
            },
        ]
    }

    fn needs_approval(self, tool: &str) -> bool {
        match self {
            Self::Auto => false,
            Self::Approve => true,
            // SmartApprove：读/网络自动，写入类操作审批（与 Goose 原生语义一致）。
            Self::SmartApprove => matches!(tool, "write" | "edit" | "bash"),
        }
    }
}

/// 构造 Inference 用的模型配置；把 `[agent.pi].max_tokens` 透传成输出上限。
///
/// 默认值只有 4096：推理模型的 thinking 与正文共用这份额度，整理这类长任务
/// 会在思考阶段就用光 → `stopReason=length`、正文 0 字（2026-12-30 生产
/// task 746 实测 `output_tokens` 恰好 4096）。pi 时代踩过同一个坑。
fn model_config_for(wire_model: &str, max_tokens: Option<u64>) -> ModelConfig {
    let mut config = ModelConfig::new(wire_model);
    if let Some(max_tokens) = max_tokens {
        config.max_tokens = Some(i32::try_from(max_tokens).unwrap_or(i32::MAX));
    }
    config
}

#[derive(Clone)]
struct ApprovalContext {
    interactions: Arc<dyn InteractionHandler>,
    run_id: String,
    task_id: Option<i64>,
    notify: Option<crate::domain::NotifyRoute>,
    mode: GooseAccessMode,
}

#[derive(Clone, Debug, Default)]
pub struct GooseProviderOptions {
    pub api: Option<String>,
    pub base_url: Option<String>,
    pub api_key_env: Option<String>,
    /// 网关鉴权关闭时的占位 key；有环境变量时优先环境变量。
    pub api_key_value: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct GooseOptions {
    /// 供应方 id（pi 的 provider 名），用于剥掉模型 id 的供应方前缀。
    pub provider: Option<String>,
    /// 模型 id；没有它就不能运行。
    pub model: Option<String>,
    /// 端点协议：anthropic-messages（默认）/ openai-completions / openai-responses。
    pub api: Option<String>,
    /// 自定义端点；缺省按协议取官方地址。
    pub base_url: Option<String>,
    /// 密钥所在环境变量名；值只在运行时读取。
    pub api_key_env: Option<String>,
    /// 额外供应方（如内嵌 polymas 网关）；模型 id 前缀决定使用哪一个。
    pub providers: BTreeMap<String, GooseProviderOptions>,
    /// 可选模型标签（`供应方/模型`）；空表示只能用默认模型。
    pub models: Vec<String>,
    /// 会话目录（沿用 [agent.pi] 的 session_dir）；None 表示不持久化。
    pub session_dir: Option<PathBuf>,
    /// 单次输出上限（沿用 [agent.pi] max_tokens）。
    pub max_tokens: Option<u64>,
}

pub struct GooseAgent {
    options: GooseOptions,
    /// 测试注入；生产为 None，运行时按 options 构造。
    provider: Option<Arc<dyn Provider>>,
    /// 工具 Operation；生产默认为空（用内置 `HostTools`）。
    tools: Option<Arc<dyn Operation<GooseSession, GooseEffect>>>,
    /// 宿主工具白名单；None = 全部。移动端必须收窄（没有 shell / 可写沙箱）。
    tool_policy: Option<Vec<String>>,
    /// App 数据（待办/日程）的只读入口；None = 不暴露这两个工具。
    app_store: Option<Arc<dyn crate::ports::storage::TaskStore>>,
    todo_options: Option<crate::domain::todo::TodoOptions>,
}

impl GooseAgent {
    /// 复用 `[agent.pi]` 的供应方配置；换底座不需要新凭证。
    pub fn from_pi(pi: &crate::bootstrap::config::PiSection) -> Self {
        Self {
            options: GooseOptions {
                provider: pi.provider.clone(),
                model: pi.model.clone(),
                api: pi.api.clone(),
                base_url: pi.base_url.clone(),
                api_key_env: pi.api_key_env.clone(),
                providers: BTreeMap::new(),
                models: Vec::new(),
                session_dir: if pi.session.unwrap_or(false) {
                    pi.session_dir.clone()
                } else {
                    None
                },
                max_tokens: pi.max_tokens,
            },
            provider: None,
            tools: None,
            tool_policy: None,
            app_store: None,
            todo_options: None,
        }
    }

    /// 挂一个额外供应方（内嵌 gemini/polymas 网关）并暴露其模型清单。
    ///
    /// 不覆盖显式主模型：`[agent.pi]` 有 model 时继续直连；网关模型只出现在
    /// `/backends[].models` 里，任务可用 `model` 覆盖选择。
    pub fn with_gateway(
        mut self,
        provider_id: &str,
        provider: GooseProviderOptions,
        models: &[String],
        default_model: &str,
    ) -> Self {
        self.options
            .providers
            .insert(provider_id.to_owned(), provider);
        if let Some(primary) = self.options.model.clone()
            && !primary.is_empty()
            && !self.options.models.contains(&primary)
        {
            self.options.models.push(primary);
        }
        for id in models {
            let label = format!("{provider_id}/{id}");
            if !self.options.models.contains(&label) {
                self.options.models.push(label);
            }
        }
        if models.is_empty() {
            let label = format!("{provider_id}/{default_model}");
            if !self.options.models.contains(&label) {
                self.options.models.push(label);
            }
        }
        if self
            .options
            .model
            .as_deref()
            .is_none_or(|m| m.trim().is_empty())
        {
            self.options.model = Some(format!("{provider_id}/{default_model}"));
        }
        self
    }

    /// 测试/嵌入：直接注入 provider。
    pub fn with_provider(options: GooseOptions, provider: Arc<dyn Provider>) -> Self {
        Self {
            options,
            provider: Some(provider),
            tools: None,
            tool_policy: None,
            app_store: None,
            todo_options: None,
        }
    }

    /// 暴露只读的 App 数据工具（`app_todos` / `app_calendar`）。
    ///
    /// 工具只读：写操作仍走 App 自己的服务与审批，模型不能绕过界面直接改数据。
    pub fn with_app_data(
        mut self,
        store: Arc<dyn crate::ports::storage::TaskStore>,
        todo_options: crate::domain::todo::TodoOptions,
    ) -> Self {
        self.app_store = Some(store);
        self.todo_options = Some(todo_options);
        self
    }

    /// 宿主工具白名单（移动端：`read`/`web_fetch`，不含 `bash`/`write`/`edit`）。
    pub fn with_tool_policy(mut self, allowed: Vec<String>) -> Self {
        self.tool_policy = Some(allowed);
        self
    }

    /// 从 `RU41_GOOSE_TOOLS`（逗号分隔）读白名单；未设置 = 全部。
    pub fn with_tool_policy_from_env(self) -> Self {
        match std::env::var("RU41_GOOSE_TOOLS") {
            Ok(raw) if !raw.trim().is_empty() => {
                let allowed: Vec<String> = raw
                    .split(',')
                    .map(|name| name.trim().to_owned())
                    .filter(|name| !name.is_empty())
                    .collect();
                self.with_tool_policy(allowed)
            }
            _ => self,
        }
    }

    pub fn with_tools(mut self, tools: Arc<dyn Operation<GooseSession, GooseEffect>>) -> Self {
        self.tools = Some(tools);
        self
    }

    fn build_provider_for(&self, provider_id: Option<&str>) -> Result<Arc<dyn Provider>> {
        if let Some(provider) = &self.provider {
            return Ok(provider.clone());
        }
        let extra = provider_id.and_then(|id| self.options.providers.get(id));
        let key_env = extra
            .and_then(|p| p.api_key_env.as_deref())
            .or(self.options.api_key_env.as_deref())
            .context("goose 需要 api_key_env（沿用 [agent.pi] 的配置）")?;
        let key = extra
            .and_then(|p| p.api_key_value.clone())
            .or_else(|| std::env::var(key_env).ok())
            .with_context(|| format!("goose 需要环境变量 {key_env}（沿用 [agent.pi] 的密钥）"))?;
        let api = extra
            .and_then(|p| p.api.as_deref())
            .or(self.options.api.as_deref())
            .unwrap_or("anthropic-messages");
        match api {
            "openai-completions" | "openai-responses" => {
                let base = extra
                    .and_then(|p| p.base_url.clone())
                    .or_else(|| self.options.base_url.clone())
                    .unwrap_or_else(|| "https://api.openai.com/v1".into());
                let client = ApiClient::new_with_tls(base, AuthMethod::BearerToken(key), None)?;
                Ok(Arc::new(OpenAiCompatibleProvider::new(
                    "openai-compatible".into(),
                    client,
                    String::new(),
                )))
            }
            _ => {
                let host = extra
                    .and_then(|p| p.base_url.clone())
                    .or_else(|| self.options.base_url.clone())
                    .unwrap_or_else(|| "https://api.anthropic.com".into());
                let client = ApiClient::with_timeout_and_tls(
                    host,
                    AuthMethod::ApiKey {
                        header_name: "x-api-key".into(),
                        key,
                    },
                    Duration::from_secs(600),
                    None,
                )?
                .with_header("anthropic-version", ANTHROPIC_API_VERSION)?;
                Ok(Arc::new(AnthropicProviderBuilder::new(client).build()))
            }
        }
    }
}

impl AgentBackend for GooseAgent {
    fn descriptor(&self) -> BackendDescriptor {
        BackendDescriptor {
            id: "goose".into(),
            model: self.options.model.clone(),
            contracts: vec![RunContract::AnalysisV1],
            supports_resume: self.options.session_dir.is_some(),
            supports_access_modes: true,
            access_modes: GooseAccessMode::options(),
            plan_is_sandboxed: false,
            models: self.options.models.clone(),
        }
    }

    fn run(
        &self,
        request: AgentRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AgentOutput>> + Send + '_>> {
        Box::pin(async move { self.run_inner(request).await })
    }
}

impl GooseAgent {
    async fn run_inner(&self, request: AgentRequest) -> Result<AgentOutput> {
        ensure!(
            request.contract == RunContract::AnalysisV1,
            "goose 只支持 analysis_v1"
        );
        let requested_model = request
            .model
            .clone()
            .filter(|model| !model.trim().is_empty())
            .filter(|model| {
                self.options.models.is_empty() || self.options.models.iter().any(|m| m == model)
            });
        let model = requested_model
            .or_else(|| self.options.model.clone())
            .context("goose 未配置模型（[agent.pi] model）")?;
        let access_mode = match request.access_mode.as_deref() {
            Some(mode) => GooseAccessMode::parse(mode)
                .with_context(|| format!("goose 不认识的访问模式: {mode}"))?,
            None => GooseAccessMode::Auto,
        };
        let approval = request.context.as_ref().map(|context| ApprovalContext {
            interactions: context.interactions.clone(),
            run_id: context.run_id.clone(),
            task_id: context.task_id,
            notify: context.notify.clone(),
            mode: access_mode,
        });
        let provider_id = model
            .split_once('/')
            .map(|(provider, _)| provider)
            .map(str::to_owned)
            .or_else(|| self.options.provider.clone());
        let provider = self.build_provider_for(provider_id.as_deref())?;
        let skills = request
            .context
            .as_ref()
            .map(|context| context.skills.clone())
            .unwrap_or_default();
        crate::skills::materialize(&request.run_dir, &skills)?;
        let system_prompt = format!(
            "{SYSTEM_PROMPT}\n\n{}",
            compact_skills_index(&skills, &request.prompt)
        );
        let wire_model = wire_model(&model, provider_id.as_deref()).to_string();
        let session_id = session_id_for(
            &self.options,
            request
                .context
                .as_ref()
                .and_then(|context| context.conversation_id.as_deref()),
            request
                .context
                .as_ref()
                .and_then(|context| context.resume_session_id.as_deref()),
        );
        let mut conversation = match (&self.options.session_dir, &session_id) {
            (Some(dir), Some(id)) => load_session(dir, id).await?,
            _ => Conversation::new_unvalidated(Vec::<Message>::new()),
        };
        conversation.push(Message::user().with_text(request.prompt));

        tokio::fs::create_dir_all(&request.run_dir).await?;
        let events_file = tokio::fs::File::create(request.run_dir.join("events.jsonl")).await?;
        let (tx, rx) = mpsc::unbounded_channel();
        let writer = tokio::spawn(write_events(rx, events_file));

        let cancel = CancellationToken::new();
        if let Some(mut host_cancel) = request.cancel.clone() {
            if *host_cancel.borrow() {
                cancel.cancel();
            } else {
                let token = cancel.clone();
                tokio::spawn(async move {
                    let _ = host_cancel.changed().await;
                    token.cancel();
                });
            }
        }

        let runtime = GooseRuntime {
            conversation: Mutex::new(conversation),
            usage: Mutex::new(None),
            run_dir: request.run_dir.clone(),
            approval: approval.clone(),
        };

        let mut steps: Vec<Step<GooseSession, GooseEffect>> =
            vec![Step::Operation(Arc::new(SystemPrompt(system_prompt)))];
        if access_mode != GooseAccessMode::Auto {
            steps.push(Step::Operation(Arc::new(ToolApprovalOperation::new(
                Arc::new(NativeApproval) as Arc<dyn ToolApproval<GooseSession>>,
            ))));
        }
        let tools: Arc<dyn Operation<GooseSession, GooseEffect>> = match &self.tools {
            Some(tools) => tools.clone(),
            None => {
                let mut host = HostTools::new(self.tool_policy.clone());
                if let (Some(store), Some(options)) = (self.app_store.clone(), self.todo_options) {
                    host = host.with_app_data(store, options);
                }
                Arc::new(ToolOperation::new().with_provider(Arc::new(host)))
            }
        };
        steps.push(Step::Operation(tools));
        let model_config = model_config_for(&wire_model, self.options.max_tokens);
        steps.push(Step::Inference(Arc::new(InferenceRunner::<
            GooseSession,
            GooseEffect,
        >::new(
            provider, model_config
        ))));
        let machine = StateMachine::new(steps, cancel.clone());
        let emit = Emitter::new(tx.clone(), cancel.clone());
        let outcome = machine.run(&runtime, "goose-run", &emit).await;
        drop(emit);
        drop(tx);
        let _ = writer.await;

        let session = outcome?;
        if cancel.is_cancelled() {
            bail!("goose 运行已取消");
        }
        if oi_kit_agent::operation::trailing_error(&session.conversation).is_some() {
            let detail = conversation_error(&session.conversation)
                .unwrap_or_else(|| "unknown provider error".into());
            eprintln!("[goose] provider error: {detail}");
            bail!("goose provider 返回错误: {detail}");
        }
        let summary = final_text(&session.conversation)
            .context("goose 没有返回任何文本（模型可能只调用了工具或返回空消息）")?;

        let provider_usage = runtime.usage.lock().unwrap().clone();
        let model_used = provider_usage
            .as_ref()
            .map(|usage| usage.model.clone())
            .unwrap_or_else(|| wire_model.clone());
        let usage = provider_usage.as_ref().map(to_token_usage);
        if let (Some(dir), Some(id)) = (&self.options.session_dir, &session_id) {
            save_session(dir, id, &session.conversation).await?;
        }

        Ok(AgentOutput {
            result: AgentResult {
                summary,
                media: Vec::new(),
            },
            session_id,
            usage,
            model: Some(model_used),
        })
    }
}

pub struct GooseSession {
    conversation: Conversation,
    run_dir: PathBuf,
    approval: Option<ApprovalContext>,
}

impl MachineSession for GooseSession {
    fn id(&self) -> &str {
        "goose-run"
    }

    fn conversation(&self) -> Option<&Conversation> {
        Some(&self.conversation)
    }
}

pub enum GooseEffect {
    Message(Message),
    Usage(Box<ProviderUsage>),
}

impl From<Message> for GooseEffect {
    fn from(message: Message) -> Self {
        GooseEffect::Message(message)
    }
}

impl InferenceEffect for GooseEffect {
    fn record_usage(usage: ProviderUsage) -> Self {
        GooseEffect::Usage(Box::new(usage))
    }
}

impl MachineEffect for GooseEffect {
    fn ensure_message_ids(&mut self) {}
}

struct GooseRuntime {
    conversation: Mutex<Conversation>,
    usage: Mutex<Option<ProviderUsage>>,
    run_dir: PathBuf,
    approval: Option<ApprovalContext>,
}

/// Goose 原生 `ToolApprovalOperation` 的策略实现：Auto 不启用该 operation，
/// Approve 全部工具审批，SmartApprove 只审批写/改/执行类工具。
struct NativeApproval;

#[async_trait]
impl ToolApproval<GooseSession> for NativeApproval {
    async fn check(
        &self,
        session: &GooseSession,
        _conversation: &Conversation,
        requests: &[&ToolRequest],
    ) -> Result<Vec<ApprovalDecision>> {
        let Some(context) = session.approval.as_ref() else {
            return Ok(requests
                .iter()
                .map(|_| ApprovalDecision::Deny {
                    reason: "没有可用的审批通道，已拒绝工具调用".into(),
                })
                .collect());
        };
        let mut decisions = Vec::with_capacity(requests.len());
        for request in requests {
            let (tool, arguments): (String, serde_json::Map<String, serde_json::Value>) =
                match request.tool_call.as_ref() {
                    Ok(call) => (
                        call.name.to_string(),
                        call.arguments.clone().unwrap_or_default(),
                    ),
                    Err(_) => ("unknown".to_owned(), serde_json::Map::new()),
                };
            if !context.mode.needs_approval(&tool) {
                decisions.push(ApprovalDecision::Allow);
                continue;
            }
            let interaction = Interaction {
                id: format!("{}-{}", context.run_id, rand::random::<u64>()),
                run_id: context.run_id.clone(),
                task_id: context.task_id,
                request_id: json!(request.id),
                method: "goose/approval".into(),
                detail: json!({
                    "mode": context.mode.as_str(),
                    "tool": tool,
                    "arguments": arguments,
                }),
                summary: Some(format!("Goose 请求执行工具 `{tool}`")),
                options: vec![
                    json!({"label": "本次允许", "decision": "allow"}),
                    json!({"label": "拒绝", "decision": "deny"}),
                ],
                expires_at: crate::runtime::worker::now() + 300,
                status: "pending".into(),
                response: None,
                notify: context.notify.clone(),
                dismiss_response: Some(json!({"decision": "deny"})),
                notified: false,
            };
            match context.interactions.request(interaction).await {
                Ok(answer) if answer.get("decision").and_then(|v| v.as_str()) == Some("allow") => {
                    decisions.push(ApprovalDecision::Allow);
                }
                Ok(_) => decisions.push(ApprovalDecision::Deny {
                    reason: "用户拒绝了这次工具调用或审批超时".into(),
                }),
                Err(error) => decisions.push(ApprovalDecision::Deny {
                    reason: format!("审批通道失败：{error:#}"),
                }),
            }
        }
        Ok(decisions)
    }
}

#[async_trait]
impl SessionLoader<GooseSession> for GooseRuntime {
    async fn load(&self, _session_id: &str) -> Result<GooseSession> {
        Ok(GooseSession {
            conversation: self.conversation.lock().unwrap().clone(),
            run_dir: self.run_dir.clone(),
            approval: self.approval.clone(),
        })
    }
}

#[async_trait]
impl EffectHandler<GooseSession, GooseEffect> for GooseRuntime {
    async fn apply_effects(
        &self,
        _session: &GooseSession,
        effects: &mut [GooseEffect],
        emit: &Emitter,
    ) -> Result<()> {
        let mut conversation = self.conversation.lock().unwrap();
        for effect in effects {
            match effect {
                GooseEffect::Message(message) => conversation.push(message.clone()),
                GooseEffect::Usage(usage) => {
                    *self.usage.lock().unwrap() = Some((**usage).clone());
                    emit.emit(AgentEvent::Usage((**usage).clone()));
                }
            }
        }
        Ok(())
    }
}

struct SystemPrompt(String);

#[async_trait]
impl Operation<GooseSession, GooseEffect> for SystemPrompt {
    fn name(&self) -> &'static str {
        "system_prompt"
    }

    async fn prompt_parts(
        &self,
        _session: &GooseSession,
        _conversation: &Conversation,
    ) -> Result<Vec<(String, String)>> {
        Ok(vec![("system".into(), self.0.clone())])
    }
}

/// 只把与当前请求相关的少量技能列进系统提示。
///
/// 全量索引会把用户请求挤出上下文（Pi 2026-12-25 的教训：索引占 prompt 90%）。
/// 按 2-gram 命中排序，最多 6 条；没有命中就不列，避免干扰。
fn compact_skills_index(skills: &[crate::skills::SkillPackage], prompt: &str) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let prompt = prompt.to_lowercase();
    let mut scored: Vec<(usize, &crate::skills::SkillPackage)> = skills
        .iter()
        .map(|skill| {
            let hay = format!("{}{}", skill.name, skill.description).to_lowercase();
            let chars: Vec<char> = hay.chars().collect();
            let hits = chars
                .windows(2)
                .filter(|pair| {
                    let token: String = pair.iter().collect();
                    !token.trim().is_empty() && prompt.contains(&token)
                })
                .count();
            (hits, skill)
        })
        .filter(|(hits, _)| *hits > 0)
        .collect();
    if scored.is_empty() {
        return String::new();
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
    let mut out = String::from(
        "可用技能（在工作目录 .agents/skills/ 下；需要时先 read 对应 SKILL.md，只读最匹配的一份）：\n",
    );
    for (_, skill) in scored.iter().take(6) {
        let description: String = skill.description.chars().take(60).collect();
        out.push_str(&format!(
            "- {}（.agents/skills/{}/SKILL.md）：{}\n",
            skill.name, skill.name, description
        ));
    }
    out.push('\n');
    out
}

/// 内置宿主工具。`allow` 收窄可用工具（移动端没有 shell / 写权限）；
/// `store` 存在时额外暴露只读的 `app_todos` / `app_calendar`。
#[derive(Default)]
struct HostTools {
    allow: Option<Vec<String>>,
    store: Option<Arc<dyn crate::ports::storage::TaskStore>>,
    todo_options: Option<crate::domain::todo::TodoOptions>,
}

impl HostTools {
    fn new(allow: Option<Vec<String>>) -> Self {
        Self {
            allow,
            store: None,
            todo_options: None,
        }
    }

    fn with_app_data(
        mut self,
        store: Arc<dyn crate::ports::storage::TaskStore>,
        todo_options: crate::domain::todo::TodoOptions,
    ) -> Self {
        self.store = Some(store);
        self.todo_options = Some(todo_options);
        self
    }

    fn allowed(&self, name: &str) -> bool {
        self.allow
            .as_ref()
            .is_none_or(|allow| allow.iter().any(|item| item == name))
    }
}

fn tool_schema(value: serde_json::Value) -> Arc<serde_json::Map<String, serde_json::Value>> {
    Arc::new(serde_json::from_value(value).expect("tool schema must be a JSON object"))
}

fn define_tool(name: &'static str, description: &'static str, schema: serde_json::Value) -> Tool {
    Tool::new(name, description, tool_schema(schema))
}

fn resolve_path(run_dir: &Path, path: &str) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        run_dir.join(path)
    }
}

fn truncate_text(mut text: String, max: usize) -> String {
    if text.len() > max {
        let mut cut = max;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("\n…[truncated]");
    }
    text
}

async fn tool_read(
    session: &GooseSession,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(|value| value.as_str())
        .ok_or("missing path")?;
    let path = resolve_path(&session.run_dir, path);
    let text = tokio::fs::read_to_string(&path)
        .await
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let offset = args
        .get("offset")
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as usize;
    let limit = args
        .get("limit")
        .and_then(|value| value.as_u64())
        .unwrap_or(0) as usize;
    if offset == 0 && limit == 0 {
        return Ok(truncate_text(text, 200_000));
    }
    let start = offset.saturating_sub(1);
    let selected: Vec<&str> = text
        .lines()
        .skip(start)
        .take(if limit == 0 { usize::MAX } else { limit })
        .collect();
    Ok(truncate_text(selected.join("\n"), 200_000))
}

async fn tool_write(
    session: &GooseSession,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(|value| value.as_str())
        .ok_or("missing path")?;
    let content = args
        .get("content")
        .and_then(|value| value.as_str())
        .ok_or("missing content")?;
    let path = resolve_path(&session.run_dir, path);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| format!("{}: {error}", parent.display()))?;
    }
    tokio::fs::write(&path, content)
        .await
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(format!(
        "wrote {} bytes to {}",
        content.len(),
        path.display()
    ))
}

async fn tool_edit(
    session: &GooseSession,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(|value| value.as_str())
        .ok_or("missing path")?;
    let old = args
        .get("old")
        .and_then(|value| value.as_str())
        .ok_or("missing old")?;
    let new = args
        .get("new")
        .and_then(|value| value.as_str())
        .ok_or("missing new")?;
    let path = resolve_path(&session.run_dir, path);
    let text = tokio::fs::read_to_string(&path)
        .await
        .map_err(|error| format!("{}: {error}", path.display()))?;
    match text.matches(old).count() {
        0 => return Err(format!("old text not found in {}", path.display())),
        count if count > 1 => {
            return Err(format!(
                "old text occurs {count} times in {}; provide more context",
                path.display()
            ));
        }
        _ => {}
    }
    tokio::fs::write(&path, text.replacen(old, new, 1))
        .await
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(format!("edited {}", path.display()))
}

async fn tool_bash(
    session: &GooseSession,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    let command = args
        .get("command")
        .and_then(|value| value.as_str())
        .ok_or("missing command")?;
    let timeout = args
        .get("timeout_secs")
        .and_then(|value| value.as_u64())
        .unwrap_or(120)
        .clamp(1, 600);
    #[cfg(windows)]
    let mut child = {
        let mut child = tokio::process::Command::new("cmd");
        child.arg("/C").arg(command);
        child
    };
    #[cfg(not(windows))]
    let mut child = {
        let mut child = tokio::process::Command::new("sh");
        child.arg("-c").arg(command);
        child
    };
    child
        .current_dir(&session.run_dir)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = tokio::time::timeout(Duration::from_secs(timeout), child.output())
        .await
        .map_err(|_| format!("command timed out after {timeout}s"))?
        .map_err(|error| format!("spawn failed: {error}"))?;
    let mut text = format!("exit={}\n", output.status.code().unwrap_or(-1));
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    if !output.stderr.is_empty() {
        text.push_str("\n[stderr]\n");
        text.push_str(&String::from_utf8_lossy(&output.stderr));
    }
    Ok(truncate_text(text, 200_000))
}

/// 只读待办：与 `todos.list` 同一份服务与视图语义。
async fn tool_app_todos(
    tools: &HostTools,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    let store = tools
        .store
        .clone()
        .ok_or("app data unavailable（没有挂 store）")?;
    let options = tools
        .todo_options
        .ok_or("app data unavailable（没有 todo options）")?;
    let view: crate::domain::todo::TodoView =
        match args.get("view").and_then(|value| value.as_str()) {
            Some(raw) => serde_json::from_value(json!(raw)).map_err(|_| {
                format!("unknown view: {raw}（today/recent/long_term/overdue/inbox/all）")
            })?,
            None => crate::domain::todo::TodoView::All,
        };
    let limit = args
        .get("limit")
        .and_then(|value| value.as_u64())
        .unwrap_or(50)
        .clamp(1, 200) as usize;
    let items = crate::app::todo::TodoService::new(store, options)
        .list(view, crate::util::now(), limit)
        .map_err(|error| format!("{error:#}"))?;
    let text = serde_json::to_string(&items).map_err(|error| error.to_string())?;
    Ok(truncate_text(text, 200_000))
}

/// 只读日程：未来 `days` 天内的事件发生。
async fn tool_app_calendar(
    tools: &HostTools,
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    let store = tools
        .store
        .clone()
        .ok_or("app data unavailable（没有挂 store）")?;
    let options = tools
        .todo_options
        .ok_or("app data unavailable（没有 todo options）")?;
    let days = args
        .get("days")
        .and_then(|value| value.as_i64())
        .unwrap_or(7)
        .clamp(1, 31);
    let limit = args
        .get("limit")
        .and_then(|value| value.as_u64())
        .unwrap_or(50)
        .clamp(1, 200) as usize;
    let items = crate::app::schedule::ScheduleService::new(store, options)
        .upcoming(crate::util::now(), days, limit)
        .map_err(|error| format!("{error:#}"))?;
    let text = serde_json::to_string(&items).map_err(|error| error.to_string())?;
    Ok(truncate_text(text, 200_000))
}

async fn tool_web_fetch(
    args: &serde_json::Map<String, serde_json::Value>,
) -> Result<String, String> {
    let url = args
        .get("url")
        .and_then(|value| value.as_str())
        .ok_or("missing url")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| format!("http client: {error}"))?;
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|error| format!("GET {url}: {error}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|error| format!("read {url}: {error}"))?;
    Ok(truncate_text(format!("HTTP {status}\n{body}"), 200_000))
}

#[async_trait]
impl ToolProvider<GooseSession> for HostTools {
    async fn tools(&self, _session: &GooseSession) -> Result<Vec<Tool>> {
        let mut all = vec![
            define_tool(
                "read",
                "读取 UTF-8 文本文件；offset/limit 按行（1-based）。路径相对工作目录或绝对路径。",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "offset": {"type": "integer", "minimum": 1},
                        "limit": {"type": "integer", "minimum": 1}
                    },
                    "required": ["path"]
                }),
            ),
            define_tool(
                "write",
                "写入文件（覆盖），自动创建父目录。",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "content": {"type": "string"}
                    },
                    "required": ["path", "content"]
                }),
            ),
            define_tool(
                "edit",
                "把文件里唯一的 old 文本替换成 new；old 必须恰好出现一次。",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "old": {"type": "string"},
                        "new": {"type": "string"}
                    },
                    "required": ["path", "old", "new"]
                }),
            ),
            define_tool(
                "bash",
                "在工作目录执行 shell 命令（sh -c），返回 exit/stdout/stderr。",
                json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string"},
                        "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 600}
                    },
                    "required": ["command"]
                }),
            ),
            define_tool(
                "web_fetch",
                "GET 一个 URL，返回状态码与文本（截断到 200KB）。",
                json!({
                    "type": "object",
                    "properties": {"url": {"type": "string"}},
                    "required": ["url"]
                }),
            ),
        ];
        if self.store.is_some() {
            all.push(define_tool(
                "app_todos",
                "只读查询本机待办。view: today/recent/long_term/overdue/inbox/all（默认 all）；limit 默认 50。",
                json!({
                    "type": "object",
                    "properties": {
                        "view": {"type": "string"},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 200}
                    }
                }),
            ));
            all.push(define_tool(
                "app_calendar",
                "只读查询未来日程。days 默认 7（最多 31）；limit 默认 50。",
                json!({
                    "type": "object",
                    "properties": {
                        "days": {"type": "integer", "minimum": 1, "maximum": 31},
                        "limit": {"type": "integer", "minimum": 1, "maximum": 200}
                    }
                }),
            ));
        }
        Ok(all
            .into_iter()
            .filter(|tool| self.allowed(tool.name.as_ref()))
            .collect())
    }

    async fn call(
        &self,
        session: &GooseSession,
        _request_id: &str,
        call: CallToolRequestParams,
        _emit: &Emitter,
    ) -> Result<CallToolResult, ErrorData> {
        let args = call.arguments.unwrap_or_default();
        let result = match call.name.to_string().as_str() {
            "read" => tool_read(session, &args).await,
            "write" => tool_write(session, &args).await,
            "edit" => tool_edit(session, &args).await,
            "bash" => tool_bash(session, &args).await,
            "web_fetch" => tool_web_fetch(&args).await,
            "app_todos" => tool_app_todos(self, &args).await,
            "app_calendar" => tool_app_calendar(self, &args).await,
            other => Err(format!("unknown tool: {other}")),
        };
        Ok(match result {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error)]),
        })
    }
}

fn fnv1a(value: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// 会话 id：优先沿用宿主存回的 goose id；否则按会话键派生一个稳定 id。
fn session_id_for(
    options: &GooseOptions,
    conversation_id: Option<&str>,
    resume_session_id: Option<&str>,
) -> Option<String> {
    options.session_dir.as_ref()?;
    if let Some(id) = resume_session_id
        && id.starts_with("goose-")
        && id.len() <= 80
    {
        return Some(id.to_string());
    }
    conversation_id.map(|id| format!("goose-{:016x}", fnv1a(id)))
}

async fn load_session(dir: &Path, id: &str) -> Result<Conversation> {
    let path = dir.join("goose").join(format!("{id}.json"));
    match tokio::fs::read(&path).await {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(conversation) => Ok(conversation),
            Err(error) => {
                eprintln!("[goose] 会话 {id} 解析失败，开新会话: {error}");
                Ok(Conversation::new_unvalidated(Vec::<Message>::new()))
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(Conversation::new_unvalidated(Vec::<Message>::new()))
        }
        Err(error) => Err(error.into()),
    }
}

async fn save_session(dir: &Path, id: &str, conversation: &Conversation) -> Result<()> {
    let dir = dir.join("goose");
    tokio::fs::create_dir_all(&dir).await?;
    let path = dir.join(format!("{id}.json"));
    let tmp = dir.join(format!("{id}.json.tmp"));
    tokio::fs::write(&tmp, serde_json::to_vec(conversation)?).await?;
    tokio::fs::rename(&tmp, &path).await?;
    Ok(())
}

fn wire_model<'a>(model: &'a str, provider: Option<&str>) -> &'a str {
    match provider {
        Some(provider) => model.strip_prefix(&format!("{provider}/")).unwrap_or(model),
        None => model,
    }
}

fn conversation_error(conversation: &Conversation) -> Option<String> {
    conversation.messages().iter().rev().find_map(|message| {
        message.content.iter().find_map(|content| match content {
            MessageContent::Error(error) => Some(error.message.clone()),
            _ => None,
        })
    })
}

fn final_text(conversation: &Conversation) -> Option<String> {
    let message = conversation.messages().iter().rev().find(|message| {
        message.role == Role::Assistant
            && message
                .content
                .iter()
                .any(|content| matches!(content, MessageContent::Text(_)))
            && !message
                .content
                .iter()
                .any(|content| matches!(content, MessageContent::ToolRequest(_)))
    })?;
    let text = message
        .content
        .iter()
        .filter_map(|content| match content {
            MessageContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("");
    (!text.trim().is_empty()).then_some(text)
}

fn to_token_usage(usage: &ProviderUsage) -> TokenUsage {
    let input = usage.usage.input_tokens.unwrap_or(0).max(0) as u64;
    let cached = usage.usage.cache_read_input_tokens.unwrap_or(0).max(0) as u64;
    let output = usage.usage.output_tokens.unwrap_or(0).max(0) as u64;
    let total = usage
        .usage
        .total_tokens
        .map(|value| value.max(0) as u64)
        .unwrap_or(input.saturating_add(output));
    TokenUsage {
        input_tokens: input.saturating_sub(cached),
        cached_input_tokens: cached,
        output_tokens: output,
        total_tokens: total,
    }
}

async fn write_events(mut rx: mpsc::UnboundedReceiver<AgentEvent>, mut file: tokio::fs::File) {
    while let Some(event) = rx.recv().await {
        let mut lines = Vec::new();
        match event {
            AgentEvent::Message(message) => {
                for content in &message.content {
                    match content {
                        MessageContent::Text(text) if !text.text.trim().is_empty() => {
                            lines.push(json!({
                                "type": "item.completed",
                                "item": {"type": "agent_message", "text": text.text}
                            }));
                        }
                        MessageContent::Thinking(thinking)
                            if !thinking.thinking.trim().is_empty() =>
                        {
                            // 与 Codex 的 reasoning item 同构，ActivityStreamer 会把它
                            // 映射成 run.thinking（RU41_STREAM_THINKING=1 时下发）。
                            lines.push(json!({
                                "type": "item.completed",
                                "item": {
                                    "type": "reasoning",
                                    "summary": thinking.thinking
                                }
                            }));
                        }
                        MessageContent::Error(error) => lines.push(json!({
                            "type": "error",
                            "message": error.message
                        })),
                        MessageContent::ToolRequest(request) => {
                            if let Ok(call) = &request.tool_call {
                                lines.push(json!({
                                    "type": "item.completed",
                                    "item": {
                                        "type": "function_call",
                                        "name": call.name,
                                        "arguments": serde_json::to_string(&call.arguments)
                                            .unwrap_or_default()
                                    }
                                }));
                            }
                        }
                        _ => {}
                    }
                }
            }
            AgentEvent::Usage(usage) => lines.push(json!({
                "type": "usage",
                "model": usage.model,
                "usage": {
                    "input_tokens": usage.usage.input_tokens,
                    "output_tokens": usage.usage.output_tokens,
                    "total_tokens": usage.usage.total_tokens
                }
            })),
            _ => {}
        }
        for line in lines {
            let _ = file.write_all(format!("{line}\n").as_bytes()).await;
        }
    }
    let _ = file.flush().await;
}

/// 测试注入用：不联网的脚本 provider 与工具。
#[cfg(test)]
pub mod tests {
    use super::*;
    use oi_kit_agent::tool::{ToolOperation, ToolProvider};
    use oi_kit_provider_types::conversation::token_usage::Usage;
    use rmcp::model::{CallToolRequestParams, CallToolResult, ErrorData, Tool};

    pub struct ScriptedProvider {
        pub seen_model: Arc<Mutex<Option<String>>>,
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        fn get_name(&self) -> &str {
            "scripted"
        }

        async fn stream(
            &self,
            model_config: &ModelConfig,
            _system: &str,
            messages: &[Message],
            _tools: &[Tool],
        ) -> Result<
            oi_kit_provider_types::base::MessageStream,
            oi_kit_provider_types::errors::ProviderError,
        > {
            *self.seen_model.lock().unwrap() = Some(model_config.model_name.clone());
            let reply = if messages.last().is_some_and(Message::is_tool_response) {
                Message::assistant().with_text("done")
            } else {
                Message::assistant().with_tool_request(
                    "call-add",
                    Ok(CallToolRequestParams::new("add").with_arguments(
                        serde_json::from_value(json!({"left": 2, "right": 3})).unwrap(),
                    )),
                )
            };
            let usage = ProviderUsage::new(
                "scripted-model".into(),
                Usage::new(Some(10), Some(5), Some(15)),
            );
            Ok(Box::pin(futures_util::stream::once(async move {
                Ok((Some(reply), Some(usage)))
            })))
        }
    }

    pub struct AddTool;

    #[async_trait]
    impl ToolProvider<GooseSession> for AddTool {
        async fn tools(&self, _session: &GooseSession) -> Result<Vec<Tool>> {
            Ok(vec![Tool::new(
                "add",
                "Add two integers",
                Arc::new(
                    serde_json::from_value(json!({
                        "type": "object",
                        "properties": {
                            "left": {"type": "integer"},
                            "right": {"type": "integer"}
                        },
                        "required": ["left", "right"]
                    }))
                    .unwrap(),
                ),
            )])
        }

        async fn call(
            &self,
            _session: &GooseSession,
            _request_id: &str,
            call: CallToolRequestParams,
            _emit: &Emitter,
        ) -> Result<CallToolResult, ErrorData> {
            let args = call.arguments.unwrap_or_default();
            let sum = args.get("left").and_then(|v| v.as_u64()).unwrap_or(0)
                + args.get("right").and_then(|v| v.as_u64()).unwrap_or(0);
            Ok(CallToolResult::structured(json!({"sum": sum})))
        }
    }

    fn request(run_dir: std::path::PathBuf) -> AgentRequest {
        AgentRequest {
            context: None,
            prompt: "use the tool".into(),
            run_dir,
            contract: RunContract::AnalysisV1,
            access_mode: None,
            model: None,
            cancel: None,
        }
    }

    #[tokio::test]
    async fn runs_one_turn_with_a_tool_and_writes_events() {
        let dir = tempfile::tempdir().unwrap();
        let tools = ToolOperation::new().with_provider(Arc::new(AddTool));
        let seen_model = Arc::new(Mutex::new(None));
        let agent = GooseAgent::with_provider(
            GooseOptions {
                provider: Some("intern".into()),
                model: Some("intern/scripted-model".into()),
                ..Default::default()
            },
            Arc::new(ScriptedProvider {
                seen_model: seen_model.clone(),
            }),
        )
        .with_tools(Arc::new(tools));

        let output = agent.run(request(dir.path().to_path_buf())).await.unwrap();

        assert_eq!(output.result.summary, "done");
        // 请求里必须是剥掉供应方前缀后的裸模型名。
        assert_eq!(
            seen_model.lock().unwrap().as_deref(),
            Some("scripted-model")
        );
        assert_eq!(output.model.as_deref(), Some("scripted-model"));
        let usage = output.usage.expect("usage should be reported");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.total_tokens, 15);

        let events = tokio::fs::read_to_string(dir.path().join("events.jsonl"))
            .await
            .unwrap();
        assert!(events.contains("\"agent_message\""), "events: {events}");
        assert!(events.contains("\"function_call\""), "events: {events}");
        assert!(events.contains("\"type\":\"usage\""), "events: {events}");
    }

    fn tool_call(name: &str, args: serde_json::Value) -> CallToolRequestParams {
        CallToolRequestParams::new(name.to_string())
            .with_arguments(args.as_object().expect("tool args").clone())
    }

    #[test]
    fn max_tokens_is_passed_through_to_model_config() {
        let config = model_config_for("MiniMax-M3", Some(65_536));
        assert_eq!(config.model_name, "MiniMax-M3");
        assert_eq!(config.max_tokens, Some(65_536));
        assert_eq!(model_config_for("MiniMax-M3", None).max_tokens, None);
    }

    #[tokio::test]
    async fn host_tools_read_write_edit_bash() {
        let dir = tempfile::tempdir().unwrap();
        let session = GooseSession {
            conversation: Conversation::new_unvalidated([Message::user().with_text("x")]),
            run_dir: dir.path().to_path_buf(),
            approval: None,
        };
        let (tx, _rx) = mpsc::unbounded_channel();
        let emit = Emitter::new(tx, CancellationToken::new());

        let write = HostTools::default()
            .call(
                &session,
                "1",
                tool_call("write", json!({"path": "a.txt", "content": "hello\nworld"})),
                &emit,
            )
            .await
            .unwrap();
        assert!(!write.is_error.unwrap_or(false), "{write:?}");

        let read = HostTools::default()
            .call(
                &session,
                "2",
                tool_call("read", json!({"path": "a.txt"})),
                &emit,
            )
            .await
            .unwrap();
        let text = format!("{:?}", read.content);
        assert!(text.contains("hello"), "{text}");

        let edit = HostTools::default()
            .call(
                &session,
                "3",
                tool_call(
                    "edit",
                    json!({"path": "a.txt", "old": "hello", "new": "HELLO"}),
                ),
                &emit,
            )
            .await
            .unwrap();
        assert!(!edit.is_error.unwrap_or(false), "{edit:?}");

        let bash = HostTools::default()
            .call(
                &session,
                "4",
                tool_call("bash", json!({"command": "echo GOOSE_TOOL_OK"})),
                &emit,
            )
            .await
            .unwrap();
        let text = format!("{:?}", bash.content);
        assert!(text.contains("GOOSE_TOOL_OK"), "{text}");

        let content = std::fs::read_to_string(dir.path().join("a.txt")).unwrap();
        assert_eq!(content, "HELLO\nworld");
    }

    /// 移动端策略：白名单之外的工具不能出现在模型可见的工具表里。
    #[tokio::test]
    async fn tool_allowlist_hides_everything_else() {
        let session = GooseSession {
            conversation: Conversation::new_unvalidated([Message::user().with_text("x")]),
            run_dir: std::env::temp_dir(),
            approval: None,
        };
        let tools = HostTools::new(Some(vec!["read".into(), "web_fetch".into()]))
            .tools(&session)
            .await
            .unwrap();
        let names: Vec<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
        assert_eq!(names, vec!["read".to_owned(), "web_fetch".to_owned()]);

        let empty = HostTools::new(Some(Vec::new()))
            .tools(&session)
            .await
            .unwrap();
        assert!(empty.is_empty(), "{empty:?}");
    }

    #[test]
    fn strips_the_provider_prefix_from_the_wire_model() {
        assert_eq!(
            wire_model("intern/Sage-S2.1-Flash", Some("intern")),
            "Sage-S2.1-Flash"
        );
        assert_eq!(
            wire_model("anthropic/claude", Some("openrouter")),
            "anthropic/claude"
        );
        assert_eq!(wire_model("gpt-5", None), "gpt-5");
    }

    #[tokio::test]
    async fn sessions_are_keyed_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let options = GooseOptions {
            session_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        assert!(session_id_for(&options, None, None).is_none());

        let id = session_id_for(&options, Some("ui:conv:1"), None).unwrap();
        assert!(id.starts_with("goose-"), "{id}");
        assert_eq!(
            session_id_for(&options, Some("ui:conv:1"), None).as_deref(),
            Some(id.as_str())
        );
        assert_eq!(
            session_id_for(&options, Some("other"), Some(&id)),
            Some(id.clone())
        );

        let conversation = Conversation::new_unvalidated([Message::user().with_text("hi")]);
        save_session(dir.path(), &id, &conversation).await.unwrap();
        let loaded = load_session(dir.path(), &id).await.unwrap();
        assert_eq!(loaded.messages().len(), 1);
    }

    #[tokio::test]
    async fn returns_error_when_no_model_is_configured() {
        let dir = tempfile::tempdir().unwrap();
        let agent = GooseAgent::from_pi(&crate::bootstrap::config::PiSection::default());
        let error = match agent.run(request(dir.path().to_path_buf())).await {
            Ok(_) => panic!("expected an error when no model is configured"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("未配置模型"), "{error:#}");
    }
}

#[cfg(test)]
mod app_data_tools {
    use super::*;
    use crate::{
        adapters::database::sqlite::SqliteTaskStore,
        app::{schedule::ScheduleService, todo::TodoService},
        domain::{
            schedule::{EventInput, EventRecurrence},
            todo::{TodoInput, TodoPriority, TodoSource},
        },
        ports::storage::TaskStore,
    };
    use serde_json::json;

    fn tool_call(name: &str, args: serde_json::Value) -> CallToolRequestParams {
        CallToolRequestParams::new(name.to_string())
            .with_arguments(args.as_object().expect("tool args").clone())
    }

    fn content_text(result: &CallToolResult) -> String {
        format!("{:?}", result.content)
    }

    /// 只读工具必须真的读同一份 SQLite：待办与日程各写一条，工具能查回来。
    #[tokio::test]
    async fn app_todos_and_calendar_read_the_same_store() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn TaskStore> =
            Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
        let options = crate::domain::todo::TodoOptions::default();
        let now = crate::util::now();

        TodoService::new(store.clone(), options)
            .add(
                TodoInput {
                    title: "取快递".into(),
                    priority: TodoPriority::Normal,
                    labels: Vec::new(),
                    due_at: Some(now + 3_600),
                    remind_at: Some(now + 1_800),
                    source: Some(TodoSource {
                        channel: "cli".into(),
                        source_id: None,
                    }),
                },
                now,
            )
            .unwrap();
        ScheduleService::new(store.clone(), options)
            .add(
                EventInput {
                    title: "组会".into(),
                    starts_at: now + 7_200,
                    ends_at: now + 10_800,
                    location: Some("A101".into()),
                    recurrence: EventRecurrence::None,
                    source: None,
                },
                now,
            )
            .unwrap();

        let tools = HostTools::new(None).with_app_data(store, options);
        let session = GooseSession {
            conversation: Conversation::new_unvalidated([Message::user().with_text("x")]),
            run_dir: dir.path().to_path_buf(),
            approval: None,
        };
        let names: Vec<String> = tools
            .tools(&session)
            .await
            .unwrap()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert!(names.iter().any(|name| name == "app_todos"), "{names:?}");
        assert!(names.iter().any(|name| name == "app_calendar"), "{names:?}");

        let (tx, _rx) = mpsc::unbounded_channel();
        let emit = Emitter::new(tx, CancellationToken::new());

        let todos = tools
            .call(&session, "1", tool_call("app_todos", json!({})), &emit)
            .await
            .unwrap();
        assert!(!todos.is_error.unwrap_or(false), "{todos:?}");
        assert!(content_text(&todos).contains("取快递"), "{todos:?}");

        let calendar = tools
            .call(
                &session,
                "2",
                tool_call("app_calendar", json!({"days": 1})),
                &emit,
            )
            .await
            .unwrap();
        assert!(!calendar.is_error.unwrap_or(false), "{calendar:?}");
        assert!(content_text(&calendar).contains("组会"), "{calendar:?}");
        assert!(content_text(&calendar).contains("A101"), "{calendar:?}");

        // 白名单依然生效：只留 read，App 数据工具不出现。
        let restricted = HostTools::new(Some(vec!["read".into()])).with_app_data(
            Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap()),
            options,
        );
        let names: Vec<String> = restricted
            .tools(&session)
            .await
            .unwrap()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        assert_eq!(names, vec!["read".to_owned()], "{names:?}");
    }
}
