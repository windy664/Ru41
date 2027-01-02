//! ecard 测试共用的门户 SSO mock：CAS 验证码 → TGT/ST → sso 跳板 → 门户 token
//! → powerfee/getBalance。所有测试都走同一条生产链路，不再直连余额接口。

#![allow(dead_code)]

use axum::{
    Json, Router,
    extract::{Path, State},
    response::{AppendHeaders, IntoResponse, Redirect},
    routing::{get, post},
};
use base64::Engine as _;
use ru41_plugin_ecard::{EcardConfig, EcardRoom, PortalConfig};
use std::{
    path::Path as FsPath,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub struct Hits {
    pub kaptcha: u32,
    pub tickets: u32,
    pub balance: u32,
    pub bodies: Vec<String>,
}

pub type Shared = Arc<Mutex<Hits>>;

pub struct MockPortal {
    pub base: String,
    pub hits: Shared,
}

#[derive(Clone)]
struct MockState {
    hits: Shared,
    payload: &'static str,
}

pub async fn mock_portal(balance_json: &'static str) -> MockPortal {
    async fn kaptcha(State(state): State<MockState>) -> impl IntoResponse {
        state.hits.lock().unwrap().kaptcha += 1;
        let png = std::fs::read("tests/fixtures/captcha_6x4.png").unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);
        Json(serde_json::json!({
            "uid": "cap-fixture",
            "kaptchaType": "1",
            "content": format!("data:image/png;base64,{b64}"),
        }))
    }

    async fn create_ticket(State(state): State<MockState>) -> impl IntoResponse {
        state.hits.lock().unwrap().tickets += 1;
        Json(serde_json::json!({ "tgt": "TGT-fixture" }))
    }

    async fn service_ticket(Path(tgt): Path<String>) -> impl IntoResponse {
        assert_eq!(tgt, "TGT-fixture");
        "ST-fixture"
    }

    async fn sso_login() -> impl IntoResponse {
        (
            AppendHeaders([("set-cookie", "token=portal-token; Path=/; HttpOnly")]),
            Redirect::to("/portal/index/?token=portal-token"),
        )
    }

    async fn portal_index() -> impl IntoResponse {
        "ok"
    }

    async fn balance(State(state): State<MockState>, body: String) -> impl IntoResponse {
        let mut hits = state.hits.lock().unwrap();
        hits.balance += 1;
        hits.bodies.push(body);
        state.payload
    }

    let hits: Shared = Arc::new(Mutex::new(Hits::default()));
    let state = MockState {
        hits: hits.clone(),
        payload: balance_json,
    };
    let app = Router::new()
        .route("/cas/kaptcha", get(kaptcha))
        .route("/cas/v1/tickets", post(create_ticket))
        .route("/cas/v1/tickets/{tgt}", post(service_ticket))
        .route("/login", get(sso_login))
        .route("/portal/index/", get(portal_index))
        .route("/portal/powerfee/getBalance", post(balance))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    MockPortal { base, hits }
}

pub fn portal_config(base: &str, session_path: &FsPath) -> PortalConfig {
    PortalConfig {
        sso_base: base.to_owned(),
        portal_base: format!("{base}/portal"),
        cas_base: format!("{base}/cas"),
        cas_modulus: ru41::adapters::cas::GZUS_CAS_MODULUS.to_owned(),
        cas_exponent: ru41::adapters::cas::GZUS_CAS_EXPONENT.to_owned(),
        username: Some("u".into()),
        password: Some("p".into()),
        session_path: session_path.to_path_buf(),
    }
}

pub fn ecard_config(base: &str, session_path: &FsPath) -> EcardConfig {
    EcardConfig {
        room: Some(EcardRoom {
            impl_type: "CGCOMMON1111".into(),
            school_area_no: "81".into(),
            building_no: "1859".into(),
            room_num: "2158".into(),
        }),
        portal: Some(portal_config(base, session_path)),
        power_threshold: 10.0,
        water_threshold: 1.0,
        interval_secs: 60,
        notify_target: "default".into(),
        daily_report: false,
    }
}
