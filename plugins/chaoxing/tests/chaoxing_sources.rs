use std::collections::BTreeMap;
use std::{
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{RawQuery, State},
    response::AppendHeaders,
    routing::{get, post},
};
use ru41::{
    adapters::database::sqlite::SqliteTaskStore,
    domain::{
        NotifyRoute,
        todo::{TodoItem, TodoStatus},
    },
    ports::{channel::NotifyChannel, storage::TaskStore},
};
use ru41_plugin_chaoxing::{
    ChaoxingClient, ChaoxingConfig, ChaoxingSection, ChaoxingTracker, sign_type_name,
};
use serde_json::json;

#[derive(Default)]
struct MockChannel {
    sent: Mutex<Vec<String>>,
}

impl NotifyChannel for MockChannel {
    fn channel_id(&self) -> &str {
        "mock"
    }
    fn send<'a>(
        &'a self,
        target: &'a str,
        _msg_id: Option<&'a str>,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(format!("{target}|{text}"));
            Ok(())
        })
    }
    fn send_with_markup<'a>(
        &'a self,
        target: &'a str,
        _msg_id: Option<&'a str>,
        text: &'a str,
        markup: &'a ru41::ports::commands::ReplyMarkup,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        // 按钮命令并入记录：断言可同时覆盖正文与按钮内容。
        let buttons: Vec<&str> = markup
            .rows
            .iter()
            .flatten()
            .map(|b| b.command.as_str())
            .collect();
        Box::pin(async move {
            self.sent
                .lock()
                .unwrap()
                .push(format!("{target}|{text}|buttons:{}", buttons.join(",")));
            Ok(())
        })
    }
}

fn mock_channel() -> Arc<MockChannel> {
    Arc::new(MockChannel::default())
}

/// fixture 服务状态：登录/活动列表/签到响应可控（模拟登录失效、老师结束签到、
/// 签到失败），并记录 preSign 与签到命中参数。
/// work_list_* 字段由 fixture 服务写入、供断言路径间接使用，这里整体允许未读。
#[derive(Default)]
#[allow(dead_code)]
struct FixtureState {
    /// 平台登录是否放行；Default 手写为 true，失败场景显式置 false。
    login_ok: Mutex<bool>,
    /// 登录被拒时的服务端文案（可注入「密码错误」这类硬失败）。
    login_msg2: Mutex<String>,
    /// /fanyalogin 命中次数：用来验证熔断后**不再发登录请求**。
    login_hits: Mutex<usize>,
    activities: Mutex<String>,
    presign_hits: Mutex<usize>,
    /// stuSignajax（实际签到请求）命中次数。
    sign_hits: Mutex<usize>,
    /// stuSignajax 最后一次请求的 (activeId, latitude)。
    last_sign: Mutex<Option<(String, String, String)>>,
    /// stuSignajax 最后一次完整 query（enc/objectId/address 断言用）。
    last_query: Mutex<String>,
    /// 云盘 /upload 命中次数（拍照签到）。
    upload_hits: Mutex<usize>,
    /// 作业列表 HTML（详情直链需含 fixture 自身地址，spawn 后注入）。
    work_list_html: Mutex<String>,
    /// 作业详情页 HTML。
    work_detail_html: Mutex<String>,
    /// /mooc2/work/list 命中次数。
    work_list_hits: Mutex<usize>,
    /// stuSignajax 返回体（默认 success，可注入失败文本）。
    sign_response: Mutex<String>,
    /// 平台在签到窗口内下发的 signCode（手势轨迹）；置空则模拟「没下发」。
    gesture_sign_code: Mutex<String>,
    /// 风控模式：开启后 stuSignajax 无 validate 参数一律回 90002，带 validate 才放行。
    captcha_mode: Mutex<bool>,
    /// captcha check 是否放行（false 模拟识别位置被拒）。
    captcha_pass: Mutex<bool>,
    /// captcha check 收到的 x 坐标（识别正确性断言用）。
    last_captcha_x: Mutex<Option<String>>,
    /// fixture 自身基址（captcha image 响应里的图片 URL 用，spawn 时注入）。
    base_url: Mutex<String>,
    /// 滑块底图 PNG（notch 在 GAP_X/GAP_Y）。
    shade_png: Mutex<Vec<u8>>,
    /// 滑块拼块 PNG（整幅透明画布，拼块在缺口同位置）。
    cutout_png: Mutex<Vec<u8>>,
}

impl FixtureState {
    fn new(activities: String) -> Self {
        Self {
            login_ok: Mutex::new(true),
            login_msg2: Mutex::new("验证码错误".to_owned()),
            login_hits: Mutex::new(0),
            activities: Mutex::new(activities),
            presign_hits: Mutex::new(0),
            sign_hits: Mutex::new(0),
            last_sign: Mutex::new(None),
            last_query: Mutex::new(String::new()),
            upload_hits: Mutex::new(0),
            work_list_html: Mutex::new(String::new()),
            work_detail_html: Mutex::new(String::new()),
            work_list_hits: Mutex::new(0),
            sign_response: Mutex::new("success".into()),
            gesture_sign_code: Mutex::new("123654789".to_string()),
            captcha_mode: Mutex::new(false),
            captcha_pass: Mutex::new(true),
            last_captcha_x: Mutex::new(None),
            base_url: Mutex::new(String::new()),
            shade_png: Mutex::new(Vec::new()),
            cutout_png: Mutex::new(Vec::new()),
        }
    }
}

/// 滑块图缺口位置（captcha fixture 合成图用）。
const GAP_X: u32 = 120;
const GAP_Y: u32 = 30;

/// 合成滑块素材：底图在 (GAP_X, GAP_Y) 有 40x40 缺口（暗化+亮边）；
/// 拼块图是整幅透明画布、拼块画在缺口同位置（学习通真实形态）。
fn captcha_images() -> (Vec<u8>, Vec<u8>) {
    use image::{ImageBuffer, Luma, Rgba, RgbaImage};
    let (w, h, size) = (200u32, 100u32, 40u32);
    let mut shade: ImageBuffer<Luma<u8>, Vec<u8>> = ImageBuffer::from_pixel(w, h, Luma([200]));
    for y in GAP_Y..GAP_Y + size {
        for x in GAP_X..GAP_X + size {
            let border = x == GAP_X || y == GAP_Y || x == GAP_X + size - 1 || y == GAP_Y + size - 1;
            shade.put_pixel(x, y, Luma([if border { 255 } else { 60 }]));
        }
    }
    let mut cutout: RgbaImage = ImageBuffer::from_pixel(w, h, Rgba([0, 0, 0, 0]));
    for y in GAP_Y..GAP_Y + size {
        for x in GAP_X..GAP_X + size {
            cutout.put_pixel(x, y, Rgba([120, 120, 120, 255]));
        }
    }
    let mut shade_png = Vec::new();
    image::DynamicImage::ImageLuma8(shade)
        .write_to(
            &mut std::io::Cursor::new(&mut shade_png),
            image::ImageFormat::Png,
        )
        .unwrap();
    let mut cutout_png = Vec::new();
    image::DynamicImage::ImageRgba8(cutout)
        .write_to(
            &mut std::io::Cursor::new(&mut cutout_png),
            image::ImageFormat::Png,
        )
        .unwrap();
    (shade_png, cutout_png)
}

const COURSE_HTML: &str = r#"<div class="course clearfix  learnCourse stu_157361070" info="157361070_593022622" roleId="stu_157361070" id="c_268129408" >
    <div class="course-cover">
        <input type="hidden" class="clazzId" name="clazzId" value="157361070"/>
        <input type="hidden" class="courseId" name="courseId" value="268129408"/>
        <a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=268129408&clazzid=157361070&cpi=593022622&ismooc2=1&v=2">
        <span class="course-name overHidden2" style="word-break: break-all;" title="大学英语新视野">大学英语新视野</span>
        <p class="line2 color3" title="王金妮">王金妮</p>
    </div>
</div>
<div class="course clearfix notOpen" id="c_8" >
    <a class="not-open-tip"></a>
    <input type="hidden" class="clazzId" name="clazzId" value="9"/>
    <input type="hidden" class="courseId" name="courseId" value="8"/>
    <a href="https://mooc1.chaoxing.com/visit/stucoursemiddle?courseid=8&clazzid=9&cpi=7&ismooc2=1&v=2">
    <span class="course-name overHidden2" title="未开放课">未开放课</span>
    </a>
</div>"#;

fn activities_pending_json() -> String {
    json!({
        "result": 1,
        "data": {"activeList": [
            {"id": 1001, "activeType": 2, "type": 0, "nameOne": "普通签到",
             "status": 1, "userStatus": 1, "attendNum": 3},
            {"id": 1002, "activeType": 2, "type": 2, "nameOne": "二维码签到",
             "status": 2, "userStatus": 1, "attendNum": 50},
            {"id": 1003, "activeType": 11, "type": 11, "nameOne": "选人",
             "status": 1, "userStatus": 1}
        ]}
    })
    .to_string()
}

fn activities_resolved_json() -> String {
    json!({
        "result": 1,
        "data": {"activeList": [
            {"id": 1001, "activeType": 2, "type": 0, "nameOne": "普通签到",
             "status": 2, "userStatus": 0, "attendNum": 57}
        ]}
    })
    .to_string()
}

async fn spawn_fixture(state: Arc<FixtureState>) -> SocketAddr {
    let app = Router::new()
        .route(
            "/fanyalogin",
            post(|State(state): State<Arc<FixtureState>>| async move {
                let status = *state.login_ok.lock().unwrap();
                *state.login_hits.lock().unwrap() += 1;
                let msg2 = state.login_msg2.lock().unwrap().clone();
                let body = Json(json!({"status": status, "msg2": if status { "" } else { &msg2 }}));
                if status {
                    // 多个 set-cookie 必须用 AppendHeaders，数组形式会同名覆盖
                    (
                        AppendHeaders([
                            ("set-cookie", "_uid=487480814; Path=/"),
                            ("set-cookie", "fid=1024; Path=/"),
                        ]),
                        body,
                    )
                } else {
                    (
                        AppendHeaders([("cache-control", "no-store"), ("x-login", "failed")]),
                        body,
                    )
                }
            }),
        )
        .route(
            "/mooc/accountManage",
            get(|| async { r#"<input id="messageName" value="蔡承峰">"# }),
        )
        .route(
            "/mooc2-ans/visit/courselistdata",
            post(|| async { COURSE_HTML }),
        )
        .route(
            "/v2/apis/active/student/activelist",
            get(|State(state): State<Arc<FixtureState>>| async move {
                state.activities.lock().unwrap().clone()
            }),
        )
        // 平台在签到窗口内下发的手势轨迹（data.signCode）
        .route(
            "/v2/apis/active/getPPTActiveInfo",
            get(|State(state): State<Arc<FixtureState>>| async move {
                let code = state.gesture_sign_code.lock().unwrap().clone();
                Json(json!({"result": 1, "msg": "success", "data": {"signCode": code}}))
            }),
        )
        .route(
            "/newsign/preSign",
            get(|State(state): State<Arc<FixtureState>>| async move {
                *state.presign_hits.lock().unwrap() += 1;
                "ok"
            }),
        )
        .route(
            "/pptSign/stuSignajax",
            get(
                |State(state): State<Arc<FixtureState>>, RawQuery(raw): RawQuery| async move {
                    let query = raw.unwrap_or_default();
                    let get = |key: &str| {
                        query.split('&').find_map(|pair| {
                            let (k, v) = pair.split_once('=')?;
                            (k == key).then(|| v.to_string())
                        })
                    };
                    *state.last_sign.lock().unwrap() = Some((
                        get("activeId").unwrap_or_default(),
                        get("latitude").unwrap_or_default(),
                        query.clone(),
                    ));
                    *state.last_query.lock().unwrap() = query.clone();
                    *state.sign_hits.lock().unwrap() += 1;
                    // 风控模式：无 validate 一律 90002；带上滑块换来的 validate 才放行
                    if *state.captcha_mode.lock().unwrap() {
                        return if get("validate").as_deref() == Some("v-token-1") {
                            "success".to_string()
                        } else {
                            "签到失败[90002]".to_string()
                        };
                    }
                    state.sign_response.lock().unwrap().clone()
                },
            ),
        )
        .route(
            "/api/token/uservalid",
            get(|| async { Json(json!({"_token": "test-token"})) }),
        )
        .route(
            "/upload",
            post(
                |State(state): State<Arc<FixtureState>>, body: axum::body::Bytes| async move {
                    *state.upload_hits.lock().unwrap() += 1;
                    // multipart 里必须带 puid 表单域
                    let text = String::from_utf8_lossy(&body);
                    assert!(text.contains("puid"));
                    Json(json!({"objectId": "pan-object-1"}))
                },
            ),
        )
        // 作业链路：stucoursemiddle 隐藏域三件套（含 name 属性夹在中间）
        .route(
            "/visit/stucoursemiddle",
            get(|| async {
                r#"<input type="hidden" id="openc" name="openc" value="openc-1"/>
<input type="hidden" id="enc" name="enc" value="pageenc-2"/>
<input type="hidden" id="workEnc" name="workEnc" value="workenc-9"/>"#
            }),
        )
        // 作业列表：enc 必须用 workEnc，否则无权限文案
        .route(
            "/mooc2/work/list",
            get(
                |State(state): State<Arc<FixtureState>>, RawQuery(raw): RawQuery| async move {
                    let query = raw.unwrap_or_default();
                    if !query.contains("enc=workenc-9") || !query.contains("stuenc=pageenc-2") {
                        return "您长时间没有操作，或没有此页面访问权限，请尝试重新进入课程[3004]"
                            .to_string();
                    }
                    *state.work_list_hits.lock().unwrap() += 1;
                    state.work_list_html.lock().unwrap().clone()
                },
            ),
        )
        .route(
            "/mooc-ans/mooc2/work/task",
            get(|State(state): State<Arc<FixtureState>>| async move {
                state.work_detail_html.lock().unwrap().clone()
            }),
        )
        // 滑块验证三段：conf 拿 t → image 拿图 → check 换 validate
        .route(
            "/captcha/get/conf",
            get(|| async { r#"cx_captcha_function({"t":1793350000,"code":0})"# }),
        )
        .route(
            "/captcha/get/verification/image",
            get(|State(state): State<Arc<FixtureState>>| async move {
                let base = state.base_url.lock().unwrap().clone();
                format!(
                    r#"cx_captcha_function({{"token":"srv-token-1","imageVerificationVo":{{"shadeImage":"{base}/img/shade.png","cutoutImage":"{base}/img/cut.png"}}}})"#
                )
            }),
        )
        .route(
            "/img/shade.png",
            get(|State(state): State<Arc<FixtureState>>| async move {
                state.shade_png.lock().unwrap().clone()
            }),
        )
        .route(
            "/img/cut.png",
            get(|State(state): State<Arc<FixtureState>>| async move {
                state.cutout_png.lock().unwrap().clone()
            }),
        )
        .route(
            "/captcha/check/verification/result",
            get(
                |State(state): State<Arc<FixtureState>>, RawQuery(raw): RawQuery| async move {
                    let query = raw.unwrap_or_default();
                    let x = query
                        .split('&')
                        .find_map(|pair| pair.strip_prefix("textClickArr=%5B%7B%22x%22%3A"))
                        .and_then(|rest| rest.split('%').next().map(str::to_owned));
                    *state.last_captcha_x.lock().unwrap() = x;
                    if *state.captcha_pass.lock().unwrap() {
                        r#"cx_captcha_function({"error":0,"result":true,"extraData":"{\"validate\":\"v-token-1\"}"})"#
                            .to_string()
                    } else {
                        r#"cx_captcha_function({"error":0,"result":false})"#.to_string()
                    }
                },
            ),
        )
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // captcha image 响应要指回 fixture 自身；素材一次性合成注入
    *state.base_url.lock().unwrap() = format!("http://{addr}");
    let (shade, cutout) = captcha_images();
    *state.shade_png.lock().unwrap() = shade;
    *state.cutout_png.lock().unwrap() = cutout;
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

fn make_tracker(
    store: Arc<dyn TaskStore>,
    base: &str,
    cookie_path: std::path::PathBuf,
    notifier: Option<Arc<dyn NotifyChannel>>,
) -> ChaoxingTracker {
    make_tracker_with(store, base, cookie_path, notifier, None, None)
}

fn make_tracker_with(
    store: Arc<dyn TaskStore>,
    base: &str,
    cookie_path: std::path::PathBuf,
    notifier: Option<Arc<dyn NotifyChannel>>,
    default_location: Option<(f64, f64, String)>,
    photo_path: Option<std::path::PathBuf>,
) -> ChaoxingTracker {
    make_tracker_full(
        store,
        base,
        cookie_path,
        notifier,
        default_location,
        photo_path,
        false,
    )
}

fn make_tracker_full(
    store: Arc<dyn TaskStore>,
    base: &str,
    cookie_path: std::path::PathBuf,
    notifier: Option<Arc<dyn NotifyChannel>>,
    default_location: Option<(f64, f64, String)>,
    photo_path: Option<std::path::PathBuf>,
    auto_sign: bool,
) -> ChaoxingTracker {
    make_tracker_full_with_password(
        store,
        base,
        cookie_path,
        notifier,
        default_location,
        photo_path,
        auto_sign,
        "pw",
    )
}

/// 同 make_tracker_full，但换一套账密（测「凭据变了 → 熔断自动解除」）。
#[allow(clippy::too_many_arguments)]
fn make_tracker_full_with_password(
    store: Arc<dyn TaskStore>,
    base: &str,
    cookie_path: std::path::PathBuf,
    notifier: Option<Arc<dyn NotifyChannel>>,
    default_location: Option<(f64, f64, String)>,
    photo_path: Option<std::path::PathBuf>,
    auto_sign: bool,
    password: &str,
) -> ChaoxingTracker {
    let client = ChaoxingClient::with_base_urls(
        Some("10000000000".to_owned()),
        Some(password.to_owned()),
        cookie_path.clone(),
        base.to_owned(),
        base.to_owned(),
        base.to_owned(),
        base.to_owned(),
        base.to_owned(),
        base.to_owned(),
    );
    ChaoxingTracker::new(
        store,
        client,
        notifier,
        ChaoxingConfig {
            phone: Some("10000000000".to_owned()),
            password: Some(password.to_owned()),
            cookie_path,
            interval_secs: 60,
            notify_target: "user:mock".into(),
            auto_sign,
            gesture_sign_codes: BTreeMap::new(),
            default_location,
            photo_path,
            work_poll_secs: 1800,
            work_due_days: 3,
            work_todo_sync: true,
            work_vault_sync: true,
            vault_course_dir: None,
            vault_courses: Default::default(),
            work_vault_task_dirs: ru41::ports::vault::VaultTaskDirs::All,
            enc_sample_path: None,
            schedule_sync: false,
            schedule_sync_secs: 600,
            schedule_horizon_days: 14,
            login_mode: "password".into(),
            cas: None,
        },
    )
}

/// 插一条覆盖当前时刻的 jwxt 课表事件：课表窗口轮询默认只在学校时段实轮询，
/// 测试需要窗口放行才能走到活动枚举。
fn insert_covering_class_event(store: &SqliteTaskStore) {
    let now = ru41::util::now();
    store
        .put_document(
            "event",
            "evt_test_window",
            None,
            &serde_json::json!({
                "id": "evt_test_window",
                "title": "大学英语新视野",
                "status": "active",
                "starts_at": now - 600,
                "ends_at": now + 3600,
                "location": null,
                "recurrence": "none",
                "reminded_starts": [],
                "created_at": now,
                "updated_at": now,
                "source": {"channel": "jwxt", "source_id": "test"},
            }),
        )
        .unwrap();
}

#[tokio::test]
async fn notifies_pending_once_then_idempotent() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    insert_covering_class_event(&store);
    let channel = mock_channel();
    let tracker = make_tracker(
        store.clone(),
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
    );

    let report = tracker.poll_once().await.unwrap();
    assert!(report.login_ok);
    assert_eq!(report.courses, 1); // 未开放课被跳过
    assert_eq!(report.sign_activities, 2); // 选人活动不计入
    assert_eq!(report.new_activities, 2);
    assert_eq!(report.pending, 1);
    assert!(report.notified);
    {
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("普通签到"));
        assert!(sent[0].contains("chaoxing sign 1001"));
    }
    assert_eq!(
        store
            .document("chaoxing_sign", "268129408#1001")
            .unwrap()
            .map(|d| d
                .value
                .get("course")
                .and_then(|v| v.as_str())
                .map(str::to_owned)),
        Some(Some("大学英语新视野".into()))
    );

    // 第二轮：活动仍待签但 records 已见 → 不重复提醒
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.new_activities, 0);
    assert!(!report.notified);
    assert_eq!(channel.sent.lock().unwrap().len(), 1);

    // 第三阶段：活动结束且已签（(1,1)→(2,0)）→ 状态变迁回执 ✅
    *state.activities.lock().unwrap() = activities_resolved_json();
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.pending, 0);
    assert_eq!(report.signed, 1);
    assert!(report.notified);
    {
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].contains("签到回执"));
        assert!(sent[1].contains("签到成功"));
    }

    // 第四轮：状态无变化 → 不再重复播报
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.signed, 0);
    assert!(!report.notified);
    assert_eq!(channel.sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn missed_sign_transition_notifies_once() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    insert_covering_class_event(&store);
    let channel = mock_channel();
    let tracker = make_tracker(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
    );
    let report = tracker.poll_once().await.unwrap();
    assert!(report.notified);

    // 老师结束签到且本人未签：(1,1)→(2,1) → ❌ 漏签回执
    *state.activities.lock().unwrap() = json!({
        "result": 1,
        "data": {"activeList": [
            {"id": 1001, "activeType": 2, "type": 0, "nameOne": "普通签到",
             "status": 2, "userStatus": 1}
        ]}
    })
    .to_string();
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.missed, 1);
    assert!(report.notified);
    {
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[1].contains("仍未签到"));
    }

    // 再轮询无重复
    let report = tracker.poll_once().await.unwrap();
    assert!(!report.notified);
    assert_eq!(channel.sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn login_failure_alerts_once_per_day() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    *state.login_ok.lock().unwrap() = false;
    let addr = spawn_fixture(state).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    insert_covering_class_event(&store);
    let channel = mock_channel();
    let tracker = make_tracker(
        store.clone(),
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
    );

    let report = tracker.poll_once().await.unwrap();
    assert!(!report.login_ok);
    assert_eq!(report.courses, 0);
    assert!(report.notified); // 当日首次告警
    {
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("登录态失效"));
    }
    assert!(
        store
            .document("chaoxing_alert", &format!("login:{}", today()))
            .unwrap()
            .is_some()
    );

    // 当日第二轮：告警去重，不再推送
    let report = tracker.poll_once().await.unwrap();
    assert!(!report.login_ok);
    assert!(!report.notified);
    assert_eq!(channel.sent.lock().unwrap().len(), 1);
}

/// 账密被服务端明确拒绝后**熔断**：不再拿同一份账密去撞超星风控
/// （超星：错 6 次冻结 15 分钟；签到作业每 60 秒一轮，不熔断就会自己把账号冻上）。
///
/// 2026-11-20 实测事故：学习通那个手机号的旧密码失效后，插件每分钟重登一次，
/// 5 分钟就把账号送进 15 分钟冻结，解冻后再错、再冻。
#[tokio::test]
async fn hard_login_failure_locks_out_and_stops_hitting_the_server() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    *state.login_ok.lock().unwrap() = false;
    // 服务端明确说「密码错、错 6 次冻结」→ 硬失败。
    *state.login_msg2.lock().unwrap() =
        "账号密码错误，请重新输入，错误输入6次后将被冻结15分钟".to_owned();
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let cookie_path = dir.path().join("cookies.json");
    let tracker = make_tracker(
        store.clone(),
        &format!("http://{addr}"),
        cookie_path.clone(),
        None,
    );

    // 第一轮：登录被拒 → 熔断标记落盘。
    let report = tracker.poll_once().await.unwrap();
    assert!(!report.login_ok);
    assert_eq!(*state.login_hits.lock().unwrap(), 1, "第一轮应登录一次");
    assert!(
        cookie_path.with_file_name("login_lockout.json").exists(),
        "硬失败应写下熔断标记"
    );

    // 第二轮：熔断生效 → **不再发登录请求**（不再消耗超星的错误次数）。
    let report = tracker.poll_once().await.unwrap();
    assert!(!report.login_ok);
    assert_eq!(
        *state.login_hits.lock().unwrap(),
        1,
        "熔断后不该再打登录接口"
    );

    // 换了凭据 → 指纹对不上 → 自动解熔断，重新试一次。
    let tracker = make_tracker_full_with_password(
        store,
        &format!("http://{addr}"),
        cookie_path.clone(),
        None,
        None,
        None,
        false,
        "new-pw",
    );
    let _ = tracker.poll_once().await.unwrap();
    assert_eq!(
        *state.login_hits.lock().unwrap(),
        2,
        "换了凭据应重新尝试登录"
    );
}

/// 验证码类失败**不熔断**：那是可恢复的挑战，熔断了反而把插件锁死。
#[tokio::test]
async fn captcha_failure_does_not_lock_out() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    *state.login_ok.lock().unwrap() = false;
    *state.login_msg2.lock().unwrap() = "验证码错误".to_owned();
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let cookie_path = dir.path().join("cookies.json");
    let tracker = make_tracker(store, &format!("http://{addr}"), cookie_path.clone(), None);

    let _ = tracker.poll_once().await.unwrap();
    let _ = tracker.poll_once().await.unwrap();
    assert_eq!(
        *state.login_hits.lock().unwrap(),
        2,
        "验证码失败不该熔断，两轮都该照常尝试"
    );
    assert!(
        !cookie_path.with_file_name("login_lockout.json").exists(),
        "验证码失败不该写熔断标记"
    );
}

#[tokio::test]
async fn sign_manual_signs_via_presign_and_reports() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    insert_covering_class_event(&store);
    let channel = mock_channel();
    let tracker = make_tracker(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
    );

    let response = tracker
        .sign_manual("1001", None, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(response, "success");
    // 两次 preSign：一次是「普通签到要不要先问页面是不是图片签到」，
    // 一次是签到本身（页面不带照片组件 → 走普通参数）。
    assert_eq!(*state.presign_hits.lock().unwrap(), 2);
    let last = state.last_sign.lock().unwrap().clone().unwrap();
    assert_eq!(last.0, "1001");
    assert_eq!(last.1, "-1"); // 普通签到不带位置
    {
        // 签到成功 → 推送宿主
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("签到成功"));
        assert!(sent[0].contains("大学英语新视野"));
    }

    // 平台随后收敛为已签结束：poll 不把命令行签到再播一次
    *state.activities.lock().unwrap() = activities_resolved_json();
    let report = tracker.poll_once().await.unwrap();
    assert!(!report.notified);
    assert_eq!(channel.sent.lock().unwrap().len(), 1);

    // 未知活动 ID → 明确报错，不发请求也不推送
    let err = tracker
        .sign_manual("9999", None, None, None, None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("找不到签到活动 9999"));
    assert_eq!(channel.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn sign_failure_pushes_failure_receipt() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    *state.sign_response.lock().unwrap() = "距离太远".into();
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    insert_covering_class_event(&store);
    let channel = mock_channel();
    let tracker = make_tracker(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
    );

    // 平台返回失败文本：命令行仍拿到原文，但推送 ❌ 回执
    let response = tracker
        .sign_manual("1001", None, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(response, "距离太远");
    let sent = channel.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains("签到失败"));
    assert!(sent[0].contains("距离太远"));
}

/// 造一个指定子类型的进行中未签活动（id 固定 1001）。
fn pending_of_type(sign_type: i64, label: &str) -> String {
    json!({
        "result": 1,
        "data": {"activeList": [
            {"id": 1001, "activeType": 2, "type": sign_type, "nameOne": label,
             "status": 1, "userStatus": 1}
        ]}
    })
    .to_string()
}

#[tokio::test]
async fn photo_sign_uploads_then_signs_with_object_id() {
    let state = Arc::new(FixtureState::new(pending_of_type(1, "拍照签到")));
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let photo = dir.path().join("me.jpg");
    std::fs::write(&photo, b"jpeg-bytes").unwrap();
    let tracker = make_tracker_with(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        None,
        Some(photo),
    );

    let response = tracker
        .sign_manual("1001", None, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(response, "success");
    assert_eq!(*state.upload_hits.lock().unwrap(), 1);
    // 拍照不走 preSign（对齐参考实现）
    assert_eq!(*state.presign_hits.lock().unwrap(), 0);
    let query = state.last_query.lock().unwrap().clone();
    assert!(query.contains("objectId=pan-object-1"));
    assert!(!query.contains("objectId=aaa"));
    assert!(query.contains("latitude=-1"));
    assert!(channel.sent.lock().unwrap()[0].contains("拍照签到"));
}

#[tokio::test]
async fn photo_sign_falls_back_to_builtin_photo() {
    let state = Arc::new(FixtureState::new(pending_of_type(1, "拍照签到")));
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let cookie_path = dir.path().join("cookies.json");
    let tracker = make_tracker(
        store,
        &format!("http://{addr}"),
        cookie_path.clone(),
        Some(channel),
    );

    // 未配置照片 → 内置兜底照片落盘到 cookie 同目录并上传
    tracker
        .sign_manual("1001", None, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(*state.upload_hits.lock().unwrap(), 1);
    let fallback = dir.path().join("fallback-photo.jpg");
    assert!(fallback.is_file());
    assert_eq!(
        std::fs::read(&fallback).unwrap(),
        ru41_plugin_chaoxing::fallback_photo_bytes()
    );
}

#[tokio::test]
async fn qr_sign_requires_real_enc_or_photo() {
    let state = Arc::new(FixtureState::new(pending_of_type(2, "二维码签到")));
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let tracker = make_tracker_with(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        Some((30.5, 114.3, "宿舍".into())),
        None,
    );

    // 缺 enc → 拒签并指路图片通道（伪造 enc 已被平台证伪：2026-10-23 实测
    // 「签到失败，请重新扫描。」）。enc 只在二维码图片里，自动签必须图片驱动。
    let err = tracker
        .sign_manual("1001", None, None, None, None, None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("二维码照片发给机器人"));

    // 显式 --enc（来自解出的真实二维码图片）走正常签到
    let response = tracker
        .sign_manual("1001", None, None, None, Some("ENC123"), None)
        .await
        .unwrap();
    assert_eq!(response, "success");
    let query = state.last_query.lock().unwrap().clone();
    assert!(query.contains("enc=ENC123"));
    assert!(query.contains("location="));
    assert!(query.contains("30.5")); // 默认坐标进了 location blob
    assert!(query.contains("latitude=-1")); // 主坐标参数仍为 -1
}

#[tokio::test]
async fn location_sign_prefers_cli_then_config_default() {
    let state = Arc::new(FixtureState::new(pending_of_type(4, "位置签到")));
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let tracker = make_tracker_with(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        None,
        Some((30.5, 114.3, "宿舍".into())),
        None,
    );

    // 无命令行坐标 → 用配置的默认位置
    tracker
        .sign_manual("1001", None, None, None, None, None)
        .await
        .unwrap();
    let query = state.last_query.lock().unwrap().clone();
    assert!(query.contains("latitude=30.5"));
    assert!(query.contains("longitude=114.3"));
    assert!(query.contains("ifTiJiao=1"));
    assert!(query.contains("address="));

    // 命令行坐标优先于默认配置
    tracker
        .sign_manual("1001", Some(31.0), Some(115.0), Some("教学楼"), None, None)
        .await
        .unwrap();
    let query = state.last_query.lock().unwrap().clone();
    assert!(query.contains("latitude=31"));
    assert!(query.contains("longitude=115"));
    assert!(query.contains("address="));
}

// ---- 自动签到 ----

#[tokio::test]
async fn auto_sign_signs_pending_on_discovery_and_reports() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let tracker = make_tracker_full(
        store.clone(),
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        None,
        None,
        true,
    );

    // 首轮：发现待签 → 当场自动签 → ✅ 自动回执，无 ⏰ 提醒
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.auto_signed, 1);
    assert!(report.notified);
    {
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("自动签到成功"));
        assert!(!sent[0].contains("⏰"));
    }
    // 两次 preSign：一次是「普通签到要不要先问页面是不是图片签到」，一次是签到本身。
    assert_eq!(*state.presign_hits.lock().unwrap(), 2);
    let doc = store
        .document("chaoxing_sign", "268129408#1001")
        .unwrap()
        .unwrap();
    assert_eq!(doc.value["user_status"], 0);
    assert_eq!(doc.value["signed_via"], "auto");

    // 平台收敛为已签结束 → 不再播报（auto 的 ✅ 已覆盖）
    *state.activities.lock().unwrap() = activities_resolved_json();
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.signed, 0);
    assert!(!report.notified);
    assert_eq!(channel.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn auto_sign_platform_reject_marks_and_never_retries() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    *state.sign_response.lock().unwrap() = "距离太远".into();
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let tracker = make_tracker_full(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        // 坐标是**占位值**（测试只用它做距离判断，断言不依赖具体位置）。
        // ⚠️ 别填真实学校坐标：仓库是公开的，坐标会暴露位置。
        Some((39.9042, 116.4074, "教学楼".into())),
        None,
        true,
    );

    // 首轮：尝试被平台拒绝 → ❌ 回执 + 打「已尝试」标记
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.auto_signed, 0);
    {
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("自动签到被平台拒绝"));
        assert!(sent[0].contains("距离太远"));
    }

    // 下轮活动仍待签：不重复尝试（sign 命中数不变），也不重复推送
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.auto_signed, 0);
    assert!(!report.notified);
    // 不再重复尝试 → 不再问页面，也不发签到请求（计数停在首轮的值）。
    assert_eq!(*state.presign_hits.lock().unwrap(), 2);
    assert_eq!(channel.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn auto_sign_skips_qr_and_reminds_photo() {
    let state = Arc::new(FixtureState::new(pending_of_type(2, "二维码签到")));
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let tracker = make_tracker_full(
        store.clone(),
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        None,
        None,
        true,
    );

    // 二维码不进自动签（enc 伪造被平台证伪）：推送⏰提醒并指路图片通道，
    // 不发 sign 请求、不打「已尝试」标记（等用户把二维码照片发给机器人）。
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.auto_signed, 0);
    assert_eq!(*state.presign_hits.lock().unwrap(), 0);
    assert_eq!(*state.sign_hits.lock().unwrap(), 0);
    {
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("二维码签到"));
        assert!(sent[0].contains("把二维码照片发给机器人"));
    }
    let doc = store
        .document("chaoxing_sign", "268129408#1001")
        .unwrap()
        .unwrap();
    assert!(doc.value.get("signed_via").is_none());
    assert!(doc.value.get("auto_attempted").is_none());
}

/// 回归（2026-10-22 真实漏签）：activelist 的 type 字段恒为 2（=签到类），
/// 种类只在 nameOne 文案里。手势签到曾是「type=2 被当二维码跳过」的死代码。
/// 2026-10-30 手势直签实测被平台风控拦（90002）——client 层自动过滑块重签。
#[tokio::test]
async fn gesture_sign_90002_solved_by_slider_captcha() {
    // 真实形状：type=2 + nameOne=手势签到；平台风控：无 validate 一律 90002
    let state = Arc::new(FixtureState::new(pending_of_type(2, "手势签到")));
    *state.captcha_mode.lock().unwrap() = true;
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let tracker = make_tracker_full(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        None,
        None,
        true,
    );

    // 直签 90002 → 自动过滑块 → 带 validate 重签成功，当场 ✅
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.auto_signed, 1);
    assert_eq!(*state.sign_hits.lock().unwrap(), 2);
    assert!(
        state
            .last_query
            .lock()
            .unwrap()
            .contains("validate=v-token-1")
    );
    // 滑块缺口识别命中合成图的缺口左缘
    assert_eq!(
        state.last_captcha_x.lock().unwrap().as_deref(),
        Some(GAP_X.to_string().as_str())
    );
    let sent = channel.sent.lock().unwrap();
    assert!(sent[0].contains("手势签到"));
    assert!(sent[0].contains("自动签到成功"));
}

/// 手势签到：平台在窗口内下发轨迹（data.signCode）→ 带上它提交，平台收下。
/// 社区实现里手势轨迹形如 "123654789"；缺它或轨迹不对，平台一律回 90002。
#[tokio::test]
async fn gesture_sign_submits_platform_provided_trajectory() {
    let state = Arc::new(FixtureState::new(pending_of_type(2, "手势签到")));
    *state.gesture_sign_code.lock().unwrap() = "123654789".to_string();
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let tracker = make_tracker_full(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        None,
        None,
        true,
    );

    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.auto_signed, 1);
    // 提交的请求里必须带着 signCode（轨迹），否则平台回 90002。
    let query = state.last_query.lock().unwrap().clone();
    assert!(query.contains("signCode=123654789"), "{query}");
    let sent = channel.sent.lock().unwrap();
    assert!(sent[0].contains("签到成功"), "{sent:?}");
}

/// 滑块重签仍被拒（识别失败/平台继续拦）→ ❌ 回执指路手动签，手势窗口只有约 2 分钟。
#[tokio::test]
async fn gesture_sign_captcha_failure_falls_back_to_manual_advice() {
    let state = Arc::new(FixtureState::new(pending_of_type(2, "手势签到")));
    *state.captcha_mode.lock().unwrap() = true;
    *state.captcha_pass.lock().unwrap() = false;
    let addr = spawn_fixture(state.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let tracker = make_tracker_full(
        store,
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        None,
        None,
        true,
    );

    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.auto_signed, 0);
    {
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("手势签到"));
        assert!(sent[0].contains("手动签"));
    }
    // 打过「已尝试」标记，下一轮不重复撞（窗口外兜底轮询已记账，本轮跳过实轮询）
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.auto_signed, 0);
    assert_eq!(channel.sent.lock().unwrap().len(), 1);
}

/// 种类识别以 nameOne 文案为准，type 字段不可信。
#[test]
fn sign_kind_is_derived_from_platform_label_not_type_field() {
    use ru41_plugin_chaoxing::source::{ChaoxingActivity, ChaoxingSignKind};
    let mk = |sign_type: i64, name_one: &str| ChaoxingActivity {
        id: 1,
        active_type: Some(2),
        sign_type: Some(sign_type),
        name_one: Some(name_one.into()),
        start_time: None,
        end_time: None,
        status: Some(1),
        user_status: Some(1),
        attend_num: None,
    };
    // 关键对：同一 type=2，标签不同 → 种类不同（线上真实数据形状）
    assert_eq!(mk(2, "手势签到").sign_kind(), ChaoxingSignKind::Gesture);
    assert_eq!(mk(2, "二维码签到").sign_kind(), ChaoxingSignKind::Qr);
    assert!(mk(2, "二维码签到").is_qr());
    assert!(!mk(2, "手势签到").is_qr());
    assert_eq!(mk(4, "位置签到").sign_kind(), ChaoxingSignKind::Location);
    assert_eq!(mk(1, "拍照签到").sign_kind(), ChaoxingSignKind::Photo);
    // 标签缺失时退回 type 字段的文档映射
    let mut no_label = mk(3, "");
    no_label.name_one = None;
    assert_eq!(no_label.sign_kind(), ChaoxingSignKind::Gesture);
}

// ---- 作业监控 ----

/// 内存版 Vault（与 zhihuishu 测试同款语义：内容变化才置 dirty，commit 消费 dirty）。
#[derive(Default)]
struct WorkVault {
    files: Mutex<std::collections::BTreeMap<String, String>>,
    dirty: Mutex<bool>,
}

impl ru41::ports::vault::Vault for WorkVault {
    fn remote_branch_sha(&self, _branch: &str) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    fn push_head_to(&self, _remote_ref: &str, _force: bool) -> anyhow::Result<()> {
        Ok(())
    }
    fn delete_remote_branch(&self, _branch: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn head_sha(&self) -> anyhow::Result<String> {
        Ok("0".repeat(40))
    }
    fn merge_commit(&self, _sha: &str) -> anyhow::Result<ru41::ports::vault::SyncOutcome> {
        Ok(ru41::ports::vault::SyncOutcome::Clean)
    }
    fn merge_continue(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn merge_abort(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn conflict_files(&self) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn is_ancestor(&self, _ancestor: &str, _other: &str) -> anyhow::Result<bool> {
        Ok(true)
    }

    fn fetch(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn remote_head(&self) -> anyhow::Result<String> {
        Ok("0fake".into())
    }
    fn head_subject(&self, _sha: &str) -> anyhow::Result<String> {
        Ok("fake".into())
    }
    fn changed_files(&self, _from: &str, _to: &str) -> anyhow::Result<Vec<String>> {
        Ok(vec![])
    }
    fn changed_entries(&self, _from: &str, _to: &str) -> anyhow::Result<Vec<(String, bool)>> {
        Ok(vec![])
    }
    fn checkout_hard(&self, _sha: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn list_files(&self, _at: &str, prefix: &str) -> anyhow::Result<Vec<String>> {
        Ok(self
            .files
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
    fn read_file_at(&self, _at: &str, relative: &str) -> anyhow::Result<Option<String>> {
        Ok(self.files.lock().unwrap().get(relative).cloned())
    }
    fn commit_all(&self, _message: &str) -> anyhow::Result<bool> {
        Ok(std::mem::take(&mut *self.dirty.lock().unwrap()))
    }
    fn push(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn sync(&self) -> anyhow::Result<ru41::ports::vault::SyncOutcome> {
        Ok(ru41::ports::vault::SyncOutcome::Clean)
    }
    fn resolve_conflict(&self, _relative: &str, _merged: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn rebase_continue(&self) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn rebase_abort(&self) -> anyhow::Result<()> {
        Ok(())
    }
    fn read_file(&self, relative: &str) -> anyhow::Result<Option<String>> {
        Ok(self.files.lock().unwrap().get(relative).cloned())
    }
    fn write_file(&self, relative: &str, content: &str) -> anyhow::Result<()> {
        let mut files = self.files.lock().unwrap();
        if files.get(relative).map(String::as_str) != Some(content) {
            *self.dirty.lock().unwrap() = true;
        }
        files.insert(relative.to_owned(), content.to_owned());
        Ok(())
    }
    fn write_bytes(&self, relative: &str, data: &[u8]) -> anyhow::Result<()> {
        self.write_file(relative, &String::from_utf8_lossy(data))
    }
    fn remove_file(&self, relative: &str) -> anyhow::Result<bool> {
        Ok(self.files.lock().unwrap().remove(relative).is_some())
    }
    fn append_inbox_note(
        &self,
        _inbox_dir: &str,
        _text: &str,
        _now: i64,
        _offset_seconds: i32,
    ) -> anyhow::Result<String> {
        Ok("fake-inbox.md".into())
    }
    fn recent_inbox_moves(
        &self,
        _inbox_dir: &str,
        _days: u32,
    ) -> anyhow::Result<Vec<ru41::ports::vault::InboxMove>> {
        Ok(Vec::new())
    }
}

/// 作业列表 HTML：一条可配置状态 + 一条已提交，详情直链指向 fixture 自身。
fn work_list_html(addr: &SocketAddr, open_status: &str) -> String {
    let detail = |work_id: u32| {
        format!(
            "http://{addr}/mooc-ans/mooc2/work/task?courseId=268129408&classId=157361070&cpi=593022622&workId={work_id}&answerId=1&enc=abc"
        )
    };
    let item = |work_id: u32, title: &str, status: &str| {
        format!(
            r#"<li data="{}"><div class="tag work-icon icon-zy"></div>
<div class="right-content"><p class="overHidden2 fl">{title}</p><p class="status fl">{status}</p></div></li>"#,
            detail(work_id)
        )
    };
    format!(
        "<ul>{}{}</ul>",
        item(9001, "作业一：函数极限", open_status),
        item(9002, "作业二：导数应用", "已提交")
    )
}

fn work_detail_html(end: &str) -> String {
    format!(
        "<div class=\"mark_name\">作业一</div><p>作答时间: 11-01 08:00 至 {end}</p><span>题量: 5</span><span>满分: 100</span>"
    )
}

fn make_work_tracker(
    store: Arc<dyn TaskStore>,
    base: &str,
    cookie_path: std::path::PathBuf,
    notifier: Option<Arc<dyn NotifyChannel>>,
    vault: Option<Arc<dyn ru41::ports::vault::Vault>>,
) -> ru41_plugin_chaoxing::ChaoxingWorkTracker {
    let client = ChaoxingClient::with_base_urls(
        Some("10000000000".to_owned()),
        Some("pw".to_owned()),
        cookie_path.clone(),
        base.to_owned(),
        base.to_owned(),
        base.to_owned(),
        base.to_owned(),
        base.to_owned(),
        base.to_owned(),
    );
    ru41_plugin_chaoxing::ChaoxingWorkTracker::new(
        store,
        client,
        notifier,
        ChaoxingConfig {
            phone: Some("10000000000".to_owned()),
            password: Some("pw".to_owned()),
            cookie_path,
            interval_secs: 60,
            notify_target: "user:mock".into(),
            auto_sign: false,
            gesture_sign_codes: BTreeMap::new(),
            default_location: None,
            photo_path: None,
            work_poll_secs: 1800,
            work_due_days: 3,
            work_todo_sync: true,
            work_vault_sync: true,
            vault_course_dir: Some("学期".into()),
            vault_courses: Default::default(),
            work_vault_task_dirs: ru41::ports::vault::VaultTaskDirs::All,
            enc_sample_path: None,
            schedule_sync: false,
            schedule_sync_secs: 600,
            schedule_horizon_days: 14,
            login_mode: "password".into(),
            cas: None,
        },
        ru41::domain::todo::TodoOptions {
            offset_seconds: 28_800,
            recent_days: 7,
            long_term_days: 30,
        },
        vault,
    )
}

/// 注入作业 fixture 数据（列表 HTML 需要 fixture 地址）。
fn seed_works(state: &FixtureState, addr: &SocketAddr, open_status: &str, end: &str) {
    *state.work_list_html.lock().unwrap() = work_list_html(addr, open_status);
    *state.work_detail_html.lock().unwrap() = work_detail_html(end);
}

/// 今天 + days 天的日期（YYYY.MM.DD）：vault 笔记名由截止日期生成，断言必须同时钟。
fn due_date_compact(days: i64) -> String {
    (chrono::Local::now() + chrono::Duration::days(days))
        .format("%Y.%m.%d")
        .to_string()
}

/// 今天 + days 天的截止时刻（MM-DD 23:59）：截止日期必须跟随时钟，硬编码日期会让测试随日历腐烂。
fn due_in_days(days: i64) -> String {
    let now = chrono::Local::now() + chrono::Duration::days(days);
    now.format("%m-%d 23:59").to_string()
}

#[tokio::test]
async fn work_poll_discovers_open_and_syncs_todo_and_vault() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    let addr = spawn_fixture(state.clone()).await;
    seed_works(&state, &addr, "未交", &due_in_days(5));
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let vault = Arc::new(WorkVault::default());
    let tracker = make_work_tracker(
        store.clone(),
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        Some(vault.clone()),
    );

    let report = tracker.poll_once().await.unwrap();
    assert!(report.login_ok);
    assert_eq!(report.works, 2);
    assert_eq!(report.new_opens, 1);
    assert_eq!(report.todo_created, 1);
    assert_eq!(report.vault_files, 4); // 课程索引 + 2 条作业说明 + 作业总表
    assert!(report.notified);
    {
        let sent = channel.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].contains("📝") && sent[0].contains("作业一：函数极限"));
        // 同步成果不进推送（噪音），只进报告字段
        assert!(!sent[0].contains("已同步 4 个笔记到 Obsidian"));
    }

    // 快照与待办联动
    let snap = store
        .document("chaoxing_work", "268129408#9001")
        .unwrap()
        .unwrap();
    assert_eq!(snap.value["status"], "未交");
    let todo_id = snap.value["todo_id"].as_str().unwrap().to_owned();
    let todo_doc = store.document("todo_item", &todo_id).unwrap().unwrap();
    let item: TodoItem = serde_json::from_value(todo_doc.value).unwrap();
    assert_eq!(item.source.unwrap().channel, "chaoxing");
    assert!(item.due_at.is_some());

    // vault 文件：课程索引、作业说明、跨平台作业总表（锁守卫必须在本作用域释放）
    {
        let files = vault.files.lock().unwrap();
        let note = files.get("学期/大学英语新视野/学习通作业.md").unwrap();
        assert!(note.contains("## 未完成（1）"));
        assert!(note.contains(&format!(
            "[[{}_作业一：函数极限/作业说明|",
            due_date_compact(5)
        )));
        assert!(
            files.contains_key(
                format!(
                    "学期/大学英语新视野/{}_作业一：函数极限/作业说明.md",
                    due_date_compact(5)
                )
                .as_str()
            )
        );
        let dash = files.get("学期/作业总表.md").unwrap();
        assert!(dash.contains("学习通｜大学英语新视野｜作业一：函数极限"));
    }

    // 第二轮：同状态不再提醒
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.new_opens, 0);
    assert!(!report.notified);
    assert_eq!(channel.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn work_due_soon_nags_once_daily() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    let addr = spawn_fixture(state.clone()).await;
    // 今天 +2 天截止 → 进入临期窗口（due_days=3）
    seed_works(&state, &addr, "未交", &due_in_days(2));
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let tracker = make_work_tracker(
        store.clone(),
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        None,
    );

    // 首轮只播新发现，不播临期（临期从次轮起）
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.new_opens, 1);
    assert_eq!(report.due_soon, 0);

    // 次轮：临期提醒一次
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.due_soon, 1);
    assert!(channel.sent.lock().unwrap().last().unwrap().contains("⏰"));

    // 临期提醒是**纯消息通知**：不建交互卡片 ⇒ 没有按钮
    // （2026-11-30 用户要求：消息提醒不需要提醒按钮——提醒只需「告知」，
    //  完成与否由平台状态判定，用户点任何按钮都不能代表他交了）。
    assert!(
        store.documents("interaction", 100).unwrap().is_empty(),
        "临期提醒不该建交互卡片（卡片就意味着有按钮要人点）"
    );
    // 正文是人话：课程｜作业｜截止｜还剩多久，不是 JSON 载荷。
    let text = channel.sent.lock().unwrap().join("\n");
    assert!(text.contains("作业一：函数极限"), "{text}");
    assert!(text.contains("还剩约"), "{text}");
    assert!(!text.contains("{\"作业\""), "不该甩 JSON 载荷：{text}");

    // 三轮：当日去重，不再重复提醒
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.due_soon, 0);
    assert!(!report.notified);
}

#[tokio::test]
async fn work_submitted_transition_completes_todo() {
    let state = Arc::new(FixtureState::new(activities_pending_json()));
    let addr = spawn_fixture(state.clone()).await;
    seed_works(&state, &addr, "未交", &due_in_days(5));
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = mock_channel();
    let tracker = make_work_tracker(
        store.clone(),
        &format!("http://{addr}"),
        dir.path().join("cookies.json"),
        Some(channel.clone()),
        None,
    );

    tracker.poll_once().await.unwrap();
    let todo_id = {
        let snap = store
            .document("chaoxing_work", "268129408#9001")
            .unwrap()
            .unwrap();
        snap.value["todo_id"].as_str().unwrap().to_owned()
    };

    // 平台侧已交：快照更新 + 待办回勾 + ✅ 回执
    seed_works(&state, &addr, "已提交", &due_in_days(5));
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.submitted, 1);
    assert!(channel.sent.lock().unwrap().last().unwrap().contains("✅"));
    let todo_doc = store.document("todo_item", &todo_id).unwrap().unwrap();
    let item: TodoItem = serde_json::from_value(todo_doc.value).unwrap();
    assert_eq!(item.status, TodoStatus::Completed);

    // 再来一轮：无重复回勾
    tracker.poll_once().await.unwrap();
    let n = channel
        .sent
        .lock()
        .unwrap()
        .iter()
        .filter(|m| m.contains("已提交"))
        .count();
    assert_eq!(n, 1);
}

#[test]
fn activity_json_parses_probe_shape() {
    let raw = r#"{"userStatus":1,"nameTwo":"","otherId":"2","groupId":2,"source":15,
        "isLook":1,"type":2,"releaseNum":0,"attendNum":57,"activeType":2,
        "nameOne":"二维码签到","flagLogo":false,"startTime":1792135761000,
        "id":1000174332257,"endTime":1792135881000,"status":2,"nameFour":"10-16 15:31"}"#;
    let a: ru41_plugin_chaoxing::ChaoxingActivity = serde_json::from_str(raw).unwrap();
    assert_eq!(a.id, 1000174332257);
    assert!(a.is_sign());
    assert!(!a.is_pending());
    assert_eq!(a.type_label(), "二维码签到");
}

#[test]
fn activity_pending_detection() {
    let mk = |v: serde_json::Value| -> ru41_plugin_chaoxing::ChaoxingActivity {
        serde_json::from_value(v).unwrap()
    };
    assert!(
        mk(json!({"id":1,"activeType":2,"type":0,"nameOne":"普通签到","status":1,"userStatus":1}))
            .is_pending()
    );
    assert!(!mk(json!({"id":2,"activeType":2,"status":1,"userStatus":0})).is_pending());
    let picker =
        mk(json!({"id":3,"activeType":11,"type":11,"nameOne":"选人","status":1,"userStatus":1}));
    assert!(!picker.is_sign());
    assert!(!picker.is_pending());
}

#[test]
fn sign_type_names_cover_known_types() {
    assert_eq!(sign_type_name(Some(0)), "普通签到");
    assert_eq!(sign_type_name(Some(2)), "二维码签到");
    assert_eq!(sign_type_name(Some(4)), "位置签到");
    assert_eq!(sign_type_name(Some(99)), "签到");
    assert_eq!(sign_type_name(None), "签到");
}

#[test]
fn section_parses_minimal_toml_and_rejects_unknown() {
    let section: ChaoxingSection = toml::from_str("").unwrap();
    assert!(section.phone.is_none());
    assert!(!section.is_ready());

    let section: ChaoxingSection =
        toml::from_str("phone = \"10000000000\"\npassword = \"pw\"\nnotify = false").unwrap();
    assert!(section.is_ready());
    let config = section.resolved("target".into()).unwrap();
    assert_eq!(config.notify_target, "target");
    assert_eq!(config.interval_secs, ChaoxingSection::DEFAULT_INTERVAL_SECS);

    let err = toml::from_str::<ChaoxingSection>("unknown_field = 1").unwrap_err();
    assert!(err.to_string().contains("unknown_field"));
}

#[test]
fn resolved_does_not_require_credentials() {
    // 凭证不在配置解析阶段强制：只读作业缓存的容器（worker）没有凭证也要能加载插件；
    // 缺凭证的报错留到真正登录时（见 source/client.rs 的 login）。
    let section: ChaoxingSection = toml::from_str("notify = true").unwrap();
    let resolved = section.resolved(String::new()).unwrap();
    assert_eq!(resolved.phone, None);
    assert_eq!(resolved.password, None);
}

#[test]
fn notify_route_shape_matches_dispatcher() {
    let route = NotifyRoute {
        channel: "qq".into(),
        target: "open_kid".into(),
        msg_id: None,
    };
    assert_eq!(route.channel, "qq");
}

fn today() -> String {
    use chrono::Datelike;
    let dt = chrono::Utc::now();
    format!("{:04}-{:02}-{:02}", dt.year(), dt.month(), dt.day())
}

/// 钉住 DEF.image_consumers 接线：合并/重构最容易把它静默扫成 noop
/// （bfc2a69 曾把照片签到断线而测试全绿）。配置齐 → 恰好 1 个消费者。
#[test]
fn def_image_consumers_wires_qr_signer_when_ready() {
    let config: ru41::bootstrap::config::Config = toml::from_str(
        r#"
[sources.chaoxing]
phone = "10000000000"
password = "pw"
"#,
    )
    .unwrap();
    // 插件化后不再经过宿主 assembly 的模块注册表，直接调本插件 DEF。
    let consumers = (ru41_plugin_chaoxing::DEF.image_consumers)(&config).unwrap();
    assert_eq!(
        consumers.len(),
        1,
        "[sources.chaoxing] 配置齐时必须接上二维码照片签到消费者"
    );
}
