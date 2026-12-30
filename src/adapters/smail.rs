//! 广软邮件（亿邮 eyouws）网页端 HTTP 客户端：登录、独立密码开关、改密。
//!
//! 只做自动化需要的四件事，不实现完整网页协议：
//!
//! - 账号密码登录（亿邮前端会对密码做 XOR+base64，见 [`encode_password`]）；
//! - 读取「客户端独立密码」状态（`settings_pop` 数据接口）；
//! - 开关客户端独立密码（`settings.pop.do`）；
//! - 修改登录密码（`settings.password.edit.do`）。
//!
//! 会话会话 cookie 走通用 [`SimpleJar`]；`zid` 是登录后页面里的会话 token，
//! 后续接口（数据/设置）都要带上它。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::Value;

use crate::adapters::cookie_jar::SimpleJar;

/// 默认网页端地址。
pub const SMAIL_BASE: &str = "https://smail.gzus.edu.cn";

/// 亿邮网页登录页对密码做的变换：逐字符 XOR 一个 1..=127 的随机数，
/// 末尾附上该随机数，再整体 base64（前端 `eele.utils.encodePassword`）。
pub fn encode_password(password: &str, key: u8) -> String {
    use base64::Engine;
    let key = key.max(1);
    let mut bytes: Vec<u8> = password.chars().map(|ch| (ch as u32 as u8) ^ key).collect();
    bytes.push(key);
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// 生成随机 key 并编码（生产入口）。
pub fn encode_password_rand(password: &str) -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    let key: u8 = rng.random_range(1..=127);
    encode_password(password, key)
}

/// 网页端会话（cookie 已种在 client 里）。
pub struct SmailSession {
    client: reqwest::Client,
    base: String,
    zid: String,
}

impl SmailSession {
    pub fn zid(&self) -> &str {
        &self.zid
    }

    /// 「客户端独立密码」状态。
    pub async fn standalone_state(&self) -> Result<StandaloneState> {
        let url = format!(
            "{}/user/?q=data&_data=settings_pop%3D&zid={}",
            self.base, self.zid
        );
        let value: Value = self
            .client
            .get(&url)
            .send()
            .await
            .context("读取邮件设置失败")?
            .json()
            .await
            .context("邮件设置响应不是 JSON")?;
        ensure_logged_in(&value)?;
        let data = &value["settings_pop"]["data"];
        Ok(StandaloneState {
            enabled: truthy(&data["is_client_standalone_password"]),
            has_password: truthy(&data["has_client_standalone_password"]),
        })
    }

    /// 关闭「客户端独立密码」：客户端改用网页登录密码。
    pub async fn close_standalone(&self) -> Result<()> {
        let url = format!("{}/user/?q=settings.pop.do&zid={}", self.base, self.zid);
        let value: Value = self
            .client
            .post(&url)
            .form(&[("stat", "close_standalone_pwd")])
            .send()
            .await
            .context("关闭客户端独立密码失败")?
            .json()
            .await
            .context("关闭独立密码响应不是 JSON")?;
        ensure_logged_in(&value)?;
        ensure!(
            value["res"].as_u64() == Some(1),
            "关闭客户端独立密码失败: {}",
            value["error"]
        );
        Ok(())
    }

    /// 修改网页登录密码（旧密码 → 新密码）。
    pub async fn change_password(&self, old: &str, new: &str) -> Result<()> {
        let url = format!(
            "{}/user/?q=settings.password.edit.do&zid={}",
            self.base, self.zid
        );
        let form = [
            ("old", encode_password_rand(old)),
            ("password", encode_password_rand(new)),
            ("pass2", encode_password_rand(new)),
            ("password_cb", "dopwd".to_owned()),
        ];
        let value: Value = self
            .client
            .post(&url)
            .form(&form)
            .send()
            .await
            .context("修改邮箱密码失败")?
            .json()
            .await
            .context("修改密码响应不是 JSON")?;
        ensure_logged_in(&value)?;
        ensure!(
            value["res"].as_u64() == Some(1),
            "修改邮箱密码失败: {}",
            value["error"]
        );
        Ok(())
    }
}

/// 独立密码状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StandaloneState {
    pub enabled: bool,
    pub has_password: bool,
}

/// 网页端客户端。
#[derive(Clone)]
pub struct SmailClient {
    base: String,
    timeout: Duration,
}

impl SmailClient {
    pub fn new(base: impl Into<String>, timeout: Duration) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_owned(),
            timeout,
        }
    }

    pub fn from_env_or_default() -> Self {
        let base = std::env::var("RU41_SMAIL_BASE").unwrap_or_else(|_| SMAIL_BASE.to_owned());
        Self::new(base, Duration::from_secs(25))
    }

    /// 账号密码登录；失败（密码错误/需要额外验证）返回错误。
    pub async fn login(&self, user: &str, password: &str) -> Result<SmailSession> {
        let jar = Arc::new(SimpleJar::default());
        let client = reqwest::Client::builder()
            .cookie_provider(jar)
            .timeout(self.timeout)
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) ru41-mailpassword")
            .build()
            .context("初始化邮件网页客户端失败")?;

        // 先取登录页（种 EMPHPSID）。
        client
            .get(format!("{}/", self.base))
            .send()
            .await
            .context("打开邮件登录页失败")?;

        let form = [
            ("user", user.to_owned()),
            ("password", encode_password_rand(password)),
            ("opid", String::new()),
            ("opty", String::new()),
            ("login_ssl", "0".to_owned()),
            ("go", "/?q=base".to_owned()),
            ("referer", "/?q=login".to_owned()),
            ("pin_login", "0".to_owned()),
            ("pwd_login", "0".to_owned()),
            ("auth_code", String::new()),
            ("mfa_data", String::new()),
            ("mfa_key", String::new()),
            ("mfa_type", String::new()),
            ("mfa_device_id", String::new()),
            ("mfa_device_key", String::new()),
            ("mfa_login_sms_mobile", String::new()),
            ("mfa_login_sms_code", String::new()),
            ("mfa_login_email", String::new()),
            ("mfa_login_auth_method", String::new()),
        ];
        client
            .post(format!("{}/user/?q=login.do", self.base))
            .form(&form)
            .send()
            .await
            .context("提交邮件登录失败")?;

        let base_html = client
            .get(format!("{}/?q=base", self.base))
            .send()
            .await
            .context("打开邮箱首页失败")?
            .text()
            .await
            .context("读取邮箱首页失败")?;
        let zid = extract_zid(&base_html)
            .ok_or_else(|| anyhow!("邮件网页登录失败（账号或密码不对，或需要额外验证）"))?;
        Ok(SmailSession {
            client,
            base: self.base.clone(),
            zid,
        })
    }
}

/// 从 `?q=base` 页面提取 `gZid`。
pub fn extract_zid(html: &str) -> Option<String> {
    let index = html.find("gZid")?;
    let rest = &html[index..];
    let quote = rest.find('"')?;
    let rest = &rest[quote + 1..];
    let end = rest.find('"')?;
    let zid = &rest[..end];
    (zid.len() == 32 && zid.chars().all(|ch| ch.is_ascii_hexdigit())).then(|| zid.to_owned())
}

fn ensure_logged_in(value: &Value) -> Result<()> {
    let logged_in = value["_login"].as_u64() == Some(1);
    if !logged_in {
        bail!("邮件网页会话已失效（_login=0）");
    }
    Ok(())
}

/// 亿邮这些字段可能是 `"1"` / `1` / `true`。
fn truthy(value: &Value) -> bool {
    match value {
        Value::String(text) => text == "1" || text.eq_ignore_ascii_case("true"),
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_u64() == Some(1),
        _ => false,
    }
}

/// 生成一个满足亿邮强度要求（≥6 位、至少 1 类字符）的随机密码。
/// 默认 16 位、四类字符齐全，避免引号/反斜杠/空格这类容易在配置里出事的字符。
pub fn generate_password(len: usize) -> String {
    use rand::Rng;
    const LOWER: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
    const UPPER: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ";
    const DIGITS: &[u8] = b"23456789";
    const SYMBOLS: &[u8] = b"!@#$%^&*_-+=";
    let len = len.max(8);
    let mut rng = rand::rng();
    let mut out: Vec<u8> = Vec::with_capacity(len);
    for set in [LOWER, UPPER, DIGITS, SYMBOLS] {
        out.push(set[rng.random_range(0..set.len())]);
    }
    let all = [LOWER, UPPER, DIGITS, SYMBOLS];
    while out.len() < len {
        let set = all[rng.random_range(0..all.len())];
        out.push(set[rng.random_range(0..set.len())]);
    }
    // 打散固定顺序（不引入 sha 之类依赖，用简单 Fisher-Yates）。
    for i in (1..out.len()).rev() {
        let j = rng.random_range(0..=i);
        out.swap(i, j);
    }
    String::from_utf8(out).expect("ASCII 密码")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_password_is_xor_then_base64() {
        use base64::Engine;
        let encoded = encode_password("Ab1!", 7);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .unwrap();
        let key = *bytes.last().unwrap();
        assert_eq!(key, 7);
        let chars: String = bytes[..bytes.len() - 1]
            .iter()
            .map(|byte| (byte ^ key) as char)
            .collect();
        assert_eq!(chars, "Ab1!");
    }

    #[test]
    fn extract_zid_requires_32_hex() {
        assert_eq!(
            extract_zid("var gZid = \"0123456789abcdef0123456789abcdef\";"),
            Some("0123456789abcdef0123456789abcdef".to_owned())
        );
        assert_eq!(extract_zid("var gZid = \"short\";"), None);
        assert_eq!(extract_zid("no zid here"), None);
    }

    #[test]
    fn generated_password_is_strong_and_stable_length() {
        for _ in 0..20 {
            let password = generate_password(16);
            assert_eq!(password.len(), 16);
            assert!(password.chars().any(|ch| ch.is_ascii_lowercase()));
            assert!(password.chars().any(|ch| ch.is_ascii_uppercase()));
            assert!(password.chars().any(|ch| ch.is_ascii_digit()));
            assert!(password.chars().any(|ch| !ch.is_ascii_alphanumeric()));
            assert!(!password.contains('"'));
            assert!(!password.contains('\\'));
            assert!(!password.contains('\''));
        }
    }
}
