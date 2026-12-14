//! 虚拟校园卡门户 SSO 的本地 mock 测试：CAS 自动验证码 → ST → sso 跳板 →
//! ecarduser token → powerfee/getBalance。不访问真实教务/校园卡。

use axum::{
    Json, Router,
    extract::{Path, State},
    response::{AppendHeaders, IntoResponse, Redirect},
    routing::{get, post},
};
use base64::Engine as _;
use ru41::{adapters::database::sqlite::SqliteTaskStore, ports::storage::TaskStore};
use ru41_plugin_ecard::{EcardClient, EcardConfig, EcardRoom, EcardTracker, PortalConfig};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Hits {
    kaptcha: u32,
    tickets: u32,
    balance: u32,
    last_form: String,
}

type Shared = Arc<Mutex<Hits>>;

async fn mock_chain() -> (String, Shared) {
    async fn kaptcha(State(hits): State<Shared>) -> impl IntoResponse {
        hits.lock().unwrap().kaptcha += 1;
        let png = std::fs::read("tests/fixtures/captcha_6x4.png").unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);
        Json(serde_json::json!({
            "uid": "cap-fixture",
            "kaptchaType": "1",
            "content": format!("data:image/png;base64,{b64}"),
        }))
    }

    async fn create_ticket(State(hits): State<Shared>) -> impl IntoResponse {
        hits.lock().unwrap().tickets += 1;
        Json(serde_json::json!({ "tgt": "TGT-fixture" }))
    }

    async fn service_ticket(Path(tgt): Path<String>) -> impl IntoResponse {
        assert_eq!(tgt, "TGT-fixture");
        "ST-fixture"
    }

    // sso 跳板：真实环境会校验 ticket 后 302 到门户并种 token cookie。
    async fn sso_login() -> impl IntoResponse {
        (
            AppendHeaders([("set-cookie", "token=portal-token; Path=/; HttpOnly")]),
            Redirect::to("/portal/index/?token=portal-token"),
        )
    }

    async fn portal_index() -> impl IntoResponse {
        "ok"
    }

    async fn balance(State(hits): State<Shared>, body: String) -> impl IntoResponse {
        let mut hits = hits.lock().unwrap();
        hits.balance += 1;
        hits.last_form = body;
        Json(serde_json::json!({
            "ret": true,
            "msg": "查询成功",
            "obj": {
                "powerBalance": "21.05",
                "waterBalance": "0.2",
                "schoolArea": "广州校区",
                "building": "书院楼V栋",
                "room": "V#541",
                "formatPowerBalanceStr": "21.05度",
                "formatWaterBalanceStr": "0.20吨"
            }
        }))
    }

    let hits: Shared = Arc::new(Mutex::new(Hits::default()));
    let app = Router::new()
        .route("/cas/kaptcha", get(kaptcha))
        .route("/cas/v1/tickets", post(create_ticket))
        .route("/cas/v1/tickets/{tgt}", post(service_ticket))
        .route("/login", get(sso_login))
        .route("/portal/index/", get(portal_index))
        .route("/portal/powerfee/getBalance", post(balance))
        .with_state(hits.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, hits)
}

fn config(base: &str, dir: &std::path::Path) -> EcardConfig {
    EcardConfig {
        room: EcardRoom {
            impl_type: "CGCOMMON1111".into(),
            school_area_no: "81".into(),
            building_no: "1859".into(),
            room_num: "2158".into(),
        },
        token: None,
        portal: Some(PortalConfig {
            sso_base: base.to_owned(),
            portal_base: format!("{base}/portal"),
            cas_base: format!("{base}/cas"),
            cas_modulus: ru41::adapters::cas::GZUS_CAS_MODULUS.to_owned(),
            cas_exponent: ru41::adapters::cas::GZUS_CAS_EXPONENT.to_owned(),
            username: Some("u".into()),
            password: Some("p".into()),
            session_path: dir.join("cas-session.json"),
        }),
        power_threshold: 10.0,
        water_threshold: 1.0,
        interval_secs: 60,
        notify_target: "default".into(),
        daily_report: false,
    }
}

fn tracker(base: &str, dir: &std::path::Path) -> EcardTracker {
    let store: Arc<dyn TaskStore> = Arc::new(SqliteTaskStore::open(&dir.join("state.db")).unwrap());
    EcardTracker::new(
        store,
        EcardClient::with_base_url(format!("{base}/portal")),
        None,
        config(base, dir),
    )
}

#[tokio::test]
async fn portal_sso_fetches_balance_and_reuses_session() {
    let (base, hits) = mock_chain().await;
    let dir = tempfile::tempdir().unwrap();
    let tracker = tracker(&base, dir.path());

    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.power, Some(21.05));
    assert_eq!(report.water, Some(0.2));
    assert!(report.room_label.contains("V#541"));

    {
        let hits = hits.lock().unwrap();
        assert_eq!(hits.balance, 1);
        assert!(hits.last_form.contains("token=portal-token"));
        assert!(hits.kaptcha >= 1, "首次应走 CAS 自动登录");
    }

    // 第二次轮询：门户 cookie 已落盘，不再触发 CAS/验证码。
    let kaptcha_before = hits.lock().unwrap().kaptcha;
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.power, Some(21.05));
    let hits = hits.lock().unwrap();
    assert_eq!(hits.balance, 2);
    assert_eq!(hits.kaptcha, kaptcha_before, "会话复用后不该再取验证码");
}

#[tokio::test]
async fn token_mode_still_works_without_portal() {
    let (base, hits) = mock_chain().await;
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let tracker = EcardTracker::new(
        store,
        EcardClient::with_base_url(format!("{base}/portal")),
        None,
        EcardConfig {
            token: Some("mini-token".into()),
            portal: None,
            ..config(&base, dir.path())
        },
    );
    // 等 mock 的 CAS 路径不会被用到：直接走 token。
    tokio::time::timeout(Duration::from_secs(5), tracker.poll_once())
        .await
        .expect("token 模式不应卡在 SSO")
        .unwrap();
    let hits = hits.lock().unwrap();
    assert_eq!(hits.balance, 1);
    assert!(hits.last_form.contains("token=mini-token"));
}
