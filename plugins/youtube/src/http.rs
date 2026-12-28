//! 纯 HTTP 的 YouTube 采集：频道列表（RSS）、元数据与字幕（player response）。
//!
//! 为什么需要它：`yt-dlp` 是 Python 可执行文件，桌面/移动客户端装不了。
//! YouTube 的公开端点其实够用：
//!
//! - **频道列表**：`/feeds/videos.xml?channel_id=…`（最新 15 条，含标题与发布时间）；
//! - **元数据/字幕**：`/watch?v=…` 页面里的 `ytInitialPlayerResponse` JSON，
//!   `videoDetails`（标题/时长）与 `captions.playerCaptionsTracklistRenderer`
//!   （字幕 baseUrl，含手动与 ASR 两类）。
//!
//! 已知边界（调用方据此决定是否回退 yt-dlp）：
//! - RSS 只覆盖「上传」，不区分 `/videos` 与 `/streams` 标签页，直播回放可能漏；
//! - RSS 没有时长/播放量，`min_duration` 粗筛在 HTTP 模式下不生效；
//! - 年龄限制/登录态视频可能拿不到 captionTracks（此时回退 yt-dlp + cookies）。

use anyhow::{Context, Result, bail};
use chrono::DateTime;
use quick_xml::Reader;
use quick_xml::events::Event;
use regex::Regex;
use serde_json::Value;

use crate::source::{TranscriptSegment, VideoEntry, VideoMeta, parse_vtt};

const USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/124.0 Safari/537.36";

/// HTTP 采集器；`base` 可注入（测试用本地固定页面快照）。
#[derive(Debug, Clone)]
pub struct YoutubeHttp {
    client: reqwest::Client,
    base: String,
}

impl Default for YoutubeHttp {
    fn default() -> Self {
        Self::new("https://www.youtube.com")
    }
}

impl YoutubeHttp {
    pub fn new(base: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .build()
            .unwrap_or_default();
        Self {
            client,
            base: base.into().trim_end_matches('/').to_owned(),
        }
    }

    /// 频道最新视频（RSS）。`channel_videos_url` 是插件配置里的频道地址
    /// （`https://www.youtube.com/@handle/videos` 或 `/channel/UC…`）。
    pub async fn list_videos(
        &self,
        channel_videos_url: &str,
        limit: u32,
    ) -> Result<Vec<VideoEntry>> {
        let channel_id = self.channel_id(channel_videos_url).await?;
        let feed_url = format!("{}/feeds/videos.xml?channel_id={channel_id}", self.base);
        let xml = self.get_text(&feed_url).await?;
        let mut entries = parse_feed(&xml)?;
        if entries.is_empty() {
            bail!("RSS 里没有视频（{channel_id}）");
        }
        entries.truncate(limit as usize);
        Ok(entries)
    }

    /// 单视频元数据：标题 / 时长 / 发布时间。
    pub async fn video_meta(&self, video_id: &str) -> Result<VideoMeta> {
        let html = self.watch_page(video_id).await?;
        let player = player_response(&html).context("watch 页面里没有 ytInitialPlayerResponse")?;
        let details = &player["videoDetails"];
        let title = details["title"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| video_id.to_owned());
        let duration_secs = details["lengthSeconds"]
            .as_str()
            .and_then(|value| value.parse::<u64>().ok())
            .or_else(|| details["lengthSeconds"].as_u64());
        let timestamp = player["microformat"]["playerMicroformatRenderer"]["publishDate"]
            .as_str()
            .and_then(rfc3339_to_unix)
            .or_else(|| {
                player["microformat"]["playerMicroformatRenderer"]["uploadDate"]
                    .as_str()
                    .and_then(rfc3339_to_unix)
            });
        Ok(VideoMeta {
            title,
            duration_secs,
            timestamp,
        })
    }

    /// 英文字幕（优先手动，其次 ASR）。失败时返回错误，由调用方回退 yt-dlp。
    pub async fn transcript(&self, video_id: &str) -> Result<Vec<TranscriptSegment>> {
        let html = self.watch_page(video_id).await?;
        let player = player_response(&html).context("watch 页面里没有 ytInitialPlayerResponse")?;
        let tracks = player["captions"]["playerCaptionsTracklistRenderer"]["captionTracks"]
            .as_array()
            .context("视频没有字幕轨道（可能需要登录/年龄验证）")?;
        let track = pick_english_track(tracks).context("没有英文字幕轨道")?;
        let base_url = track["baseUrl"].as_str().context("字幕轨道缺少 baseUrl")?;
        let separator = if base_url.contains('?') { '&' } else { '?' };
        let vtt_url = format!("{base_url}{separator}fmt=vtt");
        let raw = self.get_text(&vtt_url).await?;
        let segments = parse_vtt(&raw);
        if segments.is_empty() {
            bail!("字幕为空（{video_id}）");
        }
        Ok(segments)
    }

    /// 频道 ID：URL 里直接带的用正则；`@handle` 走频道页里的 `channelId`。
    pub async fn channel_id(&self, url: &str) -> Result<String> {
        if let Some(id) = channel_id_from_url(url) {
            return Ok(id);
        }
        let html = self.get_text(url).await?;
        channel_id_from_html(&html).context("频道页里找不到 channelId（可能是 @handle 改版）")
    }

    async fn watch_page(&self, video_id: &str) -> Result<String> {
        let url = format!("{}/watch?v={video_id}&hl=en&gl=US", self.base);
        self.get_text(&url).await
    }

    async fn get_text(&self, url: &str) -> Result<String> {
        let response = self
            .client
            .get(url)
            .send()
            .await
            .with_context(|| format!("请求 {url} 失败"))?;
        let status = response.status();
        if !status.is_success() {
            bail!("请求 {url} 返回 HTTP {status}");
        }
        response
            .text()
            .await
            .with_context(|| format!("读 {url} 响应失败"))
    }
}

fn rfc3339_to_unix(value: &str) -> Option<u64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|time| time.timestamp().max(0) as u64)
}

/// `https://www.youtube.com/channel/UCxxxx/videos` → `UCxxxx`。
pub fn channel_id_from_url(url: &str) -> Option<String> {
    let regex = Regex::new(r"/channel/(UC[A-Za-z0-9_-]{10,})").ok()?;
    regex
        .captures(url)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_owned())
}

/// 频道页 HTML 里的频道 ID（三种常见编码位置）。
pub fn channel_id_from_html(html: &str) -> Option<String> {
    let patterns = [
        r#""channelId":"(UC[A-Za-z0-9_-]{10,})""#,
        r#""externalId":"(UC[A-Za-z0-9_-]{10,})""#,
        r#"itemprop="identifier" content="(UC[A-Za-z0-9_-]{10,})""#,
    ];
    for pattern in patterns {
        let Ok(regex) = Regex::new(pattern) else {
            continue;
        };
        if let Some(id) = regex
            .captures(html)
            .and_then(|caps| caps.get(1))
            .map(|m| m.as_str().to_owned())
        {
            return Some(id);
        }
    }
    None
}

/// 从 `ytInitialPlayerResponse = {…};` 里取出 JSON。
///
/// 不能用正则直接截 `{…}`：JSON 里字符串可能含 `}`，视频标题里就见过。
/// 这里做一次花括号配平扫描（跳过字符串与转义）。
pub fn player_response(html: &str) -> Option<Value> {
    let marker = "ytInitialPlayerResponse";
    let start = html.find(marker)?;
    let rest = &html[start..];
    let open = rest.find('{')?;
    let json = balanced_json(&rest[open..])?;
    serde_json::from_str(json).ok()
}

fn balanced_json(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, byte) in bytes.iter().enumerate() {
        if in_string {
            if escaped {
                escaped = false;
            } else if *byte == b'\\' {
                escaped = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&text[..=index]);
                }
            }
            _ => {}
        }
    }
    None
}

/// 英文字幕轨道：手动（非 asr）优先，其次 ASR；语言按 `en` 前缀匹配。
pub fn pick_english_track(tracks: &[Value]) -> Option<&Value> {
    let english = |track: &Value| {
        track["languageCode"]
            .as_str()
            .is_some_and(|lang| lang == "en" || lang.starts_with("en-"))
    };
    let is_asr = |track: &Value| track["kind"].as_str() == Some("asr");
    tracks
        .iter()
        .find(|track| english(track) && !is_asr(track))
        .or_else(|| tracks.iter().find(|track| english(track) && is_asr(track)))
}

/// 解析 `feeds/videos.xml`（Atom）：id / 标题 / 发布时间。
pub fn parse_feed(xml: &str) -> Result<Vec<VideoEntry>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut entries = Vec::new();
    let mut current: Option<VideoEntry> = None;
    let mut in_entry = false;
    let mut text_buf = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                let name = event.name().into_inner().to_owned();
                if name.rsplit(':').next() == Some("entry") {
                    in_entry = true;
                    current = Some(VideoEntry {
                        id: String::new(),
                        title: String::new(),
                        duration_secs: None,
                        view_count: None,
                        timestamp: None,
                    });
                }
                text_buf.clear();
            }
            Ok(Event::Empty(_)) => {}
            Ok(Event::Text(text)) => {
                if in_entry {
                    text_buf.push_str(&unescaped(text));
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                if in_entry && let Some(entity) = entity_text(&reference.into_inner()) {
                    text_buf.push_str(entity);
                }
            }
            Ok(Event::End(event)) => {
                let name = event.name().into_inner().to_owned();
                if let Some(entry) = current.as_mut()
                    && in_entry
                {
                    // Atom 用命名空间前缀：`yt:videoId` → 按本地名匹配。
                    match name.rsplit(':').next().unwrap_or(&name) {
                        "videoId" => entry.id = text_buf.trim().to_owned(),
                        "title" => entry.title = text_buf.trim().to_owned(),
                        "published" => entry.timestamp = rfc3339_to_unix(text_buf.trim()),
                        _ => {}
                    }
                }
                if name == "entry" {
                    in_entry = false;
                    if let Some(entry) = current.take()
                        && !entry.id.is_empty()
                    {
                        if entry.title.is_empty() {
                            continue;
                        }
                        entries.push(entry);
                    }
                }
                text_buf.clear();
            }
            Ok(Event::Eof) => break,
            Err(error) => bail!("解析 RSS 失败：{error}"),
            _ => {}
        }
    }
    Ok(entries)
}

fn unescaped(text: quick_xml::events::BytesText<'_>) -> String {
    let raw = text.into_inner();
    quick_xml::escape::unescape(&raw)
        .map(|value| value.into_owned())
        .unwrap_or_else(|_| raw.into_owned())
}

fn entity_text(name: &str) -> Option<&'static str> {
    match name {
        "amp" => Some("&"),
        "lt" => Some("<"),
        "gt" => Some(">"),
        "quot" => Some("\""),
        "apos" => Some("'"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FEED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:yt="http://www.youtube.com/xml/schemas/2015">
  <title>Test Channel</title>
  <entry>
    <id>yt:video:abc123</id>
    <yt:videoId>abc123</yt:videoId>
    <title>Hello &amp; World</title>
    <published>2026-12-27T08:00:00+00:00</published>
  </entry>
  <entry>
    <id>yt:video:def456</id>
    <yt:videoId>def456</yt:videoId>
    <title>Second</title>
    <published>2026-12-26T08:00:00+00:00</published>
  </entry>
</feed>"#;

    #[test]
    fn parses_rss_entries_with_entities_and_time() {
        let entries = parse_feed(FEED).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "abc123");
        assert_eq!(entries[0].title, "Hello & World");
        assert!(entries[0].timestamp.unwrap() > entries[1].timestamp.unwrap());
    }

    #[test]
    fn extracts_channel_id_from_url_and_page() {
        assert_eq!(
            channel_id_from_url("https://www.youtube.com/channel/UC1234567890abc/videos")
                .as_deref(),
            Some("UC1234567890abc")
        );
        assert_eq!(
            channel_id_from_url("https://www.youtube.com/@handle/videos"),
            None
        );
        let html = r#"<script>window.x={"channelId":"UCabcdefghij123"};</script>"#;
        assert_eq!(
            channel_id_from_html(html).as_deref(),
            Some("UCabcdefghij123")
        );
    }

    #[test]
    fn player_response_survives_braces_inside_strings() {
        let html = r#"<script>var ytInitialPlayerResponse = {"videoDetails":{"title":"a } brace","lengthSeconds":"42"},"microformat":{"playerMicroformatRenderer":{"publishDate":"2026-12-27T00:00:00+00:00"}}};</script>"#;
        let player = player_response(html).unwrap();
        assert_eq!(player["videoDetails"]["title"], "a } brace");
        assert_eq!(player["videoDetails"]["lengthSeconds"], "42");
    }

    #[test]
    fn picks_manual_english_before_asr() {
        let tracks = serde_json::json!([
            {"languageCode":"es","baseUrl":"u1"},
            {"languageCode":"en","kind":"asr","baseUrl":"u2"},
            {"languageCode":"en","baseUrl":"u3"},
        ]);
        let track = pick_english_track(tracks.as_array().unwrap()).unwrap();
        assert_eq!(track["baseUrl"], "u3");
    }

    #[test]
    fn missing_player_response_is_none_not_panic() {
        assert!(player_response("<html>no player</html>").is_none());
    }
}
