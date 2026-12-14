//! library 的 CAS 登录链（本地 mock，不访问真实教务/图书馆）。
//!
//! 覆盖：核心 CasClient 自动验证码登录 → TGT → ST → 超星验票页 → libsp 落地
//! 抓 JWT → 写回 session.json；以及旧 session.json 的 TGT/cookie 迁移。

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect},
    routing::{get, post},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ru41_plugin_library::LibraryClient;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct Hits {
    kaptcha: u32,
    tickets: u32,
    service_ticket: u32,
}

type SharedHits = Arc<Mutex<Hits>>;

/// 本地 mock：CAS + 超星统一认证 + libsp 落地。
async fn mock_cas_chain() -> (String, SharedHits) {
    async fn kaptcha() -> impl IntoResponse {
        let png = std::fs::read("tests/fixtures/captcha_6x4.png").unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);
        Json(serde_json::json!({
            "uid": "cap-fixture",
            "kaptchaType": "1",
            "content": format!("data:image/png;base64,{b64}"),
        }))
    }

    async fn create_ticket(State(hits): State<SharedHits>) -> impl IntoResponse {
        hits.lock().unwrap().tickets += 1;
        Json(serde_json::json!({ "tgt": "TGT-fixture" }))
    }

    async fn service_ticket(
        State(hits): State<SharedHits>,
        Path(tgt): Path<String>,
    ) -> impl IntoResponse {
        assert_eq!(tgt, "TGT-fixture");
        hits.lock().unwrap().service_ticket += 1;
        "ST-fixture"
    }

    async fn verify_index(Query(query): Query<HashMap<String, String>>) -> impl IntoResponse {
        if query.get("ticket").map(String::as_str) != Some("ST-fixture") {
            return (StatusCode::BAD_REQUEST, "missing ticket").into_response();
        }
        r#"<html><script>
            var data = "data-fixture";
            var time = "time-fixture";
            var enc = "enc-fixture";
        </script></html>"#
            .into_response()
    }

    async fn libsp_landing() -> impl IntoResponse {
        // jwt 放在 fragment 里，和真实 libsp 一致（自动重定向会丢 fragment）。
        Redirect::to("/home#/Home?jwt=eyJ0ZXN0IjoxfQ.sig&jwtHeader=jwtOpacAuth")
    }

    async fn login_status() -> impl IntoResponse {
        Json(serde_json::json!({ "status": true }))
    }

    let hits: SharedHits = Arc::new(Mutex::new(Hits::default()));
    let app = Router::new()
        .route(
            "/cas/kaptcha",
            get({
                let hits = hits.clone();
                move || {
                    let hits = hits.clone();
                    async move {
                        hits.lock().unwrap().kaptcha += 1;
                        kaptcha().await
                    }
                }
            }),
        )
        .route("/cas/v1/tickets", post(create_ticket))
        .route("/cas/v1/tickets/{tgt}", post(service_ticket))
        .route("/unified/login_auth/v2/gzus/init", get(|| async { "ok" }))
        .route("/unified/login_auth/v2/cas/gzus/index", get(verify_index))
        .route("/find/sso/login/gzus/1", get(libsp_landing))
        .route("/home", get(|| async { "ok" }))
        .route("/unified/login_auth/v2/cas/gzus/login", get(login_status))
        .with_state(hits.clone());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (base, hits)
}

fn jwt_with_future_exp() -> String {
    let payload = serde_json::json!({ "exp": ru41::util::now() + 3600, "sub": "fixture" });
    format!(
        "h.{}.s",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload).unwrap())
    )
}

fn client(base: &str, session_path: std::path::PathBuf) -> LibraryClient {
    LibraryClient::new(
        "u",
        "p",
        format!("{base}/cas"),
        ru41::adapters::cas::GZUS_CAS_MODULUS.into(),
        ru41::adapters::cas::GZUS_CAS_EXPONENT.into(),
        format!("{base}/unified"),
        base.into(),
        base.into(),
        "201550".into(),
        session_path,
    )
}

#[tokio::test]
async fn full_login_via_core_cas_and_persists_jwt() {
    let (base, hits) = mock_cas_chain().await;
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("session.json");
    let client = client(&base, session_path.clone());

    client.ensure_session().await.unwrap();

    let session: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&session_path).unwrap()).unwrap();
    assert_eq!(
        session.get("jwt").and_then(|v| v.as_str()),
        Some("eyJ0ZXN0IjoxfQ.sig")
    );
    assert_eq!(
        session.get("jwt_header").and_then(|v| v.as_str()),
        Some("jwtOpacAuth")
    );

    // 核心 CasClient 的会话文件：TGT 已落盘。
    let cas_session: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("cas-session.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cas_session.get("cas_tgt").and_then(|v| v.as_str()),
        Some("TGT-fixture")
    );

    let hits = hits.lock().unwrap();
    assert_eq!(hits.kaptcha, 1);
    assert_eq!(hits.tickets, 1);
    assert_eq!(hits.service_ticket, 1);
}

#[tokio::test]
async fn fresh_jwt_skips_cas_login() {
    let (base, hits) = mock_cas_chain().await;
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("session.json");
    std::fs::write(
        &session_path,
        serde_json::json!({ "jwt": jwt_with_future_exp(), "jwtHeader": "jwtOpacAuth" }).to_string(),
    )
    .unwrap();

    let client = client(&base, session_path);
    client.ensure_session().await.unwrap();

    let hits = hits.lock().unwrap();
    assert_eq!(hits.kaptcha, 0);
    assert_eq!(hits.tickets, 0);
}

#[tokio::test]
async fn legacy_session_cas_state_is_migrated() {
    let (base, _hits) = mock_cas_chain().await;
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("session.json");
    std::fs::write(
        &session_path,
        serde_json::json!({
            "cas_tgt": "TGT-legacy",
            "cookies": [{ "domain": "cas.test", "name": "CASTGC", "value": "old" }]
        })
        .to_string(),
    )
    .unwrap();

    let _client = client(&base, session_path);

    let cas_session: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("cas-session.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        cas_session.get("cas_tgt").and_then(|v| v.as_str()),
        Some("TGT-legacy")
    );
    let cookies = cas_session
        .get("cookies")
        .and_then(|v| v.as_array())
        .unwrap();
    assert!(cookies.iter().any(|c| {
        c.get("name").and_then(|v| v.as_str()) == Some("CASTGC")
            && c.get("value").and_then(|v| v.as_str()) == Some("old")
    }));
}
