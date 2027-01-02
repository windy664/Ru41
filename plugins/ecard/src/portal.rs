//! 虚拟校园卡门户（ecarduser）的 SSO 会话。
//!
//! 复用学校 CAS（与教务/智慧树同一套 `CasClient`）：
//!
//! ```text
//! CAS TGT → ST(service = {sso}/login?redirectUrl=BASE64<{portal}/index/>&t=12)
//!   → GET service&ticket=ST
//!   → 302 到 {portal}/index/?token=node0...
//! ```
//!
//! 拿到的 `token` 与小程序 token 等价，都用于 `powerfee/getBalance`；
//! 区别是它能靠 CAS 自动续期，不必等小程序 token 过期后人工抓包。
//!
//! ⚠️ service 必须是**单斜杠** `/login`、不能带尾随 `&`；浏览器里看到的
//! `//login` 在纯 HTTP 下会超时（2026-12-14 实测），单斜杠反而能被 CAS 受理。

use anyhow::{Context, Result};
use base64::Engine as _;
use ru41::adapters::cas_login::{CasClient, CasConfig, host_of};
use std::path::PathBuf;

/// 门户 SSO 配置（由 [sources.ecard] 解析）。
#[derive(Debug, Clone)]
pub struct PortalConfig {
    /// sso 跳板基址（如 https://sso.gzus.edu.cn）。
    pub sso_base: String,
    /// 虚拟校园卡基址（如 https://ecarduser.gzus.edu.cn）。
    pub portal_base: String,
    pub cas_base: String,
    pub cas_modulus: String,
    pub cas_exponent: String,
    pub username: Option<String>,
    pub password: Option<String>,
    /// CAS TGT + cookie 的持久化路径。
    pub session_path: PathBuf,
}

/// 门户会话：CAS 客户端 + 门户 token。
#[derive(Clone)]
pub struct PortalSession {
    cas: CasClient,
    service: String,
    portal_base: String,
}

impl PortalSession {
    pub fn new(config: &PortalConfig) -> Self {
        let service = portal_service(&config.sso_base, &config.portal_base);
        let cas = CasClient::new(CasConfig {
            cas_base: config.cas_base.clone(),
            modulus: config.cas_modulus.clone(),
            exponent: config.cas_exponent.clone(),
            username: config.username.clone(),
            password: config.password.clone(),
            service: service.clone(),
            session_path: config.session_path.clone(),
            extra_hosts: vec![host_of(&config.sso_base), host_of(&config.portal_base)],
        });
        Self {
            cas,
            service,
            portal_base: config.portal_base.trim_end_matches('/').to_owned(),
        }
    }

    /// 已有会话里的 token（进程重启后从 cas-session.json 的 cookie 快照恢复）。
    pub fn existing_token(&self) -> Option<String> {
        self.cas.jar().get("token")
    }

    /// 取一个可用 token：优先复用会话里的，没有再走 SSO。
    pub async fn token(&self) -> Result<String> {
        if let Some(token) = self.existing_token() {
            return Ok(token);
        }
        self.refresh().await
    }

    /// 强制重走 SSO（token 失效时）。
    pub async fn refresh(&self) -> Result<String> {
        // 先试持久化 TGT 换 ST（免验证码）；TGT 失效才走自动登录。
        // ST 只换一次：CAS 验票端点有限流，别为探测再打一遍。
        let (tgt, first_st) = match self.cas.load_session().cas_tgt {
            Some(tgt) => match self.cas.service_ticket(&tgt).await {
                Ok(st) => (tgt, Some(st)),
                Err(_) => {
                    let _ = self.cas.clear_tgt();
                    (self.cas.auto_login(3).await?, None)
                }
            },
            None => (self.cas.auto_login(3).await?, None),
        };
        let st = match first_st {
            Some(st) => st,
            None => self.cas.service_ticket(&tgt).await?,
        };
        let callback = format!(
            "{}{}ticket={}",
            self.service,
            if self.service.contains('?') { "&" } else { "?" },
            st
        );
        let (final_url, _) = self.cas.get_text(&callback).await?;
        let token = token_from_url(&final_url)
            .or_else(|| self.cas.jar().get("token"))
            .with_context(|| format!("门户登录后没拿到 token（落点 {}）", truncate(&final_url)))?;
        // 把本次门户 cookie 与 TGT 一起落盘，下次启动直接复用。
        let _ = self.cas.persist_tgt(&tgt);
        eprintln!("[ecard] 门户 SSO 已刷新（token 已写入会话文件）");
        Ok(token)
    }
}

/// 门户页里默认绑定的房间（`/powerfee/index` 的隐藏表单就是本人宿舍）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultRoom {
    pub impl_type: String,
    pub school_area_no: String,
    pub building_no: String,
    pub room_num: String,
    /// 展示名（如「广州校区 书院楼V栋 V#541」）。
    pub label: String,
}

impl PortalSession {
    /// 抓 `/powerfee/index`，解析本人默认房间（无需任何房间配置）。
    pub async fn default_room(&self, token: &str) -> Result<DefaultRoom> {
        let url = format!("{}/powerfee/index?token={token}", self.portal_base);
        let (final_url, html) = self.cas.get_text(&url).await?;
        parse_default_room(&html).with_context(|| {
            let head: String = html.chars().take(160).collect();
            format!(
                "门户水电页没有默认房间（落点 {}，{} 字节，开头 {head:?}）",
                truncate(&final_url),
                html.len()
            )
        })
    }
}

pub fn parse_default_room(html: &str) -> Option<DefaultRoom> {
    let grab = |pattern: &str| -> Option<String> {
        let re = regex::Regex::new(pattern).ok()?;
        Some(re.captures(html)?.get(1)?.as_str().to_owned())
    };
    let impl_type = grab(r#"id="implType"[^>]*value="([^"]*)""#)?;
    let school_area_no = grab(r#"name="schoolAreaNo"[^>]*value="([^"]*)""#)?;
    let building_no = grab(r#"name="buildingNo"[^>]*value="([^"]*)""#)?;
    let room_num = grab(r#"name="roomNum"[^>]*value="([^"]*)""#)?;
    let label = grab(r#"id="roomChoose"[^>]*value="([^"]*)""#)
        .unwrap_or_else(|| format!("{} {}", building_no, room_num));
    Some(DefaultRoom {
        impl_type,
        school_area_no,
        building_no,
        room_num,
        label,
    })
}

/// 构造 CAS 的 service：单斜杠 `/login` + `BASE64<portal /index/>` + `t=12`。
pub fn portal_service(sso_base: &str, portal_base: &str) -> String {
    let target = format!("{}/index/", portal_base.trim_end_matches('/'));
    let encoded = base64::engine::general_purpose::STANDARD
        .encode(target)
        .trim_end_matches('=')
        .replace('+', "%2B");
    format!(
        "{}/login?redirectUrl=BASE64{}&t=12",
        sso_base.trim_end_matches('/'),
        encoded
    )
}

fn token_from_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    parsed
        .query_pairs()
        .find(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())
}

fn truncate(text: &str) -> String {
    const MAX: usize = 140;
    if text.len() <= MAX {
        return text.to_owned();
    }
    let mut end = MAX;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_uses_single_slash_and_base64_without_padding() {
        let service = portal_service("https://sso.gzus.edu.cn/", "https://ecarduser.gzus.edu.cn/");
        assert_eq!(
            service,
            "https://sso.gzus.edu.cn/login?redirectUrl=BASE64aHR0cHM6Ly9lY2FyZHVzZXIuZ3p1cy5lZHUuY24vaW5kZXgv&t=12"
        );
    }

    #[test]
    fn default_room_parses_hidden_form() {
        let html = r#"
        <input id="implType" name="implType" type="text" value="CGCOMMON1111" style="display: none;"/>
        <input type="text" id="roomChoose" name="roomChooseText" readonly value="广州校区   书院楼V栋   V#541"/>
        <input type="text" name="schoolAreaNo" style="display: none;" value="81" class="bind"/>
        <input type="text" name="buildingNo" style="display: none;" value="1859" class="bind"/>
        <input type="text" name="roomNum" style="display: none;" value="2158" class="bind"/>
        "#;
        let room = parse_default_room(html).expect("默认房间");
        assert_eq!(room.impl_type, "CGCOMMON1111");
        assert_eq!(room.school_area_no, "81");
        assert_eq!(room.building_no, "1859");
        assert_eq!(room.room_num, "2158");
        assert!(room.label.contains("书院楼V栋"));
        assert!(parse_default_room("<html></html>").is_none());
    }

    #[test]
    fn token_from_landing_url() {
        assert_eq!(
            token_from_url("https://ecarduser.gzus.edu.cn/index/?token=node0abc").as_deref(),
            Some("node0abc")
        );
        assert_eq!(token_from_url("https://x/index/"), None);
    }
}
