//! 学习通「我的日程」（office.chaoxing.com）同步客户端。
//!
//! 这里只做云端读写，不碰 Ru41 的本地 `event`：
//! - 登录/复用 Cookie（与 chaoxing 插件默认 cookie 文件兼容）
//! - 读取某月日程（office 的 load 会返回一个窗口，调用方按时间过滤）
//! - 新建 / 删除日程
//!
//! 关键协议事实（2026-12 实测）：
//! - 鉴权是学习通 Cookie + 访问一次 office 首页后种下的 `oa_*`；
//! - `save` 只返回 success，不返回新日程 id ⇒ 必须再 load 一次按
//!   `(title, startTime)` 找 id；
//! - 没有 update，改时间只能 delete + save。

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use cbc::cipher::{BlockEncryptMut, KeyIvInit};
use chrono::{DateTime, Datelike, FixedOffset, NaiveDateTime, TimeZone};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::adapters::cookie_jar::SimpleJar;

const PASSPORT: &str = "https://passport2.chaoxing.com";
const OFFICE: &str = "https://office.chaoxing.com";
const LOGIN_PATH: &str = "/fanyalogin";
const OFFICE_INDEX: &str = "/front/apps/schedule/index";
const LOAD_PATH: &str = "/data/apps/schedule/load";
const SAVE_PATH: &str = "/data/apps/schedule/save";
const DELETE_PATH: &str = "/data/apps/schedule/details/delete";

const AES_KEY: &[u8; 16] = b"u2oh6Vu^HWe4_AES";
type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                  (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";

/// office 日程的一条原始记录。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfficeEvent {
    pub id: String,
    pub title: String,
    /// `YYYY-MM-DD HH:mm:ss`（本地墙钟，平台原样）。
    pub start_time: String,
    /// `YYYY-MM-DD HH:mm:ss`（本地墙钟，平台原样）。
    pub end_time: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedCookie {
    domain: String,
    name: String,
    value: String,
}

/// 学习通日程客户端。clone 代价很小（内部 reqwest::Client 是 Arc）。
#[derive(Clone)]
pub struct ChaoxingCalendarClient {
    http: Client,
    jar: Arc<SimpleJar>,
    phone: Option<String>,
    password: Option<String>,
    cookie_path: PathBuf,
}

impl ChaoxingCalendarClient {
    pub fn new(
        phone: Option<String>,
        password: Option<String>,
        cookie_path: impl Into<PathBuf>,
    ) -> Self {
        let jar = Arc::new(SimpleJar::default());
        let http = Client::builder()
            .cookie_provider(jar.clone())
            .user_agent(UA)
            .timeout(Duration::from_secs(20))
            .build()
            .expect("学习通日程 HTTP client build");
        Self {
            http,
            jar,
            phone,
            password,
            cookie_path: cookie_path.into(),
        }
    }

    pub fn cookie_path(&self) -> &Path {
        &self.cookie_path
    }

    /// 共享的 HTTP 客户端（带学习通 Cookie）；群聊等其它学习通 API 复用同一会话。
    pub(crate) fn http(&self) -> &Client {
        &self.http
    }

    /// 是否具备登录或已有 Cookie（只读缓存也能用）。
    pub fn can_open(&self) -> bool {
        self.cookie_path.exists() || (self.phone.is_some() && self.password.is_some())
    }

    fn load_cookies(&self) -> bool {
        let Ok(raw) = std::fs::read_to_string(&self.cookie_path) else {
            return false;
        };
        let Ok(list) = serde_json::from_str::<Vec<PersistedCookie>>(&raw) else {
            return false;
        };
        let entries: Vec<(String, String, String)> = list
            .into_iter()
            .map(|c| (c.domain, c.name, c.value))
            .collect();
        self.jar.restore(&entries);
        !entries.is_empty()
    }

    fn save_cookies(&self) -> Result<()> {
        if let Some(parent) = self.cookie_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建目录失败: {}", parent.display()))?;
        }
        let list: Vec<PersistedCookie> = self
            .jar
            .snapshot()
            .into_iter()
            .map(|(domain, name, value)| PersistedCookie {
                domain,
                name,
                value,
            })
            .collect();
        let tmp = self.cookie_path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string(&list)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &self.cookie_path)?;
        Ok(())
    }

    fn login(&self) -> Result<()> {
        let phone = self
            .phone
            .as_deref()
            .context("学习通日程需要 RU41_XXT_PHONE/sources.chaoxing.phone")?;
        let password = self
            .password
            .as_deref()
            .context("学习通日程需要 RU41_XXT_PASSWORD/sources.chaoxing.password")?;
        let response: Value = self
            .http
            .post(format!("{PASSPORT}{LOGIN_PATH}"))
            .form(&[
                ("fid", "-1"),
                ("uname", &cx_encrypt(phone)),
                ("password", &cx_encrypt(password)),
                ("refer", "https%3A%2F%2Fi.chaoxing.com"),
                ("t", "true"),
                ("forbidotherlogin", "0"),
                ("validate", ""),
                ("doubleFactorLogin", "0"),
                ("independentId", "0"),
            ])
            .send()
            .context("学习通登录请求失败")?
            .json()
            .context("学习通登录响应不是 JSON")?;
        ensure!(
            response.get("status").and_then(Value::as_bool) == Some(true),
            "学习通登录被拒绝: {}",
            response
                .get("msg2")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        self.save_cookies()
    }

    fn office_ok(&self) -> bool {
        self.http
            .get(format!("{OFFICE}{OFFICE_INDEX}"))
            .send()
            .map(|r| {
                r.status().is_success() && r.text().map(|t| t.contains("我的日程")).unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// 学习通通用会话校验（不依赖 office OA）：通讯录页能打开即视为已登录。
    fn session_ok(&self) -> bool {
        self.http
            .get("https://contactsyd.chaoxing.com/pc/contacts/home")
            .send()
            .map(|r| {
                r.status().is_success() && r.text().map(|t| t.contains("通讯录")).unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// 只保证学习通登录态（群聊/通讯录等接口用），不要求 office OA。
    pub fn ensure_login(&self) -> Result<()> {
        if self.load_cookies() && self.session_ok() {
            return Ok(());
        }
        self.login()?;
        if self.session_ok() {
            self.save_cookies()
        } else {
            bail!("学习通登录成功但通讯录会话校验失败，可能触发风控")
        }
    }

    /// 确保有可用会话，并已种下 office 的 `oa_*` Cookie。
    pub fn ensure_session(&self) -> Result<()> {
        self.ensure_login()?;
        if self.office_ok() {
            Ok(())
        } else {
            bail!("学习通登录成功但打不开 office 日程页，可能单位未开通 OA")
        }
    }

    fn load_month_once(&self, year: i32, month: u32, load: &str) -> Result<Vec<OfficeEvent>> {
        let value: Value = self
            .http
            .get(format!("{OFFICE}{LOAD_PATH}"))
            .query(&[
                ("year", year.to_string()),
                ("month", format!("{month:02}")),
                ("load", load.to_owned()),
            ])
            .header("Referer", format!("{OFFICE}{OFFICE_INDEX}"))
            .send()
            .context("学习通日程 load 请求失败")?
            .json()
            .context("学习通日程 load 响应不是 JSON")?;
        ensure!(
            value.get("success").and_then(Value::as_bool) != Some(false),
            "学习通日程 load 失败: {}",
            value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        Ok(parse_events(&value))
    }

    /// 读取某月；office 的 load 窗口不稳定，空结果时换 load 值再试。
    pub fn list_month(&self, year: i32, month: u32) -> Result<Vec<OfficeEvent>> {
        let mut last_error = None;
        for load in ["0", "-1", "1"] {
            match self.load_month_once(year, month, load) {
                Ok(events) if !events.is_empty() => return Ok(events),
                Ok(_) => {}
                Err(error) => last_error = Some(error),
            }
        }
        last_error.map_or_else(|| Ok(Vec::new()), Err)
    }

    /// 读取 [starts_at, ends_at) 内的云端日程（按本地时区过滤）。
    pub fn list_range(
        &self,
        starts_at: i64,
        ends_at: i64,
        offset_seconds: i32,
    ) -> Result<Vec<OfficeEvent>> {
        ensure!(ends_at > starts_at, "日程窗口必须非空");
        let offset = FixedOffset::east_opt(offset_seconds).context("非法时区偏移")?;
        let first = DateTime::from_timestamp(starts_at, 0)
            .context("非法开始时间")?
            .with_timezone(&offset);
        let last = DateTime::from_timestamp(ends_at, 0)
            .context("非法结束时间")?
            .with_timezone(&offset);
        let mut seen = std::collections::BTreeMap::new();
        let (mut year, mut month) = (first.year(), first.month());
        while (year, month) <= (last.year(), last.month()) {
            for event in self.list_month(year, month)? {
                let Some(start) = parse_local(&event.start_time, offset_seconds) else {
                    continue;
                };
                let Some(end) = parse_local(&event.end_time, offset_seconds) else {
                    continue;
                };
                if start < ends_at && end > starts_at {
                    seen.insert(event.id.clone(), event);
                }
            }
            month += 1;
            if month == 13 {
                year += 1;
                month = 1;
            }
        }
        Ok(seen.into_values().collect())
    }

    /// 新建日程；返回 reload 后找到的那条（含云端 id）。
    pub fn create(
        &self,
        title: &str,
        start_time: &str,
        end_time: &str,
        existing_ids: &[String],
    ) -> Result<OfficeEvent> {
        ensure!(!title.trim().is_empty(), "日程标题不能为空");
        let body = json!({
            "schedule": {
                "id": "",
                "title": title,
                "quickTimeType": 0,
                "startTime": start_time,
                "endTime": end_time,
            },
            "scheduleUsers": [],
            "scheduleDepts": [],
            "scheduleDeleteDepts": [],
            "scheduleDeleteUsers": [],
        });
        let value: Value = self
            .http
            .post(format!("{OFFICE}{SAVE_PATH}"))
            .header("Referer", format!("{OFFICE}{OFFICE_INDEX}"))
            .json(&body)
            .send()
            .context("学习通日程 save 请求失败")?
            .json()
            .context("学习通日程 save 响应不是 JSON")?;
        ensure!(
            value.get("success").and_then(Value::as_bool) == Some(true),
            "学习通日程保存失败: {}",
            value
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        let (year, month) = month_of(start_time)?;
        let events = self.list_month(year, month)?;
        events
            .into_iter()
            .find(|event| {
                event.title == title
                    && event.start_time == start_time
                    && !existing_ids.iter().any(|id| id == &event.id)
            })
            .with_context(|| format!("学习通保存成功但 reload 未找到新日程: {title} {start_time}"))
    }

    /// 删除日程。
    pub fn delete(&self, id: &str) -> Result<()> {
        let value: Value = self
            .http
            .post(format!("{OFFICE}{DELETE_PATH}"))
            .header("Referer", format!("{OFFICE}{OFFICE_INDEX}"))
            .form(&[("scheduleId", id)])
            .send()
            .context("学习通日程 delete 请求失败")?
            .json()
            .context("学习通日程 delete 响应不是 JSON")?;
        ensure!(
            value.get("success").and_then(Value::as_bool) == Some(true),
            "学习通日程删除失败: {}",
            value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        Ok(())
    }
}

fn cx_encrypt(plaintext: &str) -> String {
    let encrypted =
        Aes128CbcEnc::new(AES_KEY.into(), AES_KEY.into())
            .encrypt_padded_vec_mut::<cbc::cipher::block_padding::Pkcs7>(plaintext.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(encrypted)
}

fn parse_events(value: &Value) -> Vec<OfficeEvent> {
    let mut out = std::collections::BTreeMap::new();
    let Some(blocks) = value
        .pointer("/data/scheduleListMonth")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    for block in blocks {
        let Some(map) = block.as_object() else {
            continue;
        };
        for items in map.values() {
            let Some(items) = items.as_array() else {
                continue;
            };
            for item in items {
                let id = item.get("id").and_then(|v| {
                    v.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(str::to_owned))
                });
                let title = item.get("title").and_then(Value::as_str).unwrap_or("");
                let start = item.get("startTime").and_then(Value::as_str).unwrap_or("");
                let end = item.get("endTime").and_then(Value::as_str).unwrap_or("");
                let (Some(id), false, false, false) =
                    (id, title.is_empty(), start.is_empty(), end.is_empty())
                else {
                    continue;
                };
                out.insert(
                    id.clone(),
                    OfficeEvent {
                        id,
                        title: title.to_owned(),
                        start_time: start.to_owned(),
                        end_time: end.to_owned(),
                    },
                );
            }
        }
    }
    out.into_values().collect()
}

fn month_of(text: &str) -> Result<(i32, u32)> {
    let date = chrono::NaiveDate::parse_from_str(
        text.get(..10).context("日程时间格式不合法")?,
        "%Y-%m-%d",
    )
    .context("日程时间格式不合法")?;
    Ok((date.year(), date.month()))
}

/// `YYYY-MM-DD HH:mm:ss`（本地墙钟）+ 偏移 → Unix 秒。
pub fn parse_local(text: &str, offset_seconds: i32) -> Option<i64> {
    let offset = FixedOffset::east_opt(offset_seconds)?;
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()?;
    offset
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.timestamp())
}

/// Unix 秒 + 偏移 → `YYYY-MM-DD HH:mm:ss`（本地墙钟）。
pub fn format_local(timestamp: i64, offset_seconds: i32) -> Option<String> {
    let offset = FixedOffset::east_opt(offset_seconds)?;
    let utc = DateTime::from_timestamp(timestamp, 0)?;
    Some(
        utc.with_timezone(&offset)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_office_schedule_payload() {
        let value: Value = serde_json::from_str(
            r#"{
              "success": true,
              "data": {
                "scheduleListMonth": [
                  {"2026-12-22": [
                    {"id": 210297, "title": "高等数学I(理) @U102",
                     "startTime": "2026-12-22 10:40:00", "endTime": "2026-12-22 12:00:00"},
                    {"id": "210298", "title": "程序设计基础",
                     "startTime": "2026-12-22 14:00:00", "endTime": "2026-12-22 15:20:00"}
                  ]}
                ]
              }
            }"#,
        )
        .unwrap();
        let events = parse_events(&value);
        assert_eq!(events.len(), 2);
        assert!(events.iter().any(|e| e.id == "210297"));
        assert!(events.iter().any(|e| e.title == "程序设计基础"));
    }

    #[test]
    fn local_time_round_trip() {
        let text = format_local(1_800_000_000, 8 * 3600).unwrap();
        assert_eq!(parse_local(&text, 8 * 3600), Some(1_800_000_000));
    }

    #[test]
    fn month_of_rejects_bad_input() {
        assert!(month_of("not-a-time").is_err());
        assert_eq!(month_of("2026-12-22 10:40:00").unwrap(), (2026, 12));
    }
}
