pub mod config;
pub mod login;
pub mod qr;
pub mod service;
pub mod source;
pub mod sso;

use std::sync::Arc;

pub use config::ZhihuishuSection;
pub use service::{ZhihuishuConfig, ZhihuishuPollReport, ZhihuishuTracker};
pub use source::{
    ZhihuishuAttachment, ZhihuishuCourse, ZhihuishuReport, ZhihuishuTask, load_report,
    normalize_platform_time, parse_platform_time,
};

/// 注册表定义：zhihuishu 的调度清单、tracker、QQ 命令闭环。
pub static DEF: ru41::modules::ModuleDef = ru41::modules::ModuleDef {
    name: "zhihuishu",
    priority: 20,
    config_key: Some("zhihuishu"),
    schedule: |config| {
        let zhihuishu = config
            .sources
            .get_or_default::<crate::ZhihuishuSection>("zhihuishu");
        let sso_enabled = zhihuishu.sso.unwrap_or(true);
        let sso_ready = zhihuishu.sso_ready();
        // sidecar 驱动模块：没有凭证类开关，恒为启用（报告缺失时轮询自然空转）。
        // 第二个 job 是登录态自检：每 30 分钟验一次活，失效即走机构 SSO（纯 HTTP），
        // 结果直接写回 sidecar 的 cookies.json —— 采集/刷课/签到三个单元读同一份登录态。
        vec![
            ru41::modules::JobSchedule::simple(
                "zhihuishu",
                zhihuishu
                    .interval_secs
                    .unwrap_or(config::ZhihuishuSection::DEFAULT_INTERVAL_SECS),
                true,
                None,
            ),
            ru41::modules::JobSchedule {
                poll_command: Some("zhihuishu login"),
                run_command: Some("schedule run zhihuishu-login"),
                ..ru41::modules::JobSchedule::simple(
                    "zhihuishu-login",
                    zhihuishu
                        .login_interval_secs
                        .unwrap_or(config::ZhihuishuSection::DEFAULT_LOGIN_INTERVAL_SECS),
                    sso_enabled && sso_ready,
                    if !sso_enabled {
                        Some("sso = false：登录态交手工维护".into())
                    } else if !sso_ready {
                        Some(
                            "需学校统一身份认证账号密码（RU41_ZHS_SSO_USERNAME/PASSWORD 或 RU41_JWXT_*）"
                                .into(),
                        )
                    } else {
                        Some("登录态自检；失效即走机构 SSO 并写回 sidecar cookies.json".into())
                    },
                )
            },
        ]
    },
    tracker: |config, store, name| {
        if name == "zhihuishu-login" {
            let section = config.sources.get::<crate::ZhihuishuSection>("zhihuishu")?;
            let sso = section.resolved_sso()?;
            anyhow::ensure!(
                sso.username.is_some() && sso.password.is_some(),
                "zhihuishu-login 需要学校统一身份认证账号密码（RU41_ZHS_SSO_* 或 RU41_JWXT_*）"
            );
            return Ok(Some(Box::new(crate::sso::SsoJob {
                config: sso,
                interval_secs: section
                    .login_interval_secs
                    .unwrap_or(config::ZhihuishuSection::DEFAULT_LOGIN_INTERVAL_SECS),
            })));
        }
        if name != "zhihuishu" {
            return Ok(None);
        }
        let zhihuishu = config.sources.get::<crate::ZhihuishuSection>("zhihuishu")?;
        let (notifier, notify_target) = ru41::bootstrap::assembly::notify_pair_tracked(
            config,
            store.clone(),
            zhihuishu.notify,
        )?;
        let vault = ru41::bootstrap::assembly::vault_if_ready(
            config,
            zhihuishu.resolved(notify_target.clone())?.vault_sync,
        )?;
        Ok(Some(Box::new(ZhihuishuTracker::new(
            store,
            notifier,
            zhihuishu.resolved(notify_target)?,
            config.todo.options()?,
            vault,
        ))))
    },
    // 作业查询统一由 homework 插件聚合学习通与智慧树，这里只负责采集。
    qq_handlers: |_, _| Ok(Vec::new()),
    image_consumers: ru41::modules::no_image_consumers,
    cli: zhihuishu_cli,
};

/// 专属 CLI：ru41 zhihuishu login [--force]（手动触发一次登录态续期）。
fn zhihuishu_cli(
    config: &ru41::bootstrap::config::Config,
    _store: Arc<dyn ru41::ports::storage::TaskStore>,
    args: &[String],
) -> std::pin::Pin<
    Box<dyn std::future::Future<Output = anyhow::Result<Option<serde_json::Value>>> + Send>,
> {
    let subcommand = args.first().cloned().unwrap_or_default();
    let wants = matches!(subcommand.as_str(), "login" | "sso" | "status" | "qr");
    if !wants {
        return Box::pin(async { Ok(None) });
    }
    let force = args.iter().any(|arg| arg == "--force");
    let wait_qr = args.iter().any(|arg| arg == "--wait");
    let mut section = config
        .sources
        .get_or_default::<crate::ZhihuishuSection>("zhihuishu");
    if args.iter().any(|arg| arg == "--qr") {
        section.login_method = Some("qrcode".into());
    }
    if let Some(position) = args.iter().position(|arg| arg == "--method") {
        section.login_method = args.get(position + 1).cloned();
    }
    // 必须过 bridge：插件 CLI 的 future 由插件自己的 Tokio 驱动，
    // 直接 await 会在宿主线程里 panic（no reactor running）。
    ru41::plugins::bridge(async move {
        let service = crate::login::LoginService::from_section(&section)?;
        if subcommand == "qr" {
            let challenge = service.qr_begin().await?;
            if !wait_qr {
                return Ok(Some(serde_json::to_value(&challenge)?));
            }
            let outcome = service.qr_wait(challenge).await?;
            return Ok(Some(serde_json::to_value(outcome)?));
        }
        let outcome = service.ensure(force).await?;
        Ok(Some(serde_json::to_value(outcome)?))
    })
}

/// 宿主加载入口（插件不用 linkme，走显式注册）。
#[cfg(feature = "plugin-entry")]
#[allow(improper_ctypes_definitions)]
#[unsafe(no_mangle)]
pub extern "C" fn ru41_plugin_entry() -> ru41::plugins::PluginEntry {
    ru41::plugins::PluginEntry::new("zhihuishu", || DEF)
}
