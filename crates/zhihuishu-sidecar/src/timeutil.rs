use chrono::{DateTime, FixedOffset, NaiveDateTime, TimeZone, Utc};

/// 智慧树平台与 sidecar 对外时间戳固定为北京时间（UTC+8）。
/// 中国自 1991 年起不再使用夏令时，固定 +8 与 Asia/Shanghai 等价。
pub fn cst() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("valid UTC+8 offset")
}

pub fn local_tz_name() -> String {
    std::env::var("SIDECAR_TZ").unwrap_or_else(|_| "Asia/Shanghai".to_owned())
}

pub fn local_now() -> DateTime<FixedOffset> {
    Utc::now().with_timezone(&cst())
}

/// 当前时间（北京时间）字符串，report.generated_at 使用。
pub fn now_cst_stamp() -> String {
    local_now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// brush_log.generated_at（UTC naive 串）→ 北京时间。
pub fn parse_generated_at(raw: Option<&str>) -> Option<DateTime<FixedOffset>> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let head: String = raw.chars().take(19).collect();
    let naive = NaiveDateTime::parse_from_str(&head, "%Y-%m-%d %H:%M:%S").ok()?;
    Some(Utc.from_utc_datetime(&naive).with_timezone(&cst()))
}

/// 把 brush_log 的 UTC 时间串转成北京时间串；解析不了原样返回。
pub fn cst_stamp(raw: Option<&str>) -> Option<String> {
    match raw {
        None => None,
        Some(s) => match parse_generated_at(Some(s)) {
            Some(dt) => Some(dt.format("%Y-%m-%d %H:%M:%S").to_string()),
            None => Some(s.to_owned()),
        },
    }
}

/// Python `round()` 对于 .5 的「银行家舍入」语义（这里只用于正数百分比）。
pub fn round_half_even(value: f64) -> i64 {
    let floor = value.floor();
    let frac = value - floor;
    if (frac - 0.5).abs() < 1e-9 {
        let f = floor as i64;
        if f % 2 == 0 { f } else { f + 1 }
    } else {
        value.round() as i64
    }
}
