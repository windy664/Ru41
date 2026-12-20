//! SDK 边界错误。
//!
//! 内部服务大量使用 `anyhow::Error`；本类型在 SDK 边界把可判定的装配错误
//! （配置、存储）单独分类，其余错误保留原始 `anyhow` 链，避免丢失上下文。
//! 调用方可以按 `kind()` 做决策，也可以用 `source()` 取原始错误。

use anyhow::Error;

/// 错误类别：稳定判据，不随错误文案变化。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiErrorKind {
    /// 配置加载/解析/校验失败。
    Config,
    /// 存储打开或读写失败。
    Store,
    /// 调用参数非法。
    InvalidInput,
    /// 目标不存在。
    NotFound,
    /// 其他（内部服务返回的原始错误）。
    Other,
}

/// SDK 边界错误。
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("配置错误：{0}")]
    Config(#[source] Error),
    #[error("存储错误：{0}")]
    Store(#[source] Error),
    #[error("参数非法：{0}")]
    InvalidInput(#[source] Error),
    #[error("未找到：{0}")]
    NotFound(#[source] Error),
    #[error(transparent)]
    Other(#[from] Error),
}

impl ApiError {
    pub fn config(error: impl Into<Error>) -> Self {
        Self::Config(error.into())
    }

    pub fn store(error: impl Into<Error>) -> Self {
        Self::Store(error.into())
    }

    pub fn invalid_input(error: impl Into<Error>) -> Self {
        Self::InvalidInput(error.into())
    }

    pub fn not_found(error: impl Into<Error>) -> Self {
        Self::NotFound(error.into())
    }

    /// 稳定类别。
    pub fn kind(&self) -> ApiErrorKind {
        match self {
            Self::Config(_) => ApiErrorKind::Config,
            Self::Store(_) => ApiErrorKind::Store,
            Self::InvalidInput(_) => ApiErrorKind::InvalidInput,
            Self::NotFound(_) => ApiErrorKind::NotFound,
            Self::Other(_) => ApiErrorKind::Other,
        }
    }

    pub fn is_not_found(&self) -> bool {
        self.kind() == ApiErrorKind::NotFound
    }
}
