//! 扫码登录实现复用核心 adapter（HTTP API 与插件 CLI 共用一份协议/验活/写回）。
pub use ru41::adapters::zhihuishu_login::{
    DEFAULT_QR_SERVICE, QrChallenge, QrConfig, QrPoll, begin,
};
