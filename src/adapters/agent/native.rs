//! 原生 agent 的第一刀：**单轮 BYOK**（OpenAI 兼容 / Anthropic Messages）。
//!
//! 目标是把「agent 必须是 Node CLI（pi/codex）」这条硬依赖拆开：客户端/移动端
//! 没有 Node，也能跑一轮「把资料交给模型，拿回文本」的任务。
//!
//! 本轮范围（刻意小）：
//! - 只有**单轮**请求：system+user → 文本回复，不带工具循环、不带会话；
//! - 协议两种：`openai`（`/chat/completions`）与 `anthropic`（`/v1/messages`）；
//! - 不读写 agent 运行目录里的文件（工具能力是下一刀）；
//! - 契约只声明 `AnalysisV1`，结果就是最终文本（`AgentResult.summary`）。
//!
//! 配置走环境变量（不改 `AgentSection`，避免 api crate 布局变更）：
//! `RU41_NATIVE_BASE_URL`、`RU41_NATIVE_MODEL`、`RU41_NATIVE_API`
//! （openai/anthropic）、`RU41_NATIVE_API_KEY_ENV`（密钥变量名，默认
//! `RU41_NATIVE_API_KEY`）。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::domain::{AgentResult, RunContract, TokenUsage};
use crate::ports::agent::{AgentBackend, AgentOutput, AgentRequest, BackendDescriptor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeApi {
    OpenAi,
    Anthropic,
}

impl NativeApi {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "openai" => Ok(Self::OpenAi),
            "anthropic" | "anthropic-messages" => Ok(Self::Anthropic),
            other => bail!("未知原生 agent 协议 {other:?}（openai / anthropic）"),
        }
    }
}

pub struct NativeAgent {
    base_url: String,
    model: String,
    api: NativeApi,
    api_key: String,
    http: reqwest::Client,
}

impl NativeAgent {
    pub fn new(
        base_url: impl Into<String>,
        model: impl Into<String>,
        api: NativeApi,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            api,
            api_key: api_key.into(),
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(300))
                .build()
                .unwrap_or_default(),
        }
    }

    /// 环境变量齐备（base_url + api key + model）时才注册，避免污染默认底座清单。
    pub fn from_env() -> Option<Self> {
        let base_url = std::env::var("RU41_NATIVE_BASE_URL")
            .ok()?
            .trim()
            .to_owned();
        if base_url.is_empty() {
            return None;
        }
        let model = std::env::var("RU41_NATIVE_MODEL").ok()?.trim().to_owned();
        if model.is_empty() {
            return None;
        }
        let api =
            NativeApi::parse(&std::env::var("RU41_NATIVE_API").unwrap_or_else(|_| "openai".into()))
                .ok()?;
        let key_env = std::env::var("RU41_NATIVE_API_KEY_ENV")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "RU41_NATIVE_API_KEY".into());
        let api_key = std::env::var(&key_env).ok()?.trim().to_owned();
        if api_key.is_empty() {
            return None;
        }
        Some(Self::new(base_url, model, api, api_key))
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    fn endpoint(&self) -> String {
        match self.api {
            NativeApi::OpenAi => format!("{}/chat/completions", self.base_url),
            NativeApi::Anthropic => {
                if self.base_url.ends_with("/v1") {
                    format!("{}/messages", self.base_url)
                } else {
                    format!("{}/v1/messages", self.base_url)
                }
            }
        }
    }
}

impl AgentBackend for NativeAgent {
    fn descriptor(&self) -> BackendDescriptor {
        BackendDescriptor {
            id: "native".into(),
            model: Some(self.model.clone()),
            contracts: vec![RunContract::AnalysisV1],
            supports_resume: false,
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
        Box::pin(async move {
            let prompt = request.prompt;
            let (body, endpoint) = match self.api {
                NativeApi::OpenAi => (
                    serde_json::json!({
                        "model": self.model,
                        "messages": [
                            {"role": "system", "content": "You are a helpful assistant. Answer in Chinese unless asked otherwise."},
                            {"role": "user", "content": prompt},
                        ],
                        // 单轮、非流式：客户端只需要最终文本。
                        "stream": false,
                    }),
                    self.endpoint(),
                ),
                NativeApi::Anthropic => (
                    serde_json::json!({
                        "model": self.model,
                        "max_tokens": 4096,
                        "system": "You are a helpful assistant. Answer in Chinese unless asked otherwise.",
                        "messages": [{"role": "user", "content": prompt}],
                    }),
                    self.endpoint(),
                ),
            };
            let mut builder = self.http.post(&endpoint).json(&body);
            builder = match self.api {
                NativeApi::OpenAi => builder.bearer_auth(&self.api_key),
                NativeApi::Anthropic => builder
                    .header("x-api-key", &self.api_key)
                    .header("anthropic-version", "2023-06-01"),
            };
            let response = match request.cancel {
                Some(mut cancel) => {
                    tokio::select! {
                        result = builder.send() => result.context("原生 agent 请求失败")?,
                        _ = cancel.changed() => bail!("原生 agent 请求被取消"),
                    }
                }
                None => builder.send().await.context("原生 agent 请求失败")?,
            };
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            if !status.is_success() {
                let tail: String = text
                    .chars()
                    .rev()
                    .take(400)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect();
                bail!("原生 agent 返回 HTTP {status}：{tail}");
            }
            let parsed: ChatResponse = serde_json::from_str(&text)
                .with_context(|| format!("原生 agent 响应不是预期 JSON：{text}"))?;
            let summary = parsed.text();
            if summary.trim().is_empty() {
                bail!("原生 agent 返回空文本");
            }
            Ok(AgentOutput {
                result: AgentResult {
                    summary,
                    media: Vec::new(),
                },
                // 单轮无会话；下一刀（工具循环）再补 session。
                session_id: None,
                usage: parsed.usage(),
                model: Some(self.model.clone()),
            })
        })
    }
}

/// OpenAI 与 Anthropic 的响应都只用其中的一段；统一成一个宽松结构。
#[derive(Debug, Deserialize)]
struct ChatResponse {
    #[serde(default)]
    choices: Vec<OpenAiChoice>,
    #[serde(default)]
    content: Vec<AnthropicBlock>,
    #[serde(default)]
    usage: Option<RawUsage>,
}

#[derive(Debug, Deserialize)]
struct OpenAiChoice {
    message: OpenAiMessage,
}

#[derive(Debug, Deserialize)]
struct OpenAiMessage {
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
struct AnthropicBlock {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    text: String,
}

#[derive(Debug, Deserialize)]
struct RawUsage {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    #[serde(default)]
    input_tokens: u64,
    #[serde(default)]
    output_tokens: u64,
    #[serde(default)]
    total_tokens: u64,
}

impl ChatResponse {
    fn text(&self) -> String {
        if let Some(choice) = self.choices.first() {
            return choice.message.content.clone();
        }
        self.content
            .iter()
            .filter(|block| block.kind == "text")
            .map(|block| block.text.as_str())
            .collect::<Vec<_>>()
            .join("")
    }

    fn usage(&self) -> Option<TokenUsage> {
        let raw = self.usage.as_ref()?;
        let input = if raw.prompt_tokens > 0 {
            raw.prompt_tokens
        } else {
            raw.input_tokens
        };
        let output = if raw.completion_tokens > 0 {
            raw.completion_tokens
        } else {
            raw.output_tokens
        };
        let total = if raw.total_tokens > 0 {
            raw.total_tokens
        } else {
            input + output
        };
        Some(TokenUsage {
            input_tokens: input,
            cached_input_tokens: 0,
            output_tokens: output,
            total_tokens: total,
        })
    }
}
