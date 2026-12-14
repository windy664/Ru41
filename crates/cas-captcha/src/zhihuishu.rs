//! 智慧树机构登录（学校 source=gzus）的固定入口。
//!
//! 这些 URL 同时被两条链使用：
//! - 纯 HTTP：`plugins/zhihuishu/src/sso.rs`（会话还活着时续期）；
//! - 浏览器兜底：`sidecar/zhihuishu-sidecar/sso-browser`（网页会话整体过期）。
//!
//! 学校代号 / 应用路径改一次就要两边一起改，所以集中在共享 crate 里。

/// 超星 polymas 的 SSO 登录入口（登录中心 wxTransit 规则里的 `isDirect` 分支）。
pub const SSO_LOGIN: &str = "https://cloudapi.polymas.com/oauth/login/ssoLogin";

/// polymas 最终落地到智慧树网关的 gologin。
pub const GOLOGIN: &str = "https://onlineservice-api.zhihuishu.com/gateway/f/v1/login/gologin";

/// 智慧树「机构登录」的真正起点；param 后接 URL 编码的 SSO 登录地址。
pub const AUTHORIZE_PREFIX: &str =
    "https://zhsoc.zhihuishu.com/api/authorize?source=gzus&targetUrl=";

/// 注册到学校 CAS 的 service（已按回调链完整编码）。
///
/// 链路：CAS 验票 → zhsoc 回调 → polymas ssoLogin → gologin。
/// ⚠️ 不能拿 gologin 直接当 service（CAS 会回 NOREGISTER）。
pub const CALLBACK_SERVICE: &str = concat!(
    "https://zhsoc.zhihuishu.com/api/callback?source=gzus&platformType=1&targetUrl=",
    "https%3A%2F%2Fcloudapi.polymas.com%2Foauth%2Flogin%2FssoLogin%3Fredirect%3D",
    "https%253A%252F%252Fonlineservice-api.zhihuishu.com%252Fgateway%252Ff%252Fv1%252Flogin%252Fgologin"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_service_matches_observed_chain() {
        assert!(CALLBACK_SERVICE.starts_with(
            "https://zhsoc.zhihuishu.com/api/callback?source=gzus&platformType=1&targetUrl="
        ));
        assert!(CALLBACK_SERVICE.contains("oauth%2Flogin%2FssoLogin"));
        assert!(CALLBACK_SERVICE.ends_with("v1%252Flogin%252Fgologin"));
        assert!(AUTHORIZE_PREFIX.ends_with("&targetUrl="));
        assert!(GOLOGIN.ends_with("/login/gologin"));
    }
}
