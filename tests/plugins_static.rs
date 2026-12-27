//! 静态插件注册（rlib，不 dlopen）：单进程客户端与移动端的地基。
//!
//! 判据只有一条：**不加载任何 `.so`**，注册的 DEF 也要出现在调度注册表里，
//! 并且重复注册是幂等的（SDK / 前端会多次初始化）。

use ru41::bootstrap::assembly::scheduled_jobs;
use ru41::bootstrap::config::Config;
use ru41::modules::{DEFAULT_PRIORITY, JobSchedule, ModuleDef, no_cli, no_image_consumers};

/// 一个最小静态插件：只有一条调度声明，没有 tracker / QQ 命令。
static STATIC_DEMO: ModuleDef = ModuleDef {
    name: "static-demo",
    priority: DEFAULT_PRIORITY,
    config_key: None,
    schedule: |_config| {
        vec![JobSchedule::simple(
            "static-demo",
            600,
            true,
            Some("静态注册回归样例".into()),
        )]
    },
    tracker: |_, _, _| Ok(None),
    qq_handlers: |_, _| Ok(Vec::new()),
    image_consumers: no_image_consumers,
    cli: no_cli,
};

fn empty_config() -> Config {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("ru41.toml"), "").unwrap();
    Config::load_from(None, dir.path(), None).unwrap().0
}

#[test]
fn static_plugin_shows_up_without_loading_any_shared_library() {
    // 不调用 plugins::load_all：模拟 iOS（不允许 dlopen）的装配路径。
    let count = ru41::plugins::register_static(&[&STATIC_DEMO]);
    assert!(count >= 1, "至少注册上了这一个静态插件");

    let defs = ru41::plugins::external_defs();
    assert!(
        defs.iter().any(|def| def.name == "static-demo"),
        "静态注册的 DEF 必须出现在 external_defs 里"
    );

    let jobs = scheduled_jobs(&empty_config());
    let demo = jobs
        .iter()
        .find(|job| job.name == "static-demo")
        .expect("静态插件的 job 必须进调度注册表");
    assert_eq!(demo.interval_secs, Some(600));
    assert!(demo.enabled);
}

#[test]
fn register_static_is_idempotent() {
    let first = ru41::plugins::register_static(&[&STATIC_DEMO]);
    let second = ru41::plugins::register_static(&[&STATIC_DEMO]);
    assert_eq!(first, second, "重复注册不能把同一个 DEF 加两遍");

    let occurrences = ru41::plugins::external_defs()
        .iter()
        .filter(|def| def.name == "static-demo")
        .count();
    assert_eq!(occurrences, 1);
}
