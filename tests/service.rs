//! `ru41 service install/uninstall/status` 的集成测试。
//!
//! 用可注入的 Runner 断言「写了什么文件、跑了哪些命令」，不在测试里真装服务。
//! CLI 层再跑一次 `--dry-run`，确认参数解析与输出。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use ru41::app::service::{
    InstallReport, Platform, Roots, RunOutput, Runner, ServiceOptions, UninstallReport, install,
    plan, status, uninstall,
};

struct FakeRunner {
    calls: Mutex<Vec<String>>,
    outputs: Mutex<HashMap<String, RunOutput>>,
}

impl FakeRunner {
    fn new(outputs: &[(&str, &str)]) -> Self {
        let mut map = HashMap::new();
        for (key, stdout) in outputs {
            map.insert(
                (*key).to_owned(),
                RunOutput {
                    success: true,
                    stdout: (*stdout).to_owned(),
                    stderr: String::new(),
                },
            );
        }
        Self {
            calls: Mutex::new(Vec::new()),
            outputs: Mutex::new(map),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Runner for FakeRunner {
    fn run(&self, program: &str, args: &[String]) -> anyhow::Result<RunOutput> {
        let call = format!("{program} {}", args.join(" "));
        self.calls.lock().unwrap().push(call.clone());
        Ok(self
            .outputs
            .lock()
            .unwrap()
            .get(&call)
            .cloned()
            .unwrap_or(RunOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            }))
    }
}

fn roots(dir: &Path) -> Roots {
    Roots {
        config_dir: dir.join("config"),
        home: dir.join("home"),
    }
}

fn options(dir: &Path) -> ServiceOptions {
    let exe = dir.join("ru41");
    std::fs::write(&exe, b"binary").unwrap();
    ServiceOptions {
        name: "ru41-service-test".into(),
        exe,
        config: Some(dir.join("ru41.toml")),
        db: Some(dir.join("state.db")),
        jobs: Some("obsidian".into()),
        args: Vec::new(),
        workdir: None,
        start: true,
        dry_run: false,
    }
}

fn linux() -> bool {
    cfg!(target_os = "linux")
}

#[test]
fn install_writes_unit_and_enables_service() {
    if !linux() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let runner = FakeRunner::new(&[]);
    let report: InstallReport = install(
        Platform::Linux,
        &roots(dir.path()),
        &options(dir.path()),
        &runner,
    )
    .unwrap();

    assert!(!report.dry_run);
    assert_eq!(report.files.len(), 1);
    let unit = std::fs::read_to_string(&report.files[0]).unwrap();
    assert!(unit.contains("ExecStart="));
    assert!(unit.contains("engine run --jobs obsidian"));
    assert!(unit.contains("WantedBy=default.target"));

    let calls = runner.calls();
    assert!(calls.iter().any(|c| c.contains("daemon-reload")));
    assert!(
        calls
            .iter()
            .any(|c| c == "systemctl --user enable ru41-service-test")
    );
    assert!(
        calls
            .iter()
            .any(|c| c == "systemctl --user restart ru41-service-test")
    );

    // 幂等：再装一次不报错，文件被覆盖。
    install(
        Platform::Linux,
        &roots(dir.path()),
        &options(dir.path()),
        &runner,
    )
    .unwrap();
}

#[test]
fn dry_run_writes_nothing_and_runs_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let runner = FakeRunner::new(&[]);
    let mut opts = options(dir.path());
    opts.dry_run = true;
    let report = install(Platform::Linux, &roots(dir.path()), &opts, &runner).unwrap();
    assert!(report.dry_run);
    assert!(!std::path::Path::new(&report.files[0]).exists());
    assert!(runner.calls().is_empty());
    assert!(!report.commands.is_empty(), "dry-run 应打印计划命令");
}

#[test]
fn uninstall_disables_and_removes_file() {
    if !linux() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let runner = FakeRunner::new(&[]);
    install(
        Platform::Linux,
        &roots(dir.path()),
        &options(dir.path()),
        &runner,
    )
    .unwrap();
    let unit = roots(dir.path())
        .config_dir
        .join("systemd/user/ru41-service-test.service");
    assert!(unit.is_file());

    let report: UninstallReport = uninstall(
        Platform::Linux,
        &roots(dir.path()),
        "ru41-service-test",
        false,
        &runner,
    )
    .unwrap();
    assert!(!unit.exists(), "unit 文件应被删除");
    assert_eq!(report.removed_files.len(), 1);
    assert!(report.commands.iter().any(|c| c.contains("disable --now")));

    // 幂等：再卸载一次不报错。
    uninstall(
        Platform::Linux,
        &roots(dir.path()),
        "ru41-service-test",
        false,
        &runner,
    )
    .unwrap();
}

#[test]
fn status_reports_enabled_active_and_missing() {
    if !linux() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let installed = FakeRunner::new(&[
        ("systemctl --user is-enabled ru41-service-test", "enabled"),
        ("systemctl --user is-active ru41-service-test", "active"),
    ]);
    install(
        Platform::Linux,
        &roots(dir.path()),
        &options(dir.path()),
        &FakeRunner::new(&[]),
    )
    .unwrap();
    let state = status(
        Platform::Linux,
        &roots(dir.path()),
        "ru41-service-test",
        &installed,
    )
    .unwrap();
    assert!(state.installed);
    assert_eq!(state.active, Some(true));

    let stopped = FakeRunner::new(&[
        ("systemctl --user is-enabled ru41-service-test", "disabled"),
        ("systemctl --user is-active ru41-service-test", "inactive"),
    ]);
    let state = status(
        Platform::Linux,
        &roots(dir.path()),
        "ru41-service-test",
        &stopped,
    )
    .unwrap();
    assert_eq!(state.active, Some(false));

    let missing = status(
        Platform::Linux,
        &roots(dir.path()),
        "ru41-service-not-there",
        &FakeRunner::new(&[]),
    )
    .unwrap();
    assert!(!missing.installed);
}

#[test]
fn explicit_args_and_workdir_replace_default_engine_command() {
    if !linux() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut opts = options(dir.path());
    opts.args = vec!["serve".into(), "--listen".into(), "127.0.0.1:4141".into()];
    opts.workdir = Some(dir.path().to_path_buf());
    let plan = plan(Platform::Linux, &roots(dir.path()), &opts).unwrap();
    let unit = &plan.files[0].1;
    assert!(unit.contains("ExecStart="), "{unit}");
    assert!(
        !unit.contains("engine run"),
        "显式 args 不应再拼 engine run"
    );
    assert!(unit.contains("serve --listen 127.0.0.1:4141"), "{unit}");
    assert!(unit.contains("WorkingDirectory="), "{unit}");
}

#[test]
fn plans_cover_macos_and_windows() {
    let dir = tempfile::tempdir().unwrap();
    let mac = plan(Platform::MacOs, &roots(dir.path()), &options(dir.path())).unwrap();
    assert!(mac.files[0].0.ends_with("com.ru41.ru41-service-test.plist"));
    assert!(mac.files[0].1.contains("<key>RunAtLoad</key>"));

    let win = plan(Platform::Windows, &roots(dir.path()), &options(dir.path())).unwrap();
    assert_eq!(win.commands[0][0], "schtasks");
    assert!(win.commands[0].contains(&"ONLOGON".to_owned()));
}

/// CLI 层：`--dry-run` 能完整跑通且不落文件。
#[test]
fn cli_dry_run_prints_plan() {
    let dir = tempfile::tempdir().unwrap();
    let exe = std::env::current_exe().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ru41"))
        .args([
            "service",
            "install",
            "--dry-run",
            "--name",
            "ru41-cli-dryrun",
            "--exe",
            exe.to_str().unwrap(),
            "--jobs",
            "obsidian",
        ])
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join("config"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["dry_run"], true);
    assert!(
        json["commands"]
            .as_array()
            .is_some_and(|commands| !commands.is_empty())
    );
    assert!(
        !dir.path()
            .join("config/systemd/user/ru41-cli-dryrun.service")
            .exists(),
        "dry-run 不能写文件"
    );
}
