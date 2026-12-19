//! 入站信道抽象：渠道适配器只负责把平台事件翻译成 [`ChatMessage`]。
//!
//! 幂等（同一消息只入队一次）、单聊新消息打断旧任务、排队位置统计这些
//! **所有聊天渠道共有的语义**由 [`ChatIngress`] 的实现统一负责，渠道里不再
//! 各写一份。新渠道（Web / Discord / 未来 GUI 的聊天入口）只需要：
//!
//! 1. 实现自己的 transport（长轮询 / WebSocket / HTTP），
//! 2. 把平台消息归一化成 [`ChatMessage`]，
//! 3. 调 `ChatIngress::ingest`。
//!
//! 命令解析、回复渲染仍由各渠道自己的适配器负责（`CommandHandler` 已抽象）。

use anyhow::Result;

/// 一条归一化后的入站聊天消息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatMessage {
    /// 渠道字面量（"qq" / "telegram" / "web"…），同时写进 request_key 与通知路由。
    pub channel: String,
    /// 会话投递目标（如 `user:<openid>` / `chat:<id>` / `web:<session>`）。
    pub target: String,
    /// 平台消息 id，用于被动回复与通知路由的 `msg_id`。
    pub msg_id: String,
    /// 平台内幂等的稳定标识；与 channel 组成 request_key
    /// （QQ 用 msg_id，Telegram 用 `chat_id:message_id`）。
    pub dedupe_id: String,
    /// 已渲染好的提示词（附件转写、下载地址等由渠道适配器负责）。
    pub prompt: String,
    /// 是否单聊：单聊的新消息会打断同 target 未完成的任务。
    pub private: bool,
}

/// 消息入队后的回执。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IngestReceipt {
    pub task_id: i64,
    pub created: bool,
    pub interrupted: usize,
    /// 除本任务外仍在排队/执行的任务数。
    pub ahead: usize,
}

impl IngestReceipt {
    /// 发生打断时的即时提示；正常入队返回 None（不回执）。
    pub fn interrupt_text(&self) -> Option<String> {
        (self.interrupted > 0)
            .then(|| format!("⏹ 已打断上一条未完成的任务（{} 个）", self.interrupted))
    }
}

/// 入站处理口：渠道适配器依赖本 trait，不直接依赖存储与任务服务。
///
/// 实现必须保证幂等与打断语义（见 [`crate::app::chat_ingress::TaskIngress`]）。
pub trait ChatIngress: Send + Sync {
    fn ingest(&self, message: &ChatMessage) -> Result<IngestReceipt>;
}
