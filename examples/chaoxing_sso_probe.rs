//! 手动探针：正方 CAS → 超星统一认证 → 学习通 `.chaoxing.com` cookie。
//!
//! 用法（凭证只从配置文件/环境读，探针不打印任何值）：
//!   cargo run --example chaoxing_sso_probe -- ru41.toml
//!
//! 判据：打印 `ok: N cookies` 且含 `_uid`/`fid`，说明 SSO 链在真实上游打通。

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Jwxt {
    username: Option<String>,
    password: Option<String>,
    cas_base: Option<String>,
    cas_modulus: Option<String>,
    cas_exponent: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Chaoxing {
    login_mode: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "ru41.toml".into());
    let text = std::fs::read_to_string(&path).with_context(|| format!("读取 {path} 失败"))?;
    let value: toml::Value = toml::from_str(&text).context("解析 toml 失败")?;
    let sources = value.get("sources");
    let jwxt: Jwxt = match sources.and_then(|s| s.get("jwxt")) {
        Some(value) => Jwxt::deserialize(value.clone()).context("解析 [sources.jwxt] 失败")?,
        None => Jwxt::default(),
    };
    let chaoxing: Chaoxing = match sources.and_then(|s| s.get("chaoxing")) {
        Some(value) => {
            Chaoxing::deserialize(value.clone()).context("解析 [sources.chaoxing] 失败")?
        }
        None => Chaoxing::default(),
    };

    println!(
        "mode={:?}",
        chaoxing
            .login_mode
            .or_else(|| std::env::var("RU41_XXT_LOGIN_MODE").ok())
            .unwrap_or_else(|| "password".into())
    );

    let username = std::env::var("RU41_JWXT_USERNAME")
        .ok()
        .or(jwxt.username)
        .context("缺正方账号（RU41_JWXT_USERNAME 或 [sources.jwxt].username）")?;
    let password = std::env::var("RU41_JWXT_PASSWORD")
        .ok()
        .or(jwxt.password)
        .context("缺正方密码（RU41_JWXT_PASSWORD 或 [sources.jwxt].password）")?;

    let mut cfg = ru41::adapters::chaoxing_sso::ChaoxingSsoConfig::new(
        username,
        password,
        ".ru41/chaoxing/cas-session.json",
    );
    if let Some(base) = jwxt.cas_base {
        cfg.cas_base = base;
    }
    if let Some(modulus) = jwxt.cas_modulus {
        cfg.cas_modulus = modulus;
    }
    if let Some(exponent) = jwxt.cas_exponent {
        cfg.cas_exponent = exponent;
    }

    let cookies = ru41::adapters::chaoxing_sso::login(&cfg).await?;
    let names: Vec<&str> = cookies.iter().map(|(_, name, _)| name.as_str()).collect();
    println!("ok: {} cookies, names={names:?}", cookies.len());
    Ok(())
}
