use anyhow::Result;
use serde::Deserialize;
use std::path::{Path, PathBuf};

use crate::service::ZhihuishuConfig;
use crate::sso::SsoConfig;

/// 智慧树作业提醒配置；zhihuishu poll/run 使用。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ZhihuishuSection {
    /// sidecar 采集器写出的报告文件路径；默认 .ru41/zhihuishu/report.json。
    pub report_path: Option<String>,
    /// 截止前 N 天开始每日提醒，默认 3。
    pub deadline_days: Option<i64>,
    /// zhihuishu run 的轮询间隔（秒），默认 21600（6 小时）。
    pub interval_secs: Option<u64>,
    /// 新任务与临近截止是否经默认通知出口推送（[notify] channel）；默认 true。
    pub notify: Option<bool>,
    /// 是否把未完成作业自动写进待办（todo_item），平台完成时自动勾选；默认 true。
    pub todo_sync: Option<bool>,
    /// 是否把作业清单同步进 Obsidian Vault 的课程目录（需 [obsidian] 已配置）；默认 true。
    pub vault_sync: Option<bool>,
    /// Vault 内课程所在学期目录；默认 01-Courses-课程/2026-Fall-大一上。
    pub vault_course_dir: Option<String>,
    /// 智慧树课程名 → Vault 课程目录名映射；缺省用内置的当前学期映射，未映射课程按原名建目录。
    #[serde(default)]
    pub vault_courses: Option<std::collections::BTreeMap<String, String>>,
    /// 任务目录策略："all"（默认，每个任务都建目录）或 "substantive"
    /// （只有实质作业——有正文要求或附件——才建目录，纯在线任务不进 vault）。
    pub vault_task_dirs: Option<String>,
    /// 忽略名单：平台误采的任务（随堂练习、分层选做等不是真作业的条目）。
    /// 每项形如 `课程关键字｜作业关键字`（两边都命中才忽略），
    /// 或只写作业关键字（任意课程下同名即忽略）。
    #[serde(default)]
    pub ignore_tasks: Option<Vec<String>>,
    /// 报告超过多少小时没更新就算「数据已过期」；默认 30（采集器每晚跑一次）。
    /// 过期时作业清单会自己提示，并每日提醒一次——采集失败静默只会让人以为"没刷新"。
    pub stale_after_hours: Option<u64>,
    /// 学校统一身份认证账号（学号）。智慧树走机构 SSO，这一项与教务是同一个账号；
    /// 不写时按 RU41_ZHS_SSO_USERNAME → RU41_JWXT_USERNAME 顺序取环境变量。
    pub sso_username: Option<String>,
    /// 学校统一身份认证密码；同上，环境变量 RU41_ZHS_SSO_PASSWORD → RU41_JWXT_PASSWORD。
    pub sso_password: Option<String>,
    /// 是否由 Ru41 负责登录态续期（纯 HTTP SSO，写回 sidecar 的 cookies.json）；默认 true。
    /// 关掉之后 cookies.json 只能手工维护。
    pub sso: Option<bool>,
    /// 登录方式：sso（默认）/ password（TODO）/ qrcode。
    pub login_method: Option<String>,
    /// 扫码确认后回跳的智慧树 service；默认 onlineservice-api 的 gologin。
    pub qr_service: Option<String>,
    /// CAS 基址；默认学校联奕 lyuapServer（与 jwxt 同一台）。
    pub cas_base: Option<String>,
    /// CAS 前端 RSA modulus（hex）；校方换密钥时才需要覆盖。
    pub cas_modulus: Option<String>,
    /// CAS 前端 RSA exponent（hex）。
    pub cas_exponent: Option<String>,
    /// CAS 的 service 覆盖；默认智慧树机构登录受理入口，通常不需要改。
    pub service: Option<String>,
    /// sidecar 的 cookies.json；默认与 report_path 同目录（sidecar 数据根）。
    pub cookie_path: Option<String>,
    /// 学校统一身份认证凭据文件（JSON: {"username","password"}，0600）；
    /// 默认与 cookies.json 同目录的 cas_creds.json。容器里用它代替环境变量，
    /// 密码就不会出现在 docker inspect / 配置里。
    pub cas_creds_path: Option<String>,
    /// SSO 会话（CAS TGT）持久化路径；默认 .ru41/zhihuishu/session.json。
    pub sso_session_path: Option<String>,
    /// 登录态自检/续期间隔（秒），默认 1800（30 分钟）。
    pub login_interval_secs: Option<u64>,
}

/// 从 {"username","password"} 读学校统一身份认证凭据；缺字段或空值返回 None。
fn creds_from_file(path: &Path) -> Option<(String, String)> {
    let raw = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let username = value
        .get("username")
        .and_then(|v| v.as_str())?
        .trim()
        .to_owned();
    let password = value
        .get("password")
        .and_then(|v| v.as_str())?
        .trim()
        .to_owned();
    (!username.is_empty() && !password.is_empty()).then_some((username, password))
}

impl ZhihuishuSection {
    /// run 的轮询间隔（秒）默认值；tracker 装配与 schedule list 共用这一份。
    pub const DEFAULT_INTERVAL_SECS: u64 = 21_600;
    /// sidecar 报告路径默认值。
    /// 智慧树课程名 → Vault 目录名的内置映射（按 2026 秋实际课程核对）。
    /// 目录名以教务课表名为准；平台课名带前缀/后缀的映射到同一目录，
    /// 平台课名与课表一致的不必出现（默认同名）。
    pub const DEFAULT_COURSE_MAP: &[(&str, &str)] = &[
        ("26-27-1思想道德与法治", "思想道德与法治"),
        ("26-27（1）思想道德与法治", "思想道德与法治"),
        ("大学英语", "大学英语I（综合基础）"),
        ("形势与政策-2026-2027-1", "形势与政策 I"),
    ];
    pub const DEFAULT_REPORT_PATH: &str = ".ru41/zhihuishu/report.json";
    /// SSO 会话（TGT）默认路径。
    pub const DEFAULT_SSO_SESSION_PATH: &str = ".ru41/zhihuishu/session.json";
    /// 登录态自检间隔默认值（秒）：polymas 会话按天级过期，半小时一次足够，
    /// 且失效后最迟半小时内就能被换新，不必等下一轮采集。
    pub const DEFAULT_LOGIN_INTERVAL_SECS: u64 = 1_800;

    /// 解析 SSO 配置：CAS 与智慧树 service 都是常量，可变的部分只有凭证与两个路径。
    pub fn resolved_sso(&self) -> Result<SsoConfig> {
        let report = Path::new(
            self.report_path
                .as_deref()
                .unwrap_or(Self::DEFAULT_REPORT_PATH),
        );
        let cookie_path = self
            .cookie_path
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| report.with_file_name("cookies.json"));
        let session_path = self
            .sso_session_path
            .clone()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(Self::DEFAULT_SSO_SESSION_PATH));
        let non_empty = |value: String| {
            let trimmed = value.trim().to_owned();
            (!trimmed.is_empty()).then_some(trimmed)
        };
        let mut username = std::env::var("RU41_ZHS_SSO_USERNAME")
            .ok()
            .and_then(non_empty)
            .or_else(|| std::env::var("RU41_JWXT_USERNAME").ok().and_then(non_empty))
            .or_else(|| self.sso_username.clone().and_then(non_empty));
        let mut password = std::env::var("RU41_ZHS_SSO_PASSWORD")
            .ok()
            .and_then(non_empty)
            .or_else(|| std::env::var("RU41_JWXT_PASSWORD").ok().and_then(non_empty))
            .or_else(|| self.sso_password.clone().and_then(non_empty));
        // 容器里凭据放数据目录的 cas_creds.json（0600，只有容器用户可读）：
        // 不进环境变量、不进配置，docker inspect 里看不到密码。
        if username.is_none() || password.is_none() {
            let creds_path = self
                .cas_creds_path
                .clone()
                .map(PathBuf::from)
                .unwrap_or_else(|| cookie_path.with_file_name("cas_creds.json"));
            if let Some((file_user, file_pass)) = creds_from_file(&creds_path) {
                username.get_or_insert(file_user);
                password.get_or_insert(file_pass);
            }
        }
        Ok(SsoConfig {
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
            username,
            password,
            service: self.service.clone(),
            cookie_path,
            session_path,
        })
    }

    /// 登录续期是否具备必要条件（开关打开 + 有学号密码）。
    pub fn sso_ready(&self) -> bool {
        self.sso.unwrap_or(true)
            && self
                .resolved_sso()
                .map(|c| c.username.is_some() && c.password.is_some())
                .unwrap_or(false)
    }

    /// 由 [sources.zhihuishu] 解析出运行时配置；默认值只定义在这里。
    pub fn resolved(&self, notify_target: String) -> Result<ZhihuishuConfig> {
        let vault_courses: std::collections::BTreeMap<String, String> =
            self.vault_courses.clone().unwrap_or_else(|| {
                Self::DEFAULT_COURSE_MAP
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            });
        Ok(ZhihuishuConfig {
            report_path: self
                .report_path
                .clone()
                .unwrap_or_else(|| Self::DEFAULT_REPORT_PATH.into())
                .into(),
            attachments_dir: {
                // file 字段相对 sidecar 数据根(形如 attachments/{task_id}/{name})
                let report = self
                    .report_path
                    .clone()
                    .unwrap_or_else(|| Self::DEFAULT_REPORT_PATH.into());
                std::path::Path::new(&report)
                    .parent()
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|| ".".into())
            },
            deadline_days: self.deadline_days.unwrap_or(3),
            interval_secs: self.interval_secs.unwrap_or(Self::DEFAULT_INTERVAL_SECS),
            todo_sync: self.todo_sync.unwrap_or(true),
            vault_sync: self.vault_sync.unwrap_or(true),
            vault_course_dir: self
                .vault_course_dir
                .clone()
                .unwrap_or_else(|| "01-Courses-课程/2026-Fall-大一上".into()),
            vault_courses,
            vault_task_dirs: ru41::ports::vault::VaultTaskDirs::parse(
                self.vault_task_dirs.as_deref(),
            )?,
            ignore_tasks: self.ignore_tasks.clone().unwrap_or_default(),
            stale_after_hours: self.stale_after_hours.unwrap_or(30),
            notify_target,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creds_from_file_reads_username_and_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cas_creds.json");
        std::fs::write(&path, r#"{"username":"20241234","password":"secret"}"#).unwrap();
        assert_eq!(
            creds_from_file(&path),
            Some(("20241234".to_owned(), "secret".to_owned()))
        );
    }

    #[test]
    fn creds_from_file_rejects_missing_or_empty_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cas_creds.json");
        std::fs::write(&path, r#"{"username":"20241234","password":""}"#).unwrap();
        assert_eq!(creds_from_file(&path), None);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(creds_from_file(&path), None);
        assert_eq!(creds_from_file(&dir.path().join("absent.json")), None);
    }

    #[test]
    fn resolved_sso_falls_back_to_cas_creds_file_next_to_cookies() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("cas_creds.json"),
            r#"{"username":"20241234","password":"secret"}"#,
        )
        .unwrap();
        let section = ZhihuishuSection {
            report_path: Some(
                dir.path()
                    .join("report.json")
                    .to_string_lossy()
                    .into_owned(),
            ),
            // 明确清掉可能存在的环境变量影响
            sso_username: None,
            sso_password: None,
            ..Default::default()
        };
        let sso = section.resolved_sso().unwrap();
        assert_eq!(sso.username.as_deref(), Some("20241234"));
        assert_eq!(sso.password.as_deref(), Some("secret"));
        assert_eq!(sso.cookie_path, dir.path().join("cookies.json"));
    }
}
