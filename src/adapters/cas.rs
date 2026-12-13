//! CAS 能力入口：验证码求解（含模板库）与 Ohdave RSA 已抽到 cas-captcha crate，
//! 因为 sidecar 的 Rust 浏览器登录也要用，而它不能依赖整个 ru41 核心。
//!
//! 这里原样再导出，现有调用方（jwxt / zhihuishu 插件、cas_login）无需改动。

pub use cas_captcha::*;
