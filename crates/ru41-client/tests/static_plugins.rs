//! 静态编入的插件：不 dlopen 也要出现在注册表里，且能被 tracker 装配。
//!
//! 这是 `crates/ru41-client` 的地基判据——「去 Docker」的前提是
//! 「去 dlopen」也能跑起来（iOS 根本不允许动态库）。

use ru41::bootstrap::assembly::{scheduled_jobs, tracker_job};
use ru41::bootstrap::config::Config;
use ru41::ports::storage::TaskStore;
use std::sync::Arc;

static PLUGINS: &[&ru41::modules::ModuleDef] = &[
    &ru41_plugin_obsidian::DEF,
    &ru41_plugin_jobs::DEF,
    &ru41_plugin_events::DEF,
    &ru41_plugin_papers::DEF,
    &ru41_plugin_rss::DEF,
];

fn config_with_vault(dir: &std::path::Path) -> Config {
    let vault = dir.join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    std::fs::write(
        dir.join("ru41.toml"),
        format!(
            "[obsidian]\nvault_path = \"{}\"\nremote = \"origin\"\nbranch = \"main\"\n",
            vault.display()
        ),
    )
    .unwrap();
    Config::load_from(None, dir, None).unwrap().0
}

#[test]
fn static_plugins_are_in_the_schedule_registry() {
    let count = ru41::plugins::register_static(PLUGINS);
    assert!(count >= 5, "五个插件都要注册上，实际={count}");

    let dir = tempfile::tempdir().unwrap();
    let config = config_with_vault(dir.path());
    let jobs = scheduled_jobs(&config);
    for name in ["obsidian", "jobs", "events"] {
        let job = jobs
            .iter()
            .find(|job| job.name == name)
            .unwrap_or_else(|| panic!("静态插件的 job {name} 必须进注册表"));
        assert!(job.enabled, "{name} 在 vault 就绪时应启用");
    }
    // papers 不看 vault，看自己的 [arxiv] 配置段（缺省未配置 → 出现在表里但未启用）。
    let papers = jobs
        .iter()
        .find(|job| job.name == "papers")
        .expect("papers 必须在注册表里");
    assert!(!papers.enabled, "缺 [arxiv].categories 时不应启用");
    assert!(papers.notes.as_deref().unwrap_or("").contains("categories"));
}

#[test]
fn static_plugin_tracker_can_be_built_without_dlopen() {
    ru41::plugins::register_static(PLUGINS);
    let dir = tempfile::tempdir().unwrap();
    let config = config_with_vault(dir.path());
    let store: Arc<dyn TaskStore> = Arc::new(
        ru41::adapters::database::sqlite::SqliteTaskStore::open(&dir.path().join("state.db"))
            .unwrap(),
    );

    let tracker = tracker_job(&config, store.clone(), "obsidian").unwrap();
    assert!(tracker.is_some(), "obsidian 的 tracker 必须由静态插件提供");
    let missing = tracker_job(&config, store, "not-a-plugin").unwrap();
    assert!(missing.is_none());
}
