//! 正方 CAS → 超星统一认证 → 学习通会话（单一实现，library/chaoxing 共用）。
//!
//! 链路（与 `plugins/library` 已在生产使用的完全同一条，只是落点不同）：
//!
//! 1. `GET {unified}/login_auth/v2/gzus/init` 种统一认证 cookie；
//! 2. 正方 CAS 账密（自动算术验证码）→ TGT → ST；
//! 3. `GET {unified}/login_auth/v2/cas/gzus/index?ticket=ST` 验票，页面内嵌
//!    `data/time/enc`；
//! 4. `GET {unified}/login_auth/v2/cas/gzus/login?...` 建立统一认证会话；
//! 5. `GET https://passport2.chaoxing.com/wlogin` 把统一认证会话迁移成
//!    `.chaoxing.com` 域 cookie（`_uid/fid/vc3/p_auth_token/...`）；
//! 6. 返回 jar 里所有 `*.chaoxing.com` cookie（按 chaoxing 插件的
//!    `[{domain,name,value}]` 格式写入 cookies.json）。
//!
//! 为什么不用 `fanyalogin`：学校把学习通接在统一身份上，用正方账密一份即可；
//! 有正方账密就自动走这条链；没有才回退 fanyalogin（无需额外开关）。

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use regex::Regex;

use super::cas::{GZUS_CAS_BASE, GZUS_CAS_EXPONENT, GZUS_CAS_MODULUS};
use super::cas_login::{BROWSER_UA, CasClient, CasConfig, CasJar, host_of};

pub const DEFAULT_UNIFIED_BASE: &str = "https://unified-auth.chaoxing.com";
pub const DEFAULT_PASSPORT_BASE: &str = "https://passport2.chaoxing.com";
pub const DEFAULT_HOME: &str = "https://i.chaoxing.com";
/// 学校统一认证在超星侧的固定路径段（library 已按此生产运行）。
pub const UNIFIED_SCHOOL_PATH: &str = "gzus";

/// 一条 cookie（与 chaoxing 插件的 cookies.json 同构）。
pub type CookieTriple = (String, String, String);

#[derive(Debug, Clone)]
pub struct ChaoxingSsoConfig {
    pub username: String,
    pub password: String,
    pub cas_base: String,
    pub cas_modulus: String,
    pub cas_exponent: String,
    /// CAS TGT/cookie 的持久化文件（每个附属一个，避免互相覆盖）。
    pub session_path: std::path::PathBuf,
    pub unified_base: String,
    pub passport_base: String,
}

impl ChaoxingSsoConfig {
    pub fn new(
        username: impl Into<String>,
        password: impl Into<String>,
        session_path: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
            cas_base: GZUS_CAS_BASE.to_owned(),
            cas_modulus: GZUS_CAS_MODULUS.to_owned(),
            cas_exponent: GZUS_CAS_EXPONENT.to_owned(),
            session_path: session_path.into(),
            unified_base: DEFAULT_UNIFIED_BASE.to_owned(),
            passport_base: DEFAULT_PASSPORT_BASE.to_owned(),
        }
    }
}

/// 把 SSO 拿到的 cookie 写成 chaoxing 插件的 `cookies.json`
/// （`[{domain,name,value}]`，原子替换）。
pub fn write_cookies(path: &std::path::Path, cookies: &[CookieTriple]) -> Result<()> {
    #[derive(serde::Serialize)]
    struct Row<'a> {
        domain: &'a str,
        name: &'a str,
        value: &'a str,
    }
    let rows: Vec<Row> = cookies
        .iter()
        .map(|(domain, name, value)| Row {
            domain,
            name,
            value,
        })
        .collect();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建目录失败: {}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string(&rows)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn build_http(jar: &Arc<CasJar>, hosts: &[(&str, u16)]) -> reqwest::Client {
    crate::util::with_dns_fallback(
        crate::util::http_client_builder()
            .user_agent(BROWSER_UA)
            .cookie_provider(jar.clone()),
        hosts,
    )
    .build()
    .expect("reqwest client build")
}

/// 登录一次，返回 `.chaoxing.com` 域的 cookie 列表。
pub async fn login(cfg: &ChaoxingSsoConfig) -> Result<Vec<CookieTriple>> {
    let unified = cfg.unified_base.trim_end_matches('/').to_owned();
    let passport = cfg.passport_base.trim_end_matches('/').to_owned();
    let service = format!("{unified}/login_auth/v2/cas/{UNIFIED_SCHOOL_PATH}/index");

    let jar: Arc<CasJar> = Arc::new(CasJar::default());
    let hosts = [
        (host_of(&cfg.cas_base), 443u16),
        (host_of(&unified), 443),
        (host_of(&passport), 443),
        (host_of(DEFAULT_HOME), 443),
    ];
    let host_refs: Vec<(&str, u16)> = hosts.iter().map(|(h, p)| (h.as_str(), *p)).collect();
    let http = build_http(&jar, &host_refs);

    // 1) 统一认证入口：种 cookie / refer 上下文（失败不致命）。
    let _ = http
        .get(format!(
            "{unified}/login_auth/v2/{UNIFIED_SCHOOL_PATH}/init"
        ))
        .query(&[("refer", DEFAULT_HOME)])
        .send()
        .await;

    // 2) 正方 CAS（自动验证码）→ TGT → ST。
    let cas = CasClient::with_parts(
        CasConfig {
            cas_base: cfg.cas_base.clone(),
            modulus: cfg.cas_modulus.clone(),
            exponent: cfg.cas_exponent.clone(),
            username: Some(cfg.username.clone()),
            password: Some(cfg.password.clone()),
            service: service.clone(),
            session_path: cfg.session_path.clone(),
            extra_hosts: vec![host_of(&unified), host_of(&passport)],
        },
        jar.clone(),
        http.clone(),
    );
    cas.restore_session();
    let tgt = cas.auto_login(3).await?;
    let st = cas.service_ticket(&tgt).await?;

    // 3) 验票页：拿 data/time/enc。
    let html = http
        .get(&service)
        .query(&[("ticket", st.as_str())])
        .header("Referer", format!("{}/", DEFAULT_HOME))
        .send()
        .await
        .context("超星统一认证验票失败")?
        .text()
        .await
        .context("超星验票页读取失败")?;
    let (data, time, enc) = extract_sso_params(&html)
        .context("超星验票页缺少 data/time/enc 参数（页面结构可能变更）")?;

    // 4) 建立统一认证会话。
    let status: serde_json::Value = http
        .get(format!(
            "{unified}/login_auth/v2/cas/{UNIFIED_SCHOOL_PATH}/login"
        ))
        .query(&[
            ("data", data.as_str()),
            ("time", time.as_str()),
            ("enc", enc.as_str()),
            ("displayName", ""),
            ("userRole", ""),
        ])
        .send()
        .await
        .context("超星会话建立请求失败")?
        .json()
        .await
        .context("超星会话建立响应不是 JSON")?;
    if status.get("status") != Some(&serde_json::Value::Bool(true)) {
        bail!("超星统一认证会话建立被拒：{status}");
    }

    // 5) 迁移到学习通网页会话；再访问首页补全 cookie。
    let _ = http.get(format!("{passport}/wlogin")).send().await;
    let _ = http.get(DEFAULT_HOME).send().await;

    let cookies: Vec<CookieTriple> = jar
        .snapshot()
        .into_iter()
        .filter(|(domain, _, _)| domain.trim_start_matches('.').ends_with("chaoxing.com"))
        .collect();
    if !cookies
        .iter()
        .any(|(_, name, value)| (name == "_uid" || name == "UID") && !value.is_empty())
    {
        bail!(
            "统一认证已通过，但没拿到学习通会话 cookie（wlogin 未登入，cookies={}）",
            cookies
                .iter()
                .map(|(_, n, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
    }
    Ok(cookies)
}

fn extract_sso_params(html: &str) -> Option<(String, String, String)> {
    let grab = |name: &str| -> Option<String> {
        let re = Regex::new(&format!(r#"var\s+{name}\s*=\s*"([^"]+)""#)).ok()?;
        Some(re.captures(html)?.get(1)?.as_str().to_owned())
    };
    Some((grab("data")?, grab("time")?, grab("enc")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sso_params_extract_from_verify_page() {
        let html = r#"<script>var data = "abc"; var time = "123"; var enc = "xyz";</script>"#;
        assert_eq!(
            extract_sso_params(html),
            Some(("abc".into(), "123".into(), "xyz".into()))
        );
        assert_eq!(extract_sso_params("<html></html>"), None);
    }

    #[test]
    fn cookie_filter_keeps_only_chaoxing_domains() {
        let jar = CasJar::default();
        jar.restore(&[
            ("chaoxing.com".into(), "_uid".into(), "42".into()),
            (
                "passport2.chaoxing.com".into(),
                "fid".into(),
                "30155".into(),
            ),
            ("gzus.edu.cn".into(), "JSESSIONID".into(), "x".into()),
        ]);
        let kept: Vec<CookieTriple> = jar
            .snapshot()
            .into_iter()
            .filter(|(d, _, _)| d.trim_start_matches('.').ends_with("chaoxing.com"))
            .collect();
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().any(|(_, n, _)| n == "_uid"));
        assert!(!kept.iter().any(|(d, _, _)| d.contains("gzus")));
    }
}
