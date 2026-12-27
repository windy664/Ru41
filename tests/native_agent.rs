//! 原生 agent（单轮 BYOK）的 mock 上游测试：不发真实请求，验证协议、鉴权、
//! 解析与错误路径。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use ru41::adapters::agent::native::{NativeAgent, NativeApi};
use ru41::domain::RunContract;
use ru41::ports::agent::{AgentBackend, AgentRequest};

struct Mock {
    base: String,
    request: Arc<Mutex<Option<String>>>,
}

fn mock(status: u16, body: &'static str) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let request = Arc::new(Mutex::new(None));
    let slot = request.clone();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = vec![0u8; 65536];
            let read = stream.read(&mut buf).unwrap_or(0);
            *slot.lock().unwrap() = Some(String::from_utf8_lossy(&buf[..read]).into_owned());
            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    Mock { base, request }
}

fn request(prompt: &str) -> (AgentRequest, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let request = AgentRequest {
        context: None,
        prompt: prompt.into(),
        run_dir: dir.path().to_path_buf(),
        contract: RunContract::AnalysisV1,
        access_mode: None,
        model: None,
        cancel: None,
    };
    (request, dir)
}

#[tokio::test]
async fn openai_single_turn_parses_text_and_usage() {
    let server = mock(
        200,
        r#"{"choices":[{"message":{"content":"好的，这是总结"}}],
            "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
    );
    let agent = NativeAgent::new(
        server.base.clone(),
        "test-model",
        NativeApi::OpenAi,
        "test-key",
    );
    let (request, _dir) = request("请总结这段文字");

    let output = agent.run(request).await.expect("openai 请求应成功");
    assert_eq!(output.result.summary, "好的，这是总结");
    assert_eq!(output.usage.as_ref().unwrap().total_tokens, 15);
    assert_eq!(output.model.as_deref(), Some("test-model"));

    let raw = server.request.lock().unwrap().clone().unwrap();
    assert!(raw.starts_with("POST /chat/completions"), "实际请求：{raw}");
    assert!(
        raw.to_ascii_lowercase()
            .contains("authorization: bearer test-key")
    );
    assert!(raw.contains("请总结这段文字"));
}

#[tokio::test]
async fn anthropic_single_turn_uses_messages_api_and_headers() {
    let server = mock(
        200,
        r#"{"content":[{"type":"text","text":"答案一"},{"type":"text","text":"答案二"}],
            "usage":{"input_tokens":7,"output_tokens":3}}"#,
    );
    let agent = NativeAgent::new(
        server.base.clone(),
        "claude-test",
        NativeApi::Anthropic,
        "anthropic-key",
    );
    let (request, _dir) = request("解释一下借用检查");

    let output = agent.run(request).await.expect("anthropic 请求应成功");
    assert_eq!(output.result.summary, "答案一答案二");
    assert_eq!(output.usage.as_ref().unwrap().input_tokens, 7);
    assert_eq!(output.usage.as_ref().unwrap().total_tokens, 10);

    let raw = server.request.lock().unwrap().clone().unwrap();
    assert!(raw.starts_with("POST /v1/messages"), "实际请求：{raw}");
    assert!(
        raw.to_ascii_lowercase()
            .contains("x-api-key: anthropic-key")
    );
    assert!(raw.to_ascii_lowercase().contains("anthropic-version"));
}

#[tokio::test]
async fn http_error_surfaces_status_and_body() {
    let server = mock(500, r#"{"error":"boom"}"#);
    let agent = NativeAgent::new(server.base.clone(), "m", NativeApi::OpenAi, "k");
    let (request, _dir) = request("hi");
    let error = match agent.run(request).await {
        Ok(_) => panic!("HTTP 500 不应成功"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("500"), "错误应带状态码：{error}");
    assert!(error.contains("boom"), "错误应带上游正文：{error}");
}

#[tokio::test]
async fn empty_text_is_an_error_not_a_silent_success() {
    let server = mock(200, r#"{"choices":[{"message":{"content":"   "}}]}"#);
    let agent = NativeAgent::new(server.base.clone(), "m", NativeApi::OpenAi, "k");
    let (request, _dir) = request("hi");
    let error = match agent.run(request).await {
        Ok(_) => panic!("空文本不应成功"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("空文本"), "实际：{error}");
}

#[test]
fn descriptor_declares_analysis_contract_only() {
    let agent = NativeAgent::new("http://localhost", "m", NativeApi::OpenAi, "k");
    let descriptor = agent.descriptor();
    assert_eq!(descriptor.id, "native");
    assert_eq!(descriptor.contracts, vec![RunContract::AnalysisV1]);
    assert!(!descriptor.supports_resume);
}
