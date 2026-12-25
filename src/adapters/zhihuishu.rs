//! 智慧树群聊**只读**客户端（复用 polymas 的凭证/请求头/上游常量）。
//!
//! 2026-12-25 实测：
//! - 群列表：`POST /polymasApp/user/relation/new/agent/list`（`appType = GROUP_CHAT`）；
//! - 群历史：`POST /chatim/v1/robot/chat/history`
//!   body `{page,pageSize,fromUserNid,toUserNid:<群 friendNid>}`。
//!
//! ⚠️ 只读：不发言、不进群。发送/撤回等写接口没有接入。
//! ⚠️ 凭证与 polymas 网关共用同一份 cookie 文件（`POLYMAS_COOKIE_FILE`）。

use anyhow::{Context, Result, bail, ensure};
use chrono::{FixedOffset, NaiveDateTime, TimeZone};
use polymas::{
    protocol::pyjson::{PyVal, py_str},
    upstream::{config::UpstreamConfig, consts::CLOUD_API, creds, headers::build_headers},
};
use reqwest::blocking::Client;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

use crate::ports::messaging::MessageKind;

const CHINA_OFFSET_SECS: i32 = 8 * 3600;

/// 一个智慧树群聊（来自课程关系列表）。
#[derive(Clone, Debug)]
pub struct ZhihuishuGroup {
    /// 群 `friendNid`（历史接口的 `toUserNid`）。
    pub id: String,
    /// 所属课程 id（辅助信息）。
    pub course_id: String,
    pub course_name: String,
    pub name: String,
    pub avatar: Option<String>,
    pub unread: i64,
}

/// 一条通讯录联系人（智慧树 v2 好友列表，含**真实姓名**）。
#[derive(Clone, Debug)]
pub struct ZhihuishuContact {
    pub id: String,
    pub name: String,
    pub avatar: Option<String>,
    pub tag: Option<String>,
    pub source: Option<String>,
    pub course_names: Option<String>,
    pub unread: i64,
}

/// 一条群历史消息（只读）。
#[derive(Clone, Debug)]
pub struct ZhihuishuMessage {
    pub id: String,
    pub sender_id: String,
    pub sender_name: Option<String>,
    /// Unix 毫秒（按 UTC+8 解析平台墙钟）。
    pub timestamp: i64,
    pub text: String,
    pub kind: MessageKind,
    /// TIM 消息序号（撤回用）。
    pub seq: Option<u64>,
}

/// 智慧树群聊只读客户端。
pub struct ZhihuishuChatClient {
    http: Client,
    headers: reqwest::header::HeaderMap,
    school_id: String,
    user_nid: String,
}

impl ZhihuishuChatClient {
    /// 从 polymas cookie 文件构造；文件不存在返回 `Ok(None)`。
    pub fn from_cookie_file(path: &Path) -> Result<Option<Self>> {
        if !path.exists() {
            return Ok(None);
        }
        let path_text = path.to_string_lossy().to_string();
        let map = creds::load_cookie_file(&path_text)
            .map_err(|e| anyhow::anyhow!("解析 polymas cookie 失败: {e}"))?;
        let uinfo = py_str(map.get("AI-POLY-UINFO").unwrap_or(&PyVal::None));
        let mut cfg = UpstreamConfig {
            cookie_file: path_text,
            ..Default::default()
        };
        creds::fill_from_mapping(&mut cfg, &map, None);
        cfg.school_id = creds::uinfo_field(&uinfo, "schoolId").unwrap_or_default();
        ensure!(
            !cfg.cookie.is_empty() && !cfg.token.is_empty(),
            "polymas cookie 缺少 ai-poly / 登录态，请先让 sidecar 续期"
        );
        ensure!(
            !cfg.user_nid.is_empty(),
            "polymas cookie 里没有 userNid（AI-POLY-UINFO / ai-poly）"
        );
        ensure!(!cfg.school_id.is_empty(), "polymas cookie 里没有 schoolId");

        let mut header_map = reqwest::header::HeaderMap::new();
        for (name, value) in build_headers(&cfg, false) {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::try_from(name.as_str()),
                reqwest::header::HeaderValue::try_from(value.as_str()),
            ) {
                header_map.insert(name, value);
            }
        }
        let http = Client::builder()
            .timeout(Duration::from_secs(cfg.timeout.max(20) as u64))
            .build()
            .context("构建智慧树聊天 HTTP 客户端失败")?;
        Ok(Some(Self {
            http,
            headers: header_map,
            school_id: cfg.school_id,
            user_nid: cfg.user_nid,
        }))
    }

    /// 通讯录（v2 好友列表）；`friendNickName` 是平台真实姓名，
    /// 与 TIM 资料里的昵称（可能是微信名）不同。
    pub fn contacts(&self) -> Result<Vec<ZhihuishuContact>> {
        let mut out = Vec::new();
        let mut page = 1i64;
        loop {
            let value = self.post_json(
                "/chatim-user/v2/query/friend/list",
                &json!({
                    "userNid": self.user_nid,
                    "terminalType": "PC",
                    "roleTypeForPC": "PC_STUDENT",
                    "pageNo": page,
                    "pageSize": 50,
                    "excludeFriendNids": []
                }),
            )?;
            let data = value.get("data").cloned().unwrap_or(Value::Null);
            let list = data
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if list.is_empty() {
                break;
            }
            for item in list {
                let Some(id) = item.get("friendNid").and_then(Value::as_str) else {
                    continue;
                };
                let name = item
                    .get("friendNickName")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(id)
                    .to_owned();
                let avatar = item
                    .get("friendAvatar")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let course_names = item.get("courseNames").and_then(|v| {
                    v.as_str().map(str::to_owned).or_else(|| {
                        v.as_array().map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("、")
                        })
                    })
                });
                out.push(ZhihuishuContact {
                    id: id.to_owned(),
                    name,
                    avatar,
                    tag: item
                        .get("friendUserTagDesc")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    source: item
                        .get("friendSource")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    course_names,
                    unread: item
                        .get("unreadMsgNumber")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                });
            }
            let total_page = data
                .get("totalPage")
                .and_then(Value::as_i64)
                .unwrap_or(page);
            if page >= total_page {
                break;
            }
            page += 1;
        }
        Ok(out)
    }

    /// 当前登录用户 id（TIM identifier）。
    pub fn user_id(&self) -> &str {
        &self.user_nid
    }

    /// 取 TIM UserSig（官方 Web SDK 登录用）。
    pub fn user_sig(&self) -> Result<String> {
        let value = self.post_json("/chatim-user/v1/query/user-sig", &json!({}))?;
        value
            .pointer("/data/userSig")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .context("智慧树没有返回 userSig（登录态可能失效）")
    }

    fn post_json(&self, path: &str, body: &Value) -> Result<Value> {
        let response = self
            .http
            .post(format!("{CLOUD_API}{path}"))
            .headers(self.headers.clone())
            .json(body)
            .send()
            .with_context(|| format!("智慧树请求失败: {path}"))?;
        let value: Value = response
            .json()
            .with_context(|| format!("智慧树响应不是 JSON: {path}"))?;
        if value.get("code").and_then(Value::as_i64) != Some(200) {
            let msg = value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("未知错误");
            bail!("智慧树上游返回失败（{path}）：{msg}");
        }
        Ok(value)
    }

    /// 全部课程里当前账号加入的群聊。
    pub fn groups(&self) -> Result<Vec<ZhihuishuGroup>> {
        let courses = self.post_json(
            "/student-course/student/index/queryStudentCourse",
            &json!({
                "keyword": "",
                "term": "",
                "schoolId": self.school_id,
                "status": 2,
                "page": 1,
                "size": 16,
            }),
        )?;
        let list = courses
            .pointer("/data/list")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for course in list {
            let course_id = course
                .get("courseId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let course_name = course
                .get("courseName")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let term = course
                .get("termList")
                .and_then(Value::as_array)
                .and_then(|terms| {
                    terms.iter().find_map(|t| {
                        t.get("termId").and_then(|v| {
                            v.as_str()
                                .map(str::to_owned)
                                .or_else(|| v.as_i64().map(|n| n.to_string()))
                        })
                    })
                })
                .unwrap_or_default();
            if course_id.is_empty() || term.is_empty() {
                continue;
            }
            let relations = self.post_json(
                "/polymasApp/user/relation/new/agent/list",
                &json!({
                    "userNid": self.user_nid,
                    "terminalType": "PC",
                    "term": term,
                    "roleTypeForPC": "PC_STUDENT",
                    "courseId": course_id,
                }),
            )?;
            let items = relations
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for item in items {
                if item.get("appType").and_then(Value::as_str) != Some("GROUP_CHAT") {
                    continue;
                }
                let Some(group_id) = item.get("friendNid").and_then(Value::as_str) else {
                    continue;
                };
                if out.iter().any(|g: &ZhihuishuGroup| g.id == group_id) {
                    continue;
                }
                let name = item
                    .get("friendNickName")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&course_name)
                    .to_owned();
                let avatar = item
                    .get("friendAvatar")
                    .and_then(Value::as_str)
                    .and_then(|text| text.split(',').next())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                out.push(ZhihuishuGroup {
                    id: group_id.to_owned(),
                    course_id: course_id.clone(),
                    course_name: course_name.clone(),
                    name,
                    avatar,
                    unread: item
                        .get("unreadMsgNumber")
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                });
            }
        }
        Ok(out)
    }

    /// 群历史文本消息；按时间升序返回最近 `limit` 条。
    pub fn history(
        &self,
        group_id: &str,
        days: i64,
        limit: usize,
    ) -> Result<Vec<ZhihuishuMessage>> {
        ensure!(!group_id.trim().is_empty(), "群 id 不能为空");
        let now = chrono::Utc::now().timestamp_millis();
        let start = now - days.max(1) * 24 * 3600 * 1000;
        let page_size = limit.clamp(1, 50);
        let mut collected: Vec<ZhihuishuMessage> = Vec::new();
        let mut page = 1i64;
        loop {
            let value = self.post_json(
                "/chatim/v1/robot/chat/history",
                &json!({
                    "page": page,
                    "pageSize": page_size,
                    "fromUserNid": self.user_nid,
                    "toUserNid": group_id,
                }),
            )?;
            let data = value.get("data").cloned().unwrap_or(Value::Null);
            let items = data
                .get("list")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                break;
            }
            let mut reached_older = false;
            for item in items {
                let Some(message) = parse_history_item(&item) else {
                    continue;
                };
                if message.timestamp < start {
                    reached_older = true;
                    continue;
                }
                collected.push(message);
            }
            let total_page = data
                .get("totalPage")
                .and_then(Value::as_i64)
                .unwrap_or(page);
            if reached_older || page >= total_page || collected.len() >= limit {
                break;
            }
            page += 1;
        }
        collected.sort_by_key(|m| m.timestamp);
        if collected.len() > limit {
            collected.drain(..collected.len() - limit);
        }
        Ok(collected)
    }
}

/// 解析一条历史消息；系统提示/撤回/无正文消息返回 `None`。
fn parse_history_item(item: &Value) -> Option<ZhihuishuMessage> {
    if item.get("msgStatus").and_then(Value::as_str) == Some("REVOKE") {
        return None;
    }
    let custom_type = item
        .get("customMsgType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if custom_type == "SYSTEM_MSG" {
        return None;
    }
    let text = item
        .get("msgText")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let has_resources = item
        .get("resources")
        .and_then(Value::as_array)
        .is_some_and(|v| !v.is_empty());
    let msg_type = item
        .get("msgType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let kind = match msg_type {
        "TIMTextElem" if !text.is_empty() => MessageKind::Text,
        _ if has_resources => MessageKind::Other,
        _ if !text.is_empty() => MessageKind::Text,
        _ => return None,
    };
    let timestamp = item
        .get("msgTime")
        .and_then(Value::as_str)
        .and_then(parse_platform_time)?;
    let id = item
        .get("msgId")
        .and_then(Value::as_str)
        .or_else(|| item.get("nid").and_then(Value::as_str))?
        .to_owned();
    let sender_id = item
        .get("fromUserNid")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let sender_name = item
        .pointer("/fromUserInfo/name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let seq = item.get("msgSeq").and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    });
    Some(ZhihuishuMessage {
        id,
        sender_id,
        sender_name,
        timestamp,
        text,
        kind,
        seq,
    })
}

/// 平台墙钟（UTC+8）→ Unix 毫秒。
fn parse_platform_time(text: &str) -> Option<i64> {
    let naive = NaiveDateTime::parse_from_str(text.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
    let offset = FixedOffset::east_opt(CHINA_OFFSET_SECS)?;
    offset
        .from_local_datetime(&naive)
        .single()
        .map(|dt| dt.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_text_message() {
        let item = json!({
            "nid": "x",
            "fromUserNid": "u1",
            "msgType": "TIMTextElem",
            "customMsgType": "TIM_NORM_MSG",
            "msgText": "你好",
            "msgTime": "2026-11-18 10:32:51",
            "msgStatus": "SHOW",
            "msgId": "144115-1794969171-42",
            "fromUserInfo": {"name": "刘丹"}
        });
        let message = parse_history_item(&item).expect("message");
        assert_eq!(message.text, "你好");
        assert_eq!(message.kind, MessageKind::Text);
        assert_eq!(message.sender_id, "u1");
        assert_eq!(message.sender_name.as_deref(), Some("刘丹"));
        // 2026-11-18 10:32:51 +08:00
        assert_eq!(message.timestamp, 1794969171000);
    }

    #[test]
    fn skips_system_and_revoked() {
        let system = json!({
            "msgType": "TIMGroupTipElem",
            "customMsgType": "SYSTEM_MSG",
            "msgText": "加入群聊",
            "msgTime": "2026-11-03 10:49:06",
            "msgStatus": "SHOW",
        });
        assert!(parse_history_item(&system).is_none());
        let revoked = json!({
            "msgType": "TIMTextElem",
            "customMsgType": "TIM_NORM_MSG",
            "msgText": "hello",
            "msgTime": "2026-11-03 10:49:06",
            "msgStatus": "REVOKE",
        });
        assert!(parse_history_item(&revoked).is_none());
    }

    #[test]
    fn parses_time_with_china_offset() {
        assert_eq!(
            parse_platform_time("2026-01-01 00:00:00"),
            Some(1767196800000)
        );
    }
}
