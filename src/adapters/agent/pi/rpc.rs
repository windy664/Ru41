use super::{
    super::process::{OwnedChild, ProcessGroup},
    contract::{is_instruction_deliverable, message_text, parse_agent_result, pick_full_report},
    models::Candidate,
    steer::pump_steers,
    ui::pi_ui_interact,
};
// Pi 1.2 RPC 分析适配器。模型与认证由 Pi 管理，宿主只管理进程和结果契约。
use crate::{
    domain::{RunContract, error::Ru41Error},
    ports::agent::{AgentBackend, AgentOutput, AgentRequest, BackendDescriptor, TokenUsage},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

/// 分析底座；`session` 开启时持久化会话并支持按 session_id 恢复。
#[derive(Clone, Debug)]
pub struct PiAgent {
    pub executable: PathBuf,
    pub model: Option<String>,
    pub provider: Option<String>,
    /// 自定义端点；写入临时 agent 目录的 models.json，由 Pi 识别兼容端点。
    pub base_url: Option<String>,
    /// 端点协议；缺省按 anthropic-messages 处理。
    pub api: Option<String>,
    /// 密钥来源的环境变量名：值只进子进程环境，models.json 里只写 `$NAME`。
    pub api_key_env: Option<String>,
    /// 会话持久化开关。
    pub session: bool,
    /// 会话存储目录。
    pub session_dir: Option<PathBuf>,
    /// 工具白名单（Pi 的 --tools）；为空则禁用全部工具，只做文本分析。
    pub tools: Option<String>,
    /// 显式加载的 Pi 扩展（--extension）；扩展发现始终关闭。
    pub extensions: Vec<String>,
    /// 额外注入子进程的环境变量（扩展读配置用）。
    pub extra_env: std::collections::BTreeMap<String, String>,
    /// 模型输入模态（text/image）：写进 models.json，声明 image 后 Pi 的
    /// read 工具才会把图片作为附件发给模型。
    pub input: Vec<String>,
    /// 单次请求的输出 token 上限（写进 models.json 的 `maxTokens`）。
    ///
    /// Pi 的默认值是 16384；推理模型的思考 token 与正文共用这份额度，
    /// 思考烧光 ⇒ `stopReason=length`、正文为空。留空 = 沿用 Pi 默认值。
    pub max_tokens: Option<u64>,
    /// 模型是否支持推理（写进 models.json 的 `reasoning`）。
    ///
    /// ⚠️ Pi 的 `getSupportedThinkingLevels` 第一行是
    /// `if (!model.reasoning) return ["off"]` ⇒ 不声明 reasoning 时思考档位
    /// 被钳成 off ⇒ `--thinking` 变死参数 ⇒ 请求里不带 thinking 字段。
    pub reasoning: Option<bool>,
    /// 思考档位（Pi 的 `--thinking`）；留空 = 沿用 Pi 默认档（medium）。
    pub thinking: Option<String>,
    /// 备用模型链：主模型失败（限流/服务端错误/协议中断）时由 Pi virtual model 按顺序切换。
    /// 每项写 `供应方/模型` 或裸 `模型`（沿用主供应方）。
    pub fallback_models: Vec<String>,
    /// 额外供应方：fallback 链里 `供应方/模型` 的端点与密钥来源。
    /// 每个供应方在 models.json 里是独立条目，跨供应方切换才有的放。
    pub providers: std::collections::BTreeMap<String, PiProvider>,
    /// 只作为「任务级可选模型」暴露的条目（`供应方/模型`），不进默认候选链。
    /// 自动接入的网关模型走这里：前端能在 `/backends` 看到并可单任务选择，
    /// 但不会静默改变主模型或 fallback 策略。
    pub extra_models: Vec<String>,
    /// 底座 ID（pi / pi-session）。
    pub id: String,
}

/// Pi 的合法思考档位（对应 CLI 的 `--thinking`）。
///
/// Pi 自己**不校验**这个值：写错只记一条 warning 然后照默认值跑
/// （cli/args.js 里 isValidThinkingLevel 失败时只 push 一条 diagnostic）。
/// 所以 Ru41 这边必须自己挡一道，否则配置笔误会静默变成「没改」。
pub const THINKING_LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// 校验思考档位：空值 → None（沿用 Pi 默认档）；非法值 → 配置错误。
///
/// 放在装配阶段就会红，不等到任务跑起来才发现档位没生效。
pub fn validate_thinking(level: Option<&str>) -> Result<Option<String>> {
    match level.map(str::trim) {
        None | Some("") => Ok(None),
        Some(value) => {
            ensure!(
                THINKING_LEVELS.contains(&value),
                Ru41Error::Config(format!(
                    "pi thinking must be one of {} (got {value})",
                    THINKING_LEVELS.join(", ")
                ))
            );
            Ok(Some(value.to_owned()))
        }
    }
}

/// Pi 的额外供应方：端点 + 密钥来源 + 输入模态。
#[derive(Debug, Clone, Default)]
pub struct PiProvider {
    pub base_url: Option<String>,
    pub api: Option<String>,
    pub api_key_env: Option<String>,
    /// 非密钥场景的占位 token（如内嵌网关未设 `POLYMAS_GATEWAY_KEY`）。
    /// Pi 强制要求 providers 有 apiKey；网关鉴权关闭时任意非空值都放行。
    pub api_key_value: Option<String>,
    pub input: Vec<String>,
}
impl PiAgent {
    /// 要注入子进程的密钥环境变量名：**只取本次候选链实际用到的供应方**。
    ///
    /// 旧实现把所有配置过的 provider 都注入，导致未使用、也没有密钥的
    /// provider（如已下线的 MiniMax）直接把任务判成配置错误。
    fn api_key_envs(&self, candidates: &[Candidate]) -> Vec<String> {
        fn add(name: &Option<String>, names: &mut Vec<String>) {
            if let Some(name) = name
                && !name.trim().is_empty()
                && !names.iter().any(|n| n == name)
            {
                names.push(name.clone());
            }
        }
        let primary = self.provider.as_deref().unwrap_or("");
        let mut names: Vec<String> = Vec::new();
        for candidate in candidates {
            let (candidate_provider, _) = candidate.parts();
            let provider = if candidate_provider.is_empty() {
                primary.to_owned()
            } else {
                candidate_provider
            };
            if provider.is_empty() || provider == "ru41" || provider == primary {
                add(&self.api_key_env, &mut names);
            } else if let Some(spec) = self.providers.get(&provider) {
                add(&spec.api_key_env, &mut names);
            } else if self.provider.is_none() {
                // 没有显式主供应方时，顶层 api_key_env 就是唯一密钥来源。
                add(&self.api_key_env, &mut names);
            }
        }
        names
    }
}

impl Default for PiAgent {
    fn default() -> Self {
        Self {
            executable: "pi".into(),
            model: None,
            provider: None,
            base_url: None,
            api: None,
            api_key_env: None,
            session: false,
            session_dir: None,
            tools: None,
            extensions: Vec::new(),
            extra_env: Default::default(),
            fallback_models: Vec::new(),
            providers: Default::default(),
            extra_models: Vec::new(),
            input: vec!["text".to_owned(), "image".to_owned()],
            max_tokens: None,
            reasoning: None,
            thinking: None,
            id: "pi".into(),
        }
    }
}
impl AgentBackend for PiAgent {
    fn descriptor(&self) -> BackendDescriptor {
        BackendDescriptor {
            id: self.id.clone(),
            model: self.model.clone(),
            contracts: vec![RunContract::AnalysisV1],
            supports_resume: self.session,
            supports_access_modes: true,
            access_modes: vec![
                crate::ports::agent::AccessModeOption {
                    id: "read_only".into(),
                    label: "只读工具".into(),
                    native: "tools=read,grep".into(),
                },
                crate::ports::agent::AccessModeOption {
                    id: "standard".into(),
                    label: "标准工具".into(),
                    native: "tools=read,write,edit,bash".into(),
                },
            ],
            plan_is_sandboxed: false,
            models: {
                let mut models: Vec<String> = self
                    .candidates()
                    .iter()
                    .filter(|c| !c.model.is_empty())
                    .map(Candidate::label)
                    .collect();
                for extra in &self.extra_models {
                    if !models.contains(extra) {
                        models.push(extra.clone());
                    }
                }
                models
            },
        }
    }
    fn run(
        &self,
        request: AgentRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AgentOutput>> + Send + '_>> {
        Box::pin(self.execute(request))
    }
}

/// Pi 上报的用量字段与 Codex 命名不同（input/output/cacheRead/totalTokens），
/// 这里折算成统一的 TokenUsage；累计口径由 Pi 给出，直接取最新一次上报。
fn usage_from_event(event: &Value) -> Option<TokenUsage> {
    let usage = event.get("usage")?;
    let field = |name: &str| usage.get(name).and_then(Value::as_u64).unwrap_or(0);
    let parsed = TokenUsage {
        input_tokens: field("input"),
        cached_input_tokens: field("cacheRead"),
        output_tokens: field("output"),
        total_tokens: field("totalTokens"),
    };
    (parsed.total_tokens > 0 || parsed.input_tokens > 0 || parsed.output_tokens > 0)
        .then_some(parsed)
}

/// 从 get_state 响应里取会话 ID（不同版本字段名不一，逐个兜底）。
fn session_id_from_state(data: &Value) -> Option<String> {
    for key in ["sessionId", "session_id", "id"] {
        if let Some(value) = data.get(key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return Some(value.to_owned());
        }
    }
    data.get("session")
        .and_then(|s| s.get("id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

impl PiAgent {
    async fn execute(&self, request: AgentRequest) -> Result<AgentOutput> {
        ensure!(
            request.contract == RunContract::AnalysisV1,
            Ru41Error::UnsupportedContract(request.contract.as_str().into())
        );
        ensure!(
            self.provider.is_none() || self.model.is_some(),
            Ru41Error::Config("Pi provider requires model".into())
        );
        let mut candidates = self.candidates();
        ensure!(
            !candidates.is_empty(),
            Ru41Error::Config("Pi requires a model".into())
        );
        if let Some(model) = &request.model {
            if let Some(index) = candidates
                .iter()
                .position(|candidate| candidate.label() == *model || candidate.model == *model)
            {
                let selected = candidates.remove(index);
                candidates.insert(0, selected);
            } else if let Some(extra) = self.extra_models.iter().find(|extra| {
                *extra == model || extra.split_once('/').is_some_and(|(_, id)| id == model)
            }) {
                // 任务级选择了「只挂目录、不进默认链」的模型：
                // 直接替换候选链，不把默认 fallback 混进来。
                let (provider, id) = extra.split_once('/').unwrap_or(("", extra.as_str()));
                candidates = vec![Candidate {
                    model: id.to_owned(),
                    provider: (!provider.is_empty()).then(|| provider.to_owned()),
                }];
            } else {
                return Err(Ru41Error::Config(format!(
                    "model {model} is not declared by this pi backend"
                ))
                .into());
            }
        }
        // fallback 由 Pi 原生 virtual model 在同一个进程里处理；Ru41 不再重启候选链。
        self.run_candidate(&request, &candidates).await
    }

    async fn run_candidate(
        &self,
        request: &AgentRequest,
        candidates: &[Candidate],
    ) -> Result<AgentOutput> {
        let candidate = &candidates[0];
        let fallback_extension = if candidates.len() > 1 {
            Some(self.write_fallback_extension(&request.run_dir, candidates)?)
        } else {
            None
        };
        let skills = request
            .context
            .as_ref()
            .map_or(&[][..], |context| context.skills.as_slice());
        // 会话目录按会话隔离：不同聊天各自一个子目录。
        let session_dir = if self.session {
            session_dir_for(
                self.session_dir.as_deref(),
                request
                    .context
                    .as_ref()
                    .and_then(|context| context.conversation_id.as_deref()),
            )
        } else {
            None
        };
        // 技能落盘到 `.agents/skills/`。有工具时**交给 Pi 原生发现与索引**
        // （2026-12-26 起不再由 Ru41 拼一份重复的技能索引——那份索引占了
        //  prompt 的 90% 以上，把用户请求挤到末尾，弱模型直接看丢）。
        // 无工具的纯文本任务读不了文件，才内联全文。
        crate::skills::materialize(&request.run_dir, skills)?;
        let has_tools = self
            .tools
            .as_deref()
            .is_some_and(|tools| !tools.trim().is_empty());
        let mut command = tokio::process::Command::new(&self.executable);
        command.current_dir(&request.run_dir).args([
            "--mode",
            "rpc",
            "--no-extensions",
            "--no-mcp",
            "--no-prompt-templates",
            "--no-themes",
            "--no-context-files",
        ]);
        if has_tools {
            // 信任本次运行目录：项目级 `.agents/skills` 只有 trusted 时才被发现。
            // 运行目录是我们自己生成的，且 context-files/extensions/prompts/themes
            // 都被上面的 --no-* 关掉，这里只会多加载技能包。
            command.arg("--approve");
        } else {
            // 纯文本任务没有工具，技能正文只能内联；别让 Pi 再列一份读不到的索引。
            command.args(["--no-approve", "--no-skills"]);
        }
        command
            .env("PI_TELEMETRY", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // 任务级权限：pi 没有沙箱，read_only 只是工具白名单（不加载显式扩展）。
        let access_mode = request.access_mode.as_deref();
        // 扩展：只加载配置里显式写下的那几个。
        // --no-extensions 保留（不做扩展发现），但 Pi 允许显式 -e 覆盖它。
        if access_mode != Some("read_only") {
            for extension in &self.extensions {
                command.arg("--extension").arg(extension);
            }
        }
        if let Some(extension) = &fallback_extension {
            command.arg("--extension").arg(extension);
        }
        for (key, value) in &self.extra_env {
            command.env(key, value);
        }
        let effective_tools = match access_mode {
            Some("read_only") => Some("read,grep".to_owned()),
            Some("standard") => Some("read,write,edit,bash".to_owned()),
            _ => self.tools.clone(),
        };
        // 工具：给了白名单就按白名单开放，否则禁用全部工具（只做文本分析）。
        match effective_tools.as_deref().filter(|t| !t.trim().is_empty()) {
            Some(tools) => {
                command.args([
                    "--tools",
                    tools,
                    "--system-prompt",
                    "Carry out the task in the request using the available tools. \
                     Look up anything factual with the tools: schedules, balances, \
                     deadlines, file contents and notes must be read, never recalled \
                     from memory or guessed. The request context is a hint, not the \
                     source of truth — if it does not contain the answer, use a tool \
                     (read/bash, or a CLI such as 'ru41 event list --days 1' for today's \
                     schedule) before answering. \
                     Use the minimum number of tool calls that directly answers the \
                     user's exact request. Do not inspect directories, run general \
                     --help commands, or gather adjacent/background data unless the \
                     user asked for it or the selected skill explicitly requires it. \
                     Stop once you have enough evidence for the requested scope. \
                     Your final message is the answer to the user: write it out in \
                     full, in Markdown. Do not open with a note about what you did \
                     or are about to do.",
                ]);
            }
            None => {
                command.args([
                    "--no-tools",
                    "--system-prompt",
                    "Answer the request directly. Your final message is the answer to \
                     the user: write it out in full, in Markdown. Do not claim to have \
                     performed external actions.",
                ]);
            }
        }
        // 会话持久化：--no-session 是内存会话；续接上一轮时用 --fork。
        //
        // 为什么是 fork 而不是 --session：pi 的会话按**项目目录**归属，而每次运行
        // 的工作目录是独立的 run_dir（/data/runs/task-N-attempt-M-xxxx）。用
        // `--session <id>` 恢复时 pi 会发现会话属于另一个项目，转成交互式询问
        // 「Fork this session into current directory?」；RPC 模式无人应答，pi
        // 直接退出，整次运行失败（2026-11-12 实测：第二条消息续接失败、
        // 重试后另起新会话，上下文就丢了）。--fork 非交互，且正好把上一轮历史
        // 带进本轮工作目录：既保住上下文，又保住每次运行的目录隔离。
        if self.session {
            if let Some(dir) = &session_dir {
                // 会话目录要跨容器滚动存活（挂 /data 之类），这里先建好，
                // 免得 pi 因为目录不存在起不来。
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("cannot create Pi session dir {}", dir.display()))?;
                command.args(["--session-dir", &dir.to_string_lossy()]);
            }
            if let Some(session_id) = request
                .context
                .as_ref()
                .and_then(|c| c.resume_session_id.clone())
            {
                command.args(["--fork", &session_id]);
            }
        } else {
            command.arg("--no-session");
        }
        if fallback_extension.is_some() {
            command.args(["--model", "ru41/auto"]);
        } else {
            if !candidate.model.is_empty() {
                command.args(["--model", &candidate.model]);
            }
            if let Some(provider) = &candidate.provider {
                command.args(["--provider", provider]);
            }
        }
        // 思考档位：Pi 默认 medium。推理模型的思考 token 与正文**共用**同一个
        // 输出上限，思考就能把正文额度烧光 ⇒ stopReason=length、正文 0 字、
        // 工具调用 0 次（2026-12-01 晚报任务 3 连败的实证）。
        // 档位在这里先校验：Pi 自己不校验（写错只 warning），不能让笔误静默生效。
        if let Some(level) = validate_thinking(self.thinking.as_deref())? {
            command.args(["--thinking", &level]);
        }
        // 密钥只走环境变量；配置与日志里只有变量名。
        // 额外供应方的密钥也要注入——fallback 链里可能有它们。
        for env_name in self.api_key_envs(candidates) {
            let value = std::env::var(&env_name).map_err(|_| {
                Ru41Error::Config(format!(
                    "Pi api_key_env {env_name} is not set in the environment"
                ))
            })?;
            command.env(&env_name, value);
        }
        // 自定义端点：临时 agent 目录 + models.json。
        if self.base_url.is_some() || !self.providers.is_empty() {
            let agent_dir = self.write_models_json(&request.run_dir, candidate)?;
            command.env("PI_CODING_AGENT_DIR", agent_dir);
        }
        #[cfg(unix)]
        command.process_group(0);
        let child = command.spawn().map_err(|e| {
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
            ) {
                anyhow::Error::new(Ru41Error::Config(format!("cannot start Pi: {e}")))
            } else {
                anyhow::Error::new(e)
            }
        })?;
        let mut owned = OwnedChild(Some(child));
        let child = owned.0.as_mut().expect("owned child");
        let _group = ProcessGroup(child.id());
        let mut stdin = child.stdin.take().context("Pi stdin missing")?;
        let stdout = child.stdout.take().context("Pi stdout missing")?;
        let mut stderr = child.stderr.take().context("Pi stderr missing")?;
        let prompt = if has_tools {
            // Pi 自己会从工作目录的 `.agents/skills/` 发现技能并生成索引。
            request.prompt.clone()
        } else {
            crate::skills::render_for_prompt(&request.prompt, skills)
        };
        let mut cancel_rx = request.cancel.clone();
        let protocol = async {
            stdin
                .write_all(
                    format!(
                        "{}\n",
                        json!({"id":"ru41-prompt","type":"prompt","message":prompt})
                    )
                    .as_bytes(),
                )
                .await?;
            stdin.flush().await?;
            let mut reader = BufReader::new(stdout);
            // 底座事件原样落盘：codex 侧有 events.jsonl，pi 侧此前只解析不留档，
            // 导致「这次用了哪些工具/技能」在 QQ 对话里查不到（worker 侧才看得到）。
            let mut event_log = tokio::fs::File::create(request.run_dir.join("events.jsonl"))
                .await
                .ok();
            let mut final_message: Option<Value> = None;
            // 每条 assistant 消息的正文（用于「模型先给报告、再给压缩摘要」的兜底）
            let mut report_candidates: Vec<String> = Vec::new();
            let mut accepted = false;
            let mut settled = false;
            let mut total = 0_usize;
            let mut usage: Option<TokenUsage> = None;
            let mut session_id: Option<String> = None;
            let mut actual_model: Option<String> = None;
            let mut asked_state = false;
            // 这轮有没有撞过「配额耗尽」（区别于瞬时限流）。
            let mut quota_seen = false;
            let mut steer_tick = tokio::time::interval(std::time::Duration::from_secs(2));
            steer_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let mut line = Vec::new();
                let n = {
                    let mut limited = (&mut reader).take(1_048_577);
                    tokio::select! {
                        biased;
                        n = limited.read_until(b'\n', &mut line) => n?,
                        _ = steer_tick.tick() => {
                            if let Some(run_context) = request.context.as_ref() {
                                pump_steers(run_context, &mut stdin).await?;
                            }
                            continue;
                        }
                        _ = async {
                            match cancel_rx.as_mut() {
                                Some(rx) => rx.changed().await.map(|_| ()).unwrap_or(()),
                                None => std::future::pending::<()>().await,
                            }
                        } => {
                            // 协作式取消：走 pi 原生 abort 让它收尾（落会话状态），
                            // 宽限后仍不退出则由 kill_on_drop 兜底。
                            let abort = format!("{}\n", json!({"id":"ru41-abort","type":"abort"}));
                            let _ = stdin.write_all(abort.as_bytes()).await;
                            let _ = stdin.flush().await;
                            continue;
                        }
                    }
                };
                ensure!(
                    n > 0,
                    Ru41Error::AgentProcess("Pi exited before completion".into())
                );
                total += n;
                ensure!(
                    n <= 1_048_576 && total <= 16 * 1_048_576,
                    Ru41Error::AgentProcess("Pi protocol output exceeded limit".into())
                );
                if let Some(file) = event_log.as_mut() {
                    use tokio::io::AsyncWriteExt;
                    let _ = file.write_all(&line).await;
                    let _ = file.write_all(b"\n").await;
                }
                let event: Value = serde_json::from_slice(&line)
                    .map_err(|_| Ru41Error::AgentProcess("invalid Pi JSONL record".into()))?;
                match event["type"].as_str() {
                    Some("response") if event["id"] == "ru41-prompt" => {
                        ensure!(
                            event["success"] == true,
                            Ru41Error::AgentProcess("Pi rejected prompt".into())
                        );
                        ensure!(
                            event["data"]["disposition"] != "handled",
                            Ru41Error::InvalidOutput(
                                "Pi handled prompt without an agent run".into()
                            )
                        );
                        accepted = true;
                        // 会话模式下问一次会话 ID，供后续恢复使用。
                        // Pi 若已退出，写入会 broken pipe；这只是可选查询，
                        // 不能因此判定整次运行失败。
                        if self.session && !asked_state {
                            asked_state = true;
                            let query =
                                format!("{}\n", json!({"id":"ru41-state","type":"get_state"}));
                            let _ = stdin.write_all(query.as_bytes()).await;
                            let _ = stdin.flush().await;
                        }
                    }
                    Some("response") if event["id"] == "ru41-state" => {
                        if event["success"] == true {
                            session_id = session_id_from_state(&event["data"]);
                        }
                    }
                    Some("message_update") => {
                        if let Some(reported) = usage_from_event(&event) {
                            usage = Some(reported);
                        }
                    }
                    Some("message_end") if event["message"]["role"] == "assistant" => {
                        if let (Some(provider), Some(model)) = (
                            event["message"]["provider"].as_str(),
                            event["message"]["model"].as_str(),
                        ) {
                            actual_model = Some(format!("{provider}/{model}"));
                        }
                        // 记住「这轮撞过配额耗尽」：它和「瞬时限流」不是一回事，
                        // 几十秒后重投照样撞墙（2026-11-30 晚实测）。
                        if let Some(detail) = event["message"]["errorMessage"].as_str()
                            && is_quota_exhausted(detail)
                        {
                            quota_seen = true;
                        }
                        // 权威用量在最终消息上：Anthropic 协议端点（如 MiniMax）
                        // 流式期间 message_update 一直是 0，只有收尾才给真值。
                        if let Some(reported) = usage_from_event(&event["message"]) {
                            usage = Some(reported);
                        }
                        // 记下正文候选：有些模型会先把完整报告写出来，最后一条消息
                        // 只给一句压缩摘要（2026-11-06 晚报就是这样，日报正文被丢掉）。
                        let body = message_text(&event["message"]);
                        if !body.trim().is_empty() {
                            report_candidates.push(body);
                        }
                        final_message = Some(event["message"].clone());
                    }
                    Some("agent_settled") => {
                        ensure!(
                            event["aborted"] == false,
                            Ru41Error::AgentProcess("Pi run aborted".into())
                        );
                        settled = true;
                    }
                    Some("extension_ui_request") => {
                        // pi 原生交互（select/confirm）经宿主交互通道转发给用户
                        // （QQ 卡片 + /答复）；input/editor 等暂不接的按 cancelled
                        // 回复，pi 走自己的默认路径，运行不中断。
                        let ui_id = event["id"].clone();
                        let ui_method = event["method"].as_str().unwrap_or("");
                        let response = match ui_method {
                            "select" | "confirm" | "input" | "editor" => {
                                match request.context.as_ref() {
                                    Some(context) => pi_ui_interact(context, &event).await?,
                                    // 无交互通道（不应发生）：按取消处理。
                                    None => {
                                        json!({"type":"extension_ui_response","id":ui_id,"cancelled":true})
                                    }
                                }
                            }
                            _ => {
                                json!({"type":"extension_ui_response","id":ui_id,"cancelled":true})
                            }
                        };
                        stdin
                            .write_all(format!("{}\n", response).as_bytes())
                            .await?;
                        stdin.flush().await?;
                    }
                    _ => {}
                }
                if accepted && settled {
                    let message =
                        final_message.context("Pi did not produce an assistant message")?;
                    let stop_reason = message["stopReason"].as_str().unwrap_or("unknown");
                    if stop_reason != "stop" {
                        // 配额耗尽要和「进程崩了」分开：配额按周期恢复，
                        // 几十秒后重投照样撞墙（2026-11-30 晚实测：Pi 自己的
                        // 重试表把 Token Plan 限额当普通限流，白等 2 秒再撞一次）。
                        let detail = message["errorMessage"].as_str().unwrap_or_default();
                        return Err(if quota_seen || is_quota_exhausted(detail) {
                            Ru41Error::QuotaExhausted(detail.to_owned()).into()
                        } else {
                            Ru41Error::AgentProcess(pi_stop_error(stop_reason, &message)).into()
                        });
                    }
                    // 走 message_text：它会把**思考段**剥掉（MiniMax-M3 把思考
                    // 和正文放在同一个 text block 里，2026-11-23 实测），
                    // 否则思考会被当成交付物推给用户。
                    let text = message_text(&message);
                    let mut result = parse_agent_result(&text)?;
                    // 兜底：最后一条消息只是压缩摘要，而前面某条消息里有
                    // 完整正文（Markdown 报告）——交付完整正文，别交付压缩版。
                    // 指令围栏除外：它不是给用户看的正文，插件要靠它执行，
                    // 换成一段叙述就解析不到了（2026-11-22 收件箱整理实测）。
                    if !is_instruction_deliverable(&text)
                        && let Some(report) = pick_full_report(&report_candidates, &result.summary)
                    {
                        result.summary = report;
                    }
                    stdin.shutdown().await?;
                    return Ok::<_, anyhow::Error>(AgentOutput {
                        result,
                        session_id,
                        usage,
                        model: actual_model.or_else(|| Some(candidate.label())),
                    });
                }
            }
        };
        let diagnostics = async {
            let mut count = 0;
            let mut buf = [0_u8; 8192];
            loop {
                let n = stderr.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                count += n;
                ensure!(
                    count <= 2 * 1_048_576,
                    Ru41Error::AgentProcess("Pi stderr exceeded limit".into())
                );
            }
            std::future::pending::<Result<()>>().await
        };
        tokio::pin!(diagnostics);
        let outcome = tokio::select! {
            result = protocol => result,
            result = &mut diagnostics => {
                result?;
                Err(Ru41Error::AgentProcess("Pi stderr closed before completion".into()).into())
            }
        };
        // 无会话续跑；完成和取消均清理子进程，避免宿主留下常驻 Pi。
        let _ = child.kill().await;
        let _ = child.wait().await;
        // 每一轮续接都会 fork 出一个新会话文件（历史逐轮复制），
        // 只留当前会话与最近一个旧文件，别让磁盘和 inode 无限涨。
        if let Ok(output) = &outcome
            && let (Some(dir), Some(session)) = (&session_dir, output.session_id.as_deref())
        {
            prune_session_forks(dir, session);
        }
        outcome
    }
}

/// 每个会话一个子目录：不同聊天互不干扰，清理旧 fork 时也不会误删别人的会话。
fn session_dir_for(base: Option<&Path>, conversation_id: Option<&str>) -> Option<PathBuf> {
    let base = base?;
    let Some(conversation) = conversation_id else {
        return Some(base.to_path_buf());
    };
    use sha1::Digest;
    let digest = sha1::Sha1::digest(conversation.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    Some(base.join(&hex[..16]))
}

/// 清理本会话的旧 fork 文件：保留当前会话文件与最近一个旧文件（兜底），其余删除。
fn prune_session_forks(dir: &Path, keep_session_id: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    files.sort();
    let mut spare = false;
    for path in files.iter().rev() {
        let is_current = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.contains(keep_session_id));
        if is_current {
            continue;
        }
        if !spare {
            spare = true;
            continue;
        }
        let _ = std::fs::remove_file(path);
    }
}

/// 认出「配额耗尽」，与「瞬时限流」严格分开。
///
/// 只认**账号/套餐额度**用尽的措辞，绝不认裸的 `429` / `rate_limit`——
/// 那类是秒级限流，重试有用，必须留在瞬态里。
///
/// 措辞抄自 Pi 自己的 `NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN`
/// （`pi-ai/dist/utils/retry.js`）：Pi 把 MiniMax 的
/// 「Token Plan usage limit reached」漏在那张表外，于是当普通限流处理。
/// 我们在自己的适配层补上这一条，不必改第三方包。
fn is_quota_exhausted(text: &str) -> bool {
    const PATTERNS: &[&str] = &[
        // MiniMax：Token Plan 额度用尽（429 / 2056）
        "token plan usage limit reached",
        // MiniMax：账户余额不足（402 insufficient_balance / 1008）。
        // ⚠️ 2026-12-01 真实撞到：连撞 3 次 attempt 全废——因为漏了这条措辞，
        // 被当成普通失败（瞬态）⇒ 白烧 3 次预算。
        "insufficient balance",
        "insufficient_balance",
        "payment required",
        // Anthropic / Gemini 的同类措辞
        "credit balance is too low",
        "account balance is too low",
        "out of credit",
        "exceeded your current quota",
        // OpenAI / 网关通用
        "insufficient_quota",
        "quota exceeded",
        "out of budget",
        "available balance",
        "billing",
        "monthly usage limit reached",
        "subscription_sharing_usage_limit_exceeded",
    ];
    let lower = text.to_ascii_lowercase();
    PATTERNS.iter().any(|pattern| lower.contains(pattern))
}

/// stopReason 不是 stop 时，把 Pi 给出的真实原因带出来。
///
/// Pi 在 429（配额用尽）、401（key 失效）、协议中断时都会填 errorMessage，
/// 但之前一律被翻译成「did not finish normally」——用户看到一句没头没尾的话，
/// 还得自己去翻日志才知道是额度问题。
fn pi_stop_error(stop_reason: &str, message: &serde_json::Value) -> String {
    let detail = message["errorMessage"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match detail {
        Some(detail) => format!("Pi assistant did not finish normally（{stop_reason}）：{detail}"),
        None => format!("Pi assistant did not finish normally（{stop_reason}）"),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Candidate, PiAgent, PiProvider, is_quota_exhausted, prune_session_forks, session_dir_for,
    };
    use std::collections::BTreeMap;
    use std::path::Path;

    /// MiniMax 的 Token Plan 额度用尽 ⇒ 认成「配额耗尽」。
    #[test]
    fn recognizes_minimax_token_plan_exhaustion() {
        let text = "429 {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\
                    \"message\":\"Token Plan usage limit reached: Upgrade your Token Plan \
                    or purchase Credits for more usage. (2056)\"}}";
        assert!(is_quota_exhausted(text));
    }

    /// ⚠️ 裸的 429 / rate_limit 是**瞬时限流**，重试有用 ⇒ 不能认成配额耗尽。
    /// 认错会让任务白等好几分钟才重投。
    #[test]
    fn plain_rate_limit_is_not_quota_exhaustion() {
        assert!(!is_quota_exhausted("429 rate limit exceeded, retry in 2s"));
        assert!(!is_quota_exhausted(
            "{\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\"}}"
        ));
        assert!(!is_quota_exhausted("Too Many Requests"));
        assert!(!is_quota_exhausted(""));
    }

    /// 网关通用措辞同样认得出。
    #[test]
    fn recognizes_generic_quota_wording() {
        assert!(is_quota_exhausted(
            "insufficient_quota: your account balance is too low"
        ));
        assert!(is_quota_exhausted("quota exceeded for this organization"));
        assert!(is_quota_exhausted("out of budget"));
    }

    /// ⚠️ 2026-12-01 真实撞到：MiniMax 余额不足（402 / 1008）。
    /// 这条之前漏在表外 ⇒ 被当成普通失败 ⇒ 白烧 3 次重试预算（task 541 全废）。
    #[test]
    fn recognizes_minimax_insufficient_balance() {
        let text = "402 {\"type\":\"error\",\"error\":{\"type\":\"insufficient_balance_error\",\
                    \"message\":\"insufficient balance (1008)\",\"request_id\":\"075cb553ffc96\"}}";
        assert!(is_quota_exhausted(text));
    }

    /// Anthropic / Gemini 的同类措辞。
    #[test]
    fn recognizes_other_balance_wording() {
        assert!(is_quota_exhausted(
            "Your credit balance is too low to access the API"
        ));
        assert!(is_quota_exhausted("exceeded your current quota"));
        assert!(is_quota_exhausted("402 payment required"));
    }

    /// 不同会话要落在不同子目录：否则清理旧 fork 会误删别人的会话。
    #[test]
    fn session_dirs_are_isolated_per_conversation() {
        let base = Path::new("/data/pi-sessions");
        let first = session_dir_for(Some(base), Some("qq:user:U1")).unwrap();
        let second = session_dir_for(Some(base), Some("qq:user:U2")).unwrap();
        assert_ne!(first, second);
        assert!(first.starts_with(base));
        // 同一会话永远落在同一目录。
        assert_eq!(
            first,
            session_dir_for(Some(base), Some("qq:user:U1")).unwrap()
        );
        // 没配目录就没有会话目录。
        assert!(session_dir_for(None, Some("qq:user:U1")).is_none());
    }

    /// 清理旧 fork：保留当前会话文件与最近一个旧文件，其余删除。
    #[test]
    fn prune_keeps_current_and_one_spare() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "2026-11-12T01-00-00Z_aaa.jsonl",
            "2026-11-12T02-00-00Z_bbb.jsonl",
            "2026-11-12T03-00-00Z_ccc.jsonl",
            "2026-11-12T04-00-00Z_cur.jsonl",
        ] {
            std::fs::write(dir.path().join(name), b"{}").unwrap();
        }
        prune_session_forks(dir.path(), "cur");
        let mut left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left.len(), 2, "{left:?}");
        assert!(left.iter().any(|name| name.contains("cur")));
    }

    /// 只注入本次候选链用到的供应方密钥；未使用的 provider 缺 key 不能拖垮任务。
    #[test]
    fn only_candidate_providers_require_keys() {
        let mut providers = BTreeMap::new();
        providers.insert(
            "polymas".to_owned(),
            PiProvider {
                base_url: Some("http://127.0.0.1:18402/v1".into()),
                api: Some("openai-completions".into()),
                api_key_env: Some("POLYMAS_GATEWAY_KEY".into()),
                ..Default::default()
            },
        );
        providers.insert(
            "minimax".to_owned(),
            PiProvider {
                base_url: Some("https://api.minimax.io/anthropic".into()),
                api: Some("anthropic-messages".into()),
                api_key_env: Some("MINIMAX_API_KEY".into()),
                ..Default::default()
            },
        );
        let agent = PiAgent {
            provider: Some("intern".into()),
            api_key_env: Some("INTERN_API_KEY".into()),
            providers,
            ..Default::default()
        };
        let candidates = [Candidate {
            model: "deepseek-v4.1-flash".into(),
            provider: Some("polymas".into()),
        }];
        assert_eq!(
            agent.api_key_envs(&candidates),
            vec!["POLYMAS_GATEWAY_KEY".to_owned()]
        );
    }
}
