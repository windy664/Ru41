//! 把底座（Codex）的执行过程实时翻译成 QQ 可读的进度消息。
//!
//! 底座以 `--json` 运行时把每个事件写入 run_dir/events.jsonl（见
//! adapters/agent/codex/exec.rs 的 capture）。本模块尾随该文件，把事件
//! 映射为简短的展示行（💬/💭/⚙️/🔍），按节流窗口攒批写入 `activity`
//! 文档（每个 chunk 一个文档，id 内含零填充序号保证 dispatcher 按序发送）。
//! Worker 与 QQ 网关是独立进程，store 就是两者的消息总线。

use crate::ports::{
    run_events::{NewRunEvent, RunEventStore},
    storage::TaskStore,
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::io::AsyncReadExt;
use tokio::sync::watch;

/// 单个 run 的活动流推送器；run_claim 在 await 底座 future 的同时 spawn 它。
pub struct ActivityStreamer {
    pub store: Arc<dyn TaskStore>,
    pub run_id: String,
    pub task_id: i64,
    pub attempt_id: i64,
    /// 底座事件文件（codex 为 run_dir/events.jsonl）。
    pub path: PathBuf,
    /// 攒批 flush 的节流间隔。
    pub interval: Duration,
    /// 单次尝试最多推送的 chunk 数；超出后静默等待终态通知。
    pub max_chunks: u32,
    /// 是否向 QQ 活动流写 chunk；静默来源只写 run_events。
    pub activity_enabled: bool,
    /// 按任务的运行事件流；None 时不写 `/tasks/{id}/stream`。
    pub run_events: Option<Arc<dyn RunEventStore>>,
    /// 是否推送思考内容（默认关闭；`RU41_STREAM_THINKING=1` 开）。
    pub stream_thinking: bool,
}

impl ActivityStreamer {
    pub async fn run(self, mut stop: watch::Receiver<bool>) {
        match self.run_inner(&mut stop).await {
            Ok(chunks) => {
                if chunks > 0 {
                    eprintln!(
                        "[activity] {run} streamed {chunks} chunks",
                        run = self.run_id
                    );
                }
            }
            Err(error) => {
                eprintln!(
                    "[activity] {run} streamer error: {error:#}",
                    run = self.run_id
                )
            }
        }
    }

    async fn run_inner(&self, stop: &mut watch::Receiver<bool>) -> Result<usize> {
        // codex 进程启动到吐出首个事件可能需要几秒；最多等 60 秒。
        let mut waited = 0_u32;
        while !self.path.exists() {
            if *stop.borrow() {
                return Ok(0);
            }
            waited += 1;
            if waited > 60 {
                return Ok(0);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        let mut file = tokio::fs::File::open(&self.path).await?;
        let mut carry: Vec<u8> = Vec::new();
        let mut buffer = DisplayBuffer::default();
        let mut seq = 0_u32;
        let mut last_flush = std::time::Instant::now();
        let mut stream_pending: Vec<StreamEvent> = Vec::new();
        let mut last_stream_flush = std::time::Instant::now();
        loop {
            let stopped = *stop.borrow();
            // 尽量排空本轮可读的字节；文件末尾 read 返回 0。
            let mut buf = [0u8; 65536];
            let read = file.read(&mut buf).await.unwrap_or(0);
            if read > 0 {
                carry.extend_from_slice(&buf[..read]);
                while let Some(pos) = carry.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = carry.drain(..=pos).collect();
                    let line = &line[..line.len() - 1];
                    if line.is_empty() {
                        continue;
                    }
                    let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else {
                        continue;
                    };
                    if self.activity_enabled
                        && let Some(display) = display_line(&event)
                    {
                        buffer.push(&event, display);
                    }
                    stream_pending.extend(stream_events(&event));
                }
            }
            let due = last_flush.elapsed() >= self.interval;
            let stream_due = last_stream_flush.elapsed() >= Duration::from_millis(250);
            if stopped || stream_due || stream_pending.len() >= 200 {
                self.flush_stream(&mut stream_pending)?;
                last_stream_flush = std::time::Instant::now();
            }
            if (stopped || due) && self.activity_enabled {
                let pending = buffer.drain();
                if !pending.is_empty() && seq < self.max_chunks {
                    self.write_chunk(seq, &pending)?;
                    seq += 1;
                    last_flush = std::time::Instant::now();
                }
                if stopped {
                    return Ok(seq as usize);
                }
                if seq >= self.max_chunks {
                    // 达到上限：告知用户后续不再逐条推送，避免无声黑盒。
                    let _ = self.write_chunk(
                        seq,
                        &["⏸ 执行过程较长，后续步骤不再逐条推送，完成后通知你。".to_owned()],
                    );
                    return Ok(seq as usize + 1);
                }
            }
            if read == 0 {
                tokio::time::sleep(Duration::from_millis(400)).await;
            }
        }
    }

    fn flush_stream(&self, pending: &mut Vec<StreamEvent>) -> Result<()> {
        let Some(store) = &self.run_events else {
            pending.clear();
            return Ok(());
        };
        if pending.is_empty() {
            return Ok(());
        }
        let events: Vec<NewRunEvent> = pending
            .drain(..)
            .filter(|event| self.stream_thinking || event.kind != "run.thinking")
            .map(|event| NewRunEvent {
                task_id: self.task_id,
                attempt_id: Some(self.attempt_id),
                run_id: self.run_id.clone(),
                kind: event.kind.to_owned(),
                payload: Some(event.payload),
            })
            .collect();
        store.append_run_events(&events)?;
        Ok(())
    }

    fn write_chunk(&self, seq: u32, lines: &[String]) -> Result<bool> {
        self.store.put_document(
            "activity",
            &format!("{}-a{seq:03}", self.run_id),
            None,
            &serde_json::json!({
                "task_id": self.task_id,
                "attempt_id": self.attempt_id,
                "run_id": self.run_id,
                "seq": seq,
                "lines": lines,
                "status": "pending",
            }),
        )
    }
}

struct StreamEvent {
    kind: &'static str,
    payload: Value,
}

/// 把底座的 JSONL 事件翻译成 `/tasks/{id}/stream` 的 run.* 事件。
///
/// Codex 的 `--json` 事件通常只给 item.started/completed；pi 的
/// `message_update`/`tool_execution_*` 更细。能取到多少就推多少，不伪造。
fn stream_events(event: &Value) -> Vec<StreamEvent> {
    let mut out = Vec::new();
    match event.get("type").and_then(Value::as_str) {
        Some("item.started") | Some("item.completed") => {
            let phase = if event["type"] == "item.started" {
                "start"
            } else {
                "end"
            };
            let Some(item) = event.get("item") else {
                return out;
            };
            match item.get("type").and_then(Value::as_str) {
                Some("agent_message") if phase == "end" => {
                    if let Some(text) = item.get("text").and_then(Value::as_str)
                        && !text.trim().is_empty()
                    {
                        out.push(StreamEvent {
                            kind: "run.delta",
                            payload: json!({ "text": text }),
                        });
                    }
                }
                Some("reasoning") if phase == "end" => {
                    let text = item
                        .get("summary")
                        .or_else(|| item.get("text"))
                        .and_then(Value::as_str);
                    if let Some(text) = text.filter(|text| !text.trim().is_empty()) {
                        out.push(StreamEvent {
                            kind: "run.thinking",
                            payload: json!({ "text": text }),
                        });
                    }
                }
                Some("function_call") | Some("command_execution") => {
                    let tool = item
                        .get("name")
                        .and_then(Value::as_str)
                        .or_else(|| item.get("command").map(|_| "shell"))
                        .unwrap_or("tool");
                    let detail = item
                        .get("arguments")
                        .or_else(|| item.get("command"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    out.push(StreamEvent {
                        kind: "run.tool",
                        payload: json!({ "tool": tool, "phase": phase, "detail": detail }),
                    });
                }
                _ => {}
            }
        }
        Some("message_update") => {
            // pi 的真实形态：assistantMessageEvent = {type:"text_delta"|"thinking_delta", delta}
            if let Some(assistant) = event.get("assistantMessageEvent") {
                let delta = assistant.get("delta").and_then(Value::as_str);
                match (assistant.get("type").and_then(Value::as_str), delta) {
                    (Some("text_delta"), Some(text)) if !text.is_empty() => {
                        out.push(StreamEvent {
                            kind: "run.delta",
                            payload: json!({ "text": text }),
                        });
                    }
                    (Some("thinking_delta"), Some(text)) if !text.is_empty() => {
                        out.push(StreamEvent {
                            kind: "run.thinking",
                            payload: json!({ "text": text }),
                        });
                    }
                    _ => {}
                }
            } else if let Some(text) = message_update_text(event) {
                out.push(StreamEvent {
                    kind: "run.delta",
                    payload: json!({ "text": text }),
                });
            }
        }
        Some("tool_execution_start") | Some("tool_execution_end") => {
            let phase = if event["type"] == "tool_execution_start" {
                "start"
            } else {
                "end"
            };
            let tool = event
                .get("toolName")
                .or_else(|| event.get("tool"))
                .or_else(|| event.get("tool_name"))
                .or_else(|| event.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let detail = event
                .get("args")
                .or_else(|| event.get("arguments"))
                .cloned()
                .unwrap_or(Value::Null);
            out.push(StreamEvent {
                kind: "run.tool",
                payload: json!({ "tool": tool, "phase": phase, "detail": detail }),
            });
        }
        Some("reasoning") => {
            if let Some(text) = event
                .get("text")
                .or_else(|| event.get("summary"))
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
            {
                out.push(StreamEvent {
                    kind: "run.thinking",
                    payload: json!({ "text": text }),
                });
            }
        }
        _ => {}
    }
    out
}

fn message_update_text(event: &Value) -> Option<String> {
    if let Some(text) = event.get("delta").and_then(Value::as_str) {
        return (!text.is_empty()).then(|| text.to_owned());
    }
    if let Some(text) = event.get("text").and_then(Value::as_str) {
        return (!text.is_empty()).then(|| text.to_owned());
    }
    let content = event.get("message")?.get("content")?;
    let text = content_blocks_text(content)?;
    (!text.is_empty()).then_some(text)
}

fn content_blocks_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let mut text = String::new();
            for block in blocks {
                if let Some(part) = block.get("text").and_then(Value::as_str) {
                    text.push_str(part);
                }
            }
            Some(text)
        }
        _ => None,
    }
}

/// 展示行缓冲。最后一条 agent_message 暂缓入队：它通常就是最终回答，
/// 终态通知会完整送达；流里只保留中间过程，避免「截断预览 + 全文重发」
/// 的重复观感（半截句子看起来就像消息被 QQ 截断了）。
#[derive(Default)]
struct DisplayBuffer {
    pending: Vec<String>,
    deferred: Option<String>,
}

impl DisplayBuffer {
    fn push(&mut self, event: &serde_json::Value, line: String) {
        // 新展示行到达说明上一条 agent_message 是中间过程，放行。
        if let Some(buffered) = self.deferred.take() {
            self.pending.push(buffered);
        }
        if is_agent_message(event) {
            self.deferred = Some(line);
        } else {
            self.pending.push(line);
        }
    }

    /// 取出当前可发送的行；deferred 不随 flush 发出，run 结束时自然丢弃。
    fn drain(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending)
    }
}

fn is_agent_message(event: &serde_json::Value) -> bool {
    match event.get("type").and_then(|v| v.as_str()) {
        // codex：item.completed + agent_message
        Some("item.completed") => {
            event
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(|v| v.as_str())
                == Some("agent_message")
        }
        // pi：message_end（携带 message 对象）
        Some("message_end") => {
            event
                .get("message")
                .and_then(|m| m.get("role"))
                .and_then(|v| v.as_str())
                != Some("user")
        }
        _ => false,
    }
}

/// 取 pi 事件里 message 的纯文本（content 可能是字符串，也可能是内容块数组）。
fn pi_message_text(event: &serde_json::Value) -> String {
    let Some(message) = event.get("message") else {
        return String::new();
    };
    match message.get("content") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// 把一条 codex JSONL 事件映射为展示行；无关事件返回 None。
/// 只取 item.completed（item.started 会成对重复）。
pub fn display_line(event: &serde_json::Value) -> Option<String> {
    match event.get("type").and_then(|v| v.as_str()) {
        Some("item.completed") => {
            let item = event.get("item")?;
            match item.get("type").and_then(|v| v.as_str()) {
                Some("agent_message") => {
                    let text = item.get("text").and_then(|v| v.as_str())?.trim();
                    // 预览压成一行：多行原文在流里既难看又会重复终态通知的全文。
                    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    (!flat.is_empty()).then(|| format!("💬 {}", truncate(&flat, 120)))
                }
                Some("reasoning") => {
                    let text = item
                        .get("summary")
                        .or_else(|| item.get("text"))
                        .and_then(|v| v.as_str())?
                        .trim();
                    (!text.is_empty()).then(|| format!("💭 {}", truncate(text, 120)))
                }
                Some("function_call") => {
                    let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
                    let args = item
                        .get("arguments")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .unwrap_or("");
                    Some(format!("⚙️ {name}{}", truncate_pre(" ", args, 90)))
                }
                Some("local_shell_call") => {
                    let action = item.get("action");
                    let command = action
                        .and_then(|a| a.get("command"))
                        .and_then(|v| v.as_str())
                        .or_else(|| item.get("command").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .trim();
                    Some(format!("⚙️ $ {}", truncate(command, 100)))
                }
                Some("web_search_call") => {
                    let query = item
                        .get("action")
                        .and_then(|a| a.get("query"))
                        .and_then(|v| v.as_str())
                        .or_else(|| item.get("query").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .trim();
                    Some(format!("🔍 {}", truncate(query, 100)))
                }
                Some("plan_update") => Some("📋 更新了计划".to_owned()),
                _ => None,
            }
        }
        // pi 底座（生产底座）：事件结构与 codex 不同，但展示风格一致——
        // 2026-11-05 起 pi 也把事件写进 run_dir/events.jsonl，QQ 对话同样能看到过程。
        Some("tool_execution_start") => {
            let name = event
                .get("toolName")
                .and_then(|v| v.as_str())
                .unwrap_or("tool");
            let args = event
                .get("args")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    event
                        .get("args")
                        .and_then(|v| v.get("command"))
                        .and_then(|v| v.as_str())
                })
                .map(str::trim)
                .unwrap_or("");
            Some(format!("⚙️ {name}{}", truncate_pre(" ", args, 90)))
        }
        Some("message_end") => {
            let text = pi_message_text(event);
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            (!flat.is_empty()).then(|| format!("💬 {}", truncate(&flat, 120)))
        }
        // 底座报错（如 provider 402/401）也进展示流：用户在 QQ 里能实时看到失败原因，
        // 而不是等终态通知才看到一个干巴巴的「exit status: 1」。
        Some("error") => {
            let message = event.get("message").and_then(|v| v.as_str())?.trim();
            (!message.is_empty()).then(|| format!("⚠️ {}", truncate(message, 140)))
        }
        _ => None,
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// 有内容才带前缀截断（工具参数为空时不留尾巴空格）。
fn truncate_pre(prefix: &str, text: &str, max_chars: usize) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("{prefix}{}", truncate(text, max_chars))
    }
}

#[cfg(test)]
mod tests {
    use super::display_line;

    fn event(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn maps_agent_message() {
        let line = display_line(&event(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"我先看看目录"}}"#,
        ));
        assert_eq!(line.as_deref(), Some("💬 我先看看目录"));
    }

    #[test]
    fn maps_reasoning_summary_and_truncates() {
        let long = "x".repeat(200);
        let line = display_line(&event(&format!(
            r#"{{"type":"item.completed","item":{{"type":"reasoning","summary":"{long}"}}}}"#
        )));
        let line = line.unwrap();
        assert!(line.starts_with("💭 "));
        assert!(line.ends_with('…'));
        assert!(line.chars().count() <= 124);
    }

    #[test]
    fn maps_function_call_with_args() {
        let line = display_line(&event(
            r#"{"type":"item.completed","item":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"ls -la\"}"}}"#,
        ));
        assert_eq!(
            line.as_deref(),
            Some("⚙️ exec_command {\"cmd\":\"ls -la\"}")
        );
    }

    #[test]
    fn maps_shell_and_search_and_plan() {
        let shell = display_line(&event(
            r#"{"type":"item.completed","item":{"type":"local_shell_call","action":{"command":"df -h"}}}"#,
        ));
        assert_eq!(shell.as_deref(), Some("⚙️ $ df -h"));
        let search = display_line(&event(
            r#"{"type":"item.completed","item":{"type":"web_search_call","action":{"query":"rust tokio"}}}"#,
        ));
        assert_eq!(search.as_deref(), Some("🔍 rust tokio"));
        let plan = display_line(&event(
            r#"{"type":"item.completed","item":{"type":"plan_update"}}"#,
        ));
        assert_eq!(plan.as_deref(), Some("📋 更新了计划"));
    }

    #[test]
    fn ignores_started_pairs_and_other_events() {
        assert!(
            display_line(&event(
                r#"{"type":"item.started","item":{"type":"agent_message","text":"重复"}}"#
            ))
            .is_none()
        );
        assert!(display_line(&event(r#"{"type":"turn.completed"}"#)).is_none());
        assert!(display_line(&event(r#"{"type":"thread.started"}"#)).is_none());
    }

    #[test]
    fn maps_error_events_for_live_failure_visibility() {
        let line = display_line(&event(
            r#"{"type":"error","message":"unexpected status 402 Payment Required: Insufficient account balance"}"#,
        ));
        assert!(
            line.as_deref()
                .unwrap()
                .starts_with("⚠️ unexpected status 402")
        );
        // 无消息字段的 error 不展示
        assert!(display_line(&event(r#"{"type":"error"}"#)).is_none());
    }

    #[test]
    fn agent_message_preview_is_flattened_to_one_line() {
        let line = display_line(&event(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"第一行\n\n第二行　含空白"}}"#,
        ));
        assert_eq!(line.as_deref(), Some("💬 第一行 第二行 含空白"));
    }

    #[test]
    fn buffer_defers_last_agent_message_until_more_activity() {
        use super::DisplayBuffer;
        let mut buffer = DisplayBuffer::default();
        let msg1 = event(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"我先搜一下"}}"#,
        );
        let tool = event(
            r#"{"type":"item.completed","item":{"type":"local_shell_call","action":{"command":"curl x"}}}"#,
        );
        let msg2 = event(
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"最终完整回答"}}"#,
        );
        buffer.push(&msg1, display_line(&msg1).unwrap());
        assert!(buffer.drain().is_empty(), "中间消息先暂缓，等后续事件确认");
        buffer.push(&tool, display_line(&tool).unwrap());
        buffer.push(&msg2, display_line(&msg2).unwrap());
        let flushed = buffer.drain();
        assert_eq!(flushed, vec!["💬 我先搜一下", "⚙️ $ curl x"]);
        // 最后一条 agent_message（最终回答）留在 deferred，随 run 结束丢弃，
        // 完整内容由终态通知送达，流里不出现截断预览。
    }
}

#[cfg(test)]
mod run_stream_tests {
    use super::stream_events;
    use serde_json::json;

    #[test]
    fn codex_agent_message_becomes_delta() {
        let event = json!({
            "type":"item.completed",
            "item":{"type":"agent_message","text":"hello"}
        });
        let events = stream_events(&event);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "run.delta");
        assert_eq!(events[0].payload["text"], "hello");
    }

    #[test]
    fn codex_reasoning_becomes_thinking() {
        let event = json!({
            "type":"item.completed",
            "item":{"type":"reasoning","summary":"先分析"}
        });
        let events = stream_events(&event);
        assert_eq!(events[0].kind, "run.thinking");
        assert_eq!(events[0].payload["text"], "先分析");
    }

    #[test]
    fn codex_tool_start_and_end_have_phase() {
        let start = json!({
            "type":"item.started",
            "item":{"type":"function_call","name":"read","arguments":"{\"path\":\"a\"}"}
        });
        let end = json!({
            "type":"item.completed",
            "item":{"type":"function_call","name":"read","arguments":"{\"path\":\"a\"}"}
        });
        assert_eq!(stream_events(&start)[0].payload["phase"], "start");
        assert_eq!(stream_events(&end)[0].payload["phase"], "end");
        assert_eq!(stream_events(&start)[0].payload["tool"], "read");
    }

    #[test]
    fn pi_tool_and_delta_are_mapped() {
        let tool = json!({
            "type":"tool_execution_start",
            "toolName":"read",
            "args":{"path":"a"}
        });
        assert_eq!(stream_events(&tool)[0].payload["phase"], "start");
        let delta = json!({"type":"message_update","delta":"hi"});
        assert_eq!(stream_events(&delta)[0].kind, "run.delta");
        assert_eq!(stream_events(&delta)[0].payload["text"], "hi");
    }

    #[test]
    fn pi_real_assistant_message_event_is_mapped() {
        let text = json!({
            "type":"message_update",
            "assistantMessageEvent":{"type":"text_delta","delta":"你"}
        });
        assert_eq!(stream_events(&text)[0].kind, "run.delta");
        let thinking = json!({
            "type":"message_update",
            "assistantMessageEvent":{"type":"thinking_delta","delta":"想"}
        });
        assert_eq!(stream_events(&thinking)[0].kind, "run.thinking");
    }
}
