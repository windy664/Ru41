//! `ru41 service install|uninstall|status`：把引擎注册成**用户级**常驻服务。
//!
//! 这是「去 Docker 化」的最后一层：引擎本身只是普通前台进程
//! （`ru41 engine run`），由操作系统的服务管理器负责开机自启、崩溃重启与退出。
//!
//! | 平台 | 机制 | 文件/命令 |
//! |---|---|---|
//! | Linux | systemd user unit | `$XDG_CONFIG_HOME/systemd/user/<name>.service` + `systemctl --user` |
//! | macOS | launchd LaunchAgent | `~/Library/LaunchAgents/com.ru41.<name>.plist` + `launchctl bootstrap|bootout` |
//! | Windows | 计划任务（登录时启动） | `schtasks /Create /SC ONLOGON /TN <name>` |
//!
//! 设计要点：
//! - **纯函数 plan + 可注入 Runner**：渲染内容与执行的命令都能单测，不在测试里
//!   真装服务；
//! - 名称可覆盖（`--name`），测试用独立名字，不会碰真实的 `ru41-engine`；
//! - `--dry-run` 只打印计划，不写文件、不执行命令；
//! - 只有用户级（不需要 root）；系统级服务不在本轮范围。

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;

/// 目标平台。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Platform {
    Linux,
    MacOs,
    Windows,
}

pub fn current_platform() -> Option<Platform> {
    if cfg!(target_os = "linux") {
        Some(Platform::Linux)
    } else if cfg!(target_os = "macos") {
        Some(Platform::MacOs)
    } else if cfg!(target_os = "windows") {
        Some(Platform::Windows)
    } else {
        None
    }
}

/// 安装参数。
#[derive(Debug, Clone)]
pub struct ServiceOptions {
    /// 服务名（Linux unit 名 / Windows 任务名 / macOS label 的组成部分）。
    pub name: String,
    /// 可执行文件路径；缺省用当前进程。
    pub exe: PathBuf,
    pub config: Option<PathBuf>,
    pub db: Option<PathBuf>,
    /// 传给 `engine run` 的 `--jobs`。
    pub jobs: Option<String>,
    /// 显式参数（覆盖 engine 默认参数）；用于 serve/browser 等其它常驻进程。
    pub args: Vec<String>,
    /// 工作目录（Linux WorkingDirectory / macOS WorkingDirectory）。
    pub workdir: Option<PathBuf>,
    /// 安装后立即启动（默认 true）。
    pub start: bool,
    pub dry_run: bool,
}

impl ServiceOptions {
    pub fn with_defaults(name: Option<String>) -> Result<Self> {
        let exe = std::env::current_exe().context("无法定位当前可执行文件")?;
        Ok(Self {
            name: name.unwrap_or_else(|| "ru41-engine".into()),
            exe,
            config: None,
            db: None,
            jobs: None,
            args: Vec::new(),
            workdir: None,
            start: true,
            dry_run: false,
        })
    }

    /// 完整参数（不含可执行文件）：显式 `args` 优先，否则按 engine 约定拼。
    pub fn engine_args(&self) -> Vec<String> {
        if !self.args.is_empty() {
            return self.args.clone();
        }
        let mut args = Vec::new();
        if let Some(config) = &self.config {
            args.push("--config".into());
            args.push(config.display().to_string());
        }
        if let Some(db) = &self.db {
            args.push("--db".into());
            args.push(db.display().to_string());
        }
        args.push("engine".into());
        args.push("run".into());
        if let Some(jobs) = &self.jobs {
            args.push("--jobs".into());
            args.push(jobs.clone());
        }
        args
    }
}

/// 文件系统根（测试可注入）。
#[derive(Debug, Clone)]
pub struct Roots {
    /// `$XDG_CONFIG_HOME`（Linux）或 `~/.config`。
    pub config_dir: PathBuf,
    /// `$HOME`。
    pub home: PathBuf,
}

impl Roots {
    pub fn from_env() -> Result<Self> {
        let home = dirs::home_dir().context("无法定位 HOME")?;
        let config_dir = dirs::config_dir().unwrap_or_else(|| home.join(".config"));
        Ok(Self { home, config_dir })
    }
}

/// 一次安装/卸载的具体计划（纯数据，便于测试与 --dry-run）。
#[derive(Debug, Clone, Serialize)]
pub struct ServicePlan {
    pub platform: Platform,
    pub name: String,
    /// 要写入的文件（路径 + 内容）。
    #[serde(skip)]
    pub files: Vec<(PathBuf, String)>,
    /// 安装时执行的命令。
    pub commands: Vec<Vec<String>>,
    /// 卸载时执行的命令（先停再删）。
    pub uninstall_commands: Vec<Vec<String>>,
    /// 状态查询命令（成功的含义由平台约定）。
    pub status_commands: Vec<Vec<String>>,
}

impl ServicePlan {
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "platform": self.platform,
            "name": self.name,
            "files": self.files.iter().map(|(path, _)| path.display().to_string()).collect::<Vec<_>>(),
            "commands": self.commands,
            "uninstall_commands": self.uninstall_commands,
            "status_commands": self.status_commands,
        })
    }
}

/// 渲染安装计划。
pub fn plan(platform: Platform, roots: &Roots, options: &ServiceOptions) -> Result<ServicePlan> {
    plan_with(platform, roots, options, true)
}

fn plan_with(
    platform: Platform,
    roots: &Roots,
    options: &ServiceOptions,
    check_exe: bool,
) -> Result<ServicePlan> {
    validate_name(&options.name)?;
    if check_exe && !options.exe.is_file() {
        bail!("可执行文件不存在：{}", options.exe.display());
    }
    match platform {
        Platform::Linux => plan_linux(roots, options),
        Platform::MacOs => plan_macos(roots, options),
        Platform::Windows => plan_windows(options),
    }
}

fn plan_linux(roots: &Roots, options: &ServiceOptions) -> Result<ServicePlan> {
    let unit_dir = roots.config_dir.join("systemd/user");
    let unit_path = unit_dir.join(format!("{}.service", options.name));
    let exec_start = std::iter::once(options.exe.display().to_string())
        .chain(options.engine_args())
        .map(|arg| systemd_quote(&arg))
        .collect::<Vec<_>>()
        .join(" ");
    let unit = format!(
        "[Unit]\n\
         Description=Ru41 engine ({name})\n\
         After=network-online.target\n\
         Wants=network-online.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         {workdir_line}ExecStart={exec_start}\n\
         Restart=on-failure\n\
         RestartSec=10\n\
         TimeoutStopSec=60\n\
         KillSignal=SIGTERM\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        name = options.name,
        workdir_line = options
            .workdir
            .as_ref()
            .map(|dir| format!("WorkingDirectory={}\n", dir.display()))
            .unwrap_or_default(),
    );
    let mut commands = vec![vec![
        "systemctl".to_owned(),
        "--user".to_owned(),
        "daemon-reload".to_owned(),
    ]];
    commands.push(vec![
        "systemctl".to_owned(),
        "--user".to_owned(),
        "enable".to_owned(),
        options.name.clone(),
    ]);
    if options.start {
        commands.push(vec![
            "systemctl".to_owned(),
            "--user".to_owned(),
            "restart".to_owned(),
            options.name.clone(),
        ]);
    }
    Ok(ServicePlan {
        platform: Platform::Linux,
        name: options.name.clone(),
        files: vec![(unit_path, unit)],
        commands,
        uninstall_commands: vec![
            vec![
                "systemctl".to_owned(),
                "--user".to_owned(),
                "disable".to_owned(),
                "--now".to_owned(),
                options.name.clone(),
            ],
            vec![
                "systemctl".to_owned(),
                "--user".to_owned(),
                "daemon-reload".to_owned(),
            ],
        ],
        status_commands: vec![
            vec![
                "systemctl".to_owned(),
                "--user".to_owned(),
                "is-enabled".to_owned(),
                options.name.clone(),
            ],
            vec![
                "systemctl".to_owned(),
                "--user".to_owned(),
                "is-active".to_owned(),
                options.name.clone(),
            ],
        ],
    })
}

fn plan_macos(roots: &Roots, options: &ServiceOptions) -> Result<ServicePlan> {
    let label = macos_label(&options.name);
    let domain = format!("gui/{}", uid());
    let plist_dir = roots.home.join("Library/LaunchAgents");
    let plist_path = plist_dir.join(format!("{label}.plist"));
    let mut program = vec![options.exe.display().to_string()];
    program.extend(options.engine_args());
    let program_xml = program
        .iter()
        .map(|arg| format!("    <string>{}</string>\n", xml_escape(arg)))
        .collect::<String>();
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n\
         \t<key>Label</key><string>{label}</string>\n\
         \t<key>ProgramArguments</key>\n\
         \t<array>\n{program_xml}\t</array>\n\
         \t<key>RunAtLoad</key><true/>\n\
         \t<key>KeepAlive</key><dict><key>SuccessfulExit</key><false/></dict>\n\
         \t<key>ThrottleInterval</key><integer>10</integer>\n\
         {workdir_xml}\
         \t<key>StandardOutPath</key><string>/tmp/{name}.log</string>\n\
         \t<key>StandardErrorPath</key><string>/tmp/{name}.err.log</string>\n\
         </dict>\n\
         </plist>\n",
        program_xml = program_xml,
        name = options.name,
        workdir_xml = options
            .workdir
            .as_ref()
            .map(|dir| format!(
                "\t<key>WorkingDirectory</key><string>{}</string>\n",
                xml_escape(&dir.display().to_string())
            ))
            .unwrap_or_default(),
    );
    let mut commands = vec![vec![
        "launchctl".to_owned(),
        "bootstrap".to_owned(),
        domain.clone(),
        plist_path.display().to_string(),
    ]];
    if options.start {
        commands.push(vec![
            "launchctl".to_owned(),
            "kickstart".to_owned(),
            "-k".to_owned(),
            format!("{domain}/{label}"),
        ]);
    }
    Ok(ServicePlan {
        platform: Platform::MacOs,
        name: options.name.clone(),
        files: vec![(plist_path, plist)],
        commands,
        uninstall_commands: vec![vec![
            "launchctl".to_owned(),
            "bootout".to_owned(),
            format!("{domain}/{label}"),
        ]],
        status_commands: vec![vec![
            "launchctl".to_owned(),
            "print".to_owned(),
            format!("{domain}/{label}"),
        ]],
    })
}

fn plan_windows(options: &ServiceOptions) -> Result<ServicePlan> {
    let mut tr = format!("\"{}\"", options.exe.display());
    for arg in options.engine_args() {
        tr.push(' ');
        if arg.contains(' ') || arg.contains('"') {
            tr.push('"');
            tr.push_str(&arg.replace('"', "\\\""));
            tr.push('"');
        } else {
            tr.push_str(&arg);
        }
    }
    Ok(ServicePlan {
        platform: Platform::Windows,
        name: options.name.clone(),
        files: Vec::new(),
        commands: vec![vec![
            "schtasks".to_owned(),
            "/Create".to_owned(),
            "/SC".to_owned(),
            "ONLOGON".to_owned(),
            "/TN".to_owned(),
            options.name.clone(),
            "/TR".to_owned(),
            tr,
            "/RL".to_owned(),
            "LIMITED".to_owned(),
            "/F".to_owned(),
        ]],
        uninstall_commands: vec![vec![
            "schtasks".to_owned(),
            "/Delete".to_owned(),
            "/TN".to_owned(),
            options.name.clone(),
            "/F".to_owned(),
        ]],
        status_commands: vec![vec![
            "schtasks".to_owned(),
            "/Query".to_owned(),
            "/TN".to_owned(),
            options.name.clone(),
            "/FO".to_owned(),
            "LIST".to_owned(),
        ]],
    })
}

fn validate_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !valid {
        bail!("服务名不合法：{name:?}（只允许字母数字与 - _ .，最长 64）");
    }
    Ok(())
}

fn uid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::getuid() }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

fn macos_label(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("com.ru41.{sanitized}")
}

/// systemd 的 ExecStart 参数转义：含空白或引号时整体加引号。
fn systemd_quote(arg: &str) -> String {
    if arg.is_empty()
        || arg
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\' | '$' | ';'))
    {
        let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        arg.to_owned()
    }
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 外部命令执行器（测试注入）。
pub trait Runner {
    fn run(&self, program: &str, args: &[String]) -> Result<RunOutput>;
}

#[derive(Debug, Clone, Serialize)]
pub struct RunOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

pub struct SystemRunner;

impl Runner for SystemRunner {
    fn run(&self, program: &str, args: &[String]) -> Result<RunOutput> {
        let output = Command::new(program)
            .args(args)
            .output()
            .with_context(|| format!("无法执行 {program} {}", args.join(" ")))?;
        Ok(RunOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// 安装结果。
#[derive(Debug, Clone, Serialize)]
pub struct InstallReport {
    pub platform: Platform,
    pub name: String,
    pub files: Vec<String>,
    pub commands: Vec<String>,
    pub started: bool,
    pub dry_run: bool,
}

pub fn install(
    platform: Platform,
    roots: &Roots,
    options: &ServiceOptions,
    runner: &dyn Runner,
) -> Result<InstallReport> {
    let plan = plan(platform, roots, options)?;
    let mut executed = Vec::new();
    if !options.dry_run {
        for (path, content) in &plan.files {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("创建目录失败：{}", parent.display()))?;
            }
            std::fs::write(path, content)
                .with_context(|| format!("写服务文件失败：{}", path.display()))?;
        }
        for command in &plan.commands {
            let (program, args) = command.split_first().context("空命令")?;
            let output = runner.run(program, args)?;
            if !output.success {
                bail!(
                    "命令失败：{program} {}\nstderr: {}",
                    args.join(" "),
                    output.stderr
                );
            }
            executed.push(command.join(" "));
        }
    }
    Ok(InstallReport {
        platform,
        name: options.name.clone(),
        files: plan
            .files
            .iter()
            .map(|(path, _)| path.display().to_string())
            .collect(),
        commands: if options.dry_run {
            plan.commands.iter().map(|c| c.join(" ")).collect()
        } else {
            executed
        },
        started: options.start,
        dry_run: options.dry_run,
    })
}

/// 卸载结果。
#[derive(Debug, Clone, Serialize)]
pub struct UninstallReport {
    pub platform: Platform,
    pub name: String,
    pub removed_files: Vec<String>,
    pub commands: Vec<String>,
    pub dry_run: bool,
}

pub fn uninstall(
    platform: Platform,
    roots: &Roots,
    name: &str,
    dry_run: bool,
    runner: &dyn Runner,
) -> Result<UninstallReport> {
    validate_name(name)?;
    let options = ServiceOptions {
        name: name.to_owned(),
        exe: std::env::current_exe().unwrap_or_default(),
        config: None,
        db: None,
        jobs: None,
        args: Vec::new(),
        workdir: None,
        start: false,
        dry_run,
    };
    // plan 会校验 exe；卸载不应要求二进制存在。
    let plan = plan_for_uninstall(platform, roots, &options)?;
    let mut executed = Vec::new();
    let mut removed = Vec::new();
    if !dry_run {
        for command in &plan.uninstall_commands {
            let (program, args) = command.split_first().context("空命令")?;
            let output = runner.run(program, args)?;
            // 卸载时「服务没装/没在跑」不算失败（幂等）。
            if !output.success {
                eprintln!(
                    "[service] {program} {} 返回失败（忽略，继续卸载）：{}",
                    args.join(" "),
                    output.stderr
                );
            }
            executed.push(command.join(" "));
        }
        for (path, _) in &plan.files {
            match std::fs::remove_file(path) {
                Ok(()) => removed.push(path.display().to_string()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    bail!("删除服务文件失败：{}：{error}", path.display())
                }
            }
        }
    } else {
        executed = plan
            .uninstall_commands
            .iter()
            .map(|c| c.join(" "))
            .collect();
    }
    Ok(UninstallReport {
        platform,
        name: name.to_owned(),
        removed_files: removed,
        commands: executed,
        dry_run,
    })
}

/// 卸载用的计划：不要求可执行文件存在。
fn plan_for_uninstall(
    platform: Platform,
    roots: &Roots,
    options: &ServiceOptions,
) -> Result<ServicePlan> {
    plan_with(platform, roots, options, false)
}

/// 状态。
#[derive(Debug, Clone, Serialize)]
pub struct ServiceStatus {
    pub platform: Platform,
    pub name: String,
    pub installed: bool,
    /// None = 平台不提供或查询失败。
    pub active: Option<bool>,
    pub detail: String,
}

pub fn status(
    platform: Platform,
    roots: &Roots,
    name: &str,
    runner: &dyn Runner,
) -> Result<ServiceStatus> {
    validate_name(name)?;
    let options = ServiceOptions {
        name: name.to_owned(),
        exe: roots.home.join("__status_probe__"),
        config: None,
        db: None,
        jobs: None,
        args: Vec::new(),
        workdir: None,
        start: false,
        dry_run: true,
    };
    let plan = plan_for_uninstall(platform, roots, &options)?;
    let file_exists = plan.files.iter().any(|(path, _)| path.is_file());
    let mut installed = file_exists;
    let mut active = None;
    let mut details = Vec::new();
    for (index, command) in plan.status_commands.iter().enumerate() {
        let (program, args) = command.split_first().context("空命令")?;
        let output = runner.run(program, args);
        match (platform, index, output) {
            (Platform::Linux, 0, Ok(output)) => {
                installed = output.success && output.stdout == "enabled";
                details.push(format!("enabled={}", output.stdout));
            }
            (Platform::Linux, 1, Ok(output)) => {
                active = Some(output.success && output.stdout == "active");
                details.push(format!("active={}", output.stdout));
            }
            (Platform::MacOs, 0, Ok(output)) => {
                installed = output.success;
                active = Some(output.success);
                details.push(if output.success {
                    "launchctl print 成功".to_owned()
                } else {
                    "未加载".to_owned()
                });
            }
            (Platform::Windows, 0, Ok(output)) => {
                installed = output.success;
                details.push(if output.success {
                    "计划任务存在".to_owned()
                } else {
                    "计划任务不存在".to_owned()
                });
            }
            (_, _, Err(error)) => details.push(format!("{program} 查询失败：{error:#}")),
            _ => {}
        }
    }
    Ok(ServiceStatus {
        platform,
        name: name.to_owned(),
        installed: installed || file_exists,
        active,
        detail: details.join("；"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn options(root: &Path) -> ServiceOptions {
        let exe = root.join("ru41");
        std::fs::write(&exe, b"bin").unwrap();
        ServiceOptions {
            name: "ru41-engine".into(),
            exe,
            config: Some(root.join("ru41.toml")),
            db: Some(root.join("state.db")),
            jobs: Some("jobs,papers".into()),
            args: Vec::new(),
            workdir: None,
            start: true,
            dry_run: false,
        }
    }

    fn roots(root: &Path) -> Roots {
        Roots {
            config_dir: root.join("config"),
            home: root.join("home"),
        }
    }

    #[test]
    fn linux_unit_has_exec_start_and_install_commands() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(Platform::Linux, &roots(dir.path()), &options(dir.path())).unwrap();
        let (path, content) = &plan.files[0];
        assert!(path.ends_with("systemd/user/ru41-engine.service"));
        assert!(content.contains("ExecStart="));
        assert!(content.contains("engine run --jobs jobs,papers"));
        assert!(content.contains("--config"));
        assert!(content.contains("WantedBy=default.target"));
        assert!(
            plan.commands
                .iter()
                .any(|c| c == &vec!["systemctl", "--user", "enable", "ru41-engine"])
        );
        assert!(
            plan.commands
                .iter()
                .any(|c| c.contains(&"restart".to_owned()))
        );
    }

    #[test]
    fn macos_plist_contains_label_and_program_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(Platform::MacOs, &roots(dir.path()), &options(dir.path())).unwrap();
        let (path, content) = &plan.files[0];
        assert!(path.ends_with("Library/LaunchAgents/com.ru41.ru41-engine.plist"));
        assert!(content.contains("<string>com.ru41.ru41-engine</string>"));
        assert!(content.contains("<string>engine</string>"));
        assert!(content.contains("<string>run</string>"));
        assert!(content.contains("RunAtLoad"));
    }

    #[test]
    fn windows_task_has_schtasks_command() {
        let dir = tempfile::tempdir().unwrap();
        let plan = plan(Platform::Windows, &roots(dir.path()), &options(dir.path())).unwrap();
        let create = &plan.commands[0];
        assert_eq!(create[0], "schtasks");
        assert!(create.contains(&"ONLOGON".to_owned()));
        assert_eq!(plan.uninstall_commands[0][1], "/Delete");
    }

    #[test]
    fn rejects_illegal_names() {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = options(dir.path());
        opts.name = "bad name/../x".into();
        assert!(plan(Platform::Linux, &roots(dir.path()), &opts).is_err());
    }

    #[test]
    fn systemd_quoting_handles_spaces() {
        assert_eq!(systemd_quote("/opt/ru41"), "/opt/ru41");
        assert_eq!(systemd_quote("/opt/my ru41"), "\"/opt/my ru41\"");
    }
}
