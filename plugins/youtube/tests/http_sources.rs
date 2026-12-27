//! 纯 HTTP 采集的端到端回归：用本地固定页面快照（不联网）跑通
//! 频道列表（RSS）→ 元数据（player response）→ 英文字幕（timedtext）。
//!
//! 快照故意做得「像真页面」：JSON 嵌在 HTML 里、标题含花括号与 `&`、
//! 字幕 baseUrl 带查询串——这些都是线上踩过的解析坑。

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ru41_plugin_youtube::source::YtDlpClient;

/// 极简固定响应服务器：按 `请求行里的 target` 前缀匹配。
struct FixtureServer {
    base: String,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FixtureServer {
    /// 先绑定端口拿到 base，再用 base 生成页面快照（字幕 baseUrl 要指向它）。
    fn start(build: impl FnOnce(&str) -> Vec<(&'static str, u16, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let routes = build(&base);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let routes: Vec<(String, u16, Vec<u8>)> = routes
            .into_iter()
            .map(|(path, status, body)| (path.to_owned(), status, body.into_bytes()))
            .collect();
        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let mut buf = [0u8; 4096];
                let read = stream.read(&mut buf).unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..read]).to_string();
                let target = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (status, body) = routes
                    .iter()
                    .find(|(path, _, _)| target.starts_with(path.as_str()))
                    .map(|(_, status, body)| (*status, body.as_slice()))
                    .unwrap_or((404, b"not found".as_slice()));
                let response = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        Self {
            base,
            stop,
            handle: Some(handle),
        }
    }

    fn base(&self) -> &str {
        &self.base
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 用一个连接唤醒 accept 循环，让线程退出。
        let _ = std::net::TcpStream::connect(self.base.trim_start_matches("http://"));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

const CHANNEL_HTML: &str = r#"<!doctype html><html><head><title>Test Channel</title></head>
<body><script>window.ytInitialData = {"metadata":{"channelMetadataRenderer":{"channelId":"UCfixture1234567"}}};</script></body></html>"#;

const WATCH_HTML: &str = r#"<!doctype html><html><head><title>Lesson</title></head><body>
<script>var ytInitialPlayerResponse = {"videoDetails":{"videoId":"vid-1","title":"Learn Rust {borrow} & lifetimes","lengthSeconds":"321"},
"microformat":{"playerMicroformatRenderer":{"publishDate":"2026-12-27T08:00:00+00:00","uploadDate":"2026-12-27T08:00:00+00:00"}},
"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
 {"baseUrl":"__BASE__/api/timedtext?v=vid-1&lang=es","languageCode":"es"},
 {"baseUrl":"__BASE__/api/timedtext?v=vid-1&lang=en&kind=asr","languageCode":"en","kind":"asr"},
 {"baseUrl":"__BASE__/api/timedtext?v=vid-1&lang=en","languageCode":"en"}
]}}};</script></body></html>"#;

const FEED_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom" xmlns:yt="http://www.youtube.com/xml/schemas/2015">
  <title>Test Channel</title>
  <entry>
    <id>yt:video:vid-1</id>
    <yt:videoId>vid-1</yt:videoId>
    <title>Learn Rust {borrow} &amp; lifetimes</title>
    <published>2026-12-27T08:00:00+00:00</published>
  </entry>
  <entry>
    <id>yt:video:vid-2</id>
    <yt:videoId>vid-2</yt:videoId>
    <title>Second lesson</title>
    <published>2026-12-26T08:00:00+00:00</published>
  </entry>
</feed>"#;

const VTT: &str = "WEBVTT\nKind: captions\nLanguage: en\n\n\
00:00:01.000 --> 00:00:03.000 align:start position:0%\n\
hello <00:00:01.500><c>world</c>\n\n\
00:00:04.000 --> 00:00:06.000\n\
second line\n";

#[tokio::test]
async fn http_list_meta_and_transcript_from_fixed_snapshots() {
    let server = FixtureServer::start(|base| {
        vec![
            ("/@chan/videos", 200, CHANNEL_HTML.to_owned()),
            ("/feeds/videos.xml", 200, FEED_XML.to_owned()),
            // 字幕 baseUrl 在快照里是占位符，换成服务器地址。
            ("/watch", 200, WATCH_HTML.replace("__BASE__", base)),
            ("/api/timedtext", 200, VTT.to_owned()),
        ]
    });
    let base = server.base().to_owned();
    let client = YtDlpClient::with_http_base("nonexistent-yt-dlp", None, None, base.clone());

    let videos = client
        .list_videos(&format!("{base}/@chan/videos"), 15)
        .await
        .expect("RSS 列表");
    assert_eq!(videos.len(), 2);
    assert_eq!(videos[0].id, "vid-1");
    assert_eq!(videos[0].title, "Learn Rust {borrow} & lifetimes");
    assert!(videos[0].timestamp.is_some());

    let meta = client.video_meta("vid-1").await.expect("元数据");
    assert_eq!(meta.title, "Learn Rust {borrow} & lifetimes");
    assert_eq!(meta.duration_secs, Some(321));
    assert!(meta.timestamp.is_some());

    let segments = client.transcript("vid-1").await.expect("字幕");
    let text: Vec<&str> = segments.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(text, ["hello world", "second line"]);
}

#[tokio::test]
async fn http_failure_falls_back_to_ytdlp_binary() {
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("yt-dlp");
    std::fs::write(
        &fake,
        "#!/bin/sh\nprintf 'vid-9\\x1ffrom yt-dlp\\x1f120\\x1f1000\\x1f1700000000\\n'\n",
    )
    .unwrap();
    let mut perms = std::fs::metadata(&fake).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake, perms).unwrap();
    }

    // HTTP 全部 503 ⇒ 必须回退到 yt-dlp。
    let server = FixtureServer::start(|_| vec![("/", 503, "unavailable".to_owned())]);
    let client = YtDlpClient::with_http_base(
        fake.to_string_lossy().to_string(),
        None,
        None,
        server.base().to_owned(),
    );
    let videos = client
        .list_videos(&format!("{}/@chan/videos", server.base()), 5)
        .await
        .expect("回退 yt-dlp");
    assert_eq!(videos.len(), 1);
    assert_eq!(videos[0].id, "vid-9");
    assert_eq!(videos[0].title, "from yt-dlp");
    assert_eq!(videos[0].duration_secs, Some(120));
}

/// 线上冒烟（默认忽略）：真实频道 + 真实 watch 页 + 真实字幕。
/// 运行：`cargo test --test http_sources -- --ignored live_youtube`
#[tokio::test]
#[ignore = "需要外网，CI 不跑"]
async fn live_youtube_http_smoke() {
    let client = YtDlpClient::with_http_base(
        "yt-dlp-not-installed",
        None,
        None,
        "https://www.youtube.com",
    );
    let videos = client
        .list_videos(
            "https://www.youtube.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw/videos",
            5,
        )
        .await
        .expect("真实频道 RSS");
    assert!(!videos.is_empty(), "频道应至少返回一条视频");

    let mut checked_meta = 0;
    let mut checked_transcript = 0;
    for video in videos.iter().take(5) {
        if let Ok(meta) = client.video_meta(&video.id).await {
            assert!(!meta.title.is_empty());
            checked_meta += 1;
        }
        if let Ok(segments) = client.transcript(&video.id).await {
            assert!(!segments.is_empty());
            checked_transcript += 1;
        }
    }
    println!(
        "live: list={} meta={} transcript={}",
        videos.len(),
        checked_meta,
        checked_transcript
    );
    assert!(checked_meta > 0, "至少一个视频要能拿到元数据");
    // 字幕是 best-effort：数据中心 IP 常被 YouTube 风控（timedtext 返回空），
    // 此时插件按设计回退 yt-dlp。解析/流程由固定快照用例保证。
    assert!(checked_transcript <= videos.len());
}
