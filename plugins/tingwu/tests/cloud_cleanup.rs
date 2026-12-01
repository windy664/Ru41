//! 判据：转写成功后**云端这次的任务被删掉了**，而且**只删本次那一个**。
//!
//! 背景（2026-11-30 用户要求「转写完后删除垃圾在平台上的」）：
//! 每次听悟转写都会在云端留下一个任务 + 原始音频（课堂录音几十 MB）。
//! 攒着既占账号存储，列表里也全是「垃圾」—— 转写稿已经落库了，云端那份没用。
//!
//! ⚠️ 三条纪律，判据要逐条钉住：
//!   1. **只删本次上传的那一个 trans_id** —— 账号里还有用户自己的资料
//!      （阿里云盘导入的 `aliyun-drive-…`、网页版会议记录 `meeting#…`），一律不碰；
//!   2. **删不掉不算转写失败** —— 稿子已经拿到了，只是平台上多留一份；
//!   3. 关掉开关就**一个字节都不删**。
//!
//! 判据站在**生产那一侧**：起一个假听悟服务器（axum），让插件自己的客户端
//! 走完整条链路（上传 → 转写 → 取稿 → delTrans），断言服务器**真的收到**了
//! delTrans，且 transIds 里**只有本次的 id**。
//!
//! ⚠️ 假服务器踩过的坑（判据自己会错，写下来免得重犯）：
//!   - 听悟的 `action` 在 **JSON body** 里（query 是 `?generatePutLink&c=web`）——
//!     从 query 取 action 会永远取不到；
//!   - 客户端会真的 **PUT 一次** putLink ⇒ putLink 必须指向一个能收 PUT 的地址。
//!
//! 跑法：
//!     cargo test --manifest-path plugins/tingwu/Cargo.toml --features plugin-entry

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    routing::{post, put},
};
use ru41_plugin_tingwu::client::{CloudCleanup, TingwuClient};
use ru41_plugin_tingwu::config::TingwuSection;
use serde_json::{Value, json};

/// 假听悟服务器记下来的东西。
#[derive(Default)]
struct Recorded {
    /// 收到的 delTrans 请求体。
    deletes: Vec<Value>,
    /// 假服务器自己的基址（客户端要往这儿 PUT）。
    base: Option<String>,
    /// delTrans 是否一律报错。
    fail_delete: bool,
    /// getTransList 返回的任务行（云端已有的任务）。
    list_rows: Vec<Value>,
    /// getTransList 是否一律报错。
    fail_list: bool,
}

type Shared = Arc<Mutex<Recorded>>;

/// 从请求里取 action：**body 优先**（听悟的真实位置），query 兜底。
fn action_of(parsed: &Value, uri: &axum::http::Uri) -> String {
    parsed
        .get("action")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            uri.query()
                .and_then(|q| {
                    q.split('&')
                        .find_map(|pair| pair.strip_prefix("action=").map(str::to_owned))
                })
                .unwrap_or_default()
        })
}

/// 假听悟：把网页版的 action 复刻一遍（字段名照 client.rs 的用法）。
async fn fake_tingwu(
    State(state): State<Shared>,
    uri: axum::http::Uri,
    body: String,
) -> (StatusCode, axum::Json<Value>) {
    let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let action = action_of(&parsed, &uri);
    match action.as_str() {
        "generatePutLink" => {
            let base = state.lock().unwrap().base.clone().unwrap_or_default();
            (
                StatusCode::OK,
                axum::Json(json!({
                    "code": "0",
                    "data": {
                        // 客户端会真的 PUT 一次 ⇒ 必须指向能收 PUT 的地址。
                        "putLink": format!("{base}/put"),
                        "getLink": format!("{base}/get"),
                        "transId": "trans-mock-001",
                    }
                })),
            )
        }
        "syncPutLink" => (StatusCode::OK, axum::Json(json!({"code": "0"}))),
        "getTransList" => {
            let (rows, fail) = {
                let guard = state.lock().unwrap();
                (guard.list_rows.clone(), guard.fail_list)
            };
            if fail {
                return (
                    StatusCode::OK,
                    axum::Json(json!({"code": "500", "message": "列不出来"})),
                );
            }
            (
                StatusCode::OK,
                axum::Json(json!({"code": "0", "data": rows})),
            )
        }
        "getTransStatus" => (
            StatusCode::OK,
            axum::Json(json!({
                "code": "0",
                "data": [{"transId": "trans-mock-001", "status": 0, "statusMsg": "完成"}]
            })),
        ),
        "delTrans" => {
            let fail = {
                let mut guard = state.lock().unwrap();
                guard.deletes.push(parsed.clone());
                guard.fail_delete
            };
            if fail {
                return (
                    StatusCode::OK,
                    axum::Json(json!({"code": "500", "message": "删不掉"})),
                );
            }
            (StatusCode::OK, axum::Json(json!({"code": "0"})))
        }
        _ => (StatusCode::OK, axum::Json(json!({"code": "0"}))),
    }
}

/// 客户端上传时 PUT 到这里（收下就行）。
async fn fake_put(body: Bytes) -> StatusCode {
    let _ = body.len();
    StatusCode::OK
}

/// 假听悟的「取逐字稿」端点（不在 /api/trans/request 下面，单独一个路由）。
async fn fake_result() -> axum::Json<Value> {
    let raw =
        json!({"pg":[{"pi":1,"sc":[{"bt":0,"et":1000,"id":"1","si":"1","tc":"老师讲了一句话"}]}]});
    axum::Json(json!({
        "code": "0",
        "data": {"result": raw.to_string(), "duration": 12.0, "wordCount": 7}
    }))
}

/// 造一段 3 秒静音 WAV（客户端会检查「是不是普通文件」与大小）。
fn silent_wav(path: &std::path::Path) {
    let sample_rate: u32 = 44_100;
    let samples = (sample_rate * 3) as usize;
    let mut bytes = Vec::with_capacity(44 + samples * 2);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + (samples * 2) as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(samples as u32 * 2).to_le_bytes());
    bytes.resize(44 + samples * 2, 0);
    std::fs::write(path, bytes).expect("写 wav 失败");
}

/// 起一个假听悟服务器。`fail_delete` = delTrans 一律报错。
async fn start_fake(fail_delete: bool) -> (String, Shared) {
    start_fake_with(fail_delete, false, Vec::new()).await
}

/// 起一个假听悟服务器，并预置云端已有的任务行。
async fn start_fake_with(
    fail_delete: bool,
    fail_list: bool,
    list_rows: Vec<Value>,
) -> (String, Shared) {
    let recorded: Shared = Arc::new(Mutex::new(Recorded {
        fail_delete,
        fail_list,
        list_rows,
        ..Default::default()
    }));
    let app = Router::new()
        .route("/api/trans/request", post(fake_tingwu))
        .route("/api/trans/getTransResult", post(fake_result))
        .route("/put", put(fake_put))
        .with_state(recorded.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    recorded.lock().unwrap().base = Some(base.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, recorded)
}

/// 云端一行「我们自己上传的」任务（`rc-upload-{毫秒}-{序号}`）。
fn upload_row(trans_id: &str, millis: i64) -> Value {
    json!({
        "transId": trans_id,
        "taskId": format!("rc-upload-{millis}-2"),
        "status": 0,
        "tag": {"showName": "课堂录音.m4a"},
    })
}

/// 云端一行**用户自己的资料**（不能碰）。
fn user_row(trans_id: &str, task_id: &str) -> Value {
    json!({
        "transId": trans_id,
        "taskId": task_id,
        "status": 0,
        "tag": {"showName": "2026-11-29 15:50 记录"},
    })
}

/// 从一条 delTrans 请求体里取出 transIds。
fn deleted_ids(body: &Value) -> Vec<String> {
    body["transIds"]
        .as_array()
        .expect("transIds 要是数组")
        .iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect()
}

fn section(base_url: &str) -> TingwuSection {
    TingwuSection {
        base_url: Some(base_url.to_owned()),
        poll_timeout_secs: Some(10),
        poll_interval_secs: Some(1),
        ..Default::default()
    }
}

/// ⭐ 转写完**确实删掉了**云端这次的任务，且请求体里**只有本次的 id**。
#[tokio::test]
async fn transcription_deletes_only_its_own_cloud_task() {
    let (base, recorded) = start_fake(false).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("语音 261130_170018.m4a");
    silent_wav(&path);

    let client = TingwuClient::new("cookie", &section(&base)).unwrap();
    let outcome = client
        .transcribe_with_cleanup(&path, true, false)
        .await
        .expect("转写应成功");

    assert_eq!(
        outcome.cleanup,
        CloudCleanup::Deleted,
        "转写完应删掉云端任务"
    );
    assert_eq!(outcome.transcript.trans_id, "trans-mock-001");

    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.deletes.len(), 1, "应当只发一次 delTrans");
    let body = &recorded.deletes[0];
    let ids: Vec<&str> = body["transIds"]
        .as_array()
        .expect("transIds 要是数组")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(
        ids,
        vec!["trans-mock-001"],
        "只能删本次上传的那一个 —— 用户的其它资料不能碰"
    );
    assert_eq!(
        body["deletePermanently"],
        json!(false),
        "默认进回收站（可恢复），不默认永久删"
    );
}

/// 关掉清理 ⇒ 一个字节都不删。
#[tokio::test]
async fn cleanup_can_be_switched_off() {
    let (base, recorded) = start_fake(false).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("a.m4a");
    silent_wav(&path);

    let client = TingwuClient::new("cookie", &section(&base)).unwrap();
    let outcome = client
        .transcribe_with_cleanup(&path, false, false)
        .await
        .expect("转写应成功");

    assert_eq!(outcome.cleanup, CloudCleanup::Skipped);
    assert!(
        recorded.lock().unwrap().deletes.is_empty(),
        "关掉就不该有任何删除请求"
    );
}

/// ⭐ **删不掉不算转写失败**：稿子照样拿到，只是报告里说明没删成。
///
/// 这一条是纪律：平台上多留一份只是「下次再清」的事，
/// 把一次成功的转写报成失败会让人白重跑一遍。
#[tokio::test]
async fn cleanup_failure_does_not_fail_the_transcription() {
    let (base, _recorded) = start_fake(true).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("b.m4a");
    silent_wav(&path);
    let client = TingwuClient::new("cookie", &section(&base)).unwrap();
    let outcome = client
        .transcribe_with_cleanup(&path, true, false)
        .await
        .expect("删不掉也不能算转写失败");

    assert!(
        matches!(outcome.cleanup, CloudCleanup::Failed(_)),
        "应当报「没删成」：{:?}",
        outcome.cleanup
    );
    assert_eq!(
        outcome.transcript.full_text(),
        "老师讲了一句话",
        "稿子照常拿到"
    );
}

/// 配置默认值：**默认开清理、默认进回收站**。
#[test]
fn cleanup_defaults_are_conservative_but_on() {
    let section = TingwuSection::default();
    assert!(section.cleanup_cloud(), "默认要删平台上的这次任务");
    assert!(!section.cleanup_permanent(), "默认进回收站，不默认永久删");
}

// ────────────────────────────────────────────────────────────────────
// 自愈：转写开始前清掉「上一轮残留」的云端任务
//
// 2026-12-01 生产实测并复现：清理动作挂在「转写成功之后」，
// 于是「上传成功 → 清理之前」进程被杀（部署重启、OOM、容器被 kill）时，
// 云端那个任务就留下了 —— 实测转写中途 kill 插件进程，云端立刻多出
// 一个 `rc-upload-…`，课堂录音几十 MB 就那么躺在账号里。
// ────────────────────────────────────────────────────────────────────

/// ⭐ 自愈：转写开始前就把「上一轮残留」的上传任务清掉。
#[tokio::test]
async fn stale_uploads_are_cleaned_before_the_next_transcription() {
    let (base, recorded) =
        start_fake_with(false, false, vec![upload_row("trans-stale-001", 1_000)]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("c.m4a");
    silent_wav(&path);

    let client = TingwuClient::new("cookie", &section(&base)).unwrap();
    let outcome = client
        .transcribe_with_cleanup(&path, true, false)
        .await
        .expect("转写应成功");
    assert_eq!(outcome.cleanup, CloudCleanup::Deleted);

    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.deletes.len(), 2, "应当先清残留、再删本次");
    assert_eq!(
        deleted_ids(&recorded.deletes[0]),
        vec!["trans-stale-001".to_owned()],
        "第一次 delTrans 清的是上一轮残留"
    );
    assert_eq!(
        deleted_ids(&recorded.deletes[1]),
        vec!["trans-mock-001".to_owned()],
        "第二次 delTrans 删的是本次上传的那个"
    );
}

/// 自愈**只碰我们自己上传的**：用户的资料（阿里云盘导入、网页版会议记录）一律不删。
#[tokio::test]
async fn self_heal_never_touches_user_materials() {
    let (base, recorded) = start_fake_with(
        false,
        false,
        vec![
            user_row("trans-user-001", "meeting#5650892"),
            user_row(
                "trans-user-002",
                "aliyun-drive-4396c1676162488cbe0ce83f58e5d109",
            ),
        ],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("d.m4a");
    silent_wav(&path);

    let client = TingwuClient::new("cookie", &section(&base)).unwrap();
    client
        .transcribe_with_cleanup(&path, true, false)
        .await
        .expect("转写应成功");

    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.deletes.len(), 1, "只该发本次那一次 delTrans");
    assert_eq!(
        deleted_ids(&recorded.deletes[0]),
        vec!["trans-mock-001".to_owned()],
        "用户自己的资料不能出现在删除列表里"
    );
}

/// 并行保护：比本次**更新**的上传任务不删（可能是另一个正在转写的）。
#[tokio::test]
async fn uploads_newer_than_this_run_are_not_deleted() {
    let future = chrono::Utc::now().timestamp_millis() + 600_000;
    let (base, recorded) =
        start_fake_with(false, false, vec![upload_row("trans-future-001", future)]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("e.m4a");
    silent_wav(&path);

    let client = TingwuClient::new("cookie", &section(&base)).unwrap();
    client
        .transcribe_with_cleanup(&path, true, false)
        .await
        .expect("转写应成功");

    let recorded = recorded.lock().unwrap();
    assert_eq!(recorded.deletes.len(), 1, "只该发本次那一次 delTrans");
    assert_eq!(
        deleted_ids(&recorded.deletes[0]),
        vec!["trans-mock-001".to_owned()],
        "比本次更新的任务不能被当成残留删掉"
    );
}

/// 自愈列不出来（云端 API 报错）⇒ 不影响本次转写。
#[tokio::test]
async fn self_heal_failure_does_not_fail_the_transcription() {
    let (base, recorded) = start_fake_with(false, true, Vec::new()).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("f.m4a");
    silent_wav(&path);

    let client = TingwuClient::new("cookie", &section(&base)).unwrap();
    let outcome = client
        .transcribe_with_cleanup(&path, true, false)
        .await
        .expect("列不出来也不能算转写失败");
    assert_eq!(
        outcome.transcript.full_text(),
        "老师讲了一句话",
        "稿子照常拿到"
    );
    assert_eq!(
        deleted_ids(&recorded.lock().unwrap().deletes[0]),
        vec!["trans-mock-001".to_owned()],
        "自愈没删成，但本次还是删了"
    );
}

/// 关掉清理 ⇒ 连自愈都不做（一个字节都不删）。
#[tokio::test]
async fn self_heal_is_skipped_when_cleanup_is_off() {
    let (base, recorded) =
        start_fake_with(false, false, vec![upload_row("trans-stale-002", 1_000)]).await;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("g.m4a");
    silent_wav(&path);

    let client = TingwuClient::new("cookie", &section(&base)).unwrap();
    let outcome = client
        .transcribe_with_cleanup(&path, false, false)
        .await
        .expect("转写应成功");
    assert_eq!(outcome.cleanup, CloudCleanup::Skipped);
    assert!(
        recorded.lock().unwrap().deletes.is_empty(),
        "关掉就不该有任何删除请求（含自愈）"
    );
}
