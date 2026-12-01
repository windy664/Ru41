//! lecture 插件集成测试：handler 拦截判定、下载入队、课程匹配。

use chrono::TimeZone;
use ru41::{
    adapters::database::sqlite::SqliteTaskStore,
    app::schedule::ScheduleService,
    domain::{schedule::EventInput, schedule::EventRecurrence, todo::TodoOptions},
    ports::channel::{MediaKind, MediaRef},
    ports::commands::{CommandContext, CommandHandler},
    ports::storage::TaskStore,
};
use ru41_plugin_lecture::{
    LectureConfig, LectureHandler, LectureSection, LectureWorker, plan_note,
};
use std::{
    future::Future,
    io::{BufRead, Write},
    net::TcpListener,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

fn config(workspace: PathBuf) -> LectureConfig {
    let mut cfg = LectureSection {
        api_key: Some("test-key".into()),
        ..Default::default()
    }
    .resolved()
    .unwrap();
    // workspace 字段公开；resolved 的默认值 /data/lecture 只能在测试里直改。
    cfg.workspace = workspace;
    cfg
}

fn ctx<'a>(
    store: &'a Arc<dyn TaskStore>,
    attachments: &'a [MediaRef],
    target: &'a str,
    author: &'a str,
    msg_id: &'a str,
    is_c2c: bool,
) -> CommandContext<'a> {
    CommandContext {
        store,
        bind_secret: Some("s3cret"),
        target,
        msg_id,
        author_openid: author,
        is_c2c,
        reply_channel: "qq",
        image_url: None,
        attachments,
    }
}

fn bind(store: &Arc<dyn TaskStore>) {
    ru41::app::identity::IdentityService::new(store.clone())
        .bind("qq", "U1", "s3cret", "s3cret", 0)
        .unwrap();
}

/// 本地 mock 文件服务器：任何 GET 返回固定字节。
fn mock_file_server(payload: &'static [u8]) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            // 只读请求行就回包；读满请求体会等不到对端关写半边而卡死。
            let mut line = String::new();
            let _ = std::io::BufReader::new(&stream).read_line(&mut line);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(payload).unwrap();
        }
    });
    format!("http://{addr}/lec.m4a")
}

const AUDIO: &[u8] = b"fake-m4a-bytes";

/// 慢速 mock 文件服务器：先睡 delay 再回包（模拟几十 MB 的慢下载）。
fn slow_file_server(payload: &'static [u8], delay: Duration) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut line = String::new();
            let _ = std::io::BufReader::new(&mut stream).read_line(&mut line);
            std::thread::sleep(delay);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(payload).unwrap();
        }
    });
    format!("http://{addr}/lec.m4a")
}

/// 等后台下载把待办翻成目标状态（下载在插件自己的 runtime 上跑，异步）。
fn wait_for_status(
    store: &Arc<dyn TaskStore>,
    msg_id: &str,
    want: &str,
    timeout: Duration,
) -> Option<ru41_plugin_lecture::pending::PendingItem> {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if let Some(doc) = store.document("lecture.pending", msg_id).unwrap()
            && let Ok(item) = ru41_plugin_lecture::pending::PendingItem::from_document(&doc)
            && item.status == want
        {
            return Some(item);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

fn audio_attachment(url: &str) -> Vec<MediaRef> {
    vec![MediaRef {
        kind: MediaKind::File,
        source: url.to_owned(),
        filename: Some("高数 03-12.m4a".into()),
        auth: None,
    }]
}

fn worker(store: Arc<dyn TaskStore>, tmp: &tempfile::TempDir) -> LectureWorker {
    LectureWorker::new(
        store.clone(),
        TodoOptions::default(),
        config(tmp.path().to_path_buf()),
    )
}

/// 往待办队列里塞一条记录（测试直接构造，不走 handler）。
fn pending_doc(store: &Arc<dyn TaskStore>, msg_id: &str, received_at: i64, status: &str) {
    let item = ru41_plugin_lecture::pending::PendingItem {
        file: format!("/tmp/{msg_id}.mp3"),
        filename: format!("{msg_id}.mp3"),
        size: 1,
        channel: "qq".into(),
        target: "u".into(),
        msg_id: msg_id.into(),
        received_at,
        status: status.into(),
        error: None,
        course: None,
        transcript: None,
    };
    store
        .put_document(
            "lecture.pending",
            msg_id,
            None,
            &serde_json::to_value(&item).unwrap(),
        )
        .unwrap();
}

/// 队列按**收到时间**排队：文档 id 是 QQ 的随机 msg_id，id 序毫无意义
/// （生产库里实测 id 序与时间序完全对不上），必须按 received_at 先到先转。
#[test]
fn queue_is_ordered_by_received_at_not_document_id() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let t0 = 1761891600;
    // id 字典序："aaa-late" 更靠前，但它收到得更晚。
    pending_doc(&store, "aaa-late", t0 + 600, "pending");
    pending_doc(&store, "zzz-early", t0, "pending");
    let (_, item) = ru41_plugin_lecture::pending::oldest_unfinished(store.as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(item.msg_id, "zzz-early", "先转早收到的那条");
}

/// done 的待办记录永远不删（存储接口没有 delete），历史记录会把固定窗口占满。
/// 排在窗口外的未完成项必须还能被找到，否则队列静默饿死（不报错也不转写）。
#[test]
fn pending_beyond_scan_window_is_not_starved() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let t0 = 1761891600;
    for i in 0..250 {
        pending_doc(&store, &format!("done-{i:04}"), t0 - 100_000, "done");
    }
    // 真正待转的那条 id 字典序最大，落在首个窗口之外。
    pending_doc(&store, "zzz-waiting", t0, "pending");
    let (_, item) = ru41_plugin_lecture::pending::oldest_unfinished(store.as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(item.msg_id, "zzz-waiting", "窗口外的待办不能被饿死");
}

/// 队列位置回执的「前面还有几节」：只数别的未完成项。
#[test]
fn ahead_count_counts_only_other_unfinished_items() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let t0 = 1761891600;
    pending_doc(&store, "m1", t0, "pending");
    pending_doc(&store, "m2", t0 + 60, "pending");
    pending_doc(&store, "m3", t0 + 120, "done");
    pending_doc(&store, "m4", t0 + 180, "failed");
    let ahead = ru41_plugin_lecture::pending::unfinished_count(store.as_ref(), "m1").unwrap();
    assert_eq!(ahead, 1, "只数未完成的别人");
}

/// 转写产出后不能把整个会话目录删掉：2026-11-09 丢过一节网络空间安全导论的
/// 转写（连原始录音一起没了，笔记只能写「待补」）。切片立刻删（磁盘大头），
/// 原始音频按保留期留，转写文本留着。
#[test]
fn cleanup_keeps_transcript_and_audio_until_retention() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let worker = worker(store, &tmp);

    let work = tmp.path().join("m1");
    std::fs::create_dir_all(work.join("slices")).unwrap();
    std::fs::create_dir_all(work.join("raw")).unwrap();
    std::fs::write(work.join("slices").join("a.mp3"), b"x").unwrap();
    std::fs::write(work.join("raw").join("a.mp3"), b"x").unwrap();
    std::fs::write(work.join("transcript.md"), "老师讲了导数").unwrap();

    let item = ru41_plugin_lecture::pending::PendingItem {
        file: String::new(),
        filename: "a.mp3".into(),
        size: 1,
        channel: "qq".into(),
        target: "u".into(),
        msg_id: "m1".into(),
        received_at: ru41::util::now(),
        status: "done".into(),
        error: None,
        course: None,
        transcript: Some("老师讲了导数".into()),
    };

    // 刚转写完：切片删掉（磁盘大头），原始音频与转写文本都留着。
    worker.cleanup_workspace(&work, &item, ru41::util::now());
    assert!(!work.join("slices").exists(), "切片应立即删除");
    assert!(work.join("raw").exists(), "原始音频应按保留期留着");
    assert!(work.join("transcript.md").exists(), "转写文件应留着");

    // 过保留期（默认 7 天）：原始音频也删，转写文本仍在。
    let mut aged = item.clone();
    aged.received_at = ru41::util::now() - 8 * 86_400;
    worker.cleanup_workspace(&work, &aged, ru41::util::now());
    assert!(!work.join("raw").exists(), "过保留期应删除原始音频");
    assert!(work.join("transcript.md").exists(), "转写文件应留着");
}

#[test]
fn non_audio_attachments_are_not_intercepted() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let handler = LectureHandler::new(config(tmp.path().to_path_buf()), TodoOptions::default());
    let atts = vec![MediaRef::new(MediaKind::File, "https://x/doc.pdf")];
    let cx = ctx(&store, &atts, "user:U1", "U1", "m1", true);
    let reply = tokio_bridge_block(async { handler.handle_message("", &cx).await.unwrap() });
    assert!(reply.is_none());
}

/// 在同步测试线程里跑 async fn：plugin 侧不能自带 runtime，
/// 测试同样只在 block_on 语义下验证（宿主 dispatch 已在 block_in_place）。
fn tokio_bridge_block<F: Future>(f: F) -> F::Output {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(f)
}

#[test]
fn unbound_or_group_is_deflected() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let handler = LectureHandler::new(config(tmp.path().to_path_buf()), TodoOptions::default());
    let atts = audio_attachment("https://x/lec.m4a");
    // 未绑定单聊：提示绑定。
    let cx = ctx(&store, &atts, "user:U1", "U1", "m1", true);
    let reply = tokio_bridge_block(async { handler.handle_message("", &cx).await.unwrap() });
    assert!(reply.unwrap().text.contains("绑定"));
    // 已绑定群聊：提示单聊。
    bind(&store);
    let cx = ctx(&store, &atts, "group:G1", "U1", "m2", false);
    let reply = tokio_bridge_block(async { handler.handle_message("", &cx).await.unwrap() });
    assert!(reply.unwrap().text.contains("单聊"));
}

#[test]
fn audio_file_is_downloaded_and_queued() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let handler = LectureHandler::new(config(tmp.path().to_path_buf()), TodoOptions::default());
    let url = mock_file_server(AUDIO);
    let atts = audio_attachment(&url);
    bind(&store);
    let cx = ctx(&store, &atts, "user:U1", "U1", "m-audio", true);
    let reply = tokio_bridge_block(async { handler.handle_message("", &cx).await.unwrap() });
    let text = reply.unwrap().text;
    // 2026-11-13 起只去掉「《xxx.mp3》（xx.x MB），分段识别中（每段约 5 分钟）」那句，
    // 其余照旧：课程名 + 要做什么 + 队列。
    assert!(text.contains("这节课已结束"), "{text}");
    assert!(text.contains("课表里没对上"), "{text}");
    assert!(!text.contains("MB"), "{text}");
    // 下载在后台跑：等它把待办从 downloading 翻成 pending。
    let item = wait_for_status(&store, "m-audio", "pending", Duration::from_secs(10))
        .expect("后台下载应把待办翻成 pending");
    assert_eq!(
        PathBuf::from(&item.file).file_name().unwrap(),
        "高数 03-12.m4a"
    );
    assert_eq!(std::fs::read(&item.file).unwrap(), AUDIO);
    assert_eq!(item.size, AUDIO.len() as u64);
    // 重复投递（同 msg_id）不覆盖文档，也不重复下载。
    let cx = ctx(&store, &atts, "user:U1", "U1", "m-audio", true);
    tokio_bridge_block(async { handler.handle_message("", &cx).await.unwrap() });
    assert_eq!(store.documents("lecture.pending", 10).unwrap().len(), 1);
}

/// 回执不能等下载：2026-11-16 实测，70MB 的录音同步下载要 9 分钟，
/// 把 QQ 入站线程堵到心跳停摆掉线（断线窗口里用户发的下一条录音直接丢）。
/// 现在入站只登记 + 回执，下载在后台跑。
#[test]
fn receipt_does_not_wait_for_the_download() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let handler = LectureHandler::new(config(tmp.path().to_path_buf()), TodoOptions::default());
    // 服务器睡 3 秒才回包——模拟慢下载。
    let url = slow_file_server(AUDIO, Duration::from_secs(3));
    let atts = audio_attachment(&url);
    bind(&store);
    let cx = ctx(&store, &atts, "user:U1", "U1", "m-slow", true);
    let started = std::time::Instant::now();
    let reply = tokio_bridge_block(async { handler.handle_message("", &cx).await.unwrap() });
    let elapsed = started.elapsed();
    let text = reply.unwrap().text;
    assert!(text.contains("正在下载并转写"), "{text}");
    assert!(
        elapsed < Duration::from_secs(2),
        "回执不该等下载：实际耗时 {elapsed:?}"
    );
    // 下载仍在后台跑，状态是 downloading。
    let doc = store
        .document("lecture.pending", "m-slow")
        .unwrap()
        .unwrap();
    let item = ru41_plugin_lecture::pending::PendingItem::from_document(&doc).unwrap();
    assert_eq!(item.status, "downloading");
    // 后台下载完成后翻成 pending，文件落盘。
    let done = wait_for_status(&store, "m-slow", "pending", Duration::from_secs(20))
        .expect("后台下载应把待办翻成 pending");
    assert_eq!(std::fs::read(&done.file).unwrap(), AUDIO);
}

/// 回执全文快照：整条消息逐字断言，不只看 contains。
///
/// 模板改版时（如 2026-11-13 去掉「分段识别中」那句）靠这个用例锁住
/// 「用户到底会看到什么」——含标题行、空行、队列行，一字不差。
#[test]
fn receipt_text_is_exact() {
    // ① 课表对得上：点名课程
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let t0 = 1761891600; // 2026-10-31 10:00 +08:00
    ScheduleService::new(store.clone(), TodoOptions::default())
        .add(
            EventInput {
                title: "高等数学".into(),
                starts_at: t0,
                ends_at: t0 + 5400,
                location: Some("C301".into()),
                recurrence: EventRecurrence::None,
                source: None,
            },
            t0 - 3600,
        )
        .unwrap();
    let url = mock_file_server(AUDIO);
    let local = chrono::Local.timestamp_opt(t0 + 600, 0).single().unwrap();
    let filename = format!(
        "{}年{}月{}日 {}点{}分.m4a",
        local.format("%Y"),
        local.format("%m"),
        local.format("%d"),
        local.format("%H"),
        local.format("%M")
    );
    let atts = vec![MediaRef {
        kind: MediaKind::File,
        source: url,
        filename: Some(filename),
        auth: None,
    }];
    bind(&store);
    let handler = LectureHandler::new(config(tmp.path().to_path_buf()), TodoOptions::default());
    let cx = ctx(&store, &atts, "user:U1", "U1", "m-exact", true);
    let reply = tokio_bridge_block(async { handler.handle_message("", &cx).await.unwrap() });
    let matched = reply.unwrap().text;
    assert_eq!(
        matched,
        "## 高等数学 这节课已结束\n\n\
         正在下载并转写这节录音，完成后整理成课堂笔记、写进 Vault 并通知你。\n\
         - 队列：就这一节，不用等"
    );

    // ② 课表对不上：说清楚先放收件箱
    let tmp2 = tempfile::tempdir().unwrap();
    let store2: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp2.path().join("state.db")).unwrap());
    let url2 = mock_file_server(AUDIO);
    let atts2 = audio_attachment(&url2);
    bind(&store2);
    let handler2 = LectureHandler::new(config(tmp2.path().to_path_buf()), TodoOptions::default());
    let cx2 = ctx(&store2, &atts2, "user:U1", "U1", "m-exact2", true);
    let reply2 = tokio_bridge_block(async { handler2.handle_message("", &cx2).await.unwrap() });
    let unmatched = reply2.unwrap().text;
    assert_eq!(
        unmatched,
        "## 这节课已结束\n\n\
         正在下载并转写这节录音；课表里没对上这节课的时间，笔记先放收件箱，等你确认归到哪门课。\n\
         - 队列：就这一节，不用等"
    );

    // 供人眼核对：这两条就是 QQ 里实际收到的样子
    println!("\n===== 回执全文（课表对得上）=====\n{matched}\n");
    println!("===== 回执全文（课表对不上）=====\n{unmatched}\n");
}

/// 回执点名课程（2026-11-13 起只去掉「分段识别中」那句，点名课程照旧）。
/// 课程匹配本身由 worker 侧负责并有直接测试（course_matching_by_interval_only）。
#[test]
fn receipt_names_the_matched_course() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let t0 = 1761891600; // 2026-10-31 10:00 +08:00
    ScheduleService::new(store.clone(), TodoOptions::default())
        .add(
            EventInput {
                title: "高等数学".into(),
                starts_at: t0,
                ends_at: t0 + 5400,
                location: Some("C301".into()),
                recurrence: EventRecurrence::None,
                source: None,
            },
            t0 - 3600,
        )
        .unwrap();
    let url = mock_file_server(AUDIO);
    // 文件名带上课时刻（与课表区间重合）→ 回执直接点名课程。
    let local = chrono::Local.timestamp_opt(t0 + 600, 0).single().unwrap();
    let filename = format!(
        "{}年{}月{}日 {}点{}分.m4a",
        local.format("%Y"),
        local.format("%m"),
        local.format("%d"),
        local.format("%H"),
        local.format("%M")
    );
    let atts = vec![MediaRef {
        kind: MediaKind::File,
        source: url,
        filename: Some(filename),
        auth: None,
    }];
    bind(&store);
    let handler = LectureHandler::new(config(tmp.path().to_path_buf()), TodoOptions::default());
    let cx = ctx(&store, &atts, "user:U1", "U1", "m-course", true);
    let reply = tokio_bridge_block(async { handler.handle_message("", &cx).await.unwrap() });
    let text = reply.unwrap().text;
    assert!(text.contains("高等数学 这节课已结束"), "{text}");
    assert!(text.contains("正在下载并转写"), "{text}");
    assert!(!text.contains("分段识别中"), "{text}");
}

#[test]
fn course_matching_by_interval_only() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let w = worker(store.clone(), &tmp);
    let t0 = 1761891600; // 2026-10-31 10:00 +08:00
    ScheduleService::new(store.clone(), TodoOptions::default())
        .add(
            EventInput {
                title: "高等数学".into(),
                starts_at: t0,
                ends_at: t0 + 5400,
                location: Some("C301".into()),
                recurrence: EventRecurrence::None,
                source: None,
            },
            t0 - 3600,
        )
        .unwrap();
    // 上课中录音 → 该课。
    assert_eq!(w.course_at(t0 + 600), "高等数学");
    // 开课前 5 分钟起录 → 容差内，仍算该课。
    assert_eq!(w.course_at(t0 - 300), "高等数学");
    // 下课后不再就近猜课（猜错课比留兜底更伤归档）。
    assert_eq!(w.course_at(t0 + 5400 + 300), "课堂录音");
    // 窗口外 → fallback。
    assert_eq!(w.course_at(t0 + 5 * 3600), "课堂录音");
    // 日程为空 → fallback。
    let tmp2 = tempfile::tempdir().unwrap();
    let store2 = Arc::new(SqliteTaskStore::open(&tmp2.path().join("state.db")).unwrap());
    assert_eq!(worker(store2, &tmp2).course_at(t0), "课堂录音");
}

#[test]
fn note_target_is_absolute_and_falls_back_to_inbox() {
    let tmp = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&tmp.path().join("state.db")).unwrap());
    let w = worker(store, &tmp);
    // 认得出课程、目录已解析：绝对路径里带真实目录名。
    let target = w.note_target(
        "思想道德与法治",
        "2026-11-05",
        Some(std::path::Path::new("2026-Fall-大一上/思想道德与法治")),
    );
    assert!(target.starts_with("/vault/"), "{target}");
    assert!(target.contains("01-Courses-课程"), "{target}");
    assert!(target.ends_with("课堂笔记.md"), "{target}");
    assert!(target.contains("2026-Fall-大一上"), "{target}");
    // 目录没解析出来：留占位符，agent 自己找。
    let target = w.note_target("思想道德与法治", "2026-11-05", None);
    assert!(target.contains("<课程目录>"), "{target}");
    // 认不出课程：落收件箱，不硬造课程目录。
    let target = w.note_target("课堂录音", "2026-11-05", None);
    assert_eq!(
        target,
        "/vault/00-Inbox-收件箱/待归类-课堂笔记-2026-11-05.md"
    );
}

/// 造一个 Vault：课程根 + 学期目录 + 对照表 + 课程目录。
fn vault_fixture(root: &std::path::Path) {
    let semester = root.join("01-Courses-课程").join("2026-Fall-大一上");
    std::fs::create_dir_all(semester.join("程序设计基础")).unwrap();
    std::fs::write(
        semester.join("课程总览.md"),
        "# 课程总览\n\n\
         | 课程目录 | 课表课程 | 课程号 | 教师 | 上课时间 | 周次 |\n\
         | --- | --- | --- | --- | --- | --- |\n\
         | [程序设计基础](程序设计基础/课程索引.md) | 程序设计基础 | NN1021 | 丘宏俊 | 周五 | 10-18周 |\n",
    )
    .unwrap();
}

/// 入队前解析课程目录 ⇒ 落点与提示词里都是**真实绝对路径**，不再有占位符。
///
/// 为什么要在入队前解析：让 agent 自己去 ls/grep 找目录要多花 2~4 轮工具调用。
/// 2026-11-30 晚实测：备用模型那条路径比主模型多跑 4 轮、总耗时超过
/// 300 秒预算 ⇒ 任务被判超时失败（连烧 3 次重试预算）。
#[test]
fn plan_resolves_the_real_course_directory_before_enqueue() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    vault_fixture(&vault);

    let mut cfg = config(tmp.path().join("work"));
    cfg.vault_root = vault.to_string_lossy().into_owned();
    let plan = plan_note(&cfg, "程序设计基础", "2026-11-30");

    // 落点是真实绝对路径：没有占位符。
    assert!(!plan.note_path.contains("<课程目录>"), "{}", plan.note_path);
    assert!(
        plan.note_path
            .ends_with("2026-Fall-大一上/程序设计基础/课堂笔记.md"),
        "{}",
        plan.note_path
    );
    // 提示词里直接给出目录：agent 不用再找、也不用再读课程总览。
    assert!(
        plan.course_line.contains("2026-Fall-大一上/程序设计基础"),
        "{}",
        plan.course_line
    );
    assert!(
        !plan.course_line.contains("课程总览.md"),
        "{}",
        plan.course_line
    );
}

/// 解析不出目录时**不猜**：留占位符 + 保留让 agent 自己找的引导。
/// 猜错目录比多跑两轮工具调用更伤。
#[test]
fn plan_keeps_the_placeholder_when_the_directory_cannot_be_resolved() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();
    vault_fixture(&vault);

    let mut cfg = config(tmp.path().join("work"));
    cfg.vault_root = vault.to_string_lossy().into_owned();
    let plan = plan_note(&cfg, "查无此课", "2026-11-30");

    assert!(plan.note_path.contains("<课程目录>"), "{}", plan.note_path);
    assert!(
        plan.course_line.contains("课程总览.md"),
        "{}",
        plan.course_line
    );
}

/// 课程认不出来（fallback）⇒ 落收件箱，不硬造课程目录。
#[test]
fn plan_falls_back_to_the_inbox_for_unknown_courses() {
    let tmp = tempfile::tempdir().unwrap();
    let vault = tmp.path().join("vault");
    std::fs::create_dir_all(&vault).unwrap();

    let mut cfg = config(tmp.path().join("work"));
    cfg.vault_root = vault.to_string_lossy().into_owned();
    let plan = plan_note(&cfg, "课堂录音", "2026-11-30");

    assert_eq!(
        plan.note_path,
        format!(
            "{}/00-Inbox-收件箱/待归类-课堂笔记-2026-11-30.md",
            vault.to_string_lossy()
        )
    );
    assert!(!plan.note_path.contains("<课程目录>"), "{}", plan.note_path);
}
