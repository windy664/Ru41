//! 学习通头像代理：客户端不直连 `photo.chaoxing.com` / `p.cldisk.com`。
//!
//! 学习通 CDN 会 302 到 `p.cldisk.com` 并校验 Referer：客户端不带
//! `Referer: https://photo.chaoxing.com/` 时返回 403，Flutter `Image.network`
//! 默认不带，所以头像会变成占位。
//!
//! 本代理只允许白名单域名，跟随跳转时逐跳校验，结果做 24 小时内存缓存。

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    extract::{Query, State},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use tokio::sync::Mutex;

use super::ApiState;

/// 允许代理的学习通图床；重定向链路也会逐跳校验。
const ALLOWED_HOSTS: &[&str] = &[
    "photo.chaoxing.com",
    "p.cldisk.com",
    "p.ananas.chaoxing.com",
    "im.chaoxing.com",
];

const REFERER: &str = "https://photo.chaoxing.com/";
const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                          (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";
const TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_ENTRIES: usize = 128;
const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Deserialize)]
pub(super) struct AvatarQuery {
    /// 原始头像 URL（前端 `encodeURIComponent`）。
    url: String,
}

struct Entry {
    at: Instant,
    content_type: String,
    bytes: Bytes,
}

/// 头像代理缓存与 HTTP 客户端。
pub struct AvatarCache {
    entries: Mutex<HashMap<String, Entry>>,
    client: reqwest::Client,
}

impl AvatarCache {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 4 {
                    attempt.stop()
                } else if host_allowed(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .expect("头像代理 HTTP client");
        Self {
            entries: Mutex::new(HashMap::new()),
            client,
        }
    }

    async fn get(&self, url: &str) -> Option<(String, Bytes)> {
        let mut entries = self.entries.lock().await;
        let entry = entries.get(url)?;
        if entry.at.elapsed() > TTL {
            entries.remove(url);
            return None;
        }
        Some((entry.content_type.clone(), entry.bytes.clone()))
    }

    async fn put(&self, url: String, content_type: String, bytes: Bytes) {
        let mut entries = self.entries.lock().await;
        entries.retain(|_, entry| entry.at.elapsed() <= TTL);
        if entries.len() >= MAX_ENTRIES {
            entries.clear();
        }
        entries.insert(
            url,
            Entry {
                at: Instant::now(),
                content_type,
                bytes,
            },
        );
    }
}

impl Default for AvatarCache {
    fn default() -> Self {
        Self::new()
    }
}

pub(super) async fn proxy(
    State(state): State<ApiState>,
    Query(query): Query<AvatarQuery>,
) -> Response {
    let url = match validate_url(&query.url) {
        Ok(url) => url,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    let key = url.to_string();
    if let Some((content_type, bytes)) = state.avatar_cache.get(&key).await {
        return image(content_type, bytes);
    }
    let response = match state
        .avatar_cache
        .client
        .get(url.clone())
        .header(header::REFERER, REFERER)
        .header(header::USER_AGENT, USER_AGENT)
        .send()
        .await
    {
        Ok(response) => response,
        Err(err) => {
            eprintln!("[avatar] {url}: {err}");
            return error(StatusCode::BAD_GATEWAY, "头像下载失败");
        }
    };
    if !response.status().is_success() {
        return error(
            StatusCode::BAD_GATEWAY,
            &format!("上游头像返回 {}", response.status()),
        );
    }
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_owned();
    let lower = content_type.to_ascii_lowercase();
    if !lower.starts_with("image/") && lower != "application/octet-stream" {
        return error(StatusCode::BAD_GATEWAY, "上游返回的不是图片");
    }
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("[avatar] {url}: {err}");
            return error(StatusCode::BAD_GATEWAY, "头像读取失败");
        }
    };
    if bytes.len() > MAX_BYTES {
        return error(StatusCode::BAD_GATEWAY, "头像过大");
    }
    // 上游 Content-Type 可能与真实字节不符（见过 .jpg 给 PNG）：按魔数归一化。
    let content_type = crate::app::media::normalize_mime(&content_type, &bytes, None);
    state
        .avatar_cache
        .put(key, content_type.clone(), bytes.clone())
        .await;
    image(content_type, bytes)
}

fn image(content_type: String, bytes: Bytes) -> Response {
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "public, max-age=86400".to_owned()),
        ],
        Body::from(bytes),
    )
        .into_response()
}

fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({
            "error": {
                "code": if status == StatusCode::BAD_REQUEST { "invalid_argument" } else { "upstream_error" },
                "message": message,
                "retryable": false,
            }
        })),
    )
        .into_response()
}

fn validate_url(raw: &str) -> Result<reqwest::Url, &'static str> {
    if raw.len() > 4096 {
        return Err("url 太长");
    }
    let url = reqwest::Url::parse(raw).map_err(|_| "url 不是合法 URL")?;
    if url.scheme() != "https" {
        return Err("只允许 https");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("url 不允许带账号密码");
    }
    if !host_allowed(&url) {
        return Err("头像域名不在白名单");
    }
    Ok(url)
}

fn host_allowed(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    ALLOWED_HOSTS.contains(&host.as_str())
        && url.scheme() == "https"
        && url.port_or_known_default().is_some_and(|port| port == 443)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_chaoxing_cdn_hosts() {
        assert!(validate_url("https://photo.chaoxing.com/p/1_120?x=1").is_ok());
        assert!(validate_url("https://p.cldisk.com/star3/origin/x.jpg").is_ok());
        assert!(validate_url("https://p.ananas.chaoxing.com/x.jpg").is_ok());
    }

    #[test]
    fn rejects_other_hosts_and_schemes() {
        assert!(validate_url("https://evil.example.com/x.jpg").is_err());
        assert!(validate_url("http://photo.chaoxing.com/x.jpg").is_err());
        assert!(validate_url("https://photo.chaoxing.com.evil.com/x.jpg").is_err());
        assert!(validate_url("https://user:pass@photo.chaoxing.com/x.jpg").is_err());
        assert!(validate_url("not a url").is_err());
    }
}
