//! `/v1/*`：把请求反向代理到内嵌的课程 AI 网关（polymas）。
//!
//! 前端/pi 只需要 Ru41 的 Bearer token；网关自己的 API key 由代理注入。
//! 流式响应（SSE）按字节流转发，不做整体缓冲。

use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::TryStreamExt;

use super::ApiState;
use crate::gateway_process::GatewayProcess;

/// 内嵌网关的代理端（持有子进程，Drop 时停止）。
pub struct GatewayProxy {
    process: GatewayProcess,
    client: reqwest::Client,
}

impl GatewayProxy {
    pub fn new(process: GatewayProcess) -> Self {
        Self {
            process,
            client: reqwest::Client::new(),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.process.base_url
    }

    pub fn api_key(&self) -> Option<&str> {
        self.process.api_key.as_deref()
    }
}

pub(super) async fn proxy(
    State(state): State<ApiState>,
    method: Method,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(gateway) = state.gateway.clone() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "课程 AI 网关未启用（[gateway].enable = true）",
        );
    };
    let url = format!("{}/v1/{path}", gateway.base_url().trim_end_matches('/'));
    let mut request = gateway.client.request(
        reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::POST),
        &url,
    );
    for (name, value) in headers.iter() {
        if matches!(
            name.as_str(),
            "host" | "authorization" | "content-length" | "connection" | "transfer-encoding"
        ) {
            continue;
        }
        if let Ok(value) = value.to_str() {
            request = request.header(name.as_str(), value);
        }
    }
    if let Some(key) = gateway.api_key() {
        request = request.bearer_auth(key);
    }
    if !body.is_empty() {
        request = request.body(body);
    }
    let upstream = match request.send().await {
        Ok(response) => response,
        Err(e) => {
            eprintln!("[gateway-proxy] {url}: {e}");
            return error(StatusCode::BAD_GATEWAY, "课程 AI 网关请求失败");
        }
    };
    let status = upstream.status();
    let mut response = Response::builder().status(status);
    for (name, value) in upstream.headers() {
        if matches!(
            name.as_str(),
            "connection" | "transfer-encoding" | "content-length"
        ) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) {
            response = response.header(name, value);
        }
    }
    let stream = upstream
        .bytes_stream()
        .map_err(|e| std::io::Error::other(e.to_string()));
    response
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| error(StatusCode::BAD_GATEWAY, "网关响应构造失败").into_response())
}

fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({
            "error": {
                "code": "gateway_unavailable",
                "message": message,
                "retryable": false,
            }
        })),
    )
        .into_response()
}
