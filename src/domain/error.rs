//! 任务失败的可编程分类：瞬态按退避重试，延后等更久再来，永久直接终态。
//!
//! 适配器把可判定的失败映射为 `Ru41Error`；Worker 经 `classify` 消费。
//! 未分类的未知错误默认瞬态（有界重试兜底），宁可多试不可漏试。

use anyhow::Error;

/// 失败类别：决定 Worker 是否安排重试、以及重试走哪条预算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// 瞬态：退避后重试大概率会变好（网络抖动、进程崩了、输出不合契约）。
    Transient,
    /// 延后：重试**也许**会变好，但要等更久（配额耗尽、跑太慢没跑完）。
    ///
    /// 与瞬态分开是刻意的（2026-11-30 晚课堂笔记任务连烧 3 次预算的教训）：
    /// ① **超时不是错，是慢**——重跑一遍同样慢，烧掉预算毫无意义；
    /// ② **配额耗尽不是限流**——配额按周期恢复，几十秒后重投照样撞墙。
    /// 这类失败走**独立的**重投预算与更长的间隔，不消耗瞬态预算。
    Deferred,
    /// 永久：重试也不会变的（配置错误、审批过期）——直接终态，不消耗重试预算。
    Permanent,
}

/// 宿主可判定的错误分类；适配器按语义映射，不透传底座原文。
#[derive(Debug, thiserror::Error)]
pub enum Ru41Error {
    /// 执行超时；通常是排队或网络抖动。
    ///
    /// ⚠️ 归入**延后**而非瞬态：超时的真实含义是「跑不完」，不是「跑坏了」。
    /// 2026-11-30 晚实测：一次课堂笔记任务在备用模型上多跑 4 轮、总耗时
    /// 超过 300 秒 ⇒ 被判超时 ⇒ 按瞬态重试 ⇒ 3 次走的都是同一条路，
    /// 20 分钟预算烧光还全灭。慢就慢，给足预算重来，别当成错误撞墙。
    #[error("agent execution timed out")]
    Timeout,
    /// 供应方配额耗尽（如 MiniMax「Token Plan usage limit reached」）。
    ///
    /// 配额按周期恢复，几十秒后重投没有意义 ⇒ 归入延后类。
    #[error("provider quota exhausted: {0}")]
    QuotaExhausted(String),
    /// 底座进程异常退出或协议中断。
    #[error("agent process failed: {0}")]
    AgentProcess(String),
    /// 底座产出的结果不满足运行契约。
    #[error("invalid agent output: {0}")]
    InvalidOutput(String),
    /// 任务声明的契约不被该底座支持。
    #[error("unsupported run contract: {0}")]
    UnsupportedContract(String),
    /// 配置或环境错误（如缺少可执行文件、坏连接串）。
    #[error("invalid configuration: {0}")]
    Config(String),
    /// 审批/交互请求在用户回复前过期。
    #[error("approval interaction expired")]
    ApprovalExpired,
}

impl Ru41Error {
    /// 本错误的失败类别。
    pub fn kind(&self) -> FailureKind {
        match self {
            // 慢 ≠ 错：超时与配额都归延后（等更久再来，不烧瞬态预算）。
            Self::Timeout | Self::QuotaExhausted(_) => FailureKind::Deferred,
            Self::AgentProcess(_) => FailureKind::Transient,
            // 模型输出不合契约（少 summary、多代码块、字段不对）是采样问题：
            // 重试一次通常就过了。只有配置错误、审批过期这类「重试也不会变」
            // 的才算永久失败。持续不合契约 → 预算耗尽后自然放弃。
            Self::InvalidOutput(_) | Self::UnsupportedContract(_) => FailureKind::Transient,
            Self::Config(_) | Self::ApprovalExpired => FailureKind::Permanent,
        }
    }
}

/// 对任意 anyhow 错误分类：内含 `Ru41Error` 用其类别，未知默认瞬态。
pub fn classify(error: &Error) -> FailureKind {
    error
        .downcast_ref::<Ru41Error>()
        .map_or(FailureKind::Transient, Ru41Error::kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 超时是「慢」不是「错」：归延后类，不烧瞬态预算。
    #[test]
    fn timeout_is_deferred_not_transient() {
        assert_eq!(Ru41Error::Timeout.kind(), FailureKind::Deferred);
    }

    /// 配额耗尽按周期恢复：归延后类。
    #[test]
    fn quota_exhaustion_is_deferred() {
        assert_eq!(
            Ru41Error::QuotaExhausted("Token Plan usage limit reached".into()).kind(),
            FailureKind::Deferred
        );
    }

    /// 进程崩了重试有意义：仍是瞬态。
    #[test]
    fn process_failure_stays_transient() {
        assert_eq!(
            Ru41Error::AgentProcess("boom".into()).kind(),
            FailureKind::Transient
        );
    }

    /// 配置错误与审批过期重试也不会变：永久。
    #[test]
    fn permanent_errors_stay_permanent() {
        assert_eq!(Ru41Error::Config("x".into()).kind(), FailureKind::Permanent);
        assert_eq!(Ru41Error::ApprovalExpired.kind(), FailureKind::Permanent);
    }

    /// 未知错误默认瞬态：宁可多试不可漏试。
    #[test]
    fn unknown_errors_default_to_transient() {
        let error = anyhow::anyhow!("something else");
        assert_eq!(classify(&error), FailureKind::Transient);
    }
}
