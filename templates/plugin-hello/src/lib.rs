//! ru41 动态插件模板（hello）：最小可加载示例。
//!
//! 构建：`cargo build --release --features plugin-entry`，产物名按平台：
//!       Linux   `target/release/libru41_plugin_hello.so`
//!       macOS   `target/release/libru41_plugin_hello.dylib`
//!       Windows `target/release/ru41_plugin_hello.dll`
//! 部署：拷到宿主插件目录（Linux 默认 /etc/ru41/plugins/，
//!       macOS/Windows 默认可执行文件同级的 plugins/；`[plugins].dir` 可覆盖），
//!       重启宿主即可；`ru41 schedule list` 应出现 hello，
//!       `ru41 hello poll` 输出 JSON。
//!
//! 注意：插件不用 linkme 自注册，必须通过入口函数显式返回 DEF。

use ru41::ingress::schedule::PollJob;
use ru41::modules::{JobSchedule, ModuleDef};

/// 宿主加载时按固定符号名查找。
///
/// # Safety
/// 插件与宿主必须同一 rustc + 同一 ru41 版本编译（入口握手校验）。
// PluginEntry 是 Rust 原生布局（版本握手保证同编译器），抑制 FFI 布局警告。
#[allow(improper_ctypes_definitions)]
#[unsafe(no_mangle)]
pub extern "C" fn ru41_plugin_entry() -> ru41::plugins::PluginEntry {
    ru41::plugins::PluginEntry::new("hello", || DEF)
}

/// 模块自描述：与内建模块的 DEF 完全同构。
/// 注意返回的是值不是引用——宿主会 Box::leak 成 'static。
static DEF: ModuleDef = ModuleDef {
    name: "hello",
    priority: ru41::modules::DEFAULT_PRIORITY,
    config_key: None, // 无 [sources.hello] 配置段
    schedule: |_config| vec![JobSchedule::simple("hello", 3600, true, None)],
    tracker: |_config, _store, name| {
        Ok((name == "hello").then(|| -> Box<dyn PollJob> { Box::new(HelloJob) }))
    },
    qq_handlers: |_, _| Ok(Vec::new()),
    image_consumers: ru41::modules::no_image_consumers,
    cli: ru41::modules::no_cli,
};

struct HelloJob;

impl PollJob for HelloJob {
    fn job_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(3600)
    }

    fn poll_json(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<serde_json::Value>> + Send + '_>,
    > {
        // 插件的 async 工作必须经 bridge 在插件自己的 tokio runtime 上跑
        // （dylib 各自静态链接 tokio，宿主 reactor 对插件代码不可见）。
        ru41::plugins::bridge(async { Ok(serde_json::json!({"ok": true, "from": "hello plugin"})) })
    }
}
