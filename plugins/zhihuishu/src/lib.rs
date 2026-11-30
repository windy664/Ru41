pub mod config;
pub mod service;
pub mod source;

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
        // sidecar 驱动模块：没有凭证类开关，恒为启用（报告缺失时轮询自然空转）。
        vec![ru41::modules::JobSchedule::simple(
            "zhihuishu",
            zhihuishu
                .interval_secs
                .unwrap_or(config::ZhihuishuSection::DEFAULT_INTERVAL_SECS),
            true,
            None,
        )]
    },
    tracker: |config, store, name| {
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
    cli: ru41::modules::no_cli,
};

/// 宿主加载入口（插件不用 linkme，走显式注册）。
#[cfg(feature = "plugin-entry")]
#[allow(improper_ctypes_definitions)]
#[unsafe(no_mangle)]
pub extern "C" fn ru41_plugin_entry() -> ru41::plugins::PluginEntry {
    ru41::plugins::PluginEntry::new("zhihuishu", || DEF)
}
