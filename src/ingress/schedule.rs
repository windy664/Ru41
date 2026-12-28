//! 边界定义在 ru41-plugin-api::schedule，本文件保持原路径。
pub use ru41_plugin_api::schedule::*;

/// 把 `PollJob` 接到单进程引擎（`runtime::engine::JobRunner`）上。
///
/// 适配放在入口层而不是引擎里：引擎只认识「跑一轮」这个最小契约，
/// 不认识插件 API；`ru41-client` 之类的静态客户端可以换成自己的 runner。
pub struct PollJobRunner(pub Box<dyn PollJob>);

impl crate::runtime::engine::JobRunner for PollJobRunner {
    fn run(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<serde_json::Value>> + Send + '_>,
    > {
        self.0.poll_json()
    }
}
