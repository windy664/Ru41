use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// 当前配置 schema 版本。未写 config_version 的旧配置按 1 处理。
pub const CURRENT_CONFIG_VERSION: u32 = 1;

/// 顶层配置；全部字段可选，缺省走内置默认值。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// 配置 schema 版本；只允许 <= 当前二进制支持的版本。
    pub config_version: Option<u32>,
    pub store: StoreConfig,
    pub worker: WorkerSection,
    pub todo: TodoSection,
    pub obsidian: ObsidianSection,
    pub notes: NotesSection,
    /// 学校邮箱（亿邮）接入统一消息接口：IMAP 收信、SMTP 发信。
    pub mail: MailSection,
    pub knowledge: KnowledgeSection,
    pub agent: AgentSection,
    pub channel: ChannelSection,
    pub api: ApiSection,
    /// 内嵌课程 AI 网关（智慧树 polymas）的 `/v1` 代理。
    pub gateway: GatewaySection,
    pub sources: SourcesSection,
    pub notify: NotifySection,
    pub plugins: PluginsSection,
    /// 供应商定价（用量报告折算花费用）。
    pub pricing: PricingSection,
}

/// 动态插件（cdylib）配置。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PluginsSection {
    /// 插件目录；缺省 /etc/ru41/plugins，目录不存在视为无插件。
    pub dir: Option<PathBuf>,
    /// 显式关闭插件加载（默认开）。
    pub enabled: Option<bool>,
}

impl PluginsSection {
    pub fn dir_or_default(&self) -> PathBuf {
        self.dir.clone().unwrap_or_else(Config::resolve_plugins_dir)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }
}

/// HTTP API 配置；令牌也允许环境变量 RU41_API_TOKEN 注入（优先级更高）。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ApiSection {
    /// 监听地址，如 "127.0.0.1:4141"。
    pub listen: Option<String>,
    /// Bearer 令牌（至少 24 字节）；密钥类首选环境变量。
    pub token: Option<String>,
}

/// 内嵌课程 AI 网关配置：`ru41 serve` 拉起 `ru41-gateway` 子进程，
/// 并在同一个端口上把 `/v1/*` 反向代理过去。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GatewaySection {
    /// 是否启用（默认关）。
    pub enable: Option<bool>,
    /// `ru41-gateway` 可执行文件；缺省找当前二进制同目录，再找 PATH。
    pub bin: Option<String>,
    /// 网关内部监听地址（只绑本机），如 `127.0.0.1:18402`。
    pub listen: Option<String>,
    /// 网关 API key 所在环境变量名（默认 `POLYMAS_GATEWAY_KEY`）；
    /// 代理会自动把它注入 `Authorization`，前端只需要 Ru41 的 token。
    pub api_key_env: Option<String>,
    /// 启动等待网关就绪的秒数（默认 20）。
    pub start_timeout_secs: Option<u64>,
    /// 自动把网关注册成 Pi 供应方（默认随 `enable` 开启）。
    ///
    /// 只注册供应方，不改模型策略：默认在 `[agent.pi]` **没配**
    /// `provider` / `model` 时才把网关模型设为主模型；`pi_primary = true`
    /// 强制设为主模型，`pi_fallback = true` 追加到 fallback 链，否则只作为
    /// 可选模型出现在 `/backends` 的 `models` 里（任务级 `model` 可选用）。
    pub pi: Option<bool>,
    /// 自动注册的 Pi 供应方 id（默认 `polymas`）。
    pub pi_provider: Option<String>,
    /// 自动当主模型/fallback 时选用的模型 id（默认取 polymas 的缺省模型
    /// `polymas`）。无论这里选哪个，`/v1/models` 返回的其余模型都会作为
    /// 任务级可选模型注册进 Pi。
    pub pi_model: Option<String>,
    /// 自动注册时使用的 OpenAI 兼容 base_url（默认由 `listen` 推导为
    /// `http://127.0.0.1:<port>/v1`；跨容器/远程网关用这个显式覆盖）。
    pub pi_base_url: Option<String>,
    /// 强制把网关模型设为主模型；缺省只在 `[agent.pi]` 未配置时自动设。
    pub pi_primary: Option<bool>,
    /// 把网关模型追加到 `[agent.pi].fallback_models`（默认关）。
    pub pi_fallback: Option<bool>,
}

impl GatewaySection {
    pub fn is_enabled(&self) -> bool {
        self.enable.unwrap_or(false)
    }

    /// 是否自动注册 Pi 供应方；默认随 `enable` 开。
    pub fn pi_enabled(&self) -> bool {
        self.is_enabled() && self.pi.unwrap_or(true)
    }

    pub fn pi_provider_or_default(&self) -> String {
        self.pi_provider
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "polymas".to_owned())
    }

    /// 自动注册的 base_url；缺省从监听地址推导，只绑 `0.0.0.0`/`[::]`
    /// 时换成本机回环（Pi 子进程与网关同进程，连 0.0.0.0 在部分平台不通）。
    pub fn pi_base_url_or_default(&self) -> String {
        if let Some(url) = self.pi_base_url.clone().filter(|s| !s.trim().is_empty()) {
            return url;
        }
        let listen = self.listen_or_default();
        let (host, port) = listen
            .rsplit_once(':')
            .map(|(h, p)| (h.trim_matches(|c| c == '[' || c == ']'), p))
            .unwrap_or((listen.as_str(), "18402"));
        let host = match host {
            "" | "0.0.0.0" => "127.0.0.1",
            "::" | "[::]" => "::1",
            other => other,
        };
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host.to_owned()
        };
        format!("http://{host}:{port}/v1")
    }

    pub fn listen_or_default(&self) -> String {
        self.listen
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "127.0.0.1:18402".to_owned())
    }

    pub fn api_key_env_or_default(&self) -> String {
        self.api_key_env
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "POLYMAS_GATEWAY_KEY".to_owned())
    }

    pub fn start_timeout_secs_or_default(&self) -> u64 {
        self.start_timeout_secs.unwrap_or(20).clamp(1, 120)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StoreConfig {
    /// sqlite 或 postgres。
    pub kind: Option<String>,
    /// sqlite 数据库文件路径。
    pub path: Option<PathBuf>,
    /// postgres 连接串。
    pub url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerSection {
    pub timeout_secs: Option<u64>,
    pub runs_dir: Option<PathBuf>,
    pub sanitize: Option<bool>,
    /// 瞬态失败的重试间隔基数（秒）。默认 10；按尝试次数指数退避（10/20/40…）
    /// 并加抖动，把同时失败的任务错开。
    pub retry_delay_secs: Option<u64>,
    /// 延后类失败（供应方配额耗尽、跑太慢没跑完）的重投间隔（秒）。默认 600。
    ///
    /// 这类失败走**独立**的预算（不消耗上面的瞬态预算），等更久才重来：
    /// 配额按周期恢复、慢任务重跑一样慢，几十秒内重投只会再撞同一堵墙。
    pub deferred_retry_delay_secs: Option<u64>,
}

/// 知识库向量检索（RAG）配置；索引库与模型缓存都是可重建的衍生数据。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KnowledgeSection {
    /// 向量库文件路径；默认与 state.db 同目录的 knowledge.db。
    pub db_path: Option<PathBuf>,
    /// embedding 模型缓存目录；默认与 state.db 同目录的 fastembed/。
    pub cache_dir: Option<PathBuf>,
}

impl KnowledgeSection {
    /// 解析最终路径：显式配置优先，否则落在 state.db 旁边（容器内即 /data）。
    pub fn resolved(&self, state_db: &Path) -> (PathBuf, PathBuf) {
        let dir = state_db
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let db = self
            .db_path
            .clone()
            .unwrap_or_else(|| dir.join("knowledge.db"));
        let cache = self
            .cache_dir
            .clone()
            .unwrap_or_else(|| dir.join("fastembed"));
        (db, cache)
    }
}

/// 私人待办视图的本地日期与窗口配置。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TodoSection {
    /// 本地时区固定偏移（分钟），默认 +08:00。
    pub utc_offset_minutes: Option<i64>,
    /// 今日之后归入“近期”的天数，默认 7。
    pub recent_days: Option<i64>,
    /// 超过该天数的已排期事项归入“长期”，默认 14。
    pub long_term_days: Option<i64>,
}

impl TodoSection {
    pub fn options(&self) -> Result<crate::domain::todo::TodoOptions> {
        let minutes = self.utc_offset_minutes.unwrap_or(480);
        anyhow::ensure!(
            (-12 * 60..=14 * 60).contains(&minutes),
            "todo.utc_offset_minutes must be between -720 and 840"
        );
        crate::domain::todo::TodoOptions {
            offset_seconds: i32::try_from(minutes * 60)?,
            recent_days: self.recent_days.unwrap_or(7),
            long_term_days: self.long_term_days.unwrap_or(14),
        }
        .validated()
    }
}

/// Obsidian Vault 闭环配置（核心能力，非附属）：Git 轮询发现 Inbox 新提交，
/// 入队 Agent 整理任务，成功后提交推送；其他附属经 `ports::vault` 读写 Vault。
/// 仓库只存服务器本地路径与远端名，凭据走 git credential helper，不写进配置。
///
/// `resolved()`（产出宿主侧 ObsidianConfig）留在宿主 app::obsidian 的扩展
/// trait，本 crate 只承载数据与默认值。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ObsidianSection {
    /// 服务器上的 Vault 克隆路径（容器内路径，如 /vault）。
    pub vault_path: Option<String>,
    /// 远端与分支；默认 origin/master。
    pub remote: Option<String>,
    pub branch: Option<String>,
    /// 自动整理的目录前缀；默认 00-Inbox-收件箱。
    pub inbox_dir: Option<String>,
    /// obsidian run 的轮询间隔（秒），默认 300。
    pub interval_secs: Option<u64>,
    /// 整理 digest 任务的执行底座，默认 pi。
    pub backend: Option<String>,
    /// 整理完成后是否经默认通知出口推送（[notify] channel）；默认 true。
    pub notify: Option<bool>,
    /// rebase 冲突时用 LLM 语义合并；默认 true（无 key 时降级为保留现场+通知）。
    pub merge_ai: Option<bool>,
    /// 合并用端点；不写就用底座供应商（[agent.pi]）的端点。
    pub merge_base_url: Option<String>,
    /// 合并用模型；不写就用底座供应商的模型。
    pub merge_model: Option<String>,
    /// 合并 key 的环境变量名；不写就用底座供应商的密钥变量。
    pub merge_api_key_env: Option<String>,
    /// 合并用协议：anthropic-messages（默认）/ openai-completions；
    /// 不写就跟底座供应商一致。
    pub merge_api: Option<String>,
}

/// 笔记体系（同步通道）选择：git 已归档，当前用学习通；以后可接 OneNote 等。
///
/// 插件写笔记仍只写本地 Vault 文件，这里选的是「本地 Vault ↔ 云端」的通道。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotesSection {
    /// 后端名：`chaoxing`（默认）| `git` | `none`。
    pub backend: Option<String>,
    /// 本地 Vault 根目录；不写就复用 `[obsidian].vault_path`。
    pub vault_path: Option<String>,
    /// 同步子目录深度（chaoxing），默认 20。
    pub depth: Option<u32>,
    /// 学习通「Vault」笔记本 cid（chaoxing 必填）。
    pub folder: Option<String>,
    /// 学习通 Chromium CDP 端点，默认 http://127.0.0.1:9222。
    pub cdp: Option<String>,
    /// 由 ru41 拉起 Chromium（持久 profile），默认 false。
    pub spawn_browser: Option<bool>,
    /// 拉起的 Chromium 用 headless，默认 true。
    pub headless: Option<bool>,
    /// Chromium profile 目录；不写用引擎默认。
    pub profile_dir: Option<String>,
    /// 常驻同步间隔（秒）；默认 300，`ru41 schedule run notes` 用。
    pub interval_secs: Option<u64>,
    /// 学习通 cookies.json（复用 chaoxing 插件的文件）；给了就走纯 HTTP，无需浏览器。
    pub cookies: Option<String>,
}

impl NotesSection {
    pub const DEFAULT_BACKEND: &str = "chaoxing";
    pub const DEFAULT_DEPTH: u32 = 20;
    pub const DEFAULT_CDP: &str = "http://127.0.0.1:9222";
    pub const DEFAULT_INTERVAL_SECS: u64 = 300;

    /// 配置是否可用于同步：vault 有来源，且后端不是 none。
    pub fn sync_ready(&self, obsidian_vault: Option<&str>) -> bool {
        let has_vault = self
            .vault_path
            .as_deref()
            .or(obsidian_vault)
            .is_some_and(|v| !v.trim().is_empty());
        has_vault && !matches!(self.backend_name(), "none")
    }

    /// 生效的后端名（空值回落默认）。
    pub fn backend_name(&self) -> &str {
        self.backend
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .unwrap_or(Self::DEFAULT_BACKEND)
    }
}

/// 学校邮箱（亿邮）接入统一消息接口：IMAP 收信、SMTP 发信。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MailSection {
    /// 是否启用（默认启用；缺凭证时后端不会注册）。
    pub enabled: Option<bool>,
    /// IMAP 主机，默认 smail.gzus.edu.cn。
    pub imap_host: Option<String>,
    /// IMAP 端口，默认 993（隐式 TLS）。
    pub imap_port: Option<u16>,
    /// SMTP 主机，不写就复用 imap_host。
    pub smtp_host: Option<String>,
    /// SMTP 端口，默认 465（SMTPS；亿邮的 587 不通）。
    pub smtp_port: Option<u16>,
    /// 邮箱账号（不是密钥，可直接写）；环境变量优先。
    pub user: Option<String>,
    /// 账号环境变量名，默认 RU41_MAIL_USER。
    pub user_env: Option<String>,
    /// 客户端独立密码的环境变量名，默认 RU41_MAIL_PASSWORD。**只写变量名**。
    pub password_env: Option<String>,
    /// 发信显示名（From 的姓名部分）。
    pub from_name: Option<String>,
    /// 允许出现在消息接口里的邮箱域；默认只放本校 gzus.edu.cn。
    pub domains: Option<Vec<String>>,
    /// 每个文件夹扫描的最近邮件数，默认 200（上限 500）。
    pub scan_limit: Option<usize>,
    /// 已发送文件夹名；不写就用 IMAP LIST 的 \Sent 标记自动找。
    pub sent_folder: Option<String>,
    /// 单次网络操作超时（秒），默认 20。
    pub timeout_secs: Option<u64>,
}

impl MailSection {
    pub const DEFAULT_IMAP_HOST: &str = "smail.gzus.edu.cn";
    pub const DEFAULT_IMAP_PORT: u16 = 993;
    pub const DEFAULT_SMTP_PORT: u16 = 465;
    pub const DEFAULT_USER_ENV: &str = "RU41_MAIL_USER";
    pub const DEFAULT_PASSWORD_ENV: &str = "RU41_MAIL_PASSWORD";
    pub const DEFAULT_SCAN_LIMIT: usize = 200;
    pub const MAX_SCAN_LIMIT: usize = 500;
    pub const DEFAULT_TIMEOUT_SECS: u64 = 20;

    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn imap_host(&self) -> &str {
        self.imap_host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .unwrap_or(Self::DEFAULT_IMAP_HOST)
    }

    pub fn imap_port(&self) -> u16 {
        self.imap_port.unwrap_or(Self::DEFAULT_IMAP_PORT)
    }

    pub fn smtp_host(&self) -> &str {
        self.smtp_host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .unwrap_or_else(|| self.imap_host())
    }

    pub fn smtp_port(&self) -> u16 {
        self.smtp_port.unwrap_or(Self::DEFAULT_SMTP_PORT)
    }

    pub fn user_env(&self) -> &str {
        self.user_env
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(Self::DEFAULT_USER_ENV)
    }

    pub fn password_env(&self) -> &str {
        self.password_env
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(Self::DEFAULT_PASSWORD_ENV)
    }

    /// 允许的邮箱域（小写、去掉 @ 与空白）；默认 `gzus.edu.cn`。
    pub fn allowed_domains(&self) -> Vec<String> {
        let configured: Vec<String> = self
            .domains
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|domain| normalize_mail_domain(&domain))
            .filter(|domain| !domain.is_empty())
            .collect();
        if configured.is_empty() {
            vec!["gzus.edu.cn".to_owned()]
        } else {
            configured
        }
    }

    pub fn scan_limit(&self) -> usize {
        self.scan_limit
            .unwrap_or(Self::DEFAULT_SCAN_LIMIT)
            .clamp(1, Self::MAX_SCAN_LIMIT)
    }

    pub fn timeout_secs(&self) -> u64 {
        self.timeout_secs
            .unwrap_or(Self::DEFAULT_TIMEOUT_SECS)
            .clamp(1, 120)
    }
}

/// `@GZUS.edu.cn` → `gzus.edu.cn`；不做子域推断。
pub fn normalize_mail_domain(value: &str) -> String {
    value
        .trim()
        .trim_start_matches('@')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// 邮箱地址是否属于允许的域（精确匹配，或 `子域.gzus.edu.cn`）。
pub fn mail_domain_allowed(address: &str, domains: &[String]) -> bool {
    let Some((_, domain)) = address.trim().rsplit_once('@') else {
        return false;
    };
    let domain = normalize_mail_domain(domain);
    domains
        .iter()
        .any(|allowed| domain == *allowed || domain.ends_with(&format!(".{allowed}")))
}

impl ObsidianSection {
    /// run 的轮询间隔（秒）默认值；装配与 schedule list 共用这一份。
    pub const DEFAULT_INTERVAL_SECS: u64 = 300;
    pub const DEFAULT_REMOTE: &str = "origin";
    pub const DEFAULT_BRANCH: &str = "master";
    pub const DEFAULT_INBOX_DIR: &str = "00-Inbox-收件箱";

    /// 配置是否已齐（schedule list 的 enabled 判定与装配共用同一套检查）。
    pub fn is_ready(&self) -> bool {
        self.vault_path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentSection {
    pub pi: PiSection,
    pub codex: CodexSection,
    pub skills: AgentSkillsSection,
    /// 全局默认底座：QQ 入口、CLI 入队、插件未显式指定时都用它。
    /// 统一底座就改这一处；不写则用 [`AgentSection::DEFAULT_BACKEND`]。
    pub default_backend: Option<String>,
}

impl AgentSection {
    /// 默认底座 id：goose（纯 Rust 运行时，无需 Node/pi 子进程）。
    /// 精简构建（`--no-default-features`，如 SDK/FFI）没有 goose feature，
    /// 需要在配置里显式写 `default_backend` 或传 `--backend`。
    pub const DEFAULT_BACKEND: &'static str = "goose";

    /// 生效的默认底座：配置优先，空值回落默认。
    pub fn default_backend(&self) -> &str {
        self.default_backend
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(Self::DEFAULT_BACKEND)
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AgentSkillsSection {
    pub roots: Vec<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodexSection {
    pub bin: Option<PathBuf>,
    pub model: Option<String>,
    pub output_schema: Option<bool>,
    pub config_overrides: Vec<String>,
    pub provider: Option<CodexProviderSection>,
    /// 底座沙箱：「bypass」（默认，维持全权限）或「workspace-write」
    /// （限制为工作区写入；agent 命令需要联网时还需在 codex 配置
    /// `[sandbox_workspace_write] network_access = true`）。
    pub sandbox: Option<String>,
}

/// 自定义模型提供方：写入 codex 的 model_providers.<id>，
/// 密钥经 api_key_env 指定的环境变量注入，不落入配置文件。
/// 类型属于配置边界（CodexSection 字段），翻译逻辑留在宿主 adapters。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodexProviderSection {
    /// provider 标识，也是 model_provider 选择键。
    pub id: Option<String>,
    pub name: Option<String>,
    /// 兼容端点地址，如 https://api.example.com/v1。
    pub base_url: Option<String>,
    /// 存放 API 密钥的环境变量名（如 OPENROUTER_API_KEY）。
    pub api_key_env: Option<String>,
    /// chat（OpenAI Chat Completions 兼容）或 responses（Responses API）。
    pub wire_api: Option<String>,
}

/// 供应商定价（人民币 / 百万 token）。
///
/// 用量报告要回答「实际花了多少钱」，光给 token 数看不懂。价格随供应商调整，
/// 所以默认走内置值（MiniMax-M3，2026-11 的公开价折合人民币），配置里可覆盖。
/// 内置值参考：输入 $0.30/M、输出 $1.20/M、缓存命中 $0.06/M（按 1 美元 ≈ 7.2 元折算）。
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct PricingSection {
    /// 默认输入价（元 / 百万 token）。
    pub input_cny_per_million: Option<f64>,
    /// 默认输出价。
    pub output_cny_per_million: Option<f64>,
    /// 默认缓存命中价。
    pub cache_read_cny_per_million: Option<f64>,
    /// 分模型覆盖（键为模型名，可写带供应方前缀的完整名）。
    pub models: std::collections::BTreeMap<String, ModelPricing>,
}

/// 单个模型的定价（元 / 百万 token）。
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelPricing {
    pub input_cny_per_million: Option<f64>,
    pub output_cny_per_million: Option<f64>,
    pub cache_read_cny_per_million: Option<f64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChannelSection {
    pub qq: QqSection,
    pub feishu: FeishuSection,
    pub telegram: TelegramSection,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QqSection {
    pub app_id: Option<String>,
    pub app_secret: Option<String>,
    /// 身份绑定口令；未配置时 QQ 的「绑定」命令不可用。
    pub bind_secret: Option<String>,
    /// 主动通知的默认目标（如 user:{openid}）；QQ 主动推送受平台配额限制。
    pub default_notify_target: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FeishuSection {
    /// 自定义群机器人 webhook URL（含 token，建议只用配置文件或环境变量注入）。
    pub webhook_url: Option<String>,
}

/// Telegram 渠道：Bot API 适配器（单向下发 + 双向网关）。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TelegramSection {
    /// Bot token（含密钥，建议只用环境变量 RU41_TELEGRAM_BOT_TOKEN 注入）。
    pub bot_token: Option<String>,
    /// 默认投递目标：私聊 chat_id（数字）或 @username；也接受 `chat:{id}` 形式。
    pub default_chat_id: Option<String>,
    /// 身份绑定口令；未配置时绑定命令不可用。
    pub bind_secret: Option<String>,
    /// 用户白名单（Telegram user id）；为空表示不限制谁能跟 bot 说话。
    pub allowed_user_ids: Option<Vec<i64>>,
    /// 该渠道专用的出网代理（如 `http://172.17.0.1:7890`）。
    /// Telegram 在境内不可直连，代理只作用于 Telegram 客户端，不影响进程内其他流量。
    pub proxy_url: Option<String>,
}

/// 默认通知出口：业务模块只说「要通知」，用哪个渠道由这里统一决定。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifySection {
    /// 渠道标识（feishu / qq / telegram）；缺省表示无默认出口，简报类任务只入队不推送。
    pub channel: Option<String>,
    /// 主动推送的额外并行渠道（如 ["telegram"]）：简报/提醒同时发多个渠道。
    /// 聊天任务只回原会话，不走这里。
    pub fanout: Option<Vec<String>>,
    /// 静默来源：这些后台服务的 agent 过程不向用户汇报（终态通知 + 活动流都不推）。
    /// 匹配 request_key 的前缀段（段数不限）：配 "obsidian" 命中
    /// "obsidian:organize:xxx"；配 "rss:opportunities" 只命中机会雷达那类。
    pub silent_sources: Option<Vec<String>>,
}

/// 附属来源配置按模块名分布式解析：新增模块不再往这里加字段，
/// 各自的 Section 类型留在模块目录里，读取走 `get::<T>(name)`。
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct SourcesSection {
    #[serde(flatten)]
    modules: std::collections::HashMap<String, toml::Value>,
}

impl SourcesSection {
    /// 按模块名解析配置段（Result 上下文用）；段缺失返回 Default，
    /// 存在但解析失败报错——字段拼错由模块 Section 的 deny_unknown_fields 兜住。
    pub fn get<T: Default + serde::de::DeserializeOwned>(&self, name: &str) -> Result<T> {
        match self.modules.get(name) {
            None => Ok(T::default()),
            Some(value) => value
                .clone()
                .try_into()
                .with_context(|| format!("[sources.{name}] 配置解析失败")),
        }
    }

    /// 合并插件目录配置：表递归合并，标量与数组由后加载的层覆盖。
    /// 主配置 `[sources]` 先加载，plugins.d/<插件>/config.toml 其后，
    /// config.local.toml 最后，因此设备本地值永远优先。
    pub fn merge_module_table(&mut self, overlay: toml::Table) {
        for (name, value) in overlay {
            match self.modules.get_mut(&name) {
                Some(existing) => merge_toml_value(existing, value),
                None => {
                    self.modules.insert(name, value);
                }
            }
        }
    }

    /// 非 Result 上下文（如 schedule 清单闭包）用：解析失败记日志并退回 Default
    /// （等价于"未配置"，模块静默缺席）。
    pub fn get_or_default<T: Default + serde::de::DeserializeOwned>(&self, name: &str) -> T {
        self.get(name).unwrap_or_else(|error| {
            eprintln!("[config] {error:#}；按未配置处理");
            T::default()
        })
    }

    /// 配置段是否存在（status 等只做"配没配"判断，不解析具体字段）。
    pub fn has(&self, name: &str) -> bool {
        self.modules.contains_key(name)
    }

    /// 已出现的配置段名（宿主做未知键告警用；注册表知识在宿主侧）。
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.modules.keys().map(String::as_str)
    }

    /// 合并后的有效 sources 配置，供 config show 展示插件目录覆盖后的真实值。
    pub fn to_toml(&self) -> toml::Table {
        self.modules
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect()
    }
}

fn merge_toml_value(base: &mut toml::Value, overlay: toml::Value) {
    match (base, overlay) {
        (toml::Value::Table(base), toml::Value::Table(overlay)) => {
            for (key, value) in overlay {
                match base.get_mut(&key) {
                    Some(existing) => merge_toml_value(existing, value),
                    None => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, overlay) => *base = overlay,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLocation {
    pub path: PathBuf,
    pub exists: bool,
}

fn candidates(
    explicit: Option<&Path>,
    cwd: &Path,
    home: Option<&Path>,
    ru41_home: Option<&Path>,
) -> Vec<PathBuf> {
    match explicit {
        Some(path) => vec![path.to_owned()],
        None => {
            let mut candidates = vec![cwd.join("ru41.toml")];
            if let Some(root) = ru41_home {
                candidates.push(root.join("ru41.toml"));
            }
            if let Some(home) = home {
                candidates.push(home.join(".config/ru41/config.toml"));
            }
            // 容器部署的标准位置（compose 把配置挂在这里）。
            candidates.push(PathBuf::from("/etc/ru41/ru41.toml"));
            candidates
        }
    }
}

impl Config {
    /// RU41_HOME：统一配置、插件配置与运行数据的默认根；空值按未设置处理。
    pub fn ru41_home() -> Option<PathBuf> {
        std::env::var_os("RU41_HOME")
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
    }

    /// 默认数据目录：有 RU41_HOME 时收敛到 `$RU41_HOME/data`，否则沿用 `.ru41`。
    pub fn default_data_dir() -> PathBuf {
        Self::default_data_dir_for(Self::ru41_home().as_deref())
    }

    /// 可注入的默认数据目录解析，便于测试与不依赖环境变量的调用方。
    pub fn default_data_dir_for(ru41_home: Option<&Path>) -> PathBuf {
        ru41_home
            .map(|root| root.join("data"))
            .unwrap_or_else(|| PathBuf::from(".ru41"))
    }

    /// **跨平台数据根**（插件默认路径用它，不再写死 `/data`）。
    ///
    /// 顺序：`RU41_DATA_DIR` > `$RU41_HOME/data` > 已存在的 `/data`（容器约定）
    /// > `$XDG_DATA_HOME/ru41` / `$HOME/.local/share/ru41`（Linux/macOS 习惯；
    /// Windows 用 `APPDATA/ru41`）> `.ru41`。
    pub fn resolve_data_dir() -> PathBuf {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from);
        let xdg = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from));
        Self::resolve_data_dir_for(
            Self::ru41_home().as_deref(),
            std::env::var_os("RU41_DATA_DIR")
                .map(PathBuf::from)
                .as_deref(),
            xdg.as_deref(),
            home.as_deref(),
            Some(Path::new("/data")),
        )
    }

    /// 可注入的解析（测试不碰环境）：`container_data` 传 `Some("/data")` 表示
    /// 「如果它存在就当容器部署」。
    pub fn resolve_data_dir_for(
        ru41_home: Option<&Path>,
        explicit: Option<&Path>,
        xdg_data_home: Option<&Path>,
        home: Option<&Path>,
        container_data: Option<&Path>,
    ) -> PathBuf {
        if let Some(dir) = explicit.filter(|d| !d.as_os_str().is_empty()) {
            return dir.to_path_buf();
        }
        if let Some(root) = ru41_home {
            return root.join("data");
        }
        if let Some(dir) = container_data.filter(|d| d.is_dir()) {
            return dir.to_path_buf();
        }
        if let Some(xdg) = xdg_data_home {
            return xdg.join("ru41");
        }
        if let Some(home) = home {
            return home.join(".local/share/ru41");
        }
        PathBuf::from(".ru41")
    }

    /// 插件 `.so` 目录：`$RU41_HOME/plugins` > 已存在的 `/etc/ru41/plugins`
    /// > `$XDG_CONFIG_HOME/ru41/plugins`（或 `$HOME/.config/ru41/plugins`）
    /// > `/etc/ru41/plugins`（兜底，目录不存在视为无插件）。
    pub fn resolve_plugins_dir() -> PathBuf {
        if let Some(root) = Self::ru41_home() {
            return root.join("plugins");
        }
        let container = PathBuf::from("/etc/ru41/plugins");
        if container.is_dir() {
            return container;
        }
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("APPDATA").map(PathBuf::from))
            .or_else(|| {
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(|home| PathBuf::from(home).join(".config"))
            });
        config_home
            .map(|dir| dir.join("ru41/plugins"))
            .unwrap_or(container)
    }

    /// 加载配置：显式路径 > ./ru41.toml > ~/.config/ru41/config.toml > 全默认。
    /// 返回配置与实际使用的文件路径（未使用配置文件时为 None）。
    pub fn load(explicit: Option<&Path>) -> Result<(Self, Option<PathBuf>)> {
        let cwd = std::env::current_dir().context("cannot resolve current directory")?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Self::load_from(explicit, &cwd, home.as_deref())
    }

    /// 插件目录配置的默认根：优先主配置旁边的 plugins.d/；没有主配置时回退到 RU41_HOME/plugins.d。
    /// 运行时布局是 plugins.d/<插件名>/config.toml（可选 config.local.toml 覆盖）。
    pub fn default_plugin_config_root(config_path: Option<&Path>, cwd: &Path) -> PathBuf {
        Self::default_plugin_config_root_with_home(config_path, cwd, Self::ru41_home().as_deref())
    }

    fn default_plugin_config_root_with_home(
        config_path: Option<&Path>,
        cwd: &Path,
        ru41_home: Option<&Path>,
    ) -> PathBuf {
        if let Some(parent) = config_path.and_then(Path::parent) {
            return parent.join("plugins.d");
        }
        ru41_home
            .map(Path::to_path_buf)
            .unwrap_or_else(|| cwd.to_path_buf())
            .join("plugins.d")
    }

    pub fn locate(explicit: Option<&Path>) -> Result<ConfigLocation> {
        let cwd = std::env::current_dir().context("cannot resolve current directory")?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Ok(Self::locate_from(explicit, &cwd, home.as_deref()))
    }

    pub fn locate_from(explicit: Option<&Path>, cwd: &Path, home: Option<&Path>) -> ConfigLocation {
        let ru41_home = Self::ru41_home();
        for path in candidates(explicit, cwd, home, ru41_home.as_deref()) {
            if path.is_file() {
                return ConfigLocation { path, exists: true };
            }
        }
        ConfigLocation {
            path: explicit.map(Path::to_owned).unwrap_or_else(|| {
                ru41_home
                    .map(|root| root.join("ru41.toml"))
                    .unwrap_or_else(|| cwd.join("ru41.toml"))
            }),
            exists: false,
        }
    }

    /// 可注入目录的加载逻辑，便于测试优先级。
    pub fn load_from(
        explicit: Option<&Path>,
        cwd: &Path,
        home: Option<&Path>,
    ) -> Result<(Self, Option<PathBuf>)> {
        let plugin_root = std::env::var_os("RU41_PLUGIN_CONFIG_ROOT").map(PathBuf::from);
        Self::load_from_with_plugin_root(explicit, cwd, home, plugin_root.as_deref())
    }

    /// 测试与部署可显式指定插件配置根；None 时取主配置旁边的 plugins.d/。
    pub fn load_from_with_plugin_root(
        explicit: Option<&Path>,
        cwd: &Path,
        home: Option<&Path>,
        plugin_root: Option<&Path>,
    ) -> Result<(Self, Option<PathBuf>)> {
        Self::load_from_with_roots(
            explicit,
            cwd,
            home,
            Self::ru41_home().as_deref(),
            plugin_root,
        )
    }

    /// 测试可显式注入 RU41_HOME，避免依赖进程环境。
    pub fn load_from_with_roots(
        explicit: Option<&Path>,
        cwd: &Path,
        home: Option<&Path>,
        ru41_home: Option<&Path>,
        plugin_root: Option<&Path>,
    ) -> Result<(Self, Option<PathBuf>)> {
        let mut config_path = None;
        let mut config = Self::default();
        for path in candidates(explicit, cwd, home, ru41_home) {
            if path.is_file() {
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("cannot read config file {}", path.display()))?;
                config = toml::from_str(&text)
                    .with_context(|| format!("invalid config file {}", path.display()))?;
                config_path = Some(path);
                break;
            }
        }
        if config_path.is_none()
            && let Some(path) = explicit
        {
            anyhow::bail!("config file not found: {}", path.display());
        }
        config.validate()?;
        let root = plugin_root.map(Path::to_path_buf).unwrap_or_else(|| {
            Self::default_plugin_config_root_with_home(config_path.as_deref(), cwd, ru41_home)
        });
        config.load_plugin_config_root(&root)?;
        Ok((config, config_path))
    }

    fn validate(&self) -> Result<()> {
        let version = self.config_version.unwrap_or(CURRENT_CONFIG_VERSION);
        ensure!(
            version >= 1,
            "config_version must be at least 1 (got {version})"
        );
        ensure!(
            version <= CURRENT_CONFIG_VERSION,
            "config_version {version} is newer than supported version {CURRENT_CONFIG_VERSION}"
        );
        Ok(())
    }

    /// 合并 plugins.d/<插件名>/{config.toml,config.local.toml}。
    /// 每个文件顶层直接写配置段名，例如 papers/config.toml 里的 `[arxiv]`。
    pub fn load_plugin_config_root(&mut self, root: &Path) -> Result<()> {
        if !root.is_dir() {
            return Ok(());
        }
        let mut plugin_dirs = Vec::new();
        for entry in std::fs::read_dir(root)
            .with_context(|| format!("cannot read plugin config root {}", root.display()))?
        {
            let path = entry?.path();
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if path.is_dir() && !name.starts_with('.') {
                plugin_dirs.push(path);
            }
        }
        plugin_dirs.sort();
        for dir in plugin_dirs {
            for file_name in ["config.toml", "config.local.toml"] {
                let path = dir.join(file_name);
                if !path.is_file() {
                    continue;
                }
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("cannot read plugin config {}", path.display()))?;
                let value: toml::Value = toml::from_str(&text)
                    .with_context(|| format!("invalid plugin config {}", path.display()))?;
                let table = value.as_table().cloned().with_context(|| {
                    format!("plugin config {} must be a TOML table", path.display())
                })?;
                self.sources.merge_module_table(table);
            }
        }
        Ok(())
    }
}

/// Pi 的默认输入模态：文本 + 图片。
fn default_input_modalities() -> Vec<String> {
    vec!["text".to_owned(), "image".to_owned()]
}

/// Pi RPC 分析配置；默认不注册，认证与自定义模型由 Pi 原生配置管理。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PiSection {
    pub enabled: bool,
    pub bin: Option<PathBuf>,
    pub model: Option<String>,
    pub provider: Option<String>,
    /// 自定义端点：写入运行目录下的临时 agent 目录（models.json），
    /// Pi 通过该文件识别兼容端点。密钥不写进文件。
    pub base_url: Option<String>,
    /// 端点协议：anthropic-messages（默认）/ openai-completions / openai-responses。
    pub api: Option<String>,
    /// 密钥来源的环境变量名：值只注入 Pi 子进程环境，
    /// models.json 里只写 `$NAME` 引用，密钥不落配置与日志。
    pub api_key_env: Option<String>,
    /// 会话持久化：开启后可按 session_id 恢复上下文。
    pub session: Option<bool>,
    /// 会话存储目录（对应 Pi 的 --session-dir）。
    pub session_dir: Option<PathBuf>,
    /// 备用模型链：主模型失败时由 Pi virtual model 按顺序切换；每项写 `供应方/模型` 或裸 `模型`。
    pub fallback_models: Vec<String>,
    /// 模型输入模态（写进 models.json 的 `input`）：text / image。
    /// Pi 默认只认文本，声明 image 后它的 read 工具才会把图片作为附件发给模型。
    /// 缺省 ["text","image"]——模型本身不支持图片时由 Pi 侧忽略附件。
    #[serde(default = "default_input_modalities")]
    pub input: Vec<String>,
    /// 单次请求的输出 token 上限（写进 models.json 的 `maxTokens`）。
    ///
    /// Pi 对自定义 provider 模型的默认上限是 16384
    /// （provider-composer.js：`maxTokens: definition.maxTokens ?? 16384`）。
    /// 推理模型的**思考 token 与正文共用**这份额度：思考烧光额度 ⇒
    /// `stopReason=length`、正文 0 字、工具调用 0 次（2026-12-01 实测：
    /// 思考 16384 全用完，正文一个字没写）。
    ///
    /// 留空 = 用 Pi 的默认值（不改行为）。
    /// ⚠️ 只对**自定义端点**生效：models.json 只在配了 base_url 时才写，
    /// 用 Pi 内置 provider 目录时这个值没有落点。
    pub max_tokens: Option<u64>,
    /// 模型是否支持推理（写进 models.json 的 `reasoning`）。
    ///
    /// ⚠️ **Pi 侧的真开关**：Pi 的 `getSupportedThinkingLevels` 第一行就是
    /// `if (!model.reasoning) return ["off"]` ⇒ 不声明 reasoning 时，
    /// Pi 会把思考档位**钳成 off**，`--thinking` 变成死参数，Pi 也就不会
    /// 在请求里带 `thinking` 字段（抓包实测：声明前 `thinking: null`，
    /// 声明后 `thinking: {type:"enabled",budget_tokens:2048}`）。
    ///
    /// 留空 = 不写这个键（Pi 默认按不支持思考处理，行为与改动前一致）。
    pub reasoning: Option<bool>,
    /// 思考档位（Pi 的 `--thinking`）：off / minimal / low / medium / high / xhigh / max。
    ///
    /// ⚠️ **只有 `reasoning = true` 时才生效**（见上）。
    /// 留空 = 用 Pi 的默认档（medium）。
    /// ⚠️ Pi 自己**不校验**这个值——写错只记一条 warning 然后照默认值跑
    /// （cli/args.js 里 isValidThinkingLevel 失败只 push diagnostic），
    /// 所以 Ru41 这边先挡一道，不让配置笔误静默变成「没改」。
    pub thinking: Option<String>,
    /// 工具白名单（Pi 的 --tools，逗号分隔，如 "read,write,edit,bash"）。
    /// 留空则禁用全部工具：只做文本分析。启用后 Pi 的工具没有操作系统级沙箱，
    /// 权限与 Codex 的 bypass 模式相当。
    pub tools: Option<String>,
    /// Pi 扩展（--extension）：显式路径列表。
    ///
    /// 只影响这里写下的扩展——Pi 的扩展发现始终是关的（--no-extensions 保留），
    /// 不会因为装了扩展包就自动多出工具。浏览器扩展示例见 docs/browser-automation.md。
    pub extensions: Vec<String>,
    /// 额外注入 Pi 子进程的环境变量（键值对）。
    ///
    /// 扩展要自己读环境变量时用这个：例如浏览器扩展读 `BU_CDP_WS`
    /// 找 CDP 端点。值只进子进程环境，不写进日志。
    pub extra_env: std::collections::BTreeMap<String, String>,
    /// 额外供应方：fallback 链里写成 `供应方/模型` 的项从这里取端点与密钥。
    ///
    /// 每个供应方在 models.json 里是独立条目（各自的 baseUrl / api / apiKey），
    /// 这样 fallback 才能跨供应方——主供应方限流时切到另一家的模型。
    ///
    /// ```toml
    /// [agent.pi.providers.intern]
    /// base_url = "https://discovery-api.intern-ai.org.cn"
    /// api = "anthropic-messages"
    /// api_key_env = "INTERN_API_KEY"
    /// ```
    ///
    /// 密钥只写环境变量名，真值留在进程环境里。
    #[serde(default)]
    pub providers: std::collections::BTreeMap<String, PiProviderSection>,
}

/// Pi 的额外供应方：端点 + 密钥来源 + 输入模态。
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PiProviderSection {
    /// 兼容端点地址（Anthropic Messages / OpenAI 兼容端点）。
    pub base_url: Option<String>,
    /// 端点协议：anthropic-messages（默认）/ openai-completions / openai-responses。
    pub api: Option<String>,
    /// 密钥来源的环境变量名；值只注入 Pi 子进程环境。
    pub api_key_env: Option<String>,
    /// 模型输入模态（text/image）；缺省同主供应方。
    #[serde(default = "default_input_modalities")]
    pub input: Vec<String>,
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn data_dir_order_is_explicit_home_container_platform_then_cwd() {
        let dir = std::env::temp_dir().join(format!("ru41-path-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let container = dir.join("data-container");
        std::fs::create_dir_all(&container).unwrap();
        let home = dir.join("home");
        let xdg = dir.join("xdg");

        // 显式 RU41_DATA_DIR 优先。
        assert_eq!(
            Config::resolve_data_dir_for(
                Some(&dir.join("rh")),
                Some(&dir.join("explicit")),
                Some(&xdg),
                Some(&home),
                Some(&container),
            ),
            dir.join("explicit")
        );
        // 其次 RU41_HOME/data。
        assert_eq!(
            Config::resolve_data_dir_for(
                Some(&dir.join("rh")),
                None,
                Some(&xdg),
                Some(&home),
                Some(&container),
            ),
            dir.join("rh/data")
        );
        // 没有 RU41_HOME 时，存在的 /data 风格目录（容器）优先。
        assert_eq!(
            Config::resolve_data_dir_for(None, None, Some(&xdg), Some(&home), Some(&container)),
            container
        );
        // 容器目录不存在 → XDG。
        assert_eq!(
            Config::resolve_data_dir_for(
                None,
                None,
                Some(&xdg),
                Some(&home),
                Some(&dir.join("absent"))
            ),
            xdg.join("ru41")
        );
        // 最后兜底 HOME/.local/share/ru41，再不行 .ru41。
        assert_eq!(
            Config::resolve_data_dir_for(None, None, None, Some(&home), Some(&dir.join("absent"))),
            home.join(".local/share/ru41")
        );
        assert_eq!(
            Config::resolve_data_dir_for(None, None, None, None, None),
            PathBuf::from(".ru41")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
