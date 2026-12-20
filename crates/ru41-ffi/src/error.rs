//! FFI 错误：稳定 code + 返回码 + retryable。

use serde_json::{Value, json};

pub const RC_OK: i32 = 0;
pub const RC_INVALID_ARGUMENT: i32 = 1;
pub const RC_INVALID_JSON: i32 = 2;
pub const RC_UNKNOWN_METHOD: i32 = 3;
pub const RC_NOT_FOUND: i32 = 4;
pub const RC_CONFLICT: i32 = 5;
pub const RC_UNAVAILABLE: i32 = 6;
pub const RC_INTERNAL: i32 = 7;
pub const RC_PANIC: i32 = 8;
pub const RC_ABI_MISMATCH: i32 = 9;
pub const RC_BUSY: i32 = 10;
pub const RC_RESPONSE_TOO_LARGE: i32 = 11;
pub const RC_REQUEST_TOO_LARGE: i32 = 12;

#[derive(Debug, Clone)]
pub struct FfiError {
    pub rc: i32,
    pub code: &'static str,
    pub message: String,
    pub retryable: bool,
}

impl FfiError {
    pub fn new(rc: i32, code: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            rc,
            code,
            message: message.into(),
            retryable,
        }
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(RC_INVALID_ARGUMENT, "invalid_argument", message, false)
    }

    pub fn invalid_json(message: impl Into<String>) -> Self {
        Self::new(RC_INVALID_JSON, "invalid_json", message, false)
    }

    pub fn unknown_method(method: &str) -> Self {
        Self::new(
            RC_UNKNOWN_METHOD,
            "unknown_method",
            format!("unknown method: {method}"),
            false,
        )
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(RC_NOT_FOUND, "not_found", message, false)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(RC_CONFLICT, "conflict", message, false)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(RC_UNAVAILABLE, "unavailable", message, false)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(RC_INTERNAL, "internal", message, false)
    }

    pub fn busy(message: impl Into<String>) -> Self {
        Self::new(RC_BUSY, "busy", message, true)
    }

    pub fn request_too_large(size: usize) -> Self {
        Self::new(
            RC_REQUEST_TOO_LARGE,
            "request_too_large",
            format!("request JSON is {size} bytes; limit is 1 MiB"),
            false,
        )
    }

    pub fn response_too_large(size: usize) -> Self {
        Self::new(
            RC_RESPONSE_TOO_LARGE,
            "response_too_large",
            format!("response JSON is {size} bytes; limit is 8 MiB"),
            false,
        )
    }

    pub fn panic(message: impl Into<String>) -> Self {
        Self::new(RC_PANIC, "panic", message, false)
    }

    /// 把内部 `anyhow` 错误映射成稳定错误码。
    ///
    /// 内部服务仍返回 `anyhow`；这里按语义归类，message 保留原文。
    pub fn from_anyhow(error: anyhow::Error) -> Self {
        let message = format!("{error:#}");
        let lower = message.to_lowercase();
        if lower.contains("database is locked")
            || lower.contains("database table is locked")
            || lower.contains("sqlite_busy")
            || lower.contains("sqlite_locked")
        {
            return Self::busy(message);
        }
        if lower.contains("not found")
            || lower.contains("不存在")
            || lower.contains("找不到")
            || lower.contains("no such")
        {
            return Self::not_found(message);
        }
        if lower.contains("already")
            || lower.contains("duplicate")
            || lower.contains("conflict")
            || lower.contains("已取消")
            || lower.contains("已答复")
            || lower.contains("已过期")
            || lower.contains("not active")
            || lower.contains("already active")
        {
            return Self::conflict(message);
        }
        if lower.contains("invalid")
            || lower.contains("must ")
            || lower.contains("requires")
            || lower.contains("cannot parse")
            || lower.contains("无法解析")
            || lower.contains("非法")
            || lower.contains("必须")
            || lower.contains("需要")
        {
            return Self::invalid_argument(message);
        }
        Self::internal(message)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "error": {
                "code": self.code,
                "message": self.message,
                "retryable": self.retryable,
            }
        })
    }
}
