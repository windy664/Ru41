//! goose/oi-kit 编译探针。
//!
//! 这个 crate 不实现任何业务，只做一件事：让 CI 在桌面 / Android / iOS 三个
//! 目标上真正编译 `oi-kit-agent` + `oi-kit-providers` + `oi-kit-provider-types`。
//! 依赖图与主工程隔离，避免探针把根 `Cargo.lock` 与插件 ABI stamp 一起带偏。
//!
//! 通过后的下一步才是：在 `src/adapters/agent/goose/` 实现 `AgentBackend`
//! （见 docs/cross-platform-client.md 与 AGENTS.md 的底座契约）。

pub use oi_kit_agent::machine;
pub use oi_kit_provider_types as provider_types;
pub use oi_kit_providers as providers;

/// 依赖确实被编进来的编译期标记；调用方不用。
pub fn probe_targets() -> [&'static str; 3] {
    ["oi-kit-agent", "oi-kit-providers", "oi-kit-provider-types"]
}
