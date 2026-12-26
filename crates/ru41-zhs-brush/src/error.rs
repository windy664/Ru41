//! 统一错误类型。

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ZhsError {
    // reqwest 的 Display 只打 "error sending request for url (...)"，
    // 真正的根因（DNS 解析失败 / 连接被拒 / TLS / 超时 / 连接被重置）藏在
    // source 链里——不展开的话用户和日志都看不出到底是没网还是登录过期。
    #[error("网络请求失败: {}", describe_reqwest(.0))]
    Http(reqwest::Error),

    #[error("JSON 解析失败: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Message(String),

    /// 明确归类为网络故障（多条请求同时失败时合并成一条提示用）。
    #[error("{0}")]
    Network(String),

    #[error("账号被智慧树临时限制，请稍后再试")]
    Captcha,

    #[error("账号或密码错误")]
    BadCredentials,

    #[error("密码错误次数过多，需要验证码，请改用扫码登录")]
    NeedCaptcha,

    #[error("该账号需要短信验证，请先在浏览器上手动登录一次再试")]
    NeedSmsAuth,

    #[error("二维码已过期，请点击刷新重新获取")]
    QrExpired,

    #[error("二维码登录已取消")]
    QrCancelled,

    #[error("未登录或登录已失效，请重新登录")]
    NotLoggedIn,

    #[error("达到单课时限")]
    TimeLimit,

    #[error("任务已被用户停止")]
    Stopped,

    /// 服务器报告"学习总时长下降了"（-8）：我们上报的进度落后于服务器记录。
    /// 需要重新拉取服务器进度并对齐（不能继续按本地进度上报，否则 -8 持续）。
    #[error("学习总时长下降了（服务器进度领先）")]
    ProgressWentBackwards,
}

impl From<reqwest::Error> for ZhsError {
    fn from(e: reqwest::Error) -> Self {
        Self::Http(e)
    }
}

/// 把 reqwest 错误展开成"人话 + 完整根因链"。
///
/// 分类文案给用户看（是没网、被拦截还是服务器挂了），
/// 后半段的 source 链留给日志/反馈定位（DNS、Connection reset、certificate …）。
fn describe_reqwest(e: &reqwest::Error) -> String {
    let mut out = String::new();
    if e.is_timeout() {
        out.push_str("连接超时（网络不通或被拦截）");
    } else if e.is_connect() {
        out.push_str("无法连接服务器（网络中断 / DNS 解析失败 / 代理异常）");
    } else if e.is_body() || e.is_decode() {
        out.push_str("响应读取中断");
    } else if let Some(status) = e.status() {
        out.push_str(&format!("服务器返回 HTTP {}", status.as_u16()));
    } else {
        out.push_str("请求发送失败");
    }
    out.push_str(&format!("：{e}"));
    // Display 不带 source，这里手动补全根因链
    let mut src = std::error::Error::source(e);
    while let Some(inner) = src {
        let text = inner.to_string();
        if !text.is_empty() {
            out.push_str(" <- ");
            out.push_str(&text);
        }
        src = inner.source();
    }
    out
}

impl ZhsError {
    pub fn msg(s: impl Into<String>) -> Self {
        Self::Message(s.into())
    }

    /// 是否是"网络/服务器"层面的故障（而非账号或参数问题）。
    /// 用于决定要不要自动重试、要不要误伤登录态。
    pub fn is_network(&self) -> bool {
        match self {
            Self::Network(_) => true,
            // 没有 status = 连响应都没拿到（DNS/连接/TLS/超时/重置）
            Self::Http(h) => h.status().map_or(true, |s| s.is_server_error()),
            _ => false,
        }
    }

    /// 返回给前端的简短分类标识
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Captcha => "captcha",
            Self::BadCredentials => "bad_credentials",
            Self::NeedCaptcha => "need_captcha",
            Self::NeedSmsAuth => "need_sms",
            Self::QrExpired => "qr_expired",
            Self::QrCancelled => "qr_cancelled",
            Self::NotLoggedIn => "not_logged_in",
            Self::TimeLimit => "time_limit",
            Self::Stopped => "stopped",
            Self::ProgressWentBackwards => "progress_went_backwards",
            Self::Network(_) => "network",
            Self::Http(h) if h.status().is_none() => "network",
            Self::Http(_) => "http",
            _ => "error",
        }
    }
}

pub type Result<T> = std::result::Result<T, ZhsError>;
