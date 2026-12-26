//! 媒体附件注册表：不透明 id ↔ 上游引用。
//!
//! 历史接口把附件登记进来，返回给前端的只有 `m_<hash>` token；
//! `GET /api/v1/messages/media/{id}` 用它还原上游引用，由后端带凭证下载。
//! id 由 url+secret 哈希而来，同一条附件反复轮询 id 不变（前端可缓存）。
//! 进程重启或条目过期后 id 失效（404），前端重拉历史即可重新登记。

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use sha2::{Digest, Sha256};

use crate::ports::messaging::{MediaAttachment, MediaRef, MessageKind};

const TTL: Duration = Duration::from_secs(24 * 3600);
const MAX_ENTRIES: usize = 4096;

struct Entry {
    at: Instant,
    reference: MediaRef,
}

/// 附件 id → 上游引用的短期注册表。
#[derive(Default)]
pub struct MediaRegistry {
    entries: Mutex<HashMap<String, Entry>>,
}

impl MediaRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记附件，返回稳定的不透明 id。
    pub fn register(
        &self,
        platform: &str,
        kind: MessageKind,
        attachment: MediaAttachment,
    ) -> String {
        let id = media_id(platform, &attachment);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        entries.retain(|_, entry| entry.at.elapsed() <= TTL);
        if entries.len() >= MAX_ENTRIES && !entries.contains_key(&id) {
            entries.clear();
        }
        entries.insert(
            id.clone(),
            Entry {
                at: Instant::now(),
                reference: MediaRef {
                    platform: platform.to_owned(),
                    kind,
                    attachment,
                },
            },
        );
        id
    }

    pub fn get(&self, id: &str) -> Option<MediaRef> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = entries.get(id)?;
        if entry.at.elapsed() > TTL {
            entries.remove(id);
            return None;
        }
        Some(entry.reference.clone())
    }
}

/// `m_` + sha256(platform|url|secret) 前 24 位 hex。
pub fn media_id(platform: &str, attachment: &MediaAttachment) -> String {
    let mut hasher = Sha256::new();
    hasher.update(platform.as_bytes());
    hasher.update(b"|");
    hasher.update(attachment.url.as_bytes());
    hasher.update(b"|");
    hasher.update(attachment.secret.as_deref().unwrap_or("").as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest
        .iter()
        .take(12)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("m_{hex}")
}

/// 上游 Content-Type 不可靠（见过裸 `jpg`、图片给 `application/octet-stream`）：
/// 具体 MIME 直接认；裸 octet-stream/非法值按魔数/文件名兜底。
pub fn normalize_mime(upstream: &str, bytes: &[u8], name: Option<&str>) -> String {
    let lower = upstream.trim().to_ascii_lowercase();
    let specific = lower.contains('/')
        && lower != "application/octet-stream"
        && (lower.starts_with("image/")
            || lower.starts_with("audio/")
            || lower.starts_with("video/")
            || lower.starts_with("application/")
            || lower.starts_with("text/"));
    if specific {
        return lower;
    }
    if let Some(mime) = sniff_magic(bytes) {
        return mime.to_owned();
    }
    if let Some(mime) = name.and_then(crate::ports::messaging::mime_from_filename) {
        return mime.to_owned();
    }
    "application/octet-stream".to_owned()
}

fn sniff_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        return Some("image/png");
    }
    if bytes.starts_with(b"GIF8") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.starts_with(b"%PDF") {
        return Some("application/pdf");
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some("video/mp4");
    }
    if bytes.starts_with(b"ID3") || bytes.starts_with(&[0xff, 0xfb]) {
        return Some("audio/mpeg");
    }
    if bytes.starts_with(b"#!AMR") {
        return Some("audio/amr");
    }
    if bytes.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some("video/webm");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attachment(url: &str) -> MediaAttachment {
        MediaAttachment {
            url: url.to_owned(),
            secret: None,
            name: None,
            size: None,
            mime: None,
        }
    }

    #[test]
    fn id_is_stable_and_url_sensitive() {
        let registry = MediaRegistry::new();
        let a = registry.register("chaoxing", MessageKind::Image, attachment("https://x/a"));
        let b = registry.register("chaoxing", MessageKind::Image, attachment("https://x/a"));
        let c = registry.register("chaoxing", MessageKind::Image, attachment("https://x/b"));
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("m_"));
        assert_eq!(registry.get(&a).unwrap().attachment.url, "https://x/a");
        assert!(registry.get("m_nope").is_none());
    }

    #[test]
    fn id_differs_across_platforms() {
        let a = media_id("chaoxing", &attachment("https://x/a"));
        let b = media_id("zhihuishu", &attachment("https://x/a"));
        assert_ne!(a, b);
    }

    #[test]
    fn mime_normalization_handles_bare_jpg_and_magic() {
        let jpeg = [0xff, 0xd8, 0xff, 0xe0];
        assert_eq!(normalize_mime("jpg", &jpeg, None), "image/jpeg");
        assert_eq!(
            normalize_mime("application/octet-stream", &jpeg, None),
            "image/jpeg"
        );
        assert_eq!(normalize_mime("", &[], Some("a.png")), "image/png");
        assert_eq!(normalize_mime("image/webp", &[], None), "image/webp");
        assert_eq!(normalize_mime("", &[], None), "application/octet-stream");
        assert_eq!(normalize_mime("text/html", &[], None), "text/html");
    }
}
