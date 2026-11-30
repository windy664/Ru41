//! 自动刷课附属的集成测试：拿一个本地 mock sidecar 验证
//! 请求路径、请求体、响应解析（尤其是**缺字段/多字段**不能炸）与报告渲染。
//!
//! 真机形态：sidecar 是 `ru41-sidecar` 容器，`/status`、`/brush`、`/targets/refresh`
//! 都是 JSON；`/brush` 是同步的长任务（浏览器刷课）。

use axum::{Router, routing::get, routing::post};
use ru41_plugin_course_brush::{CourseBrushClient, CourseBrushSection};
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::Mutex;

/// mock sidecar：记录收到的请求体，按路径返回固定数据。
async fn mock_sidecar() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = seen.clone();

    // 每个 handler 各自持一份 recorder(闭包是 move 的, 不能共用同一个变量)
    let seen_status = recorder.clone();
    let seen_brush = recorder.clone();

    let app = Router::new()
        .route(
            "/status",
            get(move || {
                let recorder = seen_status.clone();
                async move {
                    recorder.lock().await.push(json!({"path": "/status"}));
                    axum::Json(json!({
                        "ok": true,
                        "busy": false,
                        "now_local": "2026-11-24 19:05:00",
                        "timezone": "UTC+08:00",
                        "due": true,
                        "due_reason": "还没刷过，今天该刷",
                        "daily_hour": 19,
                        "generated_at": "2026-11-23 16:02:28",
                        "targets_generated_at": "2026-11-22 20:35:49",
                        "courses": [
                            {"title": "程序设计基础", "engine": "aismart", "progress": 2,
                             "url": "https://example.invalid/a"},
                            {"title": "国家安全教育", "engine": "polymas", "progress": 60,
                             "url": "https://example.invalid/b"}
                        ],
                        "last_round": {
                            "generated_at": "2026-11-23 16:02:28",
                            "results": [
                                {"title": "course-home", "watched": 27, "failed": 0, "error": null}
                            ]
                        },
                        "report": {
                            "generated_at": "2026-11-23 20:34:50",
                            "login_ok": true,
                            "courses": 10,
                            "tasks": 17,
                            "content_ready": ["程序设计基础", "国家安全教育"]
                        }
                    }))
                }
            }),
        )
        .route(
            "/health",
            get(|| async { axum::Json(json!({"ok": true, "busy": false})) }),
        )
        .route(
            "/brush",
            post(move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorder = seen_brush.clone();
                async move {
                    recorder.lock().await.push(body.clone());
                    axum::Json(json!({
                        "ok": true,
                        "exit_code": 0,
                        "elapsed_secs": 1830,
                        "status": {
                            "ok": true,
                            "now_local": "2026-11-24 21:00:00",
                            "due": false,
                            "due_reason": "今天已经刷过一轮",
                            "courses": [],
                            "last_round": {
                                "generated_at": "2026-11-24 13:00:00",
                                "results": [
                                    {"title": "程序设计基础", "watched": 18, "failed": 0, "error": null}
                                ]
                            },
                            "report": {"content_ready": ["程序设计基础"]}
                        }
                    }))
                }
            }),
        )
        .route(
            "/targets/refresh",
            post(|| async { axum::Json(json!({"ok": true})) }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), seen)
}

fn section(base_url: &str) -> CourseBrushSection {
    CourseBrushSection {
        base_url: Some(base_url.to_owned()),
        timeout_secs: Some(5),
        brush_timeout_secs: Some(30),
        ..Default::default()
    }
}

#[tokio::test]
async fn status_parses_full_payload() {
    let (base, _seen) = mock_sidecar().await;
    let client = CourseBrushClient::new(&section(&base)).unwrap();
    let status = client.status().await.unwrap();

    assert!(status.due, "该刷的场合 due 要为 true");
    assert_eq!(status.due_reason.as_deref(), Some("还没刷过，今天该刷"));
    assert_eq!(status.courses.len(), 2);
    assert_eq!(status.courses[0].title.as_deref(), Some("程序设计基础"));
    assert_eq!(status.courses[1].engine.as_deref(), Some("polymas"));
    assert_eq!(status.last_round.results.len(), 1);
    assert_eq!(status.last_round.results[0].watched, Some(27));
    assert_eq!(status.report.content_ready.len(), 2);
    assert!(client.health().await.unwrap());
}

#[tokio::test]
async fn status_tolerates_missing_fields() {
    // sidecar 升级前后的字段差异不能让插件炸 —— 缺字段一律走默认值。
    let app = Router::new().route(
        "/status",
        get(|| async { axum::Json(json!({"ok": true, "due": false, "unknown_field": 42})) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = CourseBrushClient::new(&section(&format!("http://{addr}"))).unwrap();
    let status = client.status().await.unwrap();
    assert!(!status.due);
    assert!(status.courses.is_empty());
    assert!(status.report.content_ready.is_empty());
    assert!(status.last_round.results.is_empty());
}

#[tokio::test]
async fn brush_sends_budget_in_body() {
    let (base, seen) = mock_sidecar().await;
    let client = CourseBrushClient::new(&section(&base)).unwrap();
    let result = client.brush(120, 3).await.unwrap();

    assert!(result.ok);
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.elapsed_secs, Some(1830));

    let seen = seen.lock().await;
    let body = seen
        .iter()
        .find(|item| item.get("total_minutes").is_some())
        .expect("应该发过 /brush 请求体");
    assert_eq!(body["total_minutes"], json!(120));
    assert_eq!(body["max_courses"], json!(3));
}

#[tokio::test]
async fn config_defaults_and_overrides() {
    let default = CourseBrushSection::default();
    assert_eq!(default.base_url(), "http://ru41-sidecar:9100");
    assert_eq!(default.max_minutes(), 120);
    assert_eq!(default.max_courses(), 3);
    assert!(default.notify(), "默认该发通知");
    assert!(default.is_ready());

    let custom = CourseBrushSection {
        base_url: Some("http://example.invalid:9100/".to_owned()),
        max_minutes: Some(45),
        max_courses: Some(1),
        notify: Some(false),
        ..Default::default()
    };
    assert_eq!(
        custom.base_url(),
        "http://example.invalid:9100",
        "尾部斜杠要去掉"
    );
    assert_eq!(custom.max_minutes(), 45);
    assert_eq!(custom.max_courses(), 1);
    assert!(!custom.notify());
}

#[test]
fn config_rejects_unknown_keys() {
    // 配置写错字段要当场报错，别静默忽略（deny_unknown_fields）。
    let parsed: Result<CourseBrushSection, _> =
        toml::from_str("base_url = \"x\"\ntypo_field = 1\n");
    assert!(parsed.is_err(), "未知字段应当报错");
}

// ── 通知不失真（2026-11-30）────────────────────────────────────────────
//
// 用户看到的原话：
// ```text
// 智慧树刷课 · 2026-11-30 21:12:22
// • 结果：✅ 跑完一轮（耗时 0 分 0 秒）
// • 本轮：程序设计基础：看了/浏览了 0 项
// • 平台侧内容就绪：程序设计基础、…（5 门）
// ```
// 那一条里三个数字全是假的：耗时 0 秒（什么也没刷）、「本轮」是 11-28 的旧数据、
// 「内容就绪」被当成了「已学完」。而且当天同样的通知连发 3 条（21:07/21:12/22:12）。

/// 记录发出去的消息（含 msg_id —— 失败按天去重靠它）。
#[derive(Default)]
struct MockChannel {
    sent: std::sync::Mutex<Vec<(String, Option<String>, String)>>,
}

impl ru41::ports::channel::NotifyChannel for MockChannel {
    fn channel_id(&self) -> &str {
        "mock"
    }

    fn send<'a>(
        &'a self,
        target: &'a str,
        msg_id: Option<&'a str>,
        text: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send + 'a>> {
        let record = (
            target.to_owned(),
            msg_id.map(str::to_owned),
            text.to_owned(),
        );
        Box::pin(async move {
            self.sent.lock().unwrap().push(record);
            Ok(())
        })
    }
}

/// 可控的 mock sidecar：`/status` 与 `/brush` 的返回由测试决定。
async fn mock_sidecar_with(status: serde_json::Value, brush: serde_json::Value) -> String {
    let app = Router::new()
        .route(
            "/status",
            get(move || {
                let status = status.clone();
                async move { axum::Json(status) }
            }),
        )
        .route(
            "/brush",
            post(move || {
                let brush = brush.clone();
                async move { axum::Json(brush) }
            }),
        )
        .route(
            "/health",
            get(|| async { axum::Json(json!({"ok": true, "busy": false})) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// 刷课前的状态：今天该刷、还没刷过。
fn before_status(now: &str) -> serde_json::Value {
    json!({
        "ok": true,
        "busy": false,
        "now_local": now,
        "timezone": "Asia/Shanghai",
        "due": true,
        "due_reason": "还没刷过，今天该刷",
        "daily_hour": 19,
        "courses": [],
        "last_round": {},
        "report": {"content_ready": [], "course_states": []}
    })
}

/// 刷完后的状态（`/brush` 的响应里就带着）。
fn after_status(now: &str, last_round: serde_json::Value) -> serde_json::Value {
    json!({
        "ok": true,
        "busy": false,
        "now_local": now,
        "timezone": "Asia/Shanghai",
        "due": false,
        "due_reason": "今天已经刷过一轮",
        "daily_hour": 19,
        "courses": [],
        "last_round": last_round,
        "report": {"content_ready": [], "course_states": []}
    })
}

fn tracker(base: &str, channel: Arc<MockChannel>) -> ru41_plugin_course_brush::CourseBrushTracker {
    let client = CourseBrushClient::new(&section(base)).unwrap();
    let notifier: Arc<dyn ru41::ports::channel::NotifyChannel> = channel;
    ru41_plugin_course_brush::CourseBrushTracker::new(
        client,
        Some(notifier),
        "user:test".to_owned(),
        120,
        3,
        true,
        std::time::Duration::from_secs(3600),
    )
}

/// ⭐ 「今天没什么可刷」是日常状态 ⇒ **不通知**（配置里写明的规矩）。
///
/// 修之前: 每小时重跑一次、每次都通知一次 ⇒ 2026-11-30 当天连发 3 条一模一样的。
#[tokio::test]
async fn nothing_to_do_round_is_not_notified() {
    let after = after_status(
        "2026-11-30 19:05:30",
        json!({
            "generated_at": "2026-11-30 19:05:30",
            "round_date": "2026-11-30",
            "outcome": "nothing_to_do",
            "reason": "没有要刷的课(targets.json 里没有带引擎的条目)",
            "results": []
        }),
    );
    let base = mock_sidecar_with(
        before_status("2026-11-30 19:05:00"),
        json!({"ok": true, "exit_code": 0, "elapsed_secs": 0, "status": after}),
    )
    .await;
    let channel = Arc::new(MockChannel::default());
    let tracker = tracker(&base, channel.clone());
    let report = <_ as ru41::ingress::schedule::SimplePollJob>::poll(&tracker)
        .await
        .unwrap();

    assert_eq!(report["action"], json!("nothing_to_do"));
    assert_eq!(report["notified"], json!(false));
    assert!(
        channel.sent.lock().unwrap().is_empty(),
        "没什么可刷不该通知（那是噪音）"
    );
    // 报告里也要说清楚是「没什么可刷」，而不是「跑完一轮 + 看了 0 项」。
    let markdown = report["markdown"].as_str().unwrap();
    assert!(markdown.contains("没什么要刷"), "{markdown}");
    assert!(!markdown.contains("看了/浏览了 0 项"), "{markdown}");
}

/// ⭐ 真刷了 ⇒ 通知；且**视频数与文档数分开说**。
///
/// 修之前: sidecar 根本没把 `browsed` 暴露出来 ⇒ 一轮浏览了 7 份文档的课
/// 被渲染成「看了/浏览了 0 项」。
#[tokio::test]
async fn brushed_round_notifies_with_real_counts_and_course_states() {
    let mut after = after_status(
        "2026-11-30 19:35:00",
        json!({
            "generated_at": "2026-11-30 19:35:00",
            "round_date": "2026-11-30",
            "outcome": "brushed",
            "results": [
                {"title": "程序设计基础", "watched": 3, "browsed": 2, "failed": 0,
                 "progress_after": 100}
            ]
        }),
    );
    after["report"] = json!({
        "content_ready": ["程序设计基础"],
        "course_states": [
            {"title": "程序设计基础", "platform": "polymas", "progress": 100,
             "content_published": true},
            {"title": "网络空间安全导论", "platform": "polymas", "progress": 0,
             "content_published": false},
            {"title": "军事理论", "platform": "wenda", "progress": null,
             "content_published": null}
        ]
    });
    let base = mock_sidecar_with(
        before_status("2026-11-30 19:05:00"),
        json!({"ok": true, "exit_code": 0, "elapsed_secs": 1830, "status": after}),
    )
    .await;
    let channel = Arc::new(MockChannel::default());
    let tracker = tracker(&base, channel.clone());
    let report = <_ as ru41::ingress::schedule::SimplePollJob>::poll(&tracker)
        .await
        .unwrap();

    assert_eq!(report["action"], json!("brushed"));
    assert_eq!(report["notified"], json!(true));
    let sent = channel.sent.lock().unwrap();
    assert_eq!(sent.len(), 1, "真刷了要通知一次");
    let text = &sent[0].2;
    assert!(text.contains("本轮"), "{text}");
    assert!(text.contains("看了 3 个视频、浏览了 2 份文档"), "{text}");
    // 「全看完了吗」要能一眼看出来: 已学完 / 待学 / 内容未发布 / 读不到。
    assert!(text.contains("已学完：程序设计基础（100%）"), "{text}");
    assert!(text.contains("内容未发布：网络空间安全导论"), "{text}");
    assert!(text.contains("进度读不到"), "{text}");
    // 旧措辞「平台侧内容就绪」看着像「都学完了」—— 用户就是这么误会的。
    assert!(!text.contains("平台侧内容就绪"), "{text}");
}

/// ⭐ 陈旧的轮次**不能当成本轮**报出去。
///
/// 修之前: sidecar「没课可刷」时不写日志 ⇒ /status 返回 11-28 的旧结果
/// ⇒ 插件渲染成「本轮: 程序设计基础 看了 0 项」。
#[tokio::test]
async fn stale_round_is_not_reported_as_this_round() {
    let after = after_status(
        "2026-11-30 19:05:30",
        json!({
            "generated_at": "2026-11-28 20:38:14",
            "round_date": "2026-11-28",
            "outcome": "brushed",
            "results": [{"title": "程序设计基础", "watched": 0, "failed": 0}]
        }),
    );
    let base = mock_sidecar_with(
        before_status("2026-11-30 19:05:00"),
        json!({"ok": true, "exit_code": 0, "elapsed_secs": 0, "status": after}),
    )
    .await;
    let channel = Arc::new(MockChannel::default());
    let tracker = tracker(&base, channel.clone());
    let report = <_ as ru41::ingress::schedule::SimplePollJob>::poll(&tracker)
        .await
        .unwrap();

    assert!(
        channel.sent.lock().unwrap().is_empty(),
        "陈旧轮次不该当成「本轮」通知出去"
    );
    let markdown = report["markdown"].as_str().unwrap();
    assert!(markdown.contains("上一轮（11-28）"), "{markdown}");
    assert!(!markdown.contains("本轮"), "{markdown}");
}

/// ⭐ 出错了要通知（用户得知道），而且**同一天只提醒一次**
/// （登录坏了 ⇒ 每小时重试 ⇒ 不去重就是一串一模一样的报错）。
#[tokio::test]
async fn failed_round_notifies_with_reason_and_daily_id() {
    let after = after_status(
        "2026-11-30 19:05:30",
        json!({
            "generated_at": "2026-11-30 19:05:30",
            "round_date": "2026-11-30",
            "outcome": "failed",
            "reason": "刷课异常: cookies 失效",
            "results": []
        }),
    );
    let base = mock_sidecar_with(
        before_status("2026-11-30 19:05:00"),
        json!({"ok": true, "exit_code": 1, "elapsed_secs": 3, "status": after}),
    )
    .await;
    let channel = Arc::new(MockChannel::default());
    let tracker = tracker(&base, channel.clone());
    let report = <_ as ru41::ingress::schedule::SimplePollJob>::poll(&tracker)
        .await
        .unwrap();

    assert_eq!(report["action"], json!("failed"));
    assert_eq!(report["notified"], json!(true));
    let sent = channel.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].1.as_deref(),
        Some("course-brush:fail:2026-11-30"),
        "失败按天去重（同一 msg_id ⇒ 投递层只发一次）"
    );
    assert!(sent[0].2.contains("cookies 失效"), "{}", sent[0].2);
    assert!(sent[0].2.contains("❌"), "{}", sent[0].2);
}

/// 「今天不用刷」（sidecar 说 due=false）⇒ 出报告、不通知。
#[tokio::test]
async fn not_due_is_reported_without_notification() {
    let mut before = before_status("2026-11-30 20:05:00");
    before["due"] = json!(false);
    before["due_reason"] = json!("今天已经查过：没有要刷的课（11-30 19:05）");
    let base = mock_sidecar_with(
        before,
        json!({"ok": true, "exit_code": 0, "elapsed_secs": 0}),
    )
    .await;
    let channel = Arc::new(MockChannel::default());
    let tracker = tracker(&base, channel.clone());
    let report = <_ as ru41::ingress::schedule::SimplePollJob>::poll(&tracker)
        .await
        .unwrap();

    assert_eq!(report["action"], json!("skip"));
    assert!(channel.sent.lock().unwrap().is_empty());
}
