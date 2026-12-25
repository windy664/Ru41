use ru41::bootstrap::assembly::scheduled_jobs;
use ru41::bootstrap::config::Config;

fn load(toml: &str) -> Config {
    let cwd = tempfile::tempdir().unwrap();
    std::fs::write(cwd.path().join("ru41.toml"), toml).unwrap();
    Config::load_from(None, cwd.path(), None).unwrap().0
}

/// 附属已插件化后，内建只剩 `notes`（Vault 同步，见 `src/modules/notes.rs`）。
/// 空配置下它仍会出现在 schedule list（`enabled=false` + 未就绪 reason），不 panic。
/// 其余 job 由插件 DEF（如 planner 的 todo-remind）在加载 .so 后提供。
#[test]
fn builtin_registry_only_notes_when_empty_config() {
    let jobs = scheduled_jobs(&load(""));
    let names: Vec<&str> = jobs.iter().map(|j| j.name.as_str()).collect();
    assert_eq!(
        names,
        ["notes"],
        "空配置下内建 job 应仅剩 notes，实际={names:?}"
    );
    assert!(
        !jobs[0].enabled,
        "空配置下 notes 未就绪，enabled 应为 false"
    );
}
