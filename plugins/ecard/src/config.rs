use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::PathBuf;

use crate::portal::PortalConfig;
use crate::service::EcardConfig;
use crate::source::EcardRoom;

/// 校园卡水电监控配置；ecard poll/run 使用。协议见 docs/ecard-waterfee.md。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EcardSection {
    /// ecard 平台 API 基址（如 https://ecarduser.<school>.edu.cn），学校域名只存本地。
    pub base_url: Option<String>,
    /// ecard 平台 token（建议用环境变量 RU41_ECARD_TOKEN 注入，勿提交）。
    pub token: Option<String>,
    /// 虚拟校园卡门户 SSO：sso 跳板基址（如 https://sso.gzus.edu.cn）。
    /// 配了 sso_base + portal_base 且能拿到 CAS 账密时，优先走门户会话。
    pub sso_base: Option<String>,
    /// 虚拟校园卡基址（如 https://ecarduser.gzus.edu.cn）。
    pub portal_base: Option<String>,
    /// CAS 基址 / RSA 公钥覆盖（默认学校联奕 CAS）。
    pub cas_base: Option<String>,
    pub cas_modulus: Option<String>,
    pub cas_exponent: Option<String>,
    /// CAS 账密；默认复用 RU41_JWXT_USERNAME / RU41_JWXT_PASSWORD。
    pub username: Option<String>,
    pub password: Option<String>,
    /// CAS TGT + cookie 的持久化路径；默认 .ru41/ecard/cas-session.json。
    pub sso_session_path: Option<String>,
    /// 房间定位参数（getBalance 四项）。
    pub impl_type: Option<String>,
    pub school_area_no: Option<String>,
    pub building_no: Option<String>,
    pub room_num: Option<String>,
    /// 电量低余额阈值（度），默认 10。
    pub power_threshold: Option<f64>,
    /// 水量低余额阈值（吨），默认 1。
    pub water_threshold: Option<f64>,
    /// ecard run 的轮询间隔（秒），默认 86400（每日）。
    pub interval_secs: Option<u64>,
    /// 低余额时是否经默认通知出口提醒；默认 true。
    pub notify: Option<bool>,
    /// 每日推送余额日报（健康读数也发一条）；默认 false。
    pub daily_report: Option<bool>,
}

impl EcardSection {
    /// run 的轮询间隔（秒）默认值；tracker 装配与 schedule list 共用这一份。
    pub const DEFAULT_INTERVAL_SECS: u64 = 86_400;
    /// 低余额提醒阈值默认值。
    pub const DEFAULT_POWER_THRESHOLD: f64 = 10.0;
    pub const DEFAULT_WATER_THRESHOLD: f64 = 1.0;
    /// 门户 SSO 会话文件默认路径（容器内 /data 可写；裸机按需覆盖）。
    pub const DEFAULT_SSO_SESSION_PATH: &str = ".ru41/ecard/cas-session.json";

    /// CAS 账号：ECARD 优先，教务兜底（与图书馆同一套复用规则）。
    fn resolve_username(&self) -> Option<String> {
        Self::first_non_empty(&[
            std::env::var("RU41_ECARD_USERNAME").ok(),
            std::env::var("RU41_JWXT_USERNAME").ok(),
            self.username.clone(),
        ])
    }

    fn resolve_password(&self) -> Option<String> {
        Self::first_non_empty(&[
            std::env::var("RU41_ECARD_PASSWORD").ok(),
            std::env::var("RU41_JWXT_PASSWORD").ok(),
            self.password.clone(),
        ])
    }

    fn first_non_empty(candidates: &[Option<String>]) -> Option<String> {
        candidates
            .iter()
            .find_map(|c| c.as_deref().map(str::trim).filter(|v| !v.is_empty()))
            .map(str::to_owned)
    }

    /// 门户 SSO 是否真正可用（配了 sso/portal 且能拿到 CAS 账密）。
    pub fn portal_ready(&self) -> bool {
        self.portal_config()
            .is_some_and(|p| p.username.is_some() && p.password.is_some())
    }

    /// 门户 SSO 配置（只检查 sso/portal 基址；账密缺失时由 `portal_ready` 判定）。
    pub fn portal_config(&self) -> Option<PortalConfig> {
        let sso_base = self.sso_base.as_deref()?.trim().trim_end_matches('/');
        let portal_base = self.portal_base.as_deref()?.trim().trim_end_matches('/');
        if sso_base.is_empty() || portal_base.is_empty() {
            return None;
        }
        Some(PortalConfig {
            sso_base: sso_base.to_owned(),
            portal_base: portal_base.to_owned(),
            cas_base: self
                .cas_base
                .clone()
                .unwrap_or_else(|| ru41::adapters::cas::GZUS_CAS_BASE.to_owned()),
            cas_modulus: self
                .cas_modulus
                .clone()
                .unwrap_or_else(|| ru41::adapters::cas::GZUS_CAS_MODULUS.to_owned()),
            cas_exponent: self
                .cas_exponent
                .clone()
                .unwrap_or_else(|| ru41::adapters::cas::GZUS_CAS_EXPONENT.to_owned()),
            username: self.resolve_username(),
            password: self.resolve_password(),
            session_path: PathBuf::from(
                self.sso_session_path
                    .as_deref()
                    .unwrap_or(Self::DEFAULT_SSO_SESSION_PATH),
            ),
        })
    }

    /// 由 [sources.ecard] 解析出运行时配置；默认值与 RU41_ECARD_TOKEN 兜底只定义在这里。
    pub fn resolved(&self, notify_target: String) -> Result<EcardConfig> {
        // 凭证不在配置解析阶段强制：只有要查余额的容器才需要它；
        // 只读快照的容器没有 token 也能加载插件。
        let token = std::env::var("RU41_ECARD_TOKEN")
            .ok()
            .or_else(|| self.token.clone())
            .filter(|t| !t.trim().is_empty());
        let room = EcardRoom {
            impl_type: self
                .impl_type
                .clone()
                .context("sources.ecard.impl_type required")?,
            school_area_no: self
                .school_area_no
                .clone()
                .context("sources.ecard.school_area_no required")?,
            building_no: self
                .building_no
                .clone()
                .context("sources.ecard.building_no required")?,
            room_num: self
                .room_num
                .clone()
                .context("sources.ecard.room_num required")?,
        };
        Ok(EcardConfig {
            room,
            token,
            portal: self
                .portal_config()
                .filter(|p| p.username.is_some() && p.password.is_some()),
            power_threshold: self
                .power_threshold
                .unwrap_or(Self::DEFAULT_POWER_THRESHOLD),
            water_threshold: self
                .water_threshold
                .unwrap_or(Self::DEFAULT_WATER_THRESHOLD),
            interval_secs: self.interval_secs.unwrap_or(Self::DEFAULT_INTERVAL_SECS),
            notify_target,
            daily_report: self.daily_report.unwrap_or(false),
        })
    }

    /// 配置是否已齐（schedule list 的 enabled 判定与装配共用同一套检查）。
    pub fn is_ready(&self) -> bool {
        self.base_url.is_some()
            && self.impl_type.is_some()
            && self.school_area_no.is_some()
            && self.building_no.is_some()
            && self.room_num.is_some()
            && (self.token.is_some()
                || std::env::var("RU41_ECARD_TOKEN").is_ok()
                || self.portal_ready())
    }
}
