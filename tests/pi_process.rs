#![cfg(unix)]
use ru41::{
    adapters::agent::pi::{PiAgent, PiProvider, THINKING_LEVELS, validate_thinking},
    domain::RunContract,
    ports::agent::{AgentBackend, AgentRequest},
};
use std::{collections::BTreeMap, os::unix::fs::PermissionsExt, path::Path, time::Duration};
use tokio::sync::Mutex;

/// 该文件的用例都会拉起子进程并检查进程组回收；并行跑会互相干扰
/// （ETXTBSY、时序断言误报），统一串行。
static SERIAL: Mutex<()> = Mutex::const_new(());

fn executable(dir: &Path, body: &str) -> std::path::PathBuf {
    let file = dir.join("fake-pi");
    // 先写临时文件再 rename：直接覆写正在被执行的脚本会撞 ETXTBSY。
    let tmp = dir.join("fake-pi.tmp");
    std::fs::write(&tmp, format!("#!/bin/sh\nset -eu\nprintf '%s\\n' \"$@\" > args.txt\nread -r prompt\nprintf '%s\\n' \"$prompt\" > prompt.json\n{body}\n")).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::rename(&tmp, &file).unwrap();
    file
}
fn request(dir: &Path) -> AgentRequest {
    AgentRequest {
        context: None,
        run_dir: dir.into(),
        prompt: "测试 Unicode".into(),
        contract: RunContract::AnalysisV1,
        access_mode: None,
        model: None,
        cancel: None,
    }
}
#[tokio::test]
async fn waits_for_settled_and_uses_final_message() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"error","content":[]}}'
printf '%s\n' '{"type":"agent_end"}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"summary\":\"完成\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
sleep 30
"#,
        ),
        model: Some("test-model".into()),
        provider: Some("test-provider".into()),
        ..Default::default()
    };
    // 断言 agent 在 agent_settled 后即返回、不等进程退出：超时上限需远小于
    // fake 脚本的 sleep 时长才有效，但又得给 CI 并行负载留足拉起余量。
    let output = tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.result.summary, "完成");
    assert!(output.session_id.is_none());
    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    for flag in [
        "--no-tools",
        "--no-extensions",
        "--no-context-files",
        "--no-mcp",
        "--no-session",
        "--model",
        "test-model",
        "test-provider",
    ] {
        assert!(args.lines().any(|a| a == flag));
    }
    let prompt: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("prompt.json")).unwrap())
            .unwrap();
    assert_eq!(prompt["message"], "测试 Unicode");
}
#[tokio::test]
async fn rejects_failed_aborted_and_missing_results() {
    let _guard = SERIAL.lock().await;
    for body in [
        r#"printf '%s\n' '{"id":"ru41-prompt","type":"response","success":false}'"#,
        r#"printf '%s\n' '{"type":"agent_settled","aborted":true}'"#,
        r#"printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true}' '{"type":"agent_end"}'"#,
        r#"printf '%s\n' '{"type":"extension_ui_request"}'"#,
        r#"printf '%s\n' 'not json'"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let agent = PiAgent {
            executable: executable(dir.path(), body),
            ..Default::default()
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(3), agent.run(request(dir.path())))
                .await
                .unwrap()
                .is_err(),
            "应当判失败：{body}"
        );
    }
}

/// 模型没按契约输出 JSON 时，最后一条文本就是答案——整条任务不该因此判失败。
/// （闲聊与简单问答最常见；codex 在 output_schema=false 时也是这个口径。）
#[tokio::test]
async fn plain_text_result_becomes_the_summary() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let body = r#"printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true}' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"你好！我是 Ru41 助手"}]}}' '{"type":"agent_settled","aborted":false}'"#;
    let agent = PiAgent {
        executable: executable(dir.path(), body),
        ..Default::default()
    };
    let output = tokio::time::timeout(Duration::from_secs(3), agent.run(request(dir.path())))
        .await
        .unwrap()
        .expect("普通文本应当被接受为 summary");
    assert_eq!(output.result.summary, "你好！我是 Ru41 助手");
}
#[tokio::test]
async fn bounds_output_and_cancels_process_group() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(dir.path(), "head -c 1048577 /dev/zero"),
        ..Default::default()
    };
    assert!(agent.run(request(dir.path())).await.is_err());
    let agent = PiAgent {
        executable: executable(dir.path(), "echo $$ > pid.txt\nsleep 30"),
        ..Default::default()
    };
    let result =
        tokio::time::timeout(Duration::from_millis(150), agent.run(request(dir.path()))).await;
    // 超时（挂住）或直接报错都算「没有一直挂着」；真正的断言在下面的进程回收。
    assert!(result.is_err() || result.unwrap().is_err());
    let pid: i32 = std::fs::read_to_string(dir.path().join("pid.txt"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    for _ in 0..50 {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("Pi process survived cancellation");
}

#[tokio::test]
async fn worker_routes_to_pi_alongside_codex() {
    let _guard = SERIAL.lock().await;
    use ru41::{
        adapters::{agent::codex::CodexAgent, database::sqlite::SqliteTaskStore},
        domain::TaskStatus,
        ports::{agent::BackendRegistry, storage::TaskStore},
        privacy::NoopSanitizer,
        runtime::worker::{Worker, WorkerConfig},
    };
    use std::sync::Arc;
    use tokio::sync::watch;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("db")).unwrap());
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true}' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"summary\":\"pi result\"}"}]}}' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        ..Default::default()
    };
    let mut registry = BackendRegistry::default();
    registry.register(CodexAgent::default()).unwrap();
    registry.register(agent).unwrap();
    let task = store
        .enqueue_for("pi:worker", "hello", "pi", RunContract::AnalysisV1)
        .unwrap()
        .task;
    let mut worker = Worker {
        silent_sources: Vec::new(),
        store: store.clone(),
        backends: Arc::new(registry),
        sanitizer: Arc::new(NoopSanitizer),
        knowledge: None,
        run_events: None,
        config: WorkerConfig {
            worker_id: "test".into(),
            runs_dir: dir.path().join("runs"),
            timeout: Duration::from_secs(3),
            lease_secs: 30,
            retry_delay_secs: 10,
            deferred_retry_delay_secs: 10,
        },
    };
    let (_sender, receiver) = watch::channel(false);
    assert_eq!(
        worker.run_once(receiver).await.unwrap().unwrap().status,
        TaskStatus::Succeeded
    );
    let attempts = store.attempts(task.id).unwrap();
    assert_eq!(attempts[0].backend_id, "pi");
    assert_eq!(
        store.get(task.id).unwrap().unwrap().result.unwrap().summary,
        "pi result"
    );
}

#[tokio::test]
async fn reports_usage_from_final_message_when_streaming_is_zero() {
    let _guard = SERIAL.lock().await;
    // Anthropic 协议端点（MiniMax）：流式期间 usage 全 0，
    // 真值只在最终 message_end 的 message.usage 里。
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_update","usage":{"input":0,"output":0,"cacheRead":0,"cacheWrite":0,"totalTokens":0},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"x"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","usage":{"input":434,"output":305,"cacheRead":128,"cacheWrite":0,"totalTokens":867},"content":[{"type":"text","text":"{\"summary\":\"ok\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        ..Default::default()
    };
    let output = tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
        .unwrap();
    let usage = output.usage.expect("usage should come from final message");
    assert_eq!(usage.input_tokens, 434);
    assert_eq!(usage.cached_input_tokens, 128);
    assert_eq!(usage.output_tokens, 305);
    assert_eq!(usage.total_tokens, 867);
}

#[tokio::test]
async fn accepts_json_wrapped_in_code_fence_or_prose() {
    let _guard = SERIAL.lock().await;
    // Pi 没有输出 schema 强制：模型常把 JSON 包在 ```json 里或前后带说明。
    for body in [
        r#"printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"```json\n{\"summary\":\"完成\"}\n```"}]}}' '{"type":"agent_settled","aborted":false}'"#,
        r#"printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"好的，结果如下：{\"summary\":\"完成\"}"}]}}' '{"type":"agent_settled","aborted":false}'"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let agent = PiAgent {
            executable: executable(dir.path(), body),
            ..Default::default()
        };
        let output = tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(output.result.summary, "完成");
    }
}

#[tokio::test]
async fn fallback_uses_pi_virtual_model_in_one_process() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","provider":"deepseek","model":"deepseek-chat","stopReason":"stop","usage":{"input":10,"output":5,"cacheRead":0,"cacheWrite":0,"totalTokens":15},"content":[{"type":"text","text":"{\"summary\":\"ok\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        model: Some("minimax/MiniMax-M3".into()),
        provider: Some("minimax".into()),
        fallback_models: vec!["deepseek/deepseek-chat".into()],
        ..Default::default()
    };
    let output = tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.result.summary, "ok");
    assert_eq!(output.model.as_deref(), Some("deepseek/deepseek-chat"));

    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    assert!(args.lines().any(|line| line == "--model"));
    assert!(args.lines().any(|line| line == "ru41/auto"));
    assert!(!args.lines().any(|line| line == "--provider"));
    let extension = std::fs::read_to_string(dir.path().join("ru41-fallback.ts")).unwrap();
    assert!(extension.contains("MiniMax-M3"));
    assert!(extension.contains("deepseek-chat"));
    assert!(extension.contains("request.reason === \"retry\""));
}

#[tokio::test]
async fn fatal_config_error_does_not_switch_model() {
    let _guard = SERIAL.lock().await;
    // 密钥变量缺失属于配置错误：换模型也救不了，不该白跑一遍备用链。
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(dir.path(), "sleep 30"),
        model: Some("minimax/MiniMax-M3".into()),
        api_key_env: Some("RU41_TEST_PI_MISSING_KEY".into()),
        fallback_models: vec!["zhipu/glm-4.6".into()],
        ..Default::default()
    };
    let error = match tokio::time::timeout(Duration::from_secs(5), agent.run(request(dir.path())))
        .await
        .unwrap()
    {
        Ok(_) => panic!("missing key should fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("RU41_TEST_PI_MISSING_KEY"),
        "{error:#}"
    );
}

#[tokio::test]
async fn tools_mode_enables_tool_allowlist() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"summary\":\"ok\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        tools: Some("read,write".into()),
        ..Default::default()
    };
    let output = tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.result.summary, "ok");
    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    assert!(args.lines().any(|a| a == "read,write"));
    assert!(!args.lines().any(|a| a == "--no-tools"));
}

#[tokio::test]
async fn session_query_failure_does_not_fail_the_run() {
    let _guard = SERIAL.lock().await;
    // Pi 在拿到 prompt 回执后就退出：会话 ID 查询写不进去（broken pipe），
    // 但结果已经拿到，不能因此判定整次运行失败。
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
exec 0<&-
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"summary\":\"ok\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        session: true,
        ..Default::default()
    };
    let output = tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.result.summary, "ok");
}

#[test]
fn pi_configuration_is_opt_in() {
    use ru41::bootstrap::config::Config;
    let config: Config = toml::from_str("").unwrap();
    assert!(!config.agent.pi.enabled);
    let config: Config =
        toml::from_str("[agent.pi]\nenabled=true\nbin='pi'\nmodel='test/model'\n").unwrap();
    assert!(config.agent.pi.enabled);
    assert_eq!(config.agent.pi.model.as_deref(), Some("test/model"));
}

#[test]
fn pi_provider_configuration_is_parsed() {
    use ru41::bootstrap::config::Config;
    let config: Config = toml::from_str(
        "[agent.pi]\nenabled=true\nmodel='minimax/MiniMax-M3'\nprovider='minimax'\n\
         base_url='https://api.minimaxi.chat/anthropic'\napi='anthropic-messages'\n\
         api_key_env='MINIMAX_API_KEY'\nsession=true\n",
    )
    .unwrap();
    let pi = config.agent.pi;
    assert_eq!(
        pi.base_url.as_deref(),
        Some("https://api.minimaxi.chat/anthropic")
    );
    assert_eq!(pi.api.as_deref(), Some("anthropic-messages"));
    assert_eq!(pi.api_key_env.as_deref(), Some("MINIMAX_API_KEY"));
    assert_eq!(pi.session, Some(true));
}

#[tokio::test]
async fn reports_token_usage_from_message_update() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_update","usage":{"input":120,"output":30,"cacheRead":40,"cacheWrite":0,"totalTokens":190},"assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"x"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"summary\":\"ok\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        ..Default::default()
    };
    let output = tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
        .unwrap();
    let usage = output.usage.expect("usage should be reported");
    assert_eq!(usage.input_tokens, 120);
    assert_eq!(usage.cached_input_tokens, 40);
    assert_eq!(usage.output_tokens, 30);
    assert_eq!(usage.total_tokens, 190);
}

#[tokio::test]
async fn custom_endpoint_writes_models_json_without_key_value() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"summary\":\"ok\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        model: Some("minimax/MiniMax-M3".into()),
        provider: Some("minimax".into()),
        base_url: Some("https://api.minimaxi.chat/anthropic".into()),
        api: Some("anthropic-messages".into()),
        api_key_env: Some("RU41_TEST_PI_KEY".into()),
        fallback_models: vec!["minimax/MiniMax-M3.1-Flash".into()],
        ..Default::default()
    };
    // models.json 内容与写盘无关，直接断言结构：密钥只以环境变量引用出现。
    let models = agent
        .models_json("minimax/MiniMax-M3", Some("minimax"))
        .unwrap();
    let provider = &models["providers"]["minimax"];
    assert_eq!(provider["baseUrl"], "https://api.minimaxi.chat/anthropic");
    assert_eq!(provider["api"], "anthropic-messages");
    assert_eq!(provider["apiKey"], "$RU41_TEST_PI_KEY");
    assert_eq!(provider["models"][0]["id"], "MiniMax-M3");
    assert_eq!(provider["models"][1]["id"], "MiniMax-M3.1-Flash");
    assert_eq!(provider["models"].as_array().unwrap().len(), 2);
    let raw = serde_json::to_string(&models).unwrap();
    assert!(!raw.contains("sk-"));
    // 端点协议不支持时直接报错。
    let bad = PiAgent {
        api: Some("grpc".into()),
        ..Default::default()
    };
    assert!(
        bad.models_json("minimax/MiniMax-M3", Some("minimax"))
            .is_err()
    );
}

#[test]
fn cross_provider_fallback_gets_its_own_endpoint() {
    // 跨供应方 fallback：InternAI 当 MiniMax 的备胎，两个供应方在 models.json 里
    // 各是独立条目（各自的 baseUrl / api / apiKey）。
    let agent = PiAgent {
        model: Some("minimax/MiniMax-M3".into()),
        provider: Some("minimax".into()),
        base_url: Some("https://api.minimax.io/anthropic".into()),
        api: Some("anthropic-messages".into()),
        api_key_env: Some("MINIMAX_API_KEY".into()),
        fallback_models: vec!["intern/Sage-S2.1-Flash".into()],
        providers: BTreeMap::from([(
            "intern".to_owned(),
            PiProvider {
                base_url: Some("https://discovery-api.intern-ai.org.cn".into()),
                api: Some("anthropic-messages".into()),
                api_key_env: Some("INTERN_API_KEY".into()),
                api_key_value: None,
                input: vec!["text".to_owned(), "image".to_owned()],
            },
        )]),
        ..Default::default()
    };
    let models = agent
        .models_json("minimax/MiniMax-M3", Some("minimax"))
        .unwrap();

    let minimax = &models["providers"]["minimax"];
    assert_eq!(minimax["baseUrl"], "https://api.minimax.io/anthropic");
    assert_eq!(minimax["apiKey"], "$MINIMAX_API_KEY");
    assert_eq!(minimax["models"][0]["id"], "MiniMax-M3");

    let intern = &models["providers"]["intern"];
    assert_eq!(intern["baseUrl"], "https://discovery-api.intern-ai.org.cn");
    assert_eq!(intern["api"], "anthropic-messages");
    assert_eq!(intern["apiKey"], "$INTERN_API_KEY");
    assert_eq!(intern["models"][0]["id"], "Sage-S2.1-Flash");
    assert_eq!(intern["models"][0]["input"][1], "image");

    // 真值不进文件
    let raw = serde_json::to_string(&models).unwrap();
    assert!(!raw.contains("sk-"));
    assert!(raw.contains("$INTERN_API_KEY"));
}

#[test]
fn fallback_provider_without_config_is_a_clear_config_error() {
    // 以前这种情况是「静默忽略」：fallback 写进去了，但 models.json 里没有那个
    // 供应方 → pi 找不到模型 → 报一句看不懂的 "not in the catalog"。
    // 现在配置阶段就报错，并说清去哪儿补。
    let agent = PiAgent {
        model: Some("minimax/MiniMax-M3".into()),
        provider: Some("minimax".into()),
        base_url: Some("https://api.minimax.io/anthropic".into()),
        fallback_models: vec!["intern/Sage-S2.1-Flash".into()],
        ..Default::default()
    };
    let error = agent
        .models_json("minimax/MiniMax-M3", Some("minimax"))
        .expect_err("未配置的供应方应该报错");
    let text = format!("{error:#}");
    assert!(text.contains("intern"), "{text}");
    assert!(text.contains("agent.pi.providers.intern"), "{text}");
}

#[tokio::test]
async fn stop_error_carries_the_real_reason() {
    // 429 配额用尽这类错误以前被翻译成「did not finish normally」，
    // 用户看不到原因；现在 Pi 给的 errorMessage 会原样带出来。
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"429 rate_limit_error: Token Plan usage limit reached","content":[]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        model: Some("test-model".into()),
        provider: Some("test-provider".into()),
        ..Default::default()
    };
    let error = match tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
    {
        Ok(_) => panic!("stopReason=error 应该失败"),
        Err(error) => error,
    };
    let text = format!("{error:#}");
    assert!(text.contains("429"), "{text}");
    assert!(text.contains("Token Plan usage limit reached"), "{text}");
    // 配额耗尽**单独归类**：它是「等更久再来」（配额按周期恢复），
    // 不是「进程崩了」——不能和普通失败混在一起烧瞬态预算。
    assert!(text.contains("provider quota exhausted"), "{text}");
    assert!(!text.contains("did not finish normally"), "{text}");
}

#[tokio::test]
async fn ordinary_stop_errors_still_carry_the_generic_reason() {
    // 对照：不是配额类的错误照旧走通用文案（别把所有错误都染成配额）。
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"stream was interrupted","content":[]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        model: Some("test-model".into()),
        provider: Some("test-provider".into()),
        ..Default::default()
    };
    let error = match tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
    {
        Ok(_) => panic!("stopReason=error 应该失败"),
        Err(error) => error,
    };
    let text = format!("{error:#}");
    assert!(text.contains("did not finish normally"), "{text}");
    assert!(text.contains("stream was interrupted"), "{text}");
    assert!(!text.contains("provider quota exhausted"), "{text}");
}

#[tokio::test]
async fn missing_key_env_is_reported_as_config_error() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(dir.path(), "sleep 30"),
        api_key_env: Some("RU41_TEST_PI_ABSENT_KEY".into()),
        ..Default::default()
    };
    let error = match tokio::time::timeout(Duration::from_secs(5), agent.run(request(dir.path())))
        .await
        .unwrap()
    {
        Ok(_) => panic!("missing key env should fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("RU41_TEST_PI_ABSENT_KEY"),
        "{error:#}"
    );
}

#[tokio::test]
async fn session_mode_reports_session_id_and_resumes() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"id":"ru41-state","type":"response","success":true,"data":{"sessionId":"sess-42"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"summary\":\"ok\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
while read -r _; do :; done
"#,
        ),
        session: true,
        id: "pi-session".into(),
        ..Default::default()
    };
    assert!(agent.descriptor().supports_resume);
    let output = tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.session_id.as_deref(), Some("sess-42"));
    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    // 会话模式不再传 --no-session。
    assert!(!args.lines().any(|a| a == "--no-session"));
}

#[tokio::test]
async fn insufficient_balance_is_classified_as_quota_exhaustion() {
    // ⚠️ 2026-12-01 真实撞到：MiniMax 余额不足（402 insufficient_balance 1008）。
    // 这条措辞之前漏在判据表外 ⇒ 被当成普通失败 ⇒ 白烧 3 次瞬态重试预算。
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"402 {\"type\":\"error\",\"error\":{\"type\":\"insufficient_balance_error\",\"message\":\"insufficient balance (1008)\"}}","content":[]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        model: Some("test-model".into()),
        provider: Some("test-provider".into()),
        ..Default::default()
    };
    let error = match tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
    {
        Ok(_) => panic!("stopReason=error 应该失败"),
        Err(error) => error,
    };
    let text = format!("{error:#}");
    assert!(text.contains("provider quota exhausted"), "{text}");
    assert!(text.contains("insufficient balance"), "{text}");
}

#[test]
fn provider_only_primary_endpoint_is_written_for_auto_gateway() {
    // 自动接入把网关注册成「主供应方 + providers 条目」，但 [agent.pi] 顶层
    // base_url 仍是空的。models_json 不能因此把它当成 Pi 内置 provider 跳过。
    let mut providers = BTreeMap::new();
    providers.insert(
        "polymas".to_owned(),
        PiProvider {
            base_url: Some("http://127.0.0.1:18402/v1".into()),
            api: Some("openai-completions".into()),
            api_key_env: Some("POLYMAS_GATEWAY_KEY".into()),
            api_key_value: None,
            input: vec!["text".into(), "image".into()],
        },
    );
    let agent = PiAgent {
        model: Some("polymas/polymas".into()),
        provider: Some("polymas".into()),
        providers,
        ..Default::default()
    };
    let models = agent
        .models_json("polymas/polymas", Some("polymas"))
        .unwrap();
    let provider = &models["providers"]["polymas"];
    assert_eq!(provider["baseUrl"], "http://127.0.0.1:18402/v1");
    assert_eq!(provider["api"], "openai-completions");
    assert_eq!(provider["apiKey"], "$POLYMAS_GATEWAY_KEY");
    assert_eq!(provider["models"][0]["id"], "polymas");
}

#[test]
fn keyless_gateway_provider_gets_a_placeholder_api_key() {
    // Pi 强制要求 provider 有 apiKey；网关未设 POLYMAS_GATEWAY_KEY 时鉴权关闭，
    // 用固定占位值既满足 Pi 又不会泄露/伪造真实密钥。
    let mut providers = BTreeMap::new();
    providers.insert(
        "polymas".to_owned(),
        PiProvider {
            base_url: Some("http://127.0.0.1:18402/v1".into()),
            api: Some("openai-completions".into()),
            api_key_env: None,
            api_key_value: Some("ru41-local-gateway".into()),
            input: vec!["text".into()],
        },
    );
    let agent = PiAgent {
        model: Some("polymas/kimi-k3.1-pro".into()),
        provider: Some("polymas".into()),
        providers,
        ..Default::default()
    };
    let models = agent
        .models_json("polymas/kimi-k3.1-pro", Some("polymas"))
        .unwrap();
    assert_eq!(
        models["providers"]["polymas"]["apiKey"],
        "ru41-local-gateway"
    );
}

#[test]
fn max_tokens_is_written_into_models_json() {
    // 2026-12-01 晚报任务 3 连败的根因：Pi 对自定义 provider 模型的输出上限
    // 默认 16384，推理模型的思考 token 与正文共用这份额度 ⇒ 思考烧光 ⇒
    // stopReason=length、正文 0 字。写进 models.json 的 maxTokens 才能改。
    let agent = PiAgent {
        model: Some("intern/Sage-S2.1-Flash".into()),
        provider: Some("intern".into()),
        base_url: Some("https://discovery-api.intern-ai.org.cn".into()),
        api: Some("anthropic-messages".into()),
        api_key_env: Some("INTERN_API_KEY".into()),
        max_tokens: Some(65536),
        ..Default::default()
    };
    let models = agent
        .models_json("intern/Sage-S2.1-Flash", Some("intern"))
        .unwrap();
    assert_eq!(
        models["providers"]["intern"]["models"][0]["maxTokens"],
        65536
    );

    // 不配就不写这个键：行为与改动前逐字一致（沿用 Pi 的 16384 默认值）。
    let plain = PiAgent {
        model: Some("intern/Sage-S2.1-Flash".into()),
        provider: Some("intern".into()),
        base_url: Some("https://discovery-api.intern-ai.org.cn".into()),
        ..Default::default()
    };
    let models = plain
        .models_json("intern/Sage-S2.1-Flash", Some("intern"))
        .unwrap();
    assert!(
        models["providers"]["intern"]["models"][0]
            .get("maxTokens")
            .is_none(),
        "没配 max_tokens 时不该凭空写一个上限"
    );
}

#[tokio::test]
async fn thinking_level_is_passed_to_pi() {
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"summary\":\"ok\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        thinking: Some("low".into()),
        ..Default::default()
    };
    let output = tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.result.summary, "ok");
    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    let lines: Vec<&str> = args.lines().collect();
    let pos = lines
        .iter()
        .position(|a| *a == "--thinking")
        .expect("thinking 档位应该传给 pi");
    assert_eq!(lines[pos + 1], "low");
}

#[tokio::test]
async fn no_thinking_flag_when_unset() {
    // 不配 thinking = 沿用 Pi 默认档（medium）：命令行里不该凭空多一个档位，
    // 否则「没改」和「改了」在生产日志里长得一样，查不出来。
    let _guard = SERIAL.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let agent = PiAgent {
        executable: executable(
            dir.path(),
            r#"
printf '%s\n' '{"id":"ru41-prompt","type":"response","success":true,"data":{"disposition":"started"}}'
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"{\"summary\":\"ok\"}"}]}}'
printf '%s\n' '{"type":"agent_settled","aborted":false}'
"#,
        ),
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(10), agent.run(request(dir.path())))
        .await
        .unwrap()
        .unwrap();
    let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
    assert!(!args.lines().any(|a| a == "--thinking"), "{args}");
}

#[test]
fn invalid_thinking_level_is_rejected() {
    // ⚠️ 负向测试：Pi 自己**不校验**这个值（cli/args.js 里写错只 push 一条
    // warning 然后照默认值跑）⇒ 配置笔误会静默变成「设了等于没设」。
    // Ru41 这边必须红。
    assert!(validate_thinking(Some("turbo")).is_err());
    assert!(validate_thinking(Some("MEDIUM")).is_err());
    assert!(validate_thinking(Some("")).unwrap().is_none());
    assert_eq!(validate_thinking(None).unwrap(), None);
    for level in THINKING_LEVELS {
        assert_eq!(
            validate_thinking(Some(level)).unwrap().as_deref(),
            Some(level),
            "合法档位不该被拒：{level}"
        );
    }
    // 装配阶段也要红：配置写错不能拖到任务跑起来才发现。
    use ru41::bootstrap::config::Config;
    let config: Config = toml::from_str(
        "[agent.pi]\nenabled=true\nmodel='intern/Sage-S2.1-Flash'\nprovider='intern'\nthinking='turbo'\n",
    )
    .unwrap();
    let error = match ru41::bootstrap::agents::registry(&config.agent, Default::default()) {
        Ok(_) => panic!("非法思考档位应该在装配阶段就报错"),
        Err(error) => error,
    };
    let text = format!("{error:#}");
    assert!(text.contains("thinking"), "{text}");
}

#[test]
fn pi_output_budget_configuration_is_parsed() {
    use ru41::bootstrap::config::Config;
    let config: Config = toml::from_str(
        "[agent.pi]\nenabled=true\nmodel='intern/Sage-S2.1-Flash'\nprovider='intern'\n\
         max_tokens=65536\nthinking='low'\n",
    )
    .unwrap();
    assert_eq!(config.agent.pi.max_tokens, Some(65536));
    assert_eq!(config.agent.pi.thinking.as_deref(), Some("low"));

    // 默认值 = 不写任何东西：行为与改动前一致。
    let config: Config = toml::from_str("[agent.pi]\nenabled=true\n").unwrap();
    assert_eq!(config.agent.pi.max_tokens, None);
    assert_eq!(config.agent.pi.thinking, None);
}

#[test]
fn reasoning_flag_is_written_into_models_json() {
    // ⚠️ Pi 的 getSupportedThinkingLevels 第一行：`if (!model.reasoning) return ["off"]`
    // ⇒ 不声明 reasoning 时思考档位被钳成 off ⇒ `--thinking` 变死参数、
    // 请求里不带 thinking 字段（抓包实测：声明前 thinking: null）。
    let agent = PiAgent {
        model: Some("intern/Sage-S2.1-Flash".into()),
        provider: Some("intern".into()),
        base_url: Some("https://discovery-api.intern-ai.org.cn".into()),
        reasoning: Some(true),
        ..Default::default()
    };
    let models = agent
        .models_json("intern/Sage-S2.1-Flash", Some("intern"))
        .unwrap();
    assert_eq!(
        models["providers"]["intern"]["models"][0]["reasoning"],
        true
    );

    // 不配就不写：行为与改动前逐字一致。
    let plain = PiAgent {
        model: Some("intern/Sage-S2.1-Flash".into()),
        provider: Some("intern".into()),
        base_url: Some("https://discovery-api.intern-ai.org.cn".into()),
        ..Default::default()
    };
    let models = plain
        .models_json("intern/Sage-S2.1-Flash", Some("intern"))
        .unwrap();
    assert!(
        models["providers"]["intern"]["models"][0]
            .get("reasoning")
            .is_none(),
        "没配 reasoning 时不该凭空声明"
    );
}
