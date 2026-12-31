use clap::{Parser, Subcommand, ValueEnum};
use std::path::PathBuf;

#[derive(Parser)]
#[command(version, about = "Ru41: Rust + Codex 个人自动化底座")]
pub struct Cli {
    /// 配置文件路径；缺省依次尝试 ./ru41.toml、~/.config/ru41/config.toml、/etc/ru41/ru41.toml，
    /// 或环境变量 RU41_CONFIG（容器部署由 compose 注入，agent 免带 --config）。
    #[arg(long, global = true, env = "RU41_CONFIG")]
    pub config: Option<PathBuf>,
    /// 本地运行数据路径；不要把数据库放在 Vault 里。容器由 RU41_DB 注入。
    #[arg(long, global = true, env = "RU41_DB")]
    pub db: Option<PathBuf>,
    /// 存储后端：sqlite 或 postgres。
    #[arg(long, global = true, value_parser = ["sqlite", "postgres"])]
    pub store: Option<String>,
    /// PostgreSQL 连接串（postgres 存储时使用，也可用环境变量 RU41_PG_URL）。
    #[arg(long, global = true, env = "RU41_PG_URL")]
    pub pg_url: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand)]
pub enum Command {
    /// 初始化配置、数据目录和数据库；不接收或写入密钥。
    Init {
        #[arg(long)]
        non_interactive: bool,
        #[arg(long, value_parser = ["minimax", "mimo"])]
        provider: Option<String>,
    },
    /// 启动 HTTP API；任务由独立 worker 执行。
    Serve {
        /// 监听地址；缺省取配置 [api].listen 或 127.0.0.1:4141。
        #[arg(long)]
        listen: Option<std::net::SocketAddr>,
        /// 不在本进程里跑后台任务执行器（默认跑；用于把 worker 合并进 serve）。
        #[arg(long)]
        no_worker: bool,
        /// 同时启动 QQ 机器人网关与终态通知派发（原 qq 容器）。
        #[arg(long)]
        qq: bool,
        /// 不起独立的终态通知派发循环（QQ 模式自带）。
        #[arg(long)]
        no_notify: bool,
    },
    /// 检查配置与本地运行环境；--deep 才会调用模型。
    Doctor {
        #[arg(long)]
        deep: bool,
    },
    /// 查看或校验配置；敏感值默认脱敏。
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// 查看任务与启用组件概况。
    Status,
    /// 输出适合排障分享的脱敏配置与状态报告。
    Dump,
    /// 列出已注册的运行时底座及其支持的契约。
    Backends,
    /// 执行队列中的分析任务；底座由任务的 backend_id 路由决定。
    Worker {
        /// 最多运行一个就绪任务后退出。
        #[arg(long)]
        once: bool,
        #[arg(long)]
        runs_dir: Option<PathBuf>,
        #[arg(long)]
        codex_bin: Option<PathBuf>,
        #[arg(long)]
        model: Option<String>,
        /// 关闭 Agent 调用前的信息脱敏（调试用）。
        #[arg(long)]
        no_sanitize: bool,
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=86400))]
        timeout_secs: Option<u64>,
    },
    /// 存储和查看分析请求及其执行历史。
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    /// 私人常驻待办：今日、近期、长期、逾期和收件箱视图。
    Todo {
        #[command(subcommand)]
        command: TodoCommand,
    },
    /// 日程（学习通「我的日程」）：查询/新建/取消/冲突检测；本地缓存由镜像维护。
    Event {
        #[command(subcommand)]
        command: EventCommand,
    },
    /// QQ 官方机器人消息网关：收消息入队任务，完成后回复原会话。
    Qq {
        #[command(subcommand)]
        command: QqCommand,
    },
    /// Telegram 渠道：单向下发、双向网关（长轮询收消息）与连通性体检。
    Telegram {
        #[command(subcommand)]
        command: TelegramCommand,
    },
    /// 长驻运行终态通知派发；按配置注册渠道（当前为飞书 webhook）。
    /// QQ 网关在 qq run 内自带派发，此命令用于不跑 QQ 的部署。
    Notify,
    /// 办事大厅（ehall）：人员选择器名单（传阅/下一步选人的同一数据源）。
    Affairs {
        #[command(subcommand)]
        command: AffairsCommand,
    },
    /// 附属通用入口：`ru41 <模块名> poll|run|<专属子命令>`（模块名见 `schedule list`；
    /// 所有附属（含内建 planner/obsidian）的专属子命令一律走各自 cli 钩子）。
    #[command(external_subcommand)]
    Tracker(Vec<String>),
    /// 定时任务注册表：统一查看和运行各附属的轮询任务。
    Schedule {
        #[command(subcommand)]
        command: ScheduleCommand,
    },
    /// 邮箱密码自动维护：ehall 申请 → 重置密码 → 网页改密 → 落盘。
    MailPassword {
        #[command(subcommand)]
        command: MailPasswordCommand,
    },
    /// 单进程引擎：一个进程里按调度跑多个定时任务（去容器化的运行形态）。
    ///
    /// 替代「一个功能一个 compose 容器」：进程只在后台跑，谁看护它
    /// （systemd / launchd / 托盘 / 移动端后台）是平台监督层的事。
    Engine {
        #[command(subcommand)]
        command: EngineCommand,
    },
    /// 安装/卸载/查看用户级常驻服务（Linux systemd user / macOS launchd /
    /// Windows 计划任务），把 `ru41 engine run` 交给系统管理。
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// 笔记同步：本地 Vault ↔ 配置的笔记后端（默认学习通；加密、分片、附件）。
    Notes {
        /// 已登录学习通的 Chromium CDP 端点
        #[arg(long, default_value = "http://127.0.0.1:9222")]
        cdp: String,
        /// 学习通 cookies.json（chaoxing 插件格式）：给了就纯 HTTP，不用浏览器
        #[arg(long)]
        cookies: Option<std::path::PathBuf>,
        #[command(subcommand)]
        command: NotesCommand,
    },
    /// 知识库向量检索：索引 Obsidian vault，语义搜索笔记内容。
    Knowledge {
        #[command(subcommand)]
        command: KnowledgeCommand,
    },
    /// 凭据托管：agent 运行时经 `secret get` 自取真值（不进模型上下文）；
    /// QQ 侧存/删走 planner 系命令，见「凭据」帮助。
    Secret {
        #[command(subcommand)]
        command: SecretCommand,
    },
    /// Vault 内容安全：扫描笔记中的明文密码/密钥/令牌。
    Vault {
        #[command(subcommand)]
        command: VaultCommand,
    },
}

#[derive(Subcommand)]
pub enum VaultCommand {
    /// 扫描 vault 笔记中的明文密钥；报告只含位置与规则名，不输出原值。
    ScanSecrets {
        /// vault 路径；缺省取 [obsidian].vault_path。
        #[arg(long)]
        vault: Option<PathBuf>,
        /// 报告写入该 JSON 文件；缺省打印到 stdout。
        #[arg(long)]
        out: Option<PathBuf>,
        /// 跳过含该子串的路径（可重复）：博客示例、归档项目文档等不算残留。
        #[arg(long = "exclude", value_name = "SUBSTR")]
        exclude: Vec<String>,
    },
    /// 把 vault 笔记里的明文密码搬进凭据托管库，原地换成「凭据「名字」」引用。
    /// 缺省只出计划（位置+名字，不含真值）；加 --apply 才真正写入。
    MigrateSecrets {
        /// vault 路径；缺省取 [obsidian].vault_path。
        #[arg(long)]
        vault: Option<PathBuf>,
        /// 真执行：写凭据库并改写笔记；缺省只打印迁移计划。
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// 跳过含该子串的路径（可重复）；研究笔记里的泄露样本等用这个排除。
        #[arg(long = "exclude", value_name = "SUBSTR")]
        exclude: Vec<String>,
    },
}

#[derive(Subcommand)]
pub enum KnowledgeCommand {
    /// 全量重建向量索引（索引是衍生数据，可随时重建）。
    Index {
        /// vault 路径；缺省取 [obsidian].vault_path。
        #[arg(long)]
        vault: Option<PathBuf>,
    },
    /// 语义检索：返回最相关的若干笔记块（路径 + 标题 + 片段）。
    Search {
        /// 查询文本，自然语言即可。
        query: String,
        /// 返回条数，默认 5。
        #[arg(long, default_value = "5")]
        limit: usize,
    },
}

#[derive(Subcommand)]
pub enum ScheduleCommand {
    /// 列出所有已登记的定时任务、间隔与启停状态。
    List,
    /// 以长驻方式运行指定任务，等价于对应模块的 run 入口。
    Run {
        /// 任务名（schedule list 的 name 列）。
        job: String,
        /// 覆盖轮询间隔（秒），缺省取任务登记值。
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=86400))]
        interval_secs: Option<u64>,
        /// 通知渠道，仅 todo-remind 使用；缺省取 [notify] 默认出口。
        #[arg(long, default_value = "qq")]
        channel: String,
        /// 通知目标，仅 todo-remind 使用；缺省取 [notify] 默认出口。
        #[arg(long)]
        target: Option<String>,
    },
}

/// 办事大厅（ehall）人员目录。
#[derive(Subcommand)]
pub enum AffairsCommand {
    /// 人员名单（传阅弹窗「所有用户列表」的同一数据源）。
    Users {
        /// 服务端搜索词；**只匹配 Userid 前缀，不匹配中文名**。
        #[arg(long)]
        search: Option<String>,
        /// 页码（从 1 开始）。
        #[arg(long, default_value_t = 1)]
        page: u32,
        /// 每页条数（服务端上限 5000）。
        #[arg(long, default_value_t = 25)]
        rows: u32,
        /// 部门/班级 Folderid（配合 --org-class）。
        #[arg(long)]
        dept: Option<String>,
        /// 部门树里的 OrgClass（部门接口用，根部门通常是空串）。
        #[arg(long, default_value = "")]
        org_class: String,
        /// 全量拉取（27k 人约 28 页），配合 --out 落盘或 --local-search。
        #[arg(long)]
        all: bool,
        /// 全量结果写入 JSON 文件；stdout 只打印摘要。
        #[arg(long)]
        out: Option<PathBuf>,
        /// 全量拉取后在本地按姓名/账号/部门过滤（服务端不支持按姓名搜）。
        #[arg(long)]
        local_search: Option<String>,
    },
    /// 组织架构树（人员选择器左侧）；给 --id 时展开该节点的下一级。
    Org {
        /// 节点 id（根节点通常为学校 id）。
        #[arg(long)]
        id: Option<String>,
        /// 节点的 OrgClass（传给子节点请求）。
        #[arg(long, default_value = "")]
        org_class: String,
        /// 节点的 dtype（Role / Group / 空）。
        #[arg(long, default_value = "")]
        dtype: String,
    },
}

/// 邮箱密码自动维护。
#[derive(Subcommand)]
pub enum MailPasswordCommand {
    /// 跑一轮：密码可用就跳过；不可用则提交申请并尝试取回/改密。
    Run {
        /// 只检查与报告，不提交申请、不改密。
        #[arg(long)]
        dry_run: bool,
        /// 现有密码可用也强制走一遍（申请 → 改密）。
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
pub enum EngineCommand {
    /// 常驻运行任务；`--once` 时每个任务只跑一轮就退出（cron / CI / 自检用）。
    Run {
        /// 任务名，逗号分隔（见 `engine list`）；缺省 = 全部已启用任务。
        #[arg(long, value_delimiter = ',')]
        jobs: Vec<String>,
        /// 每个任务只跑一轮后退出；退出码反映这一轮是否有任务失败。
        #[arg(long)]
        once: bool,
        /// 同时执行的任务上限（不是任务总数）。
        #[arg(long, default_value_t = 4)]
        concurrency: usize,
        /// 单轮执行超时（秒）；超时只中断这一轮，不拖垮进程。
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=86400))]
        timeout_secs: Option<u64>,
        /// 覆盖所有任务的轮询间隔（秒，调试用）。
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=86400))]
        interval_secs: Option<u64>,
        /// 关闭首次运行的确定性抖动（自检 / 对时用）。
        #[arg(long)]
        no_jitter: bool,
        /// 每个任务最多跑多少轮后退出（自检 / 冒烟用）。
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        max_runs: Option<u64>,
        /// 通知渠道，仅 todo-remind 使用；缺省取 [notify] 默认出口。
        #[arg(long, default_value = "qq")]
        channel: String,
        /// 通知目标，仅 todo-remind 使用；缺省取 [notify] 默认出口。
        #[arg(long)]
        target: Option<String>,
    },
    /// 查看账本：上次跑没跑、成功没有、下次什么时候跑。
    Status,
    /// 列出可被引擎调度的任务（名字、间隔、能否实例化）。
    List,
}

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// 安装为当前用户的常驻服务并启动（幂等，可重复执行）。
    Install {
        /// 服务名；缺省 ru41-engine。测试可用独立名字，避免碰真实服务。
        #[arg(long)]
        name: Option<String>,
        /// 可执行文件路径；缺省用当前进程。
        #[arg(long)]
        exe: Option<std::path::PathBuf>,
        /// 传给 `engine run` 的 --config。
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// 传给 `engine run` 的 --db。
        #[arg(long)]
        db: Option<std::path::PathBuf>,
        /// 传给 `engine run` 的 --jobs（逗号分隔）。
        #[arg(long)]
        jobs: Option<String>,
        /// 显式参数（覆盖 engine 默认参数），如 `--args "serve --listen 127.0.0.1:4141"`。
        #[arg(long)]
        args: Option<String>,
        /// 工作目录（Linux/macOS 服务定义里写 WorkingDirectory）。
        #[arg(long)]
        workdir: Option<std::path::PathBuf>,
        /// 只安装不启动。
        #[arg(long)]
        no_start: bool,
        /// 只打印计划，不写文件、不执行命令。
        #[arg(long)]
        dry_run: bool,
    },
    /// 停止并移除服务（幂等：没装也不报错）。
    Uninstall {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// 查看是否已安装/在运行。
    Status {
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// 输出当前配置文件路径及是否存在。
    Path,
    /// 输出脱敏后的配置。
    Show,
    /// 校验配置和供应商装配，不访问网络或数据库。
    Check,
    /// 生成剔除 sources 账密段后的配置文件，供 worker 容器只读挂载。
    Redact {
        /// 裁剪配置写入路径。
        #[arg(long)]
        out: PathBuf,
    },
    /// 导出换机迁移包：可移植配置、插件清单与 SQLite 一致性快照；不导出密钥真值。
    Export {
        /// 新目录；必须尚不存在，避免覆盖旧迁移包。
        #[arg(long)]
        out: PathBuf,
    },
    /// 预检或恢复迁移包；默认 dry-run，只有 --apply 才写入新 RU41_HOME。
    Restore {
        /// 迁移包目录。
        #[arg(long)]
        from: PathBuf,
        /// 目标 RU41_HOME；必须尚不存在，避免覆盖现有配置和数据库。
        #[arg(long)]
        target: PathBuf,
        /// 真正恢复；缺省只校验并列出缺失环境变量，不写文件。
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
}

#[derive(Subcommand, Clone, Copy)]
pub enum TrackerCommand {
    /// 执行一轮轮询（适合系统 cron 定时调用）。
    Poll,
    /// 常驻运行，按该来源配置的 interval_secs 周期轮询。
    Run,
}

#[derive(Subcommand)]
pub enum EventCommand {
    Add {
        /// 自然语言时间：明天14:00-16:00、每周二14:00-15:40、今晚20:00-22:00。
        #[arg(long)]
        when: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        location: Option<String>,
    },
    /// 列出今天起 N 天的发生（含周期事件展开）。
    List {
        #[arg(long, default_value_t = 7)]
        days: i64,
    },
    Cancel {
        /// 完整 ID 或短 ID。
        id: String,
    },
    /// 查询与给定时间段重叠的行程（agent 规划前占用检查）。
    Conflicts {
        /// 自然语言时间，格式同 add --when。
        #[arg(long)]
        when: String,
    },
}

#[derive(clap::Args)]
pub struct QqCredentials {
    /// QQ 开放平台 AppID（也可用环境变量 RU41_QQ_APP_ID 或配置文件）。
    #[arg(long, env = "RU41_QQ_APP_ID")]
    pub app_id: Option<String>,
    /// QQ 开放平台 ClientSecret（也可用环境变量 RU41_QQ_APP_SECRET 或配置文件）。
    #[arg(long, env = "RU41_QQ_APP_SECRET")]
    pub app_secret: Option<String>,
}

#[derive(Subcommand)]
pub enum QqCommand {
    /// 长驻运行消息网关（WebSocket 收消息 + 结果通知循环）。
    Run {
        #[command(flatten)]
        credentials: QqCredentials,
        /// 消息任务入队时绑定的底座。
        #[arg(long)]
        backend: Option<String>,
        /// 身份绑定口令（也可用环境变量 RU41_QQ_BIND_SECRET 或配置文件 channel.qq.bind_secret）。
        #[arg(long, env = "RU41_QQ_BIND_SECRET")]
        bind_secret: Option<String>,
    },
    /// 手动发送一条消息（用于测试连通性）；支持文本与富媒体（图片/视频/语音/文件）。
    Send {
        #[command(flatten)]
        credentials: QqCredentials,
        /// 群 openid；与 --user-openid 二选一。
        #[arg(long)]
        group_openid: Option<String>,
        /// 单聊用户 openid；与 --group-openid 二选一。
        #[arg(long)]
        user_openid: Option<String>,
        /// 文本内容；富媒体时作为配文（可空）。
        #[arg(long, default_value = "")]
        text: String,
        /// 富媒体：本地文件路径或 http(s) URL。
        #[arg(long)]
        media: Option<String>,
        /// 显式媒体类型 image|video|voice|file；缺省按扩展名猜测，猜不中按文件。
        #[arg(long)]
        kind: Option<String>,
    },
    /// 检查 QQ 凭证和 gateway；不连接 WebSocket、不发送消息。
    Doctor {
        #[command(flatten)]
        credentials: QqCredentials,
    },
    /// 通过 QQ 官方扫码流程创建/绑定机器人并写入本地凭证。
    Onboard,
}

#[derive(Subcommand)]
pub enum TelegramCommand {
    /// 检查 bot token 与网络（调用 getMe）；不发送消息。
    Doctor,
    /// 手动发送一条消息（测试连通性）。
    Send {
        /// 目标 chat_id（数字）或 @username；缺省用配置里的默认 chat。
        #[arg(long)]
        chat_id: Option<String>,
        /// 文本内容。
        #[arg(long, default_value = "")]
        text: String,
    },
    /// 长驻运行消息网关（长轮询收消息 + 结果通知循环）。
    Run {
        /// 消息任务入队时绑定的底座。
        #[arg(long)]
        backend: Option<String>,
        /// 身份绑定口令（也可用环境变量 RU41_TELEGRAM_BIND_SECRET 或配置 channel.telegram.bind_secret）。
        #[arg(long, env = "RU41_TELEGRAM_BIND_SECRET")]
        bind_secret: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum TaskCommand {
    /// 入队一个请求。相同事件用相同的 key 与 prompt 重试。
    Add {
        /// 执行底座；不写就用配置里的默认底座（[agent].default_backend）。
        #[arg(long)]
        backend: Option<String>,
        #[arg(long)]
        key: String,
        #[arg(long)]
        prompt: String,
        /// 终态后经默认通知出口推送（[notify] channel 配置决定渠道）。
        #[arg(long)]
        notify: bool,
    },
    List {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    Show {
        id: i64,
    },
    /// 这次任务用了哪些工具、技能包、改了哪些文件（读底座事件日志汇总）。
    Trace {
        id: i64,
    },
    /// 显示全部执行尝试，包括错误与本地产物路径。
    Attempts {
        id: i64,
    },
    /// 手动重试失败任务，追加新的尝试预算。
    Retry {
        id: i64,
    },
    /// 取消排队中或运行中的请求。重复取消是安全的。
    Cancel {
        id: i64,
    },
    /// Token 用量统计：按来源（request_key 前缀）分组。
    Usage {
        /// 统计窗口（天）。
        #[arg(long, default_value_t = 7)]
        days: u32,
        /// 写成 Markdown 报告（表格版，适合 Obsidian / 文档）到指定路径。
        #[arg(long, value_name = "PATH")]
        out: Option<String>,
    },
}

/// 凭据托管子命令：凭据只有唯一标识（cred_xxxxxxxxxxxx）。
///
/// 按调研结论（Auth0「Separate Decide from Do」、passwd 的 `exec --inject`、
/// OpenClaw SecretRef）：**模型不能有直接读值的路径**——真值只经环境变量注入
/// 子进程执行，stdout 里的真值被掩码，审计留痕。
#[derive(Subcommand)]
pub enum SecretCommand {
    /// 用凭据执行命令：真值注入到子进程环境变量 `RU41_SECRET`，
    /// stdout/stderr 中的真值替换为掩码。命令里用 `$RU41_SECRET` 引用。
    /// 例：`ru41 secret exec --id cred_xxx -- curl -u "u:$RU41_SECRET" ftp://host/`
    Exec {
        /// 凭据唯一标识（也接受唯一的标签）；可重复给多条。
        /// 多条时：第一条注入 RU41_SECRET，其余注入 RU41_SECRET_2、RU41_SECRET_3…
        #[arg(long = "id", value_name = "ID", required = true)]
        id: Vec<String>,
        /// 要执行的命令及其参数（`--` 之后的部分）。
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// 按唯一标识取凭据真值。默认拒绝（明文会进模型上下文），
    /// 必须显式加 --allow-plain；agent 应该用 `secret exec`。
    Get {
        /// 凭据唯一标识（也接受唯一的标签）。
        id: String,
        /// 允许把明文打到 stdout（人用；模型用 exec）。
        #[arg(long, default_value_t = false)]
        allow_plain: bool,
    },
    /// 列出全部凭据的「标识 + 标签」（不含值）。
    List,
    /// 新增凭据：给标签与值，生成唯一标识并打印。
    Set {
        /// 描述性标签（给人看，不参与寻址）。
        label: String,
        /// 真值。
        value: String,
    },
    /// 删除凭据（墓碑标记，立即对 get 不可见）。按标识或唯一标签。
    Delete { id: String },
    /// **出站解封**：把文本里的凭据标识换成真值（网关发消息前做的那一步）。
    ///
    /// 排查用：想知道「这条消息发出去时长什么样」时，拿同样的文本跑一遍。
    /// ⚠️ 输出含明文 —— 只在终端里看，别把输出喂给模型。
    Unseal {
        /// 要解封的文本。
        text: String,
    },
    /// 凭据使用审计：谁在什么时候用了哪条凭据（不含真值）。
    Audit {
        /// 最多显示多少条。
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
}

#[derive(Subcommand)]
pub enum TodoCommand {
    /// 不传视图时返回今日、逾期、近期、长期和收件箱摘要。
    List {
        #[arg(value_enum)]
        view: Option<TodoViewArg>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    Add {
        #[arg(long)]
        title: String,
        /// 支持 YYYY-MM-DD、YYYY-MM-DD HH:MM、今天、明天、后天、N天后。
        #[arg(long)]
        due: Option<String>,
        /// 提醒时间与 --due 使用同一格式。
        #[arg(long)]
        remind: Option<String>,
        #[arg(long = "label", value_delimiter = ',')]
        labels: Vec<String>,
        #[arg(long, value_enum, default_value_t = TodoPriorityArg::Normal)]
        priority: TodoPriorityArg,
    },
    Done {
        /// 完整 ID 或至少不歧义的短 ID 前缀。
        id: String,
    },
    Postpone {
        id: String,
        /// 支持 --due 的日期格式。
        until: String,
    },
    Cancel {
        id: String,
    },
    Restore {
        id: String,
    },
    /// 按 remind_at 发送主动提醒；--once 适合 cron，缺省常驻循环。
    Remind {
        #[arg(long)]
        once: bool,
        #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..=86400))]
        interval_secs: u64,
        /// 覆盖 [notify] 默认出口；个人提醒通常为 qq + user:{openid}。
        #[arg(long, default_value = "qq")]
        channel: String,
        #[arg(long)]
        target: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum TodoViewArg {
    Today,
    Recent,
    LongTerm,
    Overdue,
    Inbox,
    /// 已完成历史（按完成时间倒序），配 --limit 取最近 N 条。
    Completed,
    All,
}

impl TodoViewArg {
    pub fn into_domain(self) -> crate::domain::todo::TodoView {
        match self {
            Self::Today => crate::domain::todo::TodoView::Today,
            Self::Recent => crate::domain::todo::TodoView::Recent,
            Self::LongTerm => crate::domain::todo::TodoView::LongTerm,
            Self::Overdue => crate::domain::todo::TodoView::Overdue,
            Self::Inbox => crate::domain::todo::TodoView::Inbox,
            Self::Completed => crate::domain::todo::TodoView::Completed,
            Self::All => crate::domain::todo::TodoView::All,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum TodoPriorityArg {
    Low,
    #[default]
    Normal,
    High,
}

impl TodoPriorityArg {
    pub fn into_domain(self) -> crate::domain::todo::TodoPriority {
        match self {
            Self::Low => crate::domain::todo::TodoPriority::Low,
            Self::Normal => crate::domain::todo::TodoPriority::Normal,
            Self::High => crate::domain::todo::TodoPriority::High,
        }
    }
}

#[derive(Subcommand)]
pub enum NotesCommand {
    /// 按配置的笔记后端同步一轮（[notes].backend，默认 chaoxing）
    Sync {
        /// 全量：重新上传全部非 md 文件并完整重传正文（chaoxing）
        #[arg(long)]
        full: bool,
    },
    /// 列出已实现的笔记后端
    Backends,
    /// 列出文件夹
    Folders {
        #[arg(long, default_value = "root")]
        parent: String,
    },
    /// 查看 Vault 状态
    Status,
    /// 从云端现有笔记重建 path↔cid state（不上传、不改云端）
    Bootstrap {
        #[arg(long)]
        folder: String,
        #[arg(long)]
        vault: std::path::PathBuf,
        #[arg(long, default_value_t = 10)]
        depth: u32,
    },
    /// 同步一轮：先推本地改动，再拉远端
    Run {
        #[arg(long)]
        folder: String,
        #[arg(long)]
        vault: std::path::PathBuf,
        #[arg(long, default_value_t = 10)]
        depth: u32,
        /// 只处理带附件引用的笔记
        #[arg(long)]
        images_only: bool,
        /// 全量：上传全部非 md 文件，并完整重传正文（含 frontmatter）
        #[arg(long)]
        full: bool,
    },
    /// 拉取一个文件夹（递归）
    Pull {
        #[arg(long)]
        folder: String,
        #[arg(long)]
        out: std::path::PathBuf,
        #[arg(long, default_value_t = 0)]
        depth: u32,
    },
    /// 上传一个 Markdown 文件
    Push {
        #[arg(long)]
        folder: String,
        #[arg(long)]
        file: std::path::PathBuf,
        #[arg(long)]
        title: Option<String>,
    },
    /// 建文件夹
    Mkfolder {
        #[arg(long, default_value = "root")]
        parent: String,
        #[arg(long)]
        name: String,
    },
    /// 删文件夹
    Rmfolder {
        #[arg(long)]
        cid: String,
    },
}
