//! 一轮「假模型 + 真工具」的端到端探针。
//!
//! 不联网、不需要 API key：provider 返回固定脚本（先要两个工具，再回 "done"），
//! 工具在进程内真实执行。用来回答两件事：
//!   1. goose/oi-kit 的 agent 循环在目标平台（桌面 / Android / iOS）能跑；
//!   2. 「模型请求工具 → 宿主执行工具 → 结果回填 → 模型收尾」这条链路成立。
//!
//! 退出码 0 = 全部断言通过；非 0 = 失败（CI 直接红）。

use std::{
    borrow::Cow,
    sync::{Arc, Mutex},
};

use anyhow::{ensure, Result};
use async_trait::async_trait;
use oi_kit_agent::{
    events::AgentEvent,
    inference::{InferenceEffect, InferenceRunner},
    machine::{EffectHandler, MachineSession, SessionLoader, StateMachine, Step},
    operation::{Emitter, MachineEffect},
    tool::ToolOperation,
};
use oi_kit_provider_types::{
    base::{MessageStream, Provider},
    conversation::{
        message::{Message, MessageContent},
        token_usage::{ProviderUsage, Usage},
        Conversation,
    },
    errors::ProviderError,
    model::ModelConfig,
};
use rmcp::{
    handler::server::router::tool::{AsyncTool, SyncTool, ToolBase},
    model::{CallToolRequestParams, ErrorData, Tool},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

// ── 同步工具：加两个数 ────────────────────────────────────────────────────────

#[derive(Default, Deserialize, JsonSchema)]
struct AddInput {
    left: u64,
    right: u64,
}

#[derive(Serialize, JsonSchema)]
struct AddOutput {
    sum: u64,
}

struct Add;

impl ToolBase for Add {
    type Parameter = AddInput;
    type Output = AddOutput;
    type Error = ErrorData;

    fn name() -> Cow<'static, str> {
        "add".into()
    }

    fn description() -> Option<Cow<'static, str>> {
        Some("Add two integers".into())
    }
}

impl SyncTool<Session> for Add {
    fn invoke(_session: &Session, input: AddInput) -> Result<AddOutput, ErrorData> {
        Ok(AddOutput {
            sum: input.left + input.right,
        })
    }
}

// ── 异步工具：打招呼（模拟「要等外部 IO」的工具）──────────────────────────────

#[derive(Default, Deserialize, JsonSchema)]
struct GreetInput {
    name: String,
}

#[derive(Serialize, JsonSchema)]
struct GreetOutput {
    greeting: String,
}

struct Greet;

impl ToolBase for Greet {
    type Parameter = GreetInput;
    type Output = GreetOutput;
    type Error = ErrorData;

    fn name() -> Cow<'static, str> {
        "greet".into()
    }
}

impl AsyncTool<Session> for Greet {
    async fn invoke(_session: &Session, input: GreetInput) -> Result<GreetOutput, ErrorData> {
        Ok(GreetOutput {
            greeting: format!("Hello, {}!", input.name),
        })
    }
}

// ── 固定模型：第一轮要工具，工具回填后回 "done" ────────────────────────────────

struct ScriptedProvider;

#[async_trait]
impl Provider for ScriptedProvider {
    fn get_name(&self) -> &str {
        "scripted"
    }

    async fn stream(
        &self,
        _model_config: &ModelConfig,
        _system: &str,
        messages: &[Message],
        _tools: &[Tool],
    ) -> Result<MessageStream, ProviderError> {
        let reply = if messages.last().is_some_and(Message::is_tool_response) {
            Message::assistant().with_text("done")
        } else {
            Message::assistant()
                .with_tool_request(
                    "call-add",
                    Ok(CallToolRequestParams::new("add").with_arguments(
                        serde_json::from_value(json!({"left": 2, "right": 3})).unwrap(),
                    )),
                )
                .with_tool_request(
                    "call-greet",
                    Ok(CallToolRequestParams::new("greet").with_arguments(
                        serde_json::from_value(json!({"name": "Mobile"})).unwrap(),
                    )),
                )
        };
        let usage = ProviderUsage::new("scripted-model".to_string(), Usage::default());
        Ok(Box::pin(futures::stream::once(async move {
            Ok((Some(reply), Some(usage)))
        })))
    }
}

// ── 效果与会话（宿主自己的存储；探针放内存）──────────────────────────────────

enum Effect {
    Message(Message),
    Usage,
}

impl From<Message> for Effect {
    fn from(message: Message) -> Self {
        Effect::Message(message)
    }
}

impl InferenceEffect for Effect {
    fn record_usage(_usage: ProviderUsage) -> Self {
        Effect::Usage
    }
}

impl MachineEffect for Effect {
    fn ensure_message_ids(&mut self) {}
}

#[derive(Clone)]
struct Session {
    conversation: Conversation,
}

impl MachineSession for Session {
    fn id(&self) -> &str {
        "mobile-probe"
    }

    fn conversation(&self) -> Option<&Conversation> {
        Some(&self.conversation)
    }
}

struct Runtime {
    conversation: Mutex<Conversation>,
}

#[async_trait]
impl SessionLoader<Session> for Runtime {
    async fn load(&self, _session_id: &str) -> Result<Session> {
        Ok(Session {
            conversation: self.conversation.lock().unwrap().clone(),
        })
    }
}

#[async_trait]
impl EffectHandler<Session, Effect> for Runtime {
    async fn apply_effects(
        &self,
        _session: &Session,
        effects: &mut [Effect],
        _emit: &Emitter,
    ) -> Result<()> {
        let mut conversation = self.conversation.lock().unwrap();
        for effect in effects {
            if let Effect::Message(message) = effect {
                conversation.push(message.clone());
            }
        }
        Ok(())
    }
}

// ── 跑一轮并断言 ──────────────────────────────────────────────────────────────

fn tool_result(conversation: &Conversation, call_id: &str) -> Value {
    let messages = conversation.messages();
    let tool_message = messages
        .iter()
        .find(|message| {
            message.content.iter().any(|c| {
                c.as_tool_response()
                    .is_some_and(|response| response.id == call_id)
            })
        })
        .expect("tool response message");
    let response = tool_message
        .content
        .iter()
        .find_map(MessageContent::as_tool_response)
        .expect("tool response content");
    response
        .tool_result
        .as_ref()
        .expect("tool result ok")
        .structured_content
        .clone()
        .expect("structured content")
}

async fn run_turn() -> Result<Value> {
    let cancel = CancellationToken::new();
    let tools = ToolOperation::new()
        .with_sync_tool::<Add>()
        .with_async_tool::<Greet>();
    let inference = InferenceRunner::<Session, Effect>::new(
        Arc::new(ScriptedProvider),
        ModelConfig::new("scripted-model"),
    );
    let machine = StateMachine::new(
        vec![
            Step::Operation(Arc::new(tools)),
            Step::Inference(Arc::new(inference)),
        ],
        cancel.clone(),
    );
    let runtime = Runtime {
        conversation: Mutex::new(Conversation::new_unvalidated([
            Message::user().with_text("use both tools")
        ])),
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    let emit = Emitter::new(tx, cancel);

    let session = machine.run(&runtime, "mobile-probe", &emit).await?;

    let mut events = 0usize;
    while rx.try_recv().is_ok() {
        events += 1;
    }

    let messages = session.conversation.messages();
    ensure!(
        messages.len() == 4,
        "expected 4 messages (user/tool-requests/tool-results/done), got {}",
        messages.len()
    );
    let last = messages.last().expect("last message");
    let reply = last
        .content
        .iter()
        .find_map(|content| match content {
            MessageContent::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .expect("final text reply");
    ensure!(reply == "done", "unexpected final reply: {reply}");

    let sum = tool_result(&session.conversation, "call-add");
    let greeting = tool_result(&session.conversation, "call-greet");
    ensure!(sum == json!({"sum": 5}), "unexpected add result: {sum}");
    ensure!(
        greeting == json!({"greeting": "Hello, Mobile!"}),
        "unexpected greet result: {greeting}"
    );
    ensure!(events > 0, "agent emitted no events");

    Ok(json!({
        "ok": true,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "messages": messages.len(),
        "events": events,
        "add": sum,
        "greet": greeting,
        "final": reply,
    }))
}

#[tokio::main]
async fn main() {
    match run_turn().await {
        Ok(report) => {
            println!("{}", serde_json::to_string_pretty(&report).unwrap());
        }
        Err(error) => {
            eprintln!("probe failed: {error:#}");
            std::process::exit(1);
        }
    }
}
