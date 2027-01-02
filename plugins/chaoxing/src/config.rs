use anyhow::Result;
use serde::Deserialize;

/// 只读 `[sources.jwxt]` 里的 CAS 字段（不依赖 jwxt 插件 crate；
/// serde 默认忽略未知字段，所以 jwxt 段的其他键不会让它解析失败）。
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct JwxtSsoSection {
    username: Option<String>,
    password: Option<String>,
    cas_base: Option<String>,
    cas_modulus: Option<String>,
    cas_exponent: Option<String>,
}

/// 学习通签到监控运行时配置（由 ChaoxingSection::resolved 解析产出）。
#[derive(Debug, Clone)]
pub struct ChaoxingConfig {
    /// 登录手机号；None = 本容器不登录（只读缓存）。
    pub phone: Option<String>,
    /// 登录密码；None = 本容器不登录（只读缓存）。
    pub password: Option<String>,
    /// 会话 cookie 持久化路径。
    pub cookie_path: std::path::PathBuf,
    pub interval_secs: u64,
    /// 提醒投递目标（装配层按 [notify] 渠道解析）。
    pub notify_target: String,
    /// 自动签到：poll 发现待签活动时当场尝试（全类型；二维码 enc 为伪造值，
    /// 平台不校验真实性，被拒时打标记并回执）。
    pub auto_sign: bool,
    /// 课程 id → 手势轨迹（网格坐标数字串，如 "123654789"）。
    /// 平台只在签到窗口内下发正确轨迹；这里给的是老师长期用同一图案时的兜底。
    pub gesture_sign_codes: std::collections::BTreeMap<String, String>,
    /// 默认位置（坐标 + 地址文本）：位置/二维码签到的坐标缺省来源。
    pub default_location: Option<(f64, f64, String)>,
    /// 拍照签到默认照片路径；未配置且命令行未给 --photo 时用内置兜底照片。
    pub photo_path: Option<std::path::PathBuf>,
    /// 作业轮询间隔（秒）。
    pub work_poll_secs: u64,
    /// 截止前 N 天开始临期提醒。
    pub work_due_days: i64,
    /// 未交作业自动进待办、平台已交自动回勾。
    pub work_todo_sync: bool,
    /// 作业清单同步进 Obsidian 课程目录 + 跨平台作业总表。
    pub work_vault_sync: bool,
    /// Vault 内课程所在学期目录；None 表示不落 vault。
    pub vault_course_dir: Option<String>,
    /// 学习通课程名 → Vault 课程目录名映射。
    pub vault_courses: std::collections::BTreeMap<String, String>,
    /// 作业任务目录策略；substantive 下只给未交作业建目录。
    pub work_vault_task_dirs: ru41::ports::vault::VaultTaskDirs,
    /// enc 样本库路径（科研线：QR 窗口探测 + 照片解码样本的 JSONL 落盘）；
    /// None 关闭采集。缺省 /data/chaoxing/enc-samples.jsonl。
    pub enc_sample_path: Option<std::path::PathBuf>,
    /// 把本地行程/课表镜像到学习通日程；默认开。
    pub schedule_sync: bool,
    /// 日程镜像轮询间隔（秒），默认 600。
    pub schedule_sync_secs: u64,
    /// 日程镜像向前看多少天，默认 14。
    pub schedule_horizon_days: i64,
    /// 登录方式：`password`（fanyalogin，默认）或 `cas`（正方统一身份 → 超星）。
    pub login_mode: String,
    /// CAS 登录参数；`login_mode = "cas"` 且凭据齐全时才有值。
    pub cas: Option<ru41::adapters::chaoxing_sso::ChaoxingSsoConfig>,
}

/// 学习通签到监控配置；chaoxing poll/run/sign 使用。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChaoxingSection {
    /// 学习通手机号（建议用环境变量 RU41_XXT_PHONE 注入，勿提交）。
    pub phone: Option<String>,
    /// `password`（默认）或 `cas`；`cas` 复用 [sources.jwxt] / RU41_JWXT_* 账密。
    pub login_mode: Option<String>,
    /// 学习通密码（建议用环境变量 RU41_XXT_PASSWORD 注入，勿提交）。
    pub password: Option<String>,
    /// 会话 cookie 持久化路径；默认 .ru41/chaoxing/cookies.json。
    pub cookie_path: Option<String>,
    /// chaoxing run 的轮询间隔（秒），默认 60（签到窗口常为 1-2 分钟，
    /// 太疏会漏签；代价是每轮 3 个只读请求，介意风控可调大）。
    pub interval_secs: Option<u64>,
    /// 检测到待签活动是否经默认通知出口推送（[notify] channel）；默认 true。
    pub notify: Option<bool>,
    /// 自动签到：poll 发现待签活动时当场尝试签到（除二维码外全类型）。
    /// 平台拒绝后不自动重试；网络错误下轮自然重试。默认 false。
    pub auto_sign: Option<bool>,
    /// 课程 id → 手势轨迹（网格坐标数字串，如 "123654789"）。
    /// 平台只在签到窗口内下发正确轨迹；这里给的是老师长期用同一图案时的兜底。
    pub gesture_sign_codes: Option<std::collections::BTreeMap<String, String>>,
    /// 默认纬度（位置/二维码签到的坐标缺省来源，如教学楼）。
    pub default_lat: Option<f64>,
    /// 默认经度。
    pub default_lon: Option<f64>,
    /// 默认地址文本（位置签到的 address 参数，教师端可见）。
    pub default_addr: Option<String>,
    /// 拍照签到默认照片路径；缺省用内置兜底照片。
    pub photo_path: Option<String>,
    /// 作业轮询间隔（秒），默认 1800。作业列表请求比签到重，务必低频。
    pub work_poll_secs: Option<u64>,
    /// 截止前 N 天开始临期提醒，默认 3。
    pub work_due_days: Option<i64>,
    /// 未交作业自动进待办（平台已交时自动回勾），默认 true。
    pub work_todo_sync: Option<bool>,
    /// 作业清单同步进 Obsidian 课程目录 + 跨平台作业总表，默认 true。
    pub work_vault_sync: Option<bool>,
    /// Vault 内课程所在学期目录（与 [sources.zhihuishu] 指向同一目录实现聚合）。
    pub vault_course_dir: Option<String>,
    /// 学习通课程名 → Vault 课程目录名映射。
    pub vault_courses: Option<std::collections::BTreeMap<String, String>>,
    /// 作业任务目录策略："all"（默认）或 "substantive"。学习通作业说明
    /// 不含正文，"substantive" 下只为未交作业建目录，已交的空壳目录不再产生。
    pub work_vault_task_dirs: Option<String>,
    /// enc 样本库路径（科研线）；缺省开在 /data。
    pub enc_sample_path: Option<String>,
    /// 把本地行程/课表镜像到学习通日程；默认 true。
    pub schedule_sync: Option<bool>,
    /// 日程镜像轮询间隔（秒），默认 600。
    pub schedule_sync_secs: Option<u64>,
    /// 日程镜像向前看多少天，默认 14。
    pub schedule_horizon_days: Option<i64>,
}

impl ChaoxingSection {
    /// run 的轮询间隔（秒）默认值；tracker 装配与 schedule list 共用这一份。
    pub const DEFAULT_INTERVAL_SECS: u64 = 60;
    /// 作业轮询间隔（秒）默认值；作业列表请求重，务必低频。
    pub const DEFAULT_WORK_POLL_SECS: u64 = 1800;
    /// 临期提醒窗口（天）默认值。
    pub const DEFAULT_WORK_DUE_DAYS: i64 = 3;
    /// 日程镜像间隔（秒）默认值。
    pub const DEFAULT_SCHEDULE_SYNC_SECS: u64 = 600;
    /// 日程镜像向前看（天）默认值。
    pub const DEFAULT_SCHEDULE_HORIZON_DAYS: i64 = 14;
    /// cookie 持久化路径默认值。
    pub const DEFAULT_COOKIE_PATH: &str = ".ru41/chaoxing/cookies.json";
    /// Vault 学期目录默认值——必须与 sources.zhihuishu 的缺省一致，
    /// 两个平台的作业才聚合到同一目录（作业总表.md 也落在这里）。
    pub const DEFAULT_VAULT_COURSE_DIR: &str = "01-Courses-课程/2026-Fall-大一上";
    /// 学习通课程名 → Vault 课程目录名的内置映射（按 2026 秋实际课程核对）。
    /// 目录名以教务课表名为准；平台课名与课表一致的不必出现（默认同名）。
    pub const DEFAULT_COURSE_MAP: &[(&str, &str)] = &[("大学英语新视野", "大学英语I（综合基础）")];

    /// 由 [sources.chaoxing] 解析出运行时配置；默认值与凭证兜底只定义在这里。
    pub fn resolved(&self, notify_target: String) -> Result<ChaoxingConfig> {
        // 凭证不在配置解析阶段强制：只有要登录学习通的容器才需要它们；
        // 只读作业缓存的容器（worker）没有凭证也能加载插件。
        let phone = std::env::var("RU41_XXT_PHONE")
            .ok()
            .or_else(|| self.phone.clone())
            .filter(|v| !v.trim().is_empty());
        let password = std::env::var("RU41_XXT_PASSWORD")
            .ok()
            .or_else(|| self.password.clone())
            .filter(|v| !v.trim().is_empty());
        Ok(ChaoxingConfig {
            phone,
            password,
            cookie_path: self
                .cookie_path
                .clone()
                .unwrap_or_else(|| Self::DEFAULT_COOKIE_PATH.into())
                .into(),
            interval_secs: self.interval_secs.unwrap_or(Self::DEFAULT_INTERVAL_SECS),
            notify_target,
            auto_sign: self.auto_sign.unwrap_or(false),
            gesture_sign_codes: self.gesture_sign_codes.clone().unwrap_or_default(),
            default_location: match (
                self.default_lat,
                self.default_lon,
                self.default_addr.clone(),
            ) {
                (Some(lat), Some(lon), addr) => {
                    Some((lat, lon, addr.unwrap_or_else(|| "宿舍".to_owned())))
                }
                _ => None,
            },
            photo_path: self.photo_path.clone().map(std::path::PathBuf::from),
            work_poll_secs: self.work_poll_secs.unwrap_or(Self::DEFAULT_WORK_POLL_SECS),
            work_due_days: self.work_due_days.unwrap_or(Self::DEFAULT_WORK_DUE_DAYS),
            work_todo_sync: self.work_todo_sync.unwrap_or(true),
            work_vault_sync: self.work_vault_sync.unwrap_or(true),
            vault_course_dir: Some(
                self.vault_course_dir
                    .clone()
                    .unwrap_or_else(|| Self::DEFAULT_VAULT_COURSE_DIR.into()),
            ),
            vault_courses: self.vault_courses.clone().unwrap_or_else(|| {
                Self::DEFAULT_COURSE_MAP
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect()
            }),
            work_vault_task_dirs: ru41::ports::vault::VaultTaskDirs::parse(
                self.work_vault_task_dirs.as_deref(),
            )?,
            enc_sample_path: Some(
                self.enc_sample_path
                    .clone()
                    .unwrap_or_else(|| {
                        ru41::bootstrap::config::Config::resolve_data_dir()
                            .join("chaoxing/enc-samples.jsonl")
                            .to_string_lossy()
                            .into_owned()
                    })
                    .into(),
            ),
            schedule_sync: self.schedule_sync.unwrap_or(true),
            schedule_sync_secs: self
                .schedule_sync_secs
                .unwrap_or(Self::DEFAULT_SCHEDULE_SYNC_SECS),
            schedule_horizon_days: self
                .schedule_horizon_days
                .unwrap_or(Self::DEFAULT_SCHEDULE_HORIZON_DAYS),
            login_mode: "password".to_owned(),
            cas: None,
        })
    }

    /// 带全校配置解析：`login_mode = "cas"` 时从 `[sources.jwxt]` / `RU41_JWXT_*`
    /// 取正方账密，构造 CAS 登录参数（失败则回退 password，只记日志）。
    pub fn resolved_with_config(
        &self,
        config: &ru41::bootstrap::config::Config,
        notify_target: String,
    ) -> Result<ChaoxingConfig> {
        let mut out = self.resolved(notify_target)?;
        let mode = self
            .login_mode
            .clone()
            .or_else(|| std::env::var("RU41_XXT_LOGIN_MODE").ok())
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "password".to_owned());
        out.login_mode = mode.clone();
        if mode != "cas" {
            return Ok(out);
        }
        let jwxt: JwxtSsoSection = config.sources.get_or_default("jwxt");
        let username = std::env::var("RU41_JWXT_USERNAME")
            .ok()
            .or(jwxt.username)
            .filter(|v| !v.trim().is_empty());
        let password = std::env::var("RU41_JWXT_PASSWORD")
            .ok()
            .or(jwxt.password)
            .filter(|v| !v.trim().is_empty());
        let (Some(username), Some(password)) = (username, password) else {
            eprintln!(
                "[chaoxing] login_mode=cas 但缺正方账密（[sources.jwxt] 或 RU41_JWXT_USERNAME/PASSWORD），回退 password"
            );
            return Ok(out);
        };
        let mut cas = ru41::adapters::chaoxing_sso::ChaoxingSsoConfig::new(
            username,
            password,
            out.cookie_path.with_file_name("cas-session.json"),
        );
        if let Some(base) = jwxt.cas_base {
            cas.cas_base = base;
        }
        if let Some(modulus) = jwxt.cas_modulus {
            cas.cas_modulus = modulus;
        }
        if let Some(exponent) = jwxt.cas_exponent {
            cas.cas_exponent = exponent;
        }
        out.cas = Some(cas);
        Ok(out)
    }

    /// 带全校配置的就绪判断：password 账密或 CAS（正方）账密任一可用即可。
    pub fn is_ready_with(&self, config: &ru41::bootstrap::config::Config) -> bool {
        if self.is_ready() {
            return true;
        }
        let mode = self
            .login_mode
            .clone()
            .or_else(|| std::env::var("RU41_XXT_LOGIN_MODE").ok())
            .map(|v| v.trim().to_ascii_lowercase());
        if mode.as_deref() != Some("cas") {
            return false;
        }
        let jwxt: JwxtSsoSection = config.sources.get_or_default("jwxt");
        (std::env::var("RU41_JWXT_USERNAME").is_ok() || jwxt.username.is_some())
            && (std::env::var("RU41_JWXT_PASSWORD").is_ok() || jwxt.password.is_some())
    }

    /// 配置是否已齐（schedule list 的 enabled 判定与装配共用同一套检查）。
    pub fn is_ready(&self) -> bool {
        (self.phone.is_some() || std::env::var("RU41_XXT_PHONE").is_ok())
            && (self.password.is_some() || std::env::var("RU41_XXT_PASSWORD").is_ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ru41::bootstrap::config::Config;

    fn config_with_jwxt() -> Config {
        let mut config = Config::default();
        config.sources.merge_module_table(
            toml::from_str::<toml::Table>(
                r#"
[jwxt]
username = "20230001"
password = "secret"
"#,
            )
            .unwrap(),
        );
        config
    }

    #[test]
    fn cas_mode_reuses_jwxt_credentials() {
        let section: ChaoxingSection = toml::from_str(r#"login_mode = "cas""#).unwrap();
        let config = config_with_jwxt();
        let resolved = section
            .resolved_with_config(&config, "target".into())
            .unwrap();
        assert_eq!(resolved.login_mode, "cas");
        let cas = resolved.cas.expect("cas config");
        assert_eq!(cas.username, "20230001");
        assert_eq!(cas.password, "secret");
        assert!(cas.session_path.ends_with("cas-session.json"));
        assert!(section.is_ready_with(&config), "CAS 凭据应让 job 启用");
    }

    #[test]
    fn cas_mode_without_credentials_falls_back_to_password() {
        let section: ChaoxingSection = toml::from_str(r#"login_mode = "cas""#).unwrap();
        let config = Config::default();
        let resolved = section
            .resolved_with_config(&config, "target".into())
            .unwrap();
        assert_eq!(resolved.login_mode, "cas");
        assert!(resolved.cas.is_none(), "没账密不能构造 CAS 配置");
        assert!(!section.is_ready_with(&config));
    }

    #[test]
    fn password_mode_ignores_jwxt_credentials() {
        let section: ChaoxingSection = toml::from_str(
            r#"
phone = "10000000000"
password = "pw"
"#,
        )
        .unwrap();
        let config = config_with_jwxt();
        let resolved = section
            .resolved_with_config(&config, "target".into())
            .unwrap();
        assert_eq!(resolved.login_mode, "password");
        assert!(resolved.cas.is_none());
        assert!(section.is_ready_with(&config));
    }
}
