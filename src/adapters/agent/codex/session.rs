use super::{super::process::ProcessGroup, SandboxMode};
use crate::{
    domain::{AgentResult, RunContract, error::Ru41Error, records::Interaction},
    ports::agent::{AgentBackend, AgentOutput, AgentRequest, BackendDescriptor, TokenUsage},
    runtime::worker::now,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{future::Future, path::PathBuf, pin::Pin, process::Stdio};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub struct CodexSession {
    pub executable: PathBuf,
    pub model: Option<String>,
    /// 附加的 `-c key=value` 覆盖项（自定义 provider 等）。
    pub config_overrides: Vec<String>,
    pub output_schema: bool,
    pub sandbox: SandboxMode,
}
impl AgentBackend for CodexSession {
    fn descriptor(&self) -> BackendDescriptor {
        BackendDescriptor {
            id: "codex-session".into(),
            model: self.model.clone(),
            contracts: vec![RunContract::AnalysisV1],
            supports_resume: false,
            supports_access_modes: true,
            access_modes: super::access_modes(),
            plan_is_sandboxed: true,
            models: self.model.clone().into_iter().collect(),
        }
    }
    fn run(
        &self,
        request: AgentRequest,
    ) -> Pin<Box<dyn Future<Output = Result<AgentOutput>> + Send + '_>> {
        Box::pin(self.execute(request))
    }
}
async fn send(writer: &mut tokio::process::ChildStdin, value: Value) -> Result<()> {
    writer.write_all(format!("{value}\n").as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}
impl CodexSession {
    async fn execute(&self, request: AgentRequest) -> Result<AgentOutput> {
        let skills = request
            .context
            .as_ref()
            .map_or(&[][..], |context| context.skills.as_slice());
        crate::skills::materialize(&request.run_dir, skills)?;
        let mut command = tokio::process::Command::new(&self.executable);
        command
            .args(["app-server", "--listen", "stdio://"])
            .current_dir(&request.run_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for override_ in &self.config_overrides {
            command.arg("-c").arg(override_);
        }
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().context("cannot start Codex app-server")?;
        let _guard = ProcessGroup(child.id());
        let mut writer = child.stdin.take().context("missing stdin")?;
        let mut reader = BufReader::new(child.stdout.take().context("missing stdout")?).lines();
        let mut cancel_rx = request.cancel.clone();
        send(&mut writer,json!({"id":1,"method":"initialize","params":{"clientInfo":{"name":"ru41","version":"0.3.0"},"capabilities":{"experimentalApi":false}}})).await?;
        let mut session = None;
        let mut turn_id: Option<String> = None;
        let mut final_text = String::new();
        loop {
            let line = {
                let next = reader.next_line();
                tokio::pin!(next);
                tokio::select! {
                    biased;
                    line = &mut next => line?,
                    _ = async {
                        match cancel_rx.as_mut() {
                            Some(rx) => rx.changed().await.map(|_| ()).unwrap_or(()),
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        // 协作式取消：走 app-server 原生 turn/interrupt，与 pi 的
                        // abort 对齐；打断后的 turn/completed（status interrupted）
                        // 由下方 ensure 按失败收尾，进程由 kill_on_drop 兜底。
                        if let (Some(thread), Some(turn)) = (session.clone(), turn_id.clone()) {
                            let _ = send(&mut writer, json!({"id":9,"method":"turn/interrupt","params":{"threadId":thread,"turnId":turn}})).await;
                            continue;
                        }
                        return Err(Ru41Error::AgentProcess(
                            "Codex run cancelled before turn start".into(),
                        ).into());
                    }
                }
            };
            let Some(line) = line else { break };
            ensure!(line.len() <= 2 * 1024 * 1024, "oversized app-server frame");
            let frame: Value = serde_json::from_str(&line)?;
            if frame.get("error").is_some() {
                return Err(
                    Ru41Error::AgentProcess("Codex app-server request failed".into()).into(),
                );
            }
            match frame.get("id").and_then(Value::as_u64) {
                Some(1) if frame.get("method").is_none() => {
                    send(&mut writer, json!({"method":"initialized"})).await?;
                    // 会话审批已转发宿主交互（approvalPolicy never + 交互通道），
                    // 沙箱按配置在 workspace-write（越权写/网络触发审批请求）与
                    // danger-full-access（历史行为）之间切换。
                    let sandbox = match self.sandbox.for_request(request.access_mode.as_deref()) {
                        SandboxMode::Bypass => "danger-full-access",
                        SandboxMode::ReadOnly => "read-only",
                        SandboxMode::WorkspaceWrite => "workspace-write",
                    };
                    let model = request.model.as_deref().or(self.model.as_deref());
                    send(&mut writer,json!({"id":2,"method":"thread/start","params":{"model":model,"cwd":request.run_dir,"approvalPolicy":"never","sandbox":sandbox,"ephemeral":true}})).await?;
                }
                Some(2) if frame.get("method").is_none() => {
                    let id = frame["result"]["thread"]["id"]
                        .as_str()
                        .context("missing thread id")?
                        .to_string();
                    let skills = request
                        .context
                        .as_ref()
                        .map_or(&[][..], |context| context.skills.as_slice());
                    let prompt = crate::skills::skills_index_prefix(skills) + &request.prompt;
                    let mut params = json!({"threadId":id,"input":[{"type":"text","text":prompt}]});
                    if self.output_schema {
                        params["outputSchema"] = json!({"type":"object","properties":{"summary":{"type":"string"},"media":{"type":"array","items":{"type":"object","properties":{"kind":{"type":"string"},"source":{"type":"string"},"filename":{"type":"string"}},"required":["source"],"additionalProperties":false}}},"required":["summary"],"additionalProperties":false});
                    }
                    send(
                        &mut writer,
                        json!({"id":3,"method":"turn/start","params":params}),
                    )
                    .await?;
                    session = Some(id);
                }
                _ => {}
            }
            let method = frame["method"].as_str().unwrap_or("");
            if frame.get("id").is_some() && !method.is_empty() {
                let options = match method {
                    "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                        vec![
                            json!({"decision":"accept"}),
                            json!({"decision":"decline"}),
                            json!({"decision":"cancel"}),
                        ]
                    }
                    _ => {
                        send(&mut writer,json!({"id":frame["id"],"error":{"code":-32601,"message":"unsupported interaction"}})).await?;
                        continue;
                    }
                };
                let context = request
                    .context
                    .as_ref()
                    .context("interactive backend needs host context")?;
                let result = context
                    .interactions
                    .request(Interaction {
                        id: format!("{}-{}", context.run_id, rand::random::<u64>()),
                        run_id: context.run_id.clone(),
                        task_id: context.task_id,
                        request_id: frame["id"].clone(),
                        method: method.into(),
                        detail: frame["params"].clone(),
                        summary: None,
                        options,
                        expires_at: now() + 300,
                        status: "pending".into(),
                        response: None,
                        notify: context.notify.clone(),
                        // 审批超时未答复 = 拒绝（dismiss 语义：不让 agent 白等，
                        // 也绝不默认放行）。
                        dismiss_response: Some(json!({"decision":"decline"})),
                        notified: false,
                    })
                    .await?;
                send(&mut writer, json!({"id":frame["id"],"result":result})).await?;
            }
            if method == "item/completed" && frame["params"]["item"]["type"] == "agentMessage" {
                final_text = frame["params"]["item"]["text"]
                    .as_str()
                    .unwrap_or("")
                    .into();
            }
            if method == "turn/started" {
                turn_id = frame["params"]["turn"]["id"].as_str().map(str::to_owned);
            }
            if method == "turn/completed" {
                ensure!(
                    frame["params"]["turn"]["status"] == "completed",
                    "Codex turn did not complete"
                );
                // app-server 协议若在通知里带 usage 就收下；缺省不视为错误。
                let usage = TokenUsage::from_event(&frame["params"]);
                let result: AgentResult = if self.output_schema {
                    serde_json::from_str(&final_text).context("invalid structured agent result")?
                } else {
                    AgentResult {
                        summary: final_text.trim().to_owned(),
                        media: Vec::new(),
                    }
                };
                super::ensure_tool_calls_executed(&result.summary)?;
                result.validate().map_err(anyhow::Error::msg)?;
                child.kill().await.ok();
                let _ = child.wait().await;
                return Ok(AgentOutput {
                    result,
                    session_id: session,
                    usage,
                    model: self.model.clone(),
                });
            }
        }
        Err(Ru41Error::AgentProcess("Codex app-server ended before turn completion".into()).into())
    }
}
