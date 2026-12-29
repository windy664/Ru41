//! 智慧树扫码登录 HTTP 接口（前端弹窗 + 轮询）。
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use super::{ApiError, ApiState};
use crate::adapters::zhihuishu_login::{self, QrChallenge, QrConfig, QrOutcome};

struct Slot {
    challenge: QrChallenge,
    expires_at: DateTime<Utc>,
    /// 已终结的状态（confirmed / failed / expired / cancelled）。
    terminal: Option<String>,
    outcome: Option<QrOutcome>,
}

#[derive(Default)]
struct LoginState {
    sessions: Mutex<HashMap<String, Slot>>,
}

fn state() -> &'static LoginState {
    static STATE: OnceLock<LoginState> = OnceLock::new();
    STATE.get_or_init(LoginState::default)
}

fn cookie_path() -> Option<PathBuf> {
    std::env::var("RU41_ZHS_COOKIES")
        .ok()
        .or_else(|| std::env::var("POLYMAS_COOKIE_FILE").ok())
        .filter(|value| !value.trim().is_empty())
        .map(PathBuf::from)
}

fn qr_config(path: PathBuf) -> QrConfig {
    let mut config = QrConfig::new(path);
    if let Ok(service) = std::env::var("RU41_ZHS_QR_SERVICE")
        && !service.trim().is_empty()
    {
        config.service = service.trim().to_owned();
    }
    config
}

fn session_id() -> String {
    format!(
        "qr_{:x}{:08x}",
        Utc::now().timestamp_millis(),
        rand::random::<u32>()
    )
}

fn prune(sessions: &mut HashMap<String, Slot>) {
    let now = Utc::now();
    sessions.retain(|_, slot| {
        if slot.terminal.is_some() || slot.outcome.is_some() {
            // 终结态留 10 分钟给前端收尾，之后回收。
            slot.expires_at + chrono::Duration::minutes(10) > now
        } else {
            slot.expires_at > now
        }
    });
}

fn terminal_payload(id: &str, slot: &Slot) -> Value {
    let status = slot.terminal.as_deref().unwrap_or("pending");
    json!({
        "session_id": id,
        "status": status,
        "message": slot.outcome.as_ref().map(|o| o.detail.clone()),
        "outcome": slot.outcome,
    })
}

pub async fn start(State(_state): State<ApiState>) -> Result<(StatusCode, Json<Value>), ApiError> {
    let Some(path) = cookie_path() else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "zhihuishu cookies path is not configured (RU41_ZHS_COOKIES / POLYMAS_COOKIE_FILE)",
        ));
    };
    let config = qr_config(path);
    let timeout = config.timeout_secs;
    let challenge = zhihuishu_login::begin(config)
        .await
        .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, format!("{error:#}")))?;
    let id = session_id();
    let expires_at = Utc::now() + chrono::Duration::seconds(timeout as i64);
    let payload = json!({
        "session_id": id,
        "method": "qrcode",
        "status": "pending",
        "qr_token": challenge.qr_token,
        "qr_link": challenge.qr_link,
        "qr_image_base64": challenge.image_png_base64,
        "expires_at": expires_at.to_rfc3339(),
    });
    let mut sessions = state().sessions.lock().unwrap();
    prune(&mut sessions);
    sessions.insert(
        id,
        Slot {
            challenge,
            expires_at,
            terminal: None,
            outcome: None,
        },
    );
    Ok((StatusCode::CREATED, Json(payload)))
}

pub async fn poll(
    State(_state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let challenge = {
        let mut sessions = state().sessions.lock().unwrap();
        prune(&mut sessions);
        let Some(slot) = sessions.get_mut(&id) else {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "qr_session_not_found"));
        };
        if slot.terminal.is_some() || slot.outcome.is_some() || Utc::now() >= slot.expires_at {
            if slot.terminal.is_none() && slot.outcome.is_none() {
                slot.terminal = Some("expired".into());
            }
            return Ok(Json(terminal_payload(&id, slot)));
        }
        slot.challenge.clone()
    };
    let poll = challenge
        .poll()
        .await
        .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, format!("{error:#}")))?;
    if poll.completed {
        let outcome = challenge
            .complete(poll)
            .await
            .map_err(|error| ApiError::new(StatusCode::BAD_GATEWAY, format!("{error:#}")))?;
        let status = if outcome.status == "failed" {
            "failed"
        } else {
            "confirmed"
        };
        let mut sessions = state().sessions.lock().unwrap();
        let Some(slot) = sessions.get_mut(&id) else {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "qr_session_not_found"));
        };
        slot.terminal = Some(status.into());
        slot.outcome = Some(outcome);
        return Ok(Json(terminal_payload(&id, slot)));
    }
    let status = match poll.status {
        0 => "scanned",
        2 => "expired",
        3 => "cancelled",
        _ => "pending",
    };
    let mut sessions = state().sessions.lock().unwrap();
    let Some(slot) = sessions.get_mut(&id) else {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "qr_session_not_found"));
    };
    if matches!(status, "expired" | "cancelled") {
        slot.terminal = Some(status.into());
    }
    let mut payload = terminal_payload(&id, slot);
    payload["status"] = json!(status);
    payload["message"] = json!(poll.message);
    Ok(Json(payload))
}

pub async fn cancel(
    State(_state): State<ApiState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let mut sessions = state().sessions.lock().unwrap();
    sessions.remove(&id);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn status(State(_state): State<ApiState>) -> Result<Json<Value>, ApiError> {
    let Some(path) = cookie_path() else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "zhihuishu cookies path is not configured (RU41_ZHS_COOKIES / POLYMAS_COOKIE_FILE)",
        ));
    };
    let cookies = crate::adapters::cas_login::storage_state_map(&path);
    let logged_in = match zhihuishu_login::verify(&cookies).await {
        Ok(code) => code == Some(200),
        Err(_) => false,
    };
    Ok(Json(json!({
        "logged_in": logged_in,
        "method": "cookies",
        "checked_at": Utc::now().to_rfc3339(),
    })))
}
