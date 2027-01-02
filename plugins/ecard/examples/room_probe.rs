//! 手动探针：门户 SSO 后从 `/powerfee/index` 解析本人默认宿舍（不需要房间配置）。
//!
//!   cargo run --example room_probe -- ../../ru41.toml
//!
//! 只打印房间号/楼栋与展示名（不含 token/密码）。

use anyhow::{Context, Result};
use ru41_plugin_ecard::portal::{PortalConfig, PortalSession};

#[tokio::main]
async fn main() -> Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "ru41.toml".into());
    let text = std::fs::read_to_string(&path)?;
    let value: toml::Value = toml::from_str(&text)?;
    let jwxt = value
        .get("sources")
        .and_then(|s| s.get("jwxt"))
        .cloned()
        .unwrap_or(toml::Value::Table(Default::default()));
    let username = std::env::var("RU41_JWXT_USERNAME")
        .ok()
        .or_else(|| jwxt.get("username")?.as_str().map(str::to_owned))
        .context("缺正方账号")?;
    let password = std::env::var("RU41_JWXT_PASSWORD")
        .ok()
        .or_else(|| jwxt.get("password")?.as_str().map(str::to_owned))
        .context("缺正方密码")?;

    let portal = PortalSession::new(&PortalConfig {
        sso_base: "https://sso.gzus.edu.cn".into(),
        portal_base: "https://ecarduser.gzus.edu.cn".into(),
        cas_base: ru41::adapters::cas::GZUS_CAS_BASE.into(),
        cas_modulus: ru41::adapters::cas::GZUS_CAS_MODULUS.into(),
        cas_exponent: ru41::adapters::cas::GZUS_CAS_EXPONENT.into(),
        username: Some(username),
        password: Some(password),
        session_path: ".ru41/ecard/room-probe-session.json".into(),
    });
    let token = portal.token().await?;
    let room = portal.default_room(&token).await?;
    println!(
        "ok: impl={} area={} building={} room={} label={}",
        room.impl_type, room.school_area_no, room.building_no, room.room_num, room.label
    );
    Ok(())
}
