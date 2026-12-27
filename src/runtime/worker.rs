use crate::{
    domain::{
        error::{FailureKind, Ru41Error, classify},
        {AgentResult, Claim, MAX_RESULT_MEDIA, RunContract, TaskStatus},
    },
    ports::agent::{AgentBackend, AgentOutput, AgentRequest, BackendRegistry},
    ports::channel::MediaRef,
    ports::storage::TaskStore,
    privacy::Sanitizer,
};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::watch;

/// Worker 执行配置：标识、运行目录、超时与租约/重试参数。
#[derive(Clone)]
pub struct WorkerConfig {
    pub worker_id: String,
    pub runs_dir: PathBuf,
    pub timeout: Duration,
    pub lease_secs: i64,
    /// 瞬态失败的重试间隔基数（秒）；按尝试次数指数退避并加抖动。
    pub retry_delay_secs: i64,
    /// 延后类失败（配额耗尽、跑太慢）的重投间隔（秒）。
    ///
    /// 这类失败等几十秒重来没有意义（配额按周期恢复、慢任务重跑一样慢），
    /// 走一条**独立**的长间隔 + 独立预算，不消耗瞬态预算。
    pub deferred_retry_delay_secs: i64,
}

impl WorkerConfig {
    fn validate(&self) -> Result<()> {
        ensure!(!self.worker_id.is_empty(), "worker ID is required");
        ensure!(
            (10..=86400).contains(&self.lease_secs),
            "lease must be 10..86400 seconds"
        );
        ensure!(!self.timeout.is_zero(), "timeout must be positive");
        ensure!(
            (0..=86400).contains(&self.retry_delay_secs),
            "retry delay must be 0..86400 seconds"
        );
        ensure!(
            (0..=86400).contains(&self.deferred_retry_delay_secs),
            "deferred retry delay must be 0..86400 seconds"
        );
        Ok(())
    }
}

/// 退避抖动：在 `[base/4, base/2]` 里取一个偏移。
///
/// 目的不是「随机化」，是**把一批同时失败的任务错开醒来**——
/// 否则它们会在同一秒一起重投、再一起撞同一堵墙。
fn jitter(base: i64) -> i64 {
    if base <= 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() as i64)
        .unwrap_or(0);
    base / 4 + nanos % (base / 4 + 1)
}

#[derive(Debug, Serialize)]
/// 一次任务执行的报告（任务、尝试与终态）。
pub struct WorkReport {
    pub task_id: i64,
    pub attempt_id: i64,
    pub status: TaskStatus,
}

/// 会话键：只有「用户在聊天里说的话」才有。
///
/// 后台任务（论文日报、RSS 日报、YouTube 预习单……）也带通知路由，若和聊天
/// 共用一个键，它们会续接用户的对话上下文，把日报正文混进聊天，还会把
/// session_id 覆盖成后台那一轮——2026-11-12 定位上下文丢失时发现的坑。
/// 聊天任务的 request_key 形如 `qq:msg:{msg_id}`，后台任务不是这个形状。
fn conversation_key(task: &crate::domain::Task) -> Option<String> {
    // 前端（GZSpace）聊天：`ui:conv:<会话 id>:msg:<消息 id>`。
    // 会话 id 由前端生成并持久化，这里只负责把它映射成底座原生会话键，
    // 让 pi 用 --fork 续接同一个会话；不需要通知路由。
    if let Some(rest) = task.request_key.strip_prefix("ui:conv:")
        && let Some((conversation, _)) = rest.split_once(":msg:")
        && !conversation.is_empty()
    {
        return Some(format!("ui:{conversation}"));
    }
    let route = task.notify.as_ref()?;
    let is_chat = task
        .request_key
        .split_once(":msg:")
        .is_some_and(|(channel, _)| !channel.is_empty());
    is_chat.then(|| format!("{}:{}", route.channel, route.target))
}

/// API 进程内的交互任务执行器：只跑 `ui:conv:*`，不进后台 worker 池。
///
/// 与 Worker 共用同一套 attempt/租约/重试/活动流逻辑；差别只是“认领哪一条”
/// 由 HTTP 请求直接指定，且后台 worker 的认领 SQL 明确排除 `ui:conv:*`。
#[derive(Clone)]
pub struct DirectChat {
    pub store: Arc<dyn TaskStore>,
    pub backends: Arc<BackendRegistry>,
    pub sanitizer: Arc<dyn Sanitizer>,
    pub knowledge: Option<Arc<crate::app::knowledge::KnowledgeService>>,
    pub silent_sources: Vec<String>,
    pub run_events: Option<Arc<dyn crate::ports::run_events::RunEventStore>>,
    pub config: WorkerConfig,
}

impl DirectChat {
    /// API 启动时把遗留的交互任务（含上次进程中断时租约过期的）重新拉起。
    pub async fn resume_pending(&self) {
        let Ok(tasks) = self.store.list(100) else {
            return;
        };
        let now = now();
        for task in tasks {
            if !task.request_key.starts_with("ui:conv:") {
                continue;
            }
            let pending = match task.status {
                TaskStatus::Queued | TaskStatus::RetryScheduled => true,
                TaskStatus::Running => task.lease_until.is_some_and(|lease| lease <= now),
                _ => false,
            };
            if pending {
                let chat = self.clone();
                tokio::spawn(async move {
                    if let Err(error) = chat.run_task(task.id).await {
                        eprintln!(
                            "[api] resume direct chat task {} failed: {error:#}",
                            task.id
                        );
                    }
                });
            }
        }
    }

    /// 执行一条交互任务；失败进入 retry_scheduled 时按 available_at 自行重试。
    pub async fn run_task(&self, task_id: i64) -> Result<()> {
        loop {
            let task = self
                .store
                .get(task_id)?
                .with_context(|| format!("direct chat task {task_id} disappeared"))?;
            if matches!(
                task.status,
                TaskStatus::Succeeded
                    | TaskStatus::Failed
                    | TaskStatus::Cancelled
                    | TaskStatus::Running
            ) {
                return Ok(());
            }
            let now = now();
            if task.available_at > now {
                let wait = (task.available_at - now).clamp(1, 5) as u64;
                tokio::time::sleep(Duration::from_secs(wait)).await;
                continue;
            }
            let agent = self.backends.get(&task.backend_id)?;
            let descriptor = agent.descriptor();
            let worker_id = format!("api-{}-{}", std::process::id(), task_id);
            let Some(claim) = self.store.claim_ui_by_id(
                task_id,
                &worker_id,
                &task.backend_id,
                descriptor.model.as_deref(),
                task.contract,
                now,
                self.config.lease_secs,
            )?
            else {
                // 另一个 DirectChat 已认领，或任务刚进入终态。
                return Ok(());
            };
            let mut worker = Worker {
                store: self.store.clone(),
                backends: self.backends.clone(),
                sanitizer: self.sanitizer.clone(),
                knowledge: self.knowledge.clone(),
                silent_sources: self.silent_sources.clone(),
                run_events: self.run_events.clone(),
                config: self.config.clone(),
            };
            let (_stop, mut shutdown) = watch::channel(false);
            let report = worker.run_claimed_task(claim, &mut shutdown).await?;
            if report.status != TaskStatus::RetryScheduled {
                return Ok(());
            }
        }
    }
}

/// Worker 持有底座注册表，按任务绑定的 backend_id 路由执行。
pub struct Worker {
    pub store: Arc<dyn TaskStore>,
    pub backends: Arc<BackendRegistry>,
    pub sanitizer: Arc<dyn Sanitizer>,
    /// 配置了 [knowledge] 时挂载：每条用户消息执行前自动检索知识库并注入上下文。
    pub knowledge: Option<Arc<crate::app::knowledge::KnowledgeService>>,
    /// 静默来源（后台服务）：这些任务不推活动流（终态通知由 dispatcher 侧同样静默）。
    pub silent_sources: Vec<String>,
    /// 按任务的运行事件流存储；None 时不提供 /tasks/{id}/stream。
    pub run_events: Option<Arc<dyn crate::ports::run_events::RunEventStore>>,
    pub config: WorkerConfig,
}

impl Worker {
    pub async fn run_once(
        &mut self,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<Option<WorkReport>> {
        self.config.validate()?;
        if *shutdown.borrow() {
            return Ok(None);
        }
        // 依次按各底座的契约认领任务；任务执行时按其 backend_id 取底座。
        let mut claim = None;
        for descriptor in self.backends.descriptors() {
            if !descriptor.contracts.contains(&RunContract::AnalysisV1) {
                continue;
            }
            claim = self.store.claim_for(
                &self.config.worker_id,
                &descriptor.id,
                descriptor.model.as_deref(),
                RunContract::AnalysisV1,
                now(),
                self.config.lease_secs,
            )?;
            if claim.is_some() {
                break;
            }
        }
        let Some(claim) = claim else {
            return Ok(None);
        };
        Ok(Some(self.run_claimed_task(claim, &mut shutdown).await?))
    }

    /// 执行一个已认领的任务（后台 worker 与 API 直连聊天共用）。
    pub async fn run_claimed_task(
        &mut self,
        claim: Claim,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<WorkReport> {
        let agent = match self.backends.get(&claim.task.backend_id) {
            Ok(agent) => agent,
            // 认领按注册底座过滤，正常不会走到这里；防御性记为失败。
            Err(error) => {
                self.store.fail(
                    &claim,
                    &format!("{error:#}"),
                    now(),
                    86400,
                    false,
                    false,
                    false,
                )?;
                let status = self
                    .store
                    .get(claim.task.id)?
                    .context("task disappeared")?
                    .status;
                return Ok(WorkReport {
                    task_id: claim.task.id,
                    attempt_id: claim.attempt_id,
                    status,
                });
            }
        };
        let run_id = format!("run-{}-{}", claim.task.id, claim.attempt_id);
        let mut run = crate::domain::records::AgentRun {
            id: run_id.clone(),
            task_id: claim.task.id,
            attempt_id: claim.attempt_id,
            backend_id: claim.task.backend_id.clone(),
            status: "running".into(),
            session_id: None,
        };
        self.store
            .put_document("run", &run_id, None, &serde_json::to_value(&run)?)?;
        // 进度通知不再写 started（用户直接看活动流原生消息）；失败路径仍会写 retry。
        let result = self.run_claim(&claim, agent, shutdown).await;
        if let Ok(session_id) = &result {
            run.session_id = session_id.clone();
        }
        run.status = if result.is_ok() {
            "succeeded"
        } else {
            "failed"
        }
        .into();
        if let Some(doc) = self.store.document("run", &run_id)? {
            self.store.put_document(
                "run",
                &run_id,
                Some(doc.revision),
                &serde_json::to_value(&run)?,
            )?;
        }

        if let Err(error) = result {
            let interrupted = *shutdown.borrow();
            // 永久失败不消耗重试预算；未知错误默认瞬态。
            let kind = classify(&error);
            let multiplier = 1_i64 << (claim.task.attempt_count - 1).clamp(0, 10);
            // 部署/重启打断的任务尽快重排，不走指数退避（它没消耗公平预算）。
            //
            // 延后类（配额耗尽、跑太慢没跑完）走**独立**的长间隔：
            // 几十秒内重投只会再撞同一堵墙——2026-11-30 晚实测，额度没恢复时
            // 3 次瞬态重试走的都是同一条路，20 分钟预算烧光还全灭。
            let delay = if interrupted {
                30
            } else {
                match kind {
                    FailureKind::Transient => {
                        let base = (self.config.retry_delay_secs * multiplier).min(86400);
                        base + jitter(base)
                    }
                    FailureKind::Deferred => self.config.deferred_retry_delay_secs,
                    FailureKind::Permanent => 0,
                }
            };
            eprintln!(
                "[worker] task {} attempt {} failed ({kind:?}): {error:#}",
                claim.task.id, claim.attempt_id
            );
            // fenced 写入：已取消或转交的任务不会在这里被覆盖。
            self.store.fail(
                &claim,
                &format!("{error:#}"),
                now(),
                delay,
                interrupted,
                kind == FailureKind::Transient,
                kind == FailureKind::Deferred,
            )?;
            // 首次失败进入重试时留一条进度通知，避免用户在重试窗口里完全看不到动静。
            // 被部署/重启打断（interrupted）是基础设施噪音，不发通知，任务会静默重排。
            //
            // 延后类**只发一次**：它要等很久才重来，每次都发会变成噪音
            // （6 次延后 = 6 条提醒）。用 task 级 key ⇒ insert-or-ignore 去重。
            let retrying = self
                .store
                .get(claim.task.id)?
                .map(|task| task.status == TaskStatus::RetryScheduled)
                .unwrap_or(false);
            let deferred = kind == FailureKind::Deferred;
            let notify_key = if deferred {
                format!("task-{}-deferred", claim.task.id)
            } else {
                format!("{run_id}-retry")
            };
            if retrying && !interrupted && (deferred || claim.task.attempt_count == 1) {
                let mut reason = format!("{error:#}");
                reason.truncate(300);
                if let Err(doc_error) = self.store.put_document(
                    "progress",
                    &notify_key,
                    None,
                    &serde_json::json!({
                        "task_id": claim.task.id,
                        "attempt_id": claim.attempt_id,
                        "kind": if deferred { "deferred" } else { "retry" },
                        "status": "pending",
                        "error": reason,
                    }),
                ) {
                    eprintln!(
                        "[worker] retry progress doc for task {} failed: {doc_error:#}",
                        claim.task.id
                    );
                }
            }
        }
        let status = self
            .store
            .get(claim.task.id)?
            .context("task disappeared")?
            .status;
        Ok(WorkReport {
            task_id: claim.task.id,
            attempt_id: claim.attempt_id,
            status,
        })
    }

    async fn run_claim(
        &mut self,
        claim: &Claim,
        agent: Arc<dyn AgentBackend>,
        shutdown: &mut watch::Receiver<bool>,
    ) -> Result<Option<String>> {
        std::fs::create_dir_all(&self.config.runs_dir)?;
        let root = std::fs::canonicalize(&self.config.runs_dir)?;
        // 唯一且私有的尝试目录也避免跨数据库的 ID 冲突。
        let run_dir = tempfile::Builder::new()
            .prefix(&format!(
                "task-{}-attempt-{}-",
                claim.task.id, claim.attempt_id
            ))
            .tempdir_in(root)?
            .keep();
        self.store
            .attach_run(claim, &run_dir.to_string_lossy(), now())?;
        // 映射仅留宿主内存，不作为 Agent 工作目录中的文件暴露。
        let (prompt, mut mapping) = self.sanitizer.sanitize(&claim.task.prompt);
        if !mapping.is_empty() {
            eprintln!(
                "[sanitize] task {} masked rules: {:?}",
                claim.task.id,
                mapping.rule_counts()
            );
        }
        // RAG 自动注入：每条消息先查知识库，命中达阈值就把资料前置进 prompt，
        // 模型不必自己想到去调 vault-search。检索故障降级为无注入，不影响任务。
        let knowledge_start = std::time::Instant::now();
        let prompt = match &self.knowledge {
            Some(knowledge) => match knowledge.retrieval_context(&prompt) {
                Ok(Some(context)) => {
                    // 检索块来自 vault 原文：与用户消息走同一条脱敏链路，
                    // 映射并入回填表——否则库内敏感值经注入直达 LLM，绕过入口脱敏。
                    let (context, context_mapping) = self.sanitizer.sanitize(&context);
                    mapping.extend(context_mapping);
                    eprintln!(
                        "[knowledge] task {} injected retrieval context ({}ms)",
                        claim.task.id,
                        knowledge_start.elapsed().as_millis()
                    );
                    format!("{context}\n---\n用户消息：\n{prompt}")
                }
                Ok(None) => {
                    eprintln!(
                        "[knowledge] task {} retrieval skipped/below-threshold ({}ms)",
                        claim.task.id,
                        knowledge_start.elapsed().as_millis()
                    );
                    prompt
                }
                Err(error) => {
                    eprintln!(
                        "[knowledge] task {} retrieval failed: {error:#}",
                        claim.task.id
                    );
                    prompt
                }
            },
            None => prompt,
        };
        // 输出规范（Markdown + 公式用 LaTeX）在这里统一注入：底座无关，
        // Codex 与 Pi 拿到同一份规范，避免各适配器各写一份。
        let prompt = crate::markdown::with_output_style(&prompt);
        let conversation_id = conversation_key(&claim.task);
        let conversation = match &conversation_id {
            Some(id) => self.store.document("conversation", id)?,
            None => None,
        };
        // 会话续接按 底座+模型 双重匹配：换供应商/换模型后旧会话对供应商侧
        // 不再有效（resume 会直接报错），不匹配就从头开始新会话。
        // 旧文档没有 model 字段时视为不匹配（None != Some(model)）。
        let current_model = agent.descriptor().model.clone();
        let resume_session_id = conversation.as_ref().and_then(|doc| {
            let backend_match =
                doc.value["backend_id"].as_str() == Some(claim.task.backend_id.as_str());
            let doc_model = doc
                .value
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_owned);
            if !backend_match || doc_model != current_model {
                return None;
            }
            doc.value["session_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        });
        let resumed = resume_session_id.is_some();
        let run_id = format!("run-{}-{}", claim.task.id, claim.attempt_id);
        let request = AgentRequest {
            context: Some(crate::ports::agent::RunContext {
                run_id: run_id.clone(),
                task_id: Some(claim.task.id),
                interactions: Arc::new(crate::app::interactions::InteractionService {
                    store: self.store.clone(),
                }),
                conversation_id: conversation_id.clone(),
                resume_session_id,
                skills: self.backends.skills.clone(),
                notify: claim.task.notify.clone(),
                store: Some(self.store.clone()),
            }),
            prompt,
            run_dir: run_dir.clone(),
            contract: claim.task.contract,
            access_mode: self
                .store
                .document("task_access_mode", &claim.task.id.to_string())
                .ok()
                .flatten()
                .and_then(|doc| doc.value["mode"].as_str().map(str::to_owned)),
            model: self
                .store
                .document("task_model", &claim.task.id.to_string())
                .ok()
                .flatten()
                .and_then(|doc| doc.value["model"].as_str().map(str::to_owned)),
            cancel: None,
        };
        // 活动流推送器：尾随底座的 events.jsonl，把执行过程实时写进 store，
        // QQ 网关的通知循环扫描后发回会话（像正常使用 codex 那样可见）。
        // 静默来源（后台服务）不推——过程照留档，只是不打扰用户。
        let (activity_stop, activity_stop_rx) = watch::channel(false);
        let silent = crate::runtime::dispatcher::is_silent_source(
            &claim.task.request_key,
            &self.silent_sources,
        );
        let stream_handle = if silent && self.run_events.is_none() {
            None
        } else {
            let streamer = crate::runtime::activity::ActivityStreamer {
                store: self.store.clone(),
                run_id: run_id.clone(),
                task_id: claim.task.id,
                attempt_id: claim.attempt_id,
                path: run_dir.join("events.jsonl"),
                interval: Duration::from_secs(4),
                max_chunks: 40,
                activity_enabled: !silent,
                run_events: self.run_events.clone(),
                stream_thinking: std::env::var("RU41_STREAM_THINKING").as_deref() == Ok("1"),
            };
            Some(tokio::spawn(
                async move { streamer.run(activity_stop_rx).await },
            ))
        };
        let agent_start = std::time::Instant::now();
        // 协作式取消通道：适配器收到信号后走底座原生优雅终止（pi abort），
        // 宽限结束后 future 仍被 drop，由 kill_on_drop 兜底硬杀。
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let mut request = request;
        request.cancel = Some(cancel_rx);
        let execution = agent.run(request);
        tokio::pin!(execution);
        let timeout = tokio::time::sleep(self.config.timeout);
        tokio::pin!(timeout);
        let mut poll = tokio::time::interval(Duration::from_secs(1));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // loop/break 结构：所有退出路径统一在循环外停掉活动流，避免泄漏推送任务。
        // Ok 携带本次输出，**成功落库放在活动流 flush 之后**：
        // 先 succeed 会把任务标成终态，而 SSE 在「终态 + 暂无新事件」时立刻断开，
        // 最后几个 delta 还没写进去就丢了（2026-12-26 实测：前端正文停在半句话）。
        let outcome: Result<Option<crate::ports::agent::AgentOutput>> = loop {
            macro_rules! abort_run {
                ($error:expr) => {{
                    let _ = cancel_tx.send(true);
                    // 优雅终止宽限：适配器收尾（写回会话等）；超时照常失败。
                    let _ = tokio::time::timeout(Duration::from_secs(3), &mut execution).await;
                    break Err($error);
                }};
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => abort_run!(anyhow::anyhow!("worker shutting down")),
                _ = &mut timeout => abort_run!(Ru41Error::Timeout.into()),
                _ = poll.tick() => {
                    if *shutdown.borrow() {
                        abort_run!(anyhow::anyhow!("worker shutting down"));
                    }
                    match self.store.heartbeat(claim, now(), self.config.lease_secs) {
                        Ok(true) => {}
                        Ok(false) => abort_run!(anyhow::anyhow!("task cancelled or lease lost")),
                        Err(error) => break Err(error),
                    }
                }
                result = &mut execution => {
                    match result {
                        Ok(output) => {
                            // 回填真值后再校验落库，库里与渠道通知都是真实内容。
                            let output = AgentOutput {
                                result: AgentResult {
                                    summary: self.sanitizer.restore(&output.result.summary, &mapping),
                                    media: collect_media(&output.result.media, &run_dir),
                                },
                                session_id: output.session_id,
                                usage: output.usage,
                                model: output.model,
                            };
                            // 用量在终态判定前落库：即使后续校验/提交失败，token 也已消耗。
                            if let Some(usage) = output.usage
                                && let Err(error) = self.store.record_usage(claim, &usage)
                            {
                                eprintln!("[worker] record_usage failed: {error:#}");
                            }
                            // 实际使用的模型回写：底座带 fallback 链时，可能不是认领时那个。
                            if let Some(model) = output.model.as_deref()
                                && let Err(error) = self.store.set_attempt_model(claim.attempt_id, model)
                            {
                                eprintln!("[worker] set_attempt_model failed: {error:#}");
                            }
                            if let Err(error) = output.result.validate() {
                                break Err(Ru41Error::InvalidOutput(error).into());
                            }
                            break Ok(Some(output));
                        }
                        Err(error) => break Err(error),
                    }
                }
            }
        };
        // 停活动流并等它 flush 完剩余行（丢弃 handle 会让最后的 chunk 丢失）。
        // 必须**先 flush、再标记任务终态**：否则 SSE 看到终态就断开，尾部正文丢失。
        let _ = activity_stop.send(true);
        if let Some(handle) = stream_handle {
            let _ = tokio::time::timeout(Duration::from_secs(6), handle).await;
        }
        let outcome = match outcome {
            Ok(Some(output)) => {
                match self
                    .store
                    .succeed(claim, &output.result, output.session_id.as_deref(), now())
                {
                    Ok(true) => Ok(output.session_id),
                    Ok(false) => Err(anyhow::anyhow!(
                        "task cancelled or lease lost before commit"
                    )),
                    Err(error) => Err(error),
                }
            }
            Ok(None) => Ok(None),
            Err(error) => Err(error),
        };
        eprintln!(
            "[worker] task {} agent run {} in {:.1}s",
            claim.task.id,
            if outcome.is_ok() {
                "succeeded"
            } else {
                "failed"
            },
            agent_start.elapsed().as_secs_f64()
        );
        // 自愈：本次是续接旧会话且执行失败，说明供应商侧会话可能已失效
        // （换 provider、会话过期等），清掉会话让下一条消息从头开始。
        if outcome.is_err()
            && resumed
            && let Some(id) = &conversation_id
            && let Ok(Some(doc)) = self.store.document("conversation", id)
        {
            let mut value = doc.value.clone();
            value["session_id"] = serde_json::Value::Null;
            if let Err(error) =
                self.store
                    .put_document("conversation", id, Some(doc.revision), &value)
            {
                eprintln!("[worker] conversation self-heal failed: {error:#}");
            }
        }
        // 失败时附上这次运行的轨迹：它调了哪些工具、读了哪些技能包、改了哪些文件。
        // 排障最省事的一段——"为什么没找到答案"通常就在这几行里。
        let outcome = outcome.map_err(|error| {
            let trace = crate::app::agent_trace::summarize_run(&run_dir)
                .map(|summary| crate::app::agent_trace::render(&summary))
                .unwrap_or_default();
            if trace.is_empty() {
                error
            } else {
                error.context(format!("它做了什么：\n- {}", trace.join("\n- ")))
            }
        });
        let session_id = outcome?;
        if let (Some(id), Some(session)) = (&conversation_id, &session_id) {
            let record = serde_json::json!({
                "backend_id": claim.task.backend_id,
                "session_id": session,
                "model": current_model,
            });
            let revision = conversation.as_ref().map(|doc| doc.revision);
            match self
                .store
                .put_document("conversation", id, revision, &record)
            {
                Ok(true) => {}
                Ok(false) => eprintln!("[worker] conversation state update conflict"),
                Err(error) => eprintln!("[worker] conversation state update failed: {error:#}"),
            }
        }
        Ok(session_id)
    }
}

/// 时间源已上移到 util；此处保留 re-export 兼容既有调用方。
pub use crate::util::now;

/// 结果里的媒体附件：只收「运行目录内的文件」或 http(s) 链接。
///
/// agent 可能指任意路径（宿主上的配置、密钥、别人的 vault），所以越界的
/// 一律丢掉——它只能把这次运行自己产出的东西发出去。
fn collect_media(media: &[MediaRef], run_dir: &Path) -> Vec<MediaRef> {
    /// 单个媒体的大小上限（字节）；超了平台也会拒。
    const MAX_MEDIA_BYTES: u64 = 20 * 1024 * 1024;
    let root = run_dir.canonicalize().ok();
    let mut out: Vec<MediaRef> = Vec::new();
    for item in media.iter().take(MAX_RESULT_MEDIA) {
        if item.is_remote() {
            out.push(item.clone());
            continue;
        }
        let path = Path::new(&item.source);
        let joined = if path.is_absolute() {
            path.to_path_buf()
        } else {
            run_dir.join(path)
        };
        let Ok(real) = joined.canonicalize() else {
            continue;
        };
        if let Some(root) = &root
            && !real.starts_with(root)
        {
            eprintln!("[worker] media 越出运行目录，已丢弃: {}", item.source);
            continue;
        }
        let Ok(meta) = std::fs::metadata(&real) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_MEDIA_BYTES {
            continue;
        }
        let mut item = item.clone();
        item.source = real.to_string_lossy().into_owned();
        out.push(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{collect_media, conversation_key};
    use crate::{
        domain::{NotifyRoute, Task, TaskStatus},
        ports::channel::{MediaKind, MediaRef},
    };

    fn task_with(request_key: &str, notify: bool) -> Task {
        Task {
            id: 1,
            request_key: request_key.into(),
            backend_id: "pi".into(),
            contract: crate::domain::RunContract::AnalysisV1,
            prompt: "p".into(),
            status: TaskStatus::Queued,
            created_at: String::new(),
            updated_at: String::new(),
            attempt_count: 0,
            max_attempts: 3,
            active_attempt_id: None,
            lease_until: None,
            available_at: 0,
            result: None,
            last_error: None,
            notify: notify.then(|| NotifyRoute {
                channel: "qq".into(),
                target: "user:U1".into(),
                msg_id: None,
            }),
            notified_at: None,
        }
    }

    /// 聊天消息才有会话键：同一会话的多轮消息才能续接上下文。
    #[test]
    fn chat_messages_share_one_conversation_key() {
        let key = conversation_key(&task_with("qq:msg:abc", true));
        assert_eq!(key.as_deref(), Some("qq:user:U1"));
    }

    /// 前端聊天不依赖通知路由：会话 id 直接在 request_key 里，
    /// 同一条会话的多轮消息映射到同一个底座原生会话。
    #[test]
    fn ui_chat_messages_share_the_frontend_conversation() {
        let first = conversation_key(&task_with("ui:conv:c42:msg:1001", false));
        let second = conversation_key(&task_with("ui:conv:c42:msg:1002", false));
        assert_eq!(first.as_deref(), Some("ui:c42"));
        assert_eq!(first, second);
        assert!(conversation_key(&task_with("ui:conv::msg:1", false)).is_none());
        assert!(conversation_key(&task_with("ui:1700000000", false)).is_none());
    }

    /// 后台推送任务（论文日报、RSS 日报…）不能占用用户的聊天会话：
    /// 否则会把日报正文混进对话上下文，还覆盖掉 session_id。
    #[test]
    fn background_tasks_have_no_conversation_key() {
        assert!(conversation_key(&task_with("arxiv:digest:2026-11-12:1-40", true)).is_none());
        assert!(conversation_key(&task_with("rss:digest:2026-11-12", true)).is_none());
        assert!(conversation_key(&task_with("qq:msg:abc", false)).is_none());
    }

    /// agent 只能把「这次运行自己产出的文件」发出去：越界路径直接丢。
    #[test]
    fn collect_media_keeps_run_dir_files_and_drops_others() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("shot.png");
        std::fs::write(&shot, b"png").unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();

        let kept = collect_media(
            &[
                MediaRef::new(MediaKind::Image, "shot.png"),
                MediaRef::new(
                    MediaKind::File,
                    outside.path().to_string_lossy().into_owned(),
                ),
                MediaRef::new(MediaKind::Image, "https://example.com/a.png"),
            ],
            dir.path(),
        );
        assert_eq!(kept.len(), 2, "越界文件被丢弃，远程链接保留");
        assert!(kept[0].source.ends_with("shot.png"));
        assert!(
            kept[0]
                .source
                .starts_with(dir.path().to_string_lossy().as_ref())
        );
        assert!(kept[1].is_remote());
    }
}
