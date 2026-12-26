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
use std::{
    collections::HashMap,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

use crate::ports::messaging::{
    MEDIA_MAX_BYTES, MediaAttachment, MediaPayload, MessageKind, ensure_message_text,
    media_host_allowed, message_kind_from_filename, message_kind_placeholder, mime_from_filename,
};

const CHINA_OFFSET_SECS: i32 = 8 * 3600;
/// 群列表变化少；前端进页签会反复打，短缓存避免每门课串行上游。
const GROUPS_TTL: Duration = Duration::from_secs(30);
const CONTACTS_TTL: Duration = Duration::from_secs(5 * 60);
/// UserSig 上游签发后可复用较久；失效时下次请求会刷新。
const USER_SIG_TTL: Duration = Duration::from_secs(25 * 60);
/// 历史给前端轮询用，TTL 短一点，发送/撤回会主动失效。
const HISTORY_TTL: Duration = Duration::from_secs(8);

struct TtlEntry<T> {
    at: Instant,
    value: T,
}

fn cache_get<T: Clone>(slot: &Mutex<Option<TtlEntry<T>>>, ttl: Duration) -> Option<T> {
    let guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .as_ref()
        .and_then(|entry| (entry.at.elapsed() < ttl).then(|| entry.value.clone()))
}

fn cache_set<T>(slot: &Mutex<Option<TtlEntry<T>>>, value: T) {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(TtlEntry {
        at: Instant::now(),
        value,
    });
}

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
    /// `friendUserType`：`REAL_USER` / `SMART_ROBOT` / `GROUP` …
    pub user_type: Option<String>,
    /// `appType`：`USER_SINGLE_CHAT` / `AUTO_SMART_ROBOT` / `GROUP_CHAT` …
    pub app_type: Option<String>,
}

impl ZhihuishuContact {
    /// 真人同学私聊（排除 AI 学伴与群）。
    pub fn is_classmate_direct(&self) -> bool {
        self.user_type.as_deref() == Some("REAL_USER")
            && self.app_type.as_deref() == Some("USER_SINGLE_CHAT")
    }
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
    /// C2C 撤回三元组：`{seq}_{random}_{timestamp}`（秒）。
    pub msg_key: Option<String>,
    /// 附件原始信息（内部流转；统一接口只暴露不透明 media id）。
    pub attachment: Option<MediaAttachment>,
}

/// 智慧树群聊只读客户端。
pub struct ZhihuishuChatClient {
    http: Client,
    headers: reqwest::header::HeaderMap,
    school_id: String,
    user_nid: String,
    groups_cache: Mutex<Option<TtlEntry<Vec<ZhihuishuGroup>>>>,
    contacts_cache: Mutex<Option<TtlEntry<Vec<ZhihuishuContact>>>>,
    user_sig_cache: Mutex<Option<TtlEntry<String>>>,
    /// key = `{group_id}|{days}|{limit}`
    history_cache: Mutex<HashMap<String, TtlEntry<Vec<ZhihuishuMessage>>>>,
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
            groups_cache: Mutex::new(None),
            contacts_cache: Mutex::new(None),
            user_sig_cache: Mutex::new(None),
            history_cache: Mutex::new(HashMap::new()),
        }))
    }

    /// 通讯录（v2 好友列表）；`friendNickName` 是平台真实姓名，
    /// 与 TIM 资料里的昵称（可能是微信名）不同。
    pub fn contacts(&self) -> Result<Vec<ZhihuishuContact>> {
        if let Some(cached) = cache_get(&self.contacts_cache, CONTACTS_TTL) {
            return Ok(cached);
        }
        let out = self.fetch_contacts()?;
        cache_set(&self.contacts_cache, out.clone());
        Ok(out)
    }

    fn fetch_contacts(&self) -> Result<Vec<ZhihuishuContact>> {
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
                    user_type: item
                        .get("friendUserType")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    app_type: item
                        .get("appType")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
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
        if let Some(cached) = cache_get(&self.user_sig_cache, USER_SIG_TTL) {
            return Ok(cached);
        }
        let value = self.post_json("/chatim-user/v1/query/user-sig", &json!({}))?;
        let sig = value
            .pointer("/data/userSig")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .context("智慧树没有返回 userSig（登录态可能失效）")?;
        cache_set(&self.user_sig_cache, sig.clone());
        Ok(sig)
    }

    /// 丢掉某个群的历史缓存（发送/撤回后调用）。
    pub fn invalidate_history(&self, group_id: &str) {
        let mut guard = self
            .history_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|key, _| !key.starts_with(&format!("{group_id}|")));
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
        if let Some(cached) = cache_get(&self.groups_cache, GROUPS_TTL) {
            return Ok(cached);
        }
        let out = self.fetch_groups()?;
        cache_set(&self.groups_cache, out.clone());
        Ok(out)
    }

    fn fetch_groups(&self) -> Result<Vec<ZhihuishuGroup>> {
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
        let mut jobs = Vec::new();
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
            jobs.push((course_id, course_name, term));
        }

        // 每门课一次 relation 请求；并行把冷启动从「课程数 × RTT」压到「≈1 × RTT」。
        let results: Vec<Result<Vec<ZhihuishuGroup>>> = std::thread::scope(|scope| {
            jobs.iter()
                .map(|(course_id, course_name, term)| {
                    scope.spawn(|| self.fetch_course_groups(course_id, course_name, term))
                })
                .map(|handle| handle.join().expect("智慧树群列表线程"))
                .collect()
        });

        let mut out = Vec::new();
        for result in results {
            for group in result? {
                if out
                    .iter()
                    .any(|existing: &ZhihuishuGroup| existing.id == group.id)
                {
                    continue;
                }
                out.push(group);
            }
        }
        Ok(out)
    }

    fn fetch_course_groups(
        &self,
        course_id: &str,
        course_name: &str,
        term: &str,
    ) -> Result<Vec<ZhihuishuGroup>> {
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
        let mut out = Vec::new();
        for item in items {
            if item.get("appType").and_then(Value::as_str) != Some("GROUP_CHAT") {
                continue;
            }
            let Some(group_id) = item.get("friendNid").and_then(Value::as_str) else {
                continue;
            };
            let name = item
                .get("friendNickName")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(course_name)
                .to_owned();
            let avatar = item
                .get("friendAvatar")
                .and_then(Value::as_str)
                .and_then(|text| text.split(',').next())
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            out.push(ZhihuishuGroup {
                id: group_id.to_owned(),
                course_id: course_id.to_owned(),
                course_name: course_name.to_owned(),
                name,
                avatar,
                unread: item
                    .get("unreadMsgNumber")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
            });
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
        let days = days.max(1);
        let limit = limit.max(1);
        let cache_key = format!("{group_id}|{days}|{limit}");
        {
            let guard = self
                .history_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = guard.get(&cache_key)
                && entry.at.elapsed() < HISTORY_TTL
            {
                return Ok(entry.value.clone());
            }
        }
        let collected = self.fetch_history(group_id, days, limit)?;
        {
            let mut guard = self
                .history_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(
                cache_key,
                TtlEntry {
                    at: Instant::now(),
                    value: collected.clone(),
                },
            );
        }
        Ok(collected)
    }

    /// 下载附件（polymas OSS / TIM CDN 公开直读，不带登录态）。
    /// 白名单校验含重定向逐跳；单文件上限 [`MEDIA_MAX_BYTES`]。
    pub fn download_media(&self, attachment: &MediaAttachment) -> Result<MediaPayload> {
        let url = url::Url::parse(&attachment.url).context("附件 url 非法")?;
        ensure!(media_host_allowed("zhihuishu", &url), "附件域名不在白名单");
        let client = Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 4 {
                    attempt.stop()
                } else if media_host_allowed("zhihuishu", attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .context("构建媒体下载 client 失败")?;
        let response = client
            .get(url)
            .header("User-Agent", "Mozilla/5.0")
            .send()
            .context("智慧树附件下载失败")?;
        ensure!(
            response.status().is_success(),
            "智慧树附件上游返回 {}",
            response.status()
        );
        if let Some(length) = response.content_length()
            && length > MEDIA_MAX_BYTES as u64
        {
            bail!("附件超过大小上限");
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        let bytes = response.bytes().context("智慧树附件读取失败")?;
        ensure!(bytes.len() <= MEDIA_MAX_BYTES, "附件超过大小上限");
        Ok(MediaPayload {
            content_type,
            bytes: bytes.to_vec(),
        })
    }

    fn fetch_history(
        &self,
        group_id: &str,
        days: i64,
        limit: usize,
    ) -> Result<Vec<ZhihuishuMessage>> {
        let now = chrono::Utc::now().timestamp_millis();
        let start = now - days * 24 * 3600 * 1000;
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

/// 解析一条历史消息。系统提示 → `system`；撤回 → `recalled`（text 空）；附件按类型映射。
fn parse_history_item(item: &Value) -> Option<ZhihuishuMessage> {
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
    let msg_key = item
        .get("msgKey")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if item.get("msgStatus").and_then(Value::as_str) == Some("REVOKE") {
        return Some(ZhihuishuMessage {
            id,
            sender_id,
            sender_name,
            timestamp,
            text: String::new(),
            kind: MessageKind::Recalled,
            seq,
            msg_key,
            attachment: None,
        });
    }

    let custom_type = item
        .get("customMsgType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let raw_text = item
        .get("msgText")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let msg_type = item
        .get("msgType")
        .and_then(Value::as_str)
        .unwrap_or_default();

    if custom_type == "SYSTEM_MSG" || msg_type == "TIMGroupTipElem" {
        let text = ensure_message_text(MessageKind::System, raw_text);
        return Some(ZhihuishuMessage {
            id,
            // 系统条的发送者 = 动作主体（加入者/操作者）：上游 fromUserNid /
            // fromUserInfo.name 就是本人，前端用它补「何毅 加入群聊」的主语。
            // kind=system 仍居中灰条、不带头像气泡。
            sender_id,
            sender_name,
            timestamp,
            text,
            kind: MessageKind::System,
            seq,
            msg_key,
            attachment: None,
        });
    }

    let (kind, text, attachment) =
        classify_zhihuishu_payload(msg_type, &raw_text, item.get("resources"));
    Some(ZhihuishuMessage {
        id,
        sender_id,
        sender_name,
        timestamp,
        text: ensure_message_text(kind, text),
        kind,
        seq,
        msg_key,
        attachment,
    })
}

fn classify_zhihuishu_payload(
    msg_type: &str,
    raw_text: &str,
    resources: Option<&Value>,
) -> (MessageKind, String, Option<MediaAttachment>) {
    if let Some((kind, label, attachment)) = classify_zhihuishu_resources(resources) {
        let text = if !raw_text.trim().is_empty() {
            raw_text.to_owned()
        } else {
            label
        };
        return (kind, text, attachment);
    }
    let (kind, text) = match msg_type {
        "TIMTextElem" => (MessageKind::Text, raw_text.to_owned()),
        "TIMImageElem" => (
            MessageKind::Image,
            non_empty_or(raw_text, message_kind_placeholder(MessageKind::Image)),
        ),
        "TIMSoundElem" | "TIMAudioElem" => (
            MessageKind::Audio,
            non_empty_or(raw_text, message_kind_placeholder(MessageKind::Audio)),
        ),
        "TIMVideoFileElem" | "TIMVideoElem" => (
            MessageKind::Video,
            non_empty_or(raw_text, message_kind_placeholder(MessageKind::Video)),
        ),
        "TIMFileElem" => (
            MessageKind::File,
            non_empty_or(raw_text, message_kind_placeholder(MessageKind::File)),
        ),
        "TIMFaceElem" => (MessageKind::Other, non_empty_or(raw_text, "[表情]")),
        "TIMLocationElem" => (MessageKind::Other, non_empty_or(raw_text, "[位置]")),
        "TIMCustomElem" => (MessageKind::Other, non_empty_or(raw_text, "[卡片]")),
        _ if !raw_text.trim().is_empty() => (MessageKind::Text, raw_text.to_owned()),
        _ => (MessageKind::Other, "[非文本消息]".to_owned()),
    };
    (kind, text, None)
}

fn classify_zhihuishu_resources(
    resources: Option<&Value>,
) -> Option<(MessageKind, String, Option<MediaAttachment>)> {
    let list = resources
        .and_then(Value::as_array)
        .filter(|v| !v.is_empty())?;
    let mut best: Option<(MessageKind, String, Option<MediaAttachment>)> = None;
    for item in list {
        let resource_type = item
            .get("resourceType")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let content = item
            .get("resourceContent")
            .and_then(Value::as_str)
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .unwrap_or(Value::Null);
        let file_name = content
            .get("fileName")
            .or_else(|| content.get("linkTitle"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let url = content
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("http"))
            .unwrap_or_default();
        let attachment = if url.is_empty() {
            None
        } else {
            let size = content.get("fileSize").and_then(Value::as_u64);
            let name = (!file_name.is_empty()).then(|| file_name.to_owned());
            let mime = mime_from_filename(file_name).map(str::to_owned);
            Some(MediaAttachment {
                url: url.to_owned(),
                secret: None,
                name,
                size,
                mime,
            })
        };
        let (kind, label) = match resource_type {
            "ImageElem" | "TIMImageElem" => (
                MessageKind::Image,
                non_empty_or(file_name, message_kind_placeholder(MessageKind::Image)),
            ),
            "SoundElem" | "TIMSoundElem" | "AudioElem" => (
                MessageKind::Audio,
                non_empty_or(file_name, message_kind_placeholder(MessageKind::Audio)),
            ),
            "VideoFileElem" | "TIMVideoFileElem" | "VideoElem" => (
                MessageKind::Video,
                non_empty_or(file_name, message_kind_placeholder(MessageKind::Video)),
            ),
            "FileElem" | "TIMFileElem" => {
                let kind = message_kind_from_filename(file_name).unwrap_or(MessageKind::File);
                (
                    kind,
                    non_empty_or(file_name, message_kind_placeholder(kind)),
                )
            }
            other if !other.is_empty() => (
                MessageKind::Other,
                if file_name.is_empty() {
                    format!("[{other}]")
                } else {
                    file_name.to_owned()
                },
            ),
            _ => {
                let kind = message_kind_from_filename(file_name).unwrap_or(MessageKind::Other);
                (
                    kind,
                    non_empty_or(file_name, message_kind_placeholder(kind)),
                )
            }
        };
        // 多附件时优先图片/音视频，其次文件。
        let rank = |k: MessageKind| match k {
            MessageKind::Image => 4,
            MessageKind::Video => 3,
            MessageKind::Audio => 2,
            MessageKind::File => 1,
            _ => 0,
        };
        if best.as_ref().is_none_or(|(k, _, _)| rank(kind) >= rank(*k)) {
            best = Some((kind, label, attachment));
        }
    }
    best
}

fn non_empty_or(text: &str, fallback: &str) -> String {
    if text.trim().is_empty() {
        fallback.to_owned()
    } else {
        text.to_owned()
    }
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
    fn ttl_cache_hit_and_expire() {
        let slot: Mutex<Option<TtlEntry<i32>>> = Mutex::new(None);
        assert!(cache_get(&slot, Duration::from_secs(10)).is_none());
        cache_set(&slot, 7);
        assert_eq!(cache_get(&slot, Duration::from_secs(10)), Some(7));
        // 过期：把 at 拨到很久以前
        {
            let mut guard = slot.lock().unwrap();
            if let Some(entry) = guard.as_mut() {
                entry.at = Instant::now() - Duration::from_secs(60);
            }
        }
        assert!(cache_get(&slot, Duration::from_secs(10)).is_none());
    }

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
    fn maps_system_and_revoked_kinds() {
        let system = json!({
            "nid": "s1",
            "fromUserNid": "u",
            "msgType": "TIMGroupTipElem",
            "customMsgType": "SYSTEM_MSG",
            "msgText": "加入群聊",
            "msgTime": "2026-11-03 10:49:06",
            "msgStatus": "SHOW",
            "msgId": "sys-1",
            "fromUserInfo": {"name": "谁"},
        });
        let message = parse_history_item(&system).expect("system");
        assert_eq!(message.kind, MessageKind::System);
        assert_eq!(message.text, "加入群聊");
        // 系统条保留动作主体（加入者），前端用它补主语。
        assert_eq!(message.sender_id, "u");
        assert_eq!(message.sender_name.as_deref(), Some("谁"));

        let revoked = json!({
            "nid": "r1",
            "fromUserNid": "u2",
            "msgType": "TIMTextElem",
            "customMsgType": "TIM_NORM_MSG",
            "msgText": "hello",
            "msgTime": "2026-11-03 10:49:06",
            "msgStatus": "REVOKE",
            "msgId": "rev-1",
            "fromUserInfo": {"name": "张三"},
        });
        let message = parse_history_item(&revoked).expect("revoked");
        assert_eq!(message.kind, MessageKind::Recalled);
        assert_eq!(message.text, "");
        assert_eq!(message.sender_id, "u2");
        assert_eq!(message.sender_name.as_deref(), Some("张三"));
    }

    #[test]
    fn maps_file_resource_image_by_extension() {
        let item = json!({
            "nid": "n1",
            "fromUserNid": "u1",
            "msgType": "TIMCustomElem",
            "customMsgType": "GROUP_MSG",
            "msgText": "",
            "msgTime": "2026-11-14 23:27:14",
            "msgStatus": "SHOW",
            "msgId": "img-1",
            "resources": [{
                "resourceType": "FileElem",
                "resourceContent": "{\"url\":\"https://example.com/a.jpg\",\"fileName\":\"img_1.jpg\",\"fileSize\":12}"
            }]
        });
        let message = parse_history_item(&item).expect("image");
        assert_eq!(message.kind, MessageKind::Image);
        assert_eq!(message.text, "img_1.jpg");
        let attachment = message.attachment.expect("attachment");
        assert_eq!(attachment.url, "https://example.com/a.jpg");
        assert_eq!(attachment.name.as_deref(), Some("img_1.jpg"));
        assert_eq!(attachment.size, Some(12));
        assert_eq!(attachment.mime.as_deref(), Some("image/jpeg"));
    }

    #[test]
    fn parses_time_with_china_offset() {
        assert_eq!(
            parse_platform_time("2026-01-01 00:00:00"),
            Some(1767196800000)
        );
    }
}
