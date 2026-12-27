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

use crate::domain::{AgentResult, RunContract, TokenUsage};
use crate::ports::agent::{AgentBackend, AgentOutput, AgentRequest, BackendDescriptor};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use oi_kit_agent::{
    events::AgentEvent,
    inference::{InferenceEffect, InferenceRunner},
    machine::{EffectHandler, MachineSession, SessionLoader, StateMachine, Step},
    operation::{Emitter, MachineEffect, Operation},
};
use oi_kit_provider_types::{
    base::Provider,
    conversation::{
        Conversation,
        message::{Message, MessageContent},
        token_usage::ProviderUsage,
    },
    model::ModelConfig,
};
use oi_kit_providers::{
    anthropic::{ANTHROPIC_API_VERSION, AnthropicProviderBuilder},
    api_client::{ApiClient, AuthMethod},
    openai_compatible::OpenAiCompatibleProvider,
};
use rmcp::model::Role;
use serde_json::json;
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{io::AsyncWriteExt, sync::mpsc};
use tokio_util::sync::CancellationToken;

const SYSTEM_PROMPT: &str =
    "你是 Ru41 的助手。直接完成用户请求；最后一条助手消息就是交付给用户的完整答案。";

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
    /// 会话目录（沿用 [agent.pi] 的 session_dir）；None 表示不持久化。
    pub session_dir: Option<PathBuf>,
    /// 单次输出上限（沿用 [agent.pi] max_tokens）。
    pub max_tokens: Option<u64>,
}

pub struct GooseAgent {
    options: GooseOptions,
    /// 测试注入；生产为 None，运行时按 options 构造。
    provider: Option<Arc<dyn Provider>>,
    /// 工具 Operation；生产默认为空（暂无宿主工具接线）。
    tools: Option<Arc<dyn Operation<GooseSession, GooseEffect>>>,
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
                session_dir: if pi.session.unwrap_or(false) {
                    pi.session_dir.clone()
                } else {
                    None
                },
                max_tokens: pi.max_tokens,
            },
            provider: None,
            tools: None,
        }
    }

    /// 测试/嵌入：直接注入 provider。
    pub fn with_provider(options: GooseOptions, provider: Arc<dyn Provider>) -> Self {
        Self {
            options,
            provider: Some(provider),
            tools: None,
        }
    }

    pub fn with_tools(mut self, tools: Arc<dyn Operation<GooseSession, GooseEffect>>) -> Self {
        self.tools = Some(tools);
        self
    }

    fn build_provider(&self) -> Result<Arc<dyn Provider>> {
        if let Some(provider) = &self.provider {
            return Ok(provider.clone());
        }
        let key_env = self
            .options
            .api_key_env
            .as_deref()
            .context("goose 需要 api_key_env（沿用 [agent.pi] 的配置）")?;
        let key = std::env::var(key_env)
            .with_context(|| format!("goose 需要环境变量 {key_env}（沿用 [agent.pi] 的密钥）"))?;
        let api = self.options.api.as_deref().unwrap_or("anthropic-messages");
        match api {
            "openai-completions" | "openai-responses" => {
                let base = self
                    .options
                    .base_url
                    .clone()
                    .unwrap_or_else(|| "https://api.openai.com/v1".into());
                let client = ApiClient::new_with_tls(base, AuthMethod::BearerToken(key), None)?;
                Ok(Arc::new(OpenAiCompatibleProvider::new(
                    "openai-compatible".into(),
                    client,
                    String::new(),
                )))
            }
            _ => {
                let host = self
                    .options
                    .base_url
                    .clone()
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
            supports_access_modes: false,
            access_modes: Vec::new(),
            plan_is_sandboxed: false,
            models: Vec::new(),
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
        let model = self
            .options
            .model
            .clone()
            .context("goose 未配置模型（[agent.pi] model）")?;
        let provider = self.build_provider()?;
        let wire_model = wire_model(&model, self.options.provider.as_deref()).to_string();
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
        };

        let mut steps: Vec<Step<GooseSession, GooseEffect>> =
            vec![Step::Operation(Arc::new(SystemPrompt))];
        if let Some(tools) = &self.tools {
            steps.push(Step::Operation(tools.clone()));
        }
        steps.push(Step::Inference(Arc::new(InferenceRunner::<
            GooseSession,
            GooseEffect,
        >::new(
            provider,
            ModelConfig::new(wire_model.clone()),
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
}

#[async_trait]
impl SessionLoader<GooseSession> for GooseRuntime {
    async fn load(&self, _session_id: &str) -> Result<GooseSession> {
        Ok(GooseSession {
            conversation: self.conversation.lock().unwrap().clone(),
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

struct SystemPrompt;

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
        Ok(vec![("system".into(), SYSTEM_PROMPT.into())])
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
