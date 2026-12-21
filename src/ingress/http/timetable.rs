//! `/api/v1/timetable`：从已同步的教务课表快照读取某天/某周课程。
//!
//! 纯读缓存，不触网、不需要教务凭证；数据由 `ru41-jwxt` 插件轮询写入。

use super::{ApiError, ApiState, blocking};
use crate::domain::timetable::{StoredMeeting, timetable_snapshot, week_of};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use chrono::{Datelike, NaiveDate};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
pub(super) struct TimetableQuery {
    /// YYYY-MM-DD；缺省今天。
    #[serde(default)]
    date: Option<String>,
    /// 1..7 天，缺省 1。
    #[serde(default)]
    days: Option<u32>,
}

pub(super) async fn show(
    State(s): State<ApiState>,
    Query(query): Query<TimetableQuery>,
) -> Result<Json<Value>, ApiError> {
    let days = query.days.unwrap_or(1).clamp(1, 7);
    let today = chrono::Local::now().date_naive();
    let start = match query.date.as_deref() {
        None | Some("") => today,
        Some(raw) => NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d")
            .map_err(|_| ApiError::new(StatusCode::BAD_REQUEST, "date must be YYYY-MM-DD"))?,
    };

    let store = s.store.clone();
    let value = blocking(move || {
        let Some(snapshot) = timetable_snapshot(&store)? else {
            return Ok(None);
        };
        let semester_start = store.document("jwxt_meta", "reader")?.and_then(|doc| {
            doc.value["semester_start"]
                .as_str()
                .and_then(|raw| NaiveDate::parse_from_str(raw.trim(), "%Y-%m-%d").ok())
        });
        let Some(semester_start) = semester_start else {
            return Ok(None);
        };
        let mut out = Vec::new();
        for offset in 0..days {
            let date = start + chrono::Duration::days(i64::from(offset));
            let weekday = date.weekday().number_from_monday() as u8;
            let week = week_of(semester_start, date);
            let meetings: Vec<&StoredMeeting> = snapshot
                .meetings
                .iter()
                .filter(|meeting| {
                    meeting.weekday == weekday && meeting.weeks.contains(&(week as u32))
                })
                .collect();
            out.push(json!({
                "date": date.format("%Y-%m-%d").to_string(),
                "weekday": weekday,
                "week": week,
                "meetings": meetings,
            }));
        }
        Ok(Some(json!({
            "semester_start": semester_start.format("%Y-%m-%d").to_string(),
            "days": out,
        })))
    })
    .await?;

    let Some(value) = value else {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "timetable_not_synced",
        ));
    };
    Ok(Json(value))
}
