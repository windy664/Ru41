//! 学习通群聊（环信群）只读/管理接口。
//!
//! 2026-12 实测：
//! - 群列表：`contactsyd /pc/contacts/getJoinedChatgroups`（32 位 Chaoxing 群 id）
//! - 群成员：`contactsyd /pc/contacts/getChatgroupMembers?chatgroupId=`
//! - 建群：`learn /apis/im/creatChatGroupsForH5`（返回 Easemob 数字群 id）
//! - 改名：`learn /apis/im/updatetChatGroupName?groupid=<em id>`（form `groupname`）
//!
//! 两套群 id：
//! - `id`（32 位 hex）= 通讯录/成员接口用；
//! - `em_group_id`（数字）= 建群/改名/解散/历史/发消息用。
//!
//! - 历史、解散、成员管理走 Easemob REST；
//! - 发消息、撤回消息没有 REST，走 `adapters::chaoxing::im` 的 WebSocket 帧。

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::calendar::ChaoxingCalendarClient;
use crate::ports::messaging::{
    MEDIA_MAX_BYTES, MediaAttachment, MediaPayload, MessageKind, ensure_message_text,
    media_host_allowed,
};

const CONTACTS: &str = "https://contactsyd.chaoxing.com";
const LEARN: &str = "https://learn.chaoxing.com";
const EASEMOB: &str = "https://a1-vip6.easemob.com/cx-dev/cxstudy";

/// 学习通群聊（课程班级群 + 自建群）。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatGroup {
    /// Chaoxing 32 位群 id（成员接口用）。
    pub id: String,
    /// Easemob 数字群 id（历史/解散/成员管理用）；通讯录映射不到时为 None。
    pub em_group_id: Option<String>,
    pub name: String,
    pub avatar: Option<String>,
    pub disabled: bool,
}

/// 群成员（uid=环信账号，puid=学习通网页 id）。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct GroupMember {
    pub uid: String,
    pub puid: String,
    pub name: String,
    pub avatar: Option<String>,
}

/// 建群结果：Easemob 数字群 id + 通讯录里对应的 Chaoxing 群（可能延迟可见）。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct CreatedGroup {
    pub em_group_id: String,
    pub group: Option<ChatGroup>,
}

#[derive(Clone, Debug)]
struct ImToken {
    puid: String,
    uid: String,
    hx_token: String,
}

/// 学习通群聊客户端；会话复用 `ChaoxingCalendarClient` 的 Cookie/登录。
#[derive(Clone)]
pub struct ChaoxingGroupClient {
    session: ChaoxingCalendarClient,
    /// 合并后的群列表短缓存（成员集匹配要多打几次上游）。
    groups_cache: GroupsCache,
    /// 群成员短缓存：历史补 sender_name / 找人聚合都会反复读。
    members_cache: MembersCache,
}

/// 群列表缓存 TTL：建群/改名/解散会主动失效。
const GROUPS_TTL: Duration = Duration::from_secs(60);
/// 群成员缓存 TTL：邀请/移除会主动失效。
const MEMBERS_TTL: Duration = Duration::from_secs(60);

type GroupsCache = Arc<Mutex<Option<(Instant, Vec<ChatGroup>)>>>;
type MembersCache = Arc<Mutex<HashMap<String, (Instant, Vec<GroupMember>)>>>;

impl ChaoxingGroupClient {
    pub fn new(
        phone: Option<String>,
        password: Option<String>,
        cookie_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            session: ChaoxingCalendarClient::new(phone, password, cookie_path),
            groups_cache: Arc::new(Mutex::new(None)),
            members_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn can_open(&self) -> bool {
        self.session.can_open()
    }

    fn http(&self) -> &reqwest::blocking::Client {
        self.session.http()
    }

    fn im_token(&self) -> Result<ImToken> {
        let value: Value = self
            .http()
            .get(format!("{LEARN}/apis/user/getUserImToken"))
            .query(&[("crossOrigin", "true")])
            .header("Referer", "https://fe.chaoxing.com/front/webim/")
            .send()
            .context("学习通 getUserImToken 请求失败")?
            .json()
            .context("学习通 getUserImToken 响应不是 JSON")?;
        ensure!(
            value.get("result").and_then(Value::as_i64) == Some(1),
            "学习通 getUserImToken 失败: {}",
            value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        let msg = value.get("msg").context("缺少 msg")?;
        let puid = json_str(msg.get("puid")).context("缺少 puid")?;
        let uid = json_str(msg.get("uid")).context("缺少 uid")?;
        let hx_token = msg
            .get("hxToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("缺少 hxToken")?
            .to_owned();
        Ok(ImToken {
            puid,
            uid,
            hx_token,
        })
    }

    /// 已加入的群（课程班级群 + 自建群）。
    ///
    /// 名字/头像以 Easemob 为准：通讯录 `groupname` 对未命名群给的是
    /// 「成员姓名拼接」，`pic` 是成员头像拼接；真实群名在 Easemob `name` 或
    /// `description.courseInfo.coursename`，真实群头像在 `courseInfo.imageUrl`。
    /// 通讯录 32 位 id 与 Easemob 数字 id 没有公开换算关系：先按群名/课程名
    /// 配对，配不上的用**成员 uid 集合**相等配对（两边成员接口都实测可用）。
    pub fn list_groups(&self) -> Result<Vec<ChatGroup>> {
        {
            let guard = self
                .groups_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((at, groups)) = guard.as_ref()
                && at.elapsed() < GROUPS_TTL
            {
                return Ok(groups.clone());
            }
        }
        let groups = self.fetch_groups()?;
        let mut guard = self
            .groups_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some((Instant::now(), groups.clone()));
        Ok(groups)
    }

    fn invalidate_members(&self, chat_group_id: &str) {
        let mut guard = self
            .members_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(chat_group_id);
    }

    fn invalidate_groups(&self) {
        let mut guard = self
            .groups_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    fn fetch_groups(&self) -> Result<Vec<ChatGroup>> {
        self.session.ensure_login()?;
        let value: Value = self
            .http()
            .get(format!("{CONTACTS}/pc/contacts/getJoinedChatgroups"))
            .header("Referer", format!("{CONTACTS}/pc/contacts/home"))
            .header("X-Requested-With", "XMLHttpRequest")
            .send()
            .context("学习通群列表请求失败")?
            .json()
            .context("学习通群列表响应不是 JSON")?;
        ensure!(
            value.get("result").and_then(Value::as_i64) == Some(1),
            "学习通群列表失败: {}",
            value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        let mut contacts = Vec::new();
        if let Some(list) = value.pointer("/msg/list").and_then(Value::as_array) {
            for item in list {
                let Some(id) = json_str(item.get("groupid")) else {
                    continue;
                };
                contacts.push(ContactRaw {
                    id,
                    name: item
                        .get("groupname")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    avatar: item
                        .get("pic")
                        .and_then(Value::as_str)
                        .and_then(|s| s.split(';').next())
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    disabled: item
                        .get("disabled")
                        .map(|v| match v {
                            Value::Bool(b) => *b,
                            Value::String(s) => s == "true",
                            _ => false,
                        })
                        .unwrap_or(false),
                });
            }
        }
        let token = self.im_token()?;
        let ems = self.em_group_details(&token)?;
        // 名字/课程名能配对的不用拉成员；剩下的才比成员集。
        let em_names: Vec<&str> = ems
            .iter()
            .flat_map(|e| [e.name.as_str(), e.course_name.as_str()])
            .filter(|s| !s.is_empty())
            .collect();
        let contact_names: Vec<&str> = contacts
            .iter()
            .map(|c| c.name.as_str())
            .filter(|s| !s.is_empty())
            .collect();
        let mut contact_uids: HashMap<String, Vec<String>> = HashMap::new();
        for contact in &contacts {
            if contact.name.is_empty() || em_names.contains(&contact.name.as_str()) {
                continue;
            }
            if let Ok(members) = self.list_members(&contact.id) {
                contact_uids.insert(
                    contact.id.clone(),
                    members.into_iter().map(|m| m.uid).collect(),
                );
            }
        }
        let mut em_uids: HashMap<String, Vec<String>> = HashMap::new();
        for em in &ems {
            if (!em.name.is_empty() && contact_names.contains(&em.name.as_str()))
                || (!em.course_name.is_empty() && contact_names.contains(&em.course_name.as_str()))
            {
                continue;
            }
            if let Ok(users) = self.em_group_users(&token, &em.id) {
                em_uids.insert(em.id.clone(), users);
            }
        }
        Ok(merge_groups(contacts, ems, &contact_uids, &em_uids))
    }

    /// Easemob 已加入群（含课程名/群头像）；`name` 可能为空（未命名群）。
    fn em_group_details(&self, token: &ImToken) -> Result<Vec<EmRaw>> {
        let value: Value = self
            .http()
            .get(format!(
                "{EASEMOB}/users/{}/joined_chatgroups?detail=true&version=v3&pagenum=1&pagesize=200",
                token.uid
            ))
            .header("Authorization", format!("Bearer {}", token.hx_token))
            .header("User-Agent", "Easemob-SDK(Android) 4.9.0.1")
            .send()
            .context("学习通 Easemob 群列表请求失败")?
            .json()
            .context("学习通 Easemob 群列表响应不是 JSON")?;
        let mut out = Vec::new();
        if let Some(list) = value.get("data").and_then(Value::as_array) {
            for item in list {
                let Some(id) = json_str(item.get("id")) else {
                    continue;
                };
                let course = item
                    .get("description")
                    .and_then(Value::as_str)
                    .and_then(|text| serde_json::from_str::<Value>(text).ok())
                    .and_then(|desc| desc.pointer("/courseInfo").cloned())
                    .unwrap_or(Value::Null);
                out.push(EmRaw {
                    id,
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    course_name: course
                        .get("coursename")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    image_url: course
                        .get("imageUrl")
                        .and_then(Value::as_str)
                        .filter(|s| s.starts_with("http"))
                        .map(str::to_owned),
                    owner: json_str(item.get("owner")).unwrap_or_default(),
                    disabled: item
                        .get("disabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                });
            }
        }
        Ok(out)
    }

    /// Easemob REST 群成员 uid（`data[].member`），用于成员集配对。
    fn em_group_users(&self, token: &ImToken, em_group_id: &str) -> Result<Vec<String>> {
        let value: Value = self
            .http()
            .get(format!("{EASEMOB}/chatgroups/{em_group_id}/users"))
            .header("Authorization", format!("Bearer {}", token.hx_token))
            .header("User-Agent", "Easemob-SDK(Android) 4.9.0.1")
            .send()
            .context("学习通 Easemob 群成员请求失败")?
            .json()
            .context("学习通 Easemob 群成员响应不是 JSON")?;
        Ok(value
            .pointer("/data")
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|item| {
                        item.get("member")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// 群成员；必须传 Chaoxing 32 位群 id（不是 Easemob 数字 id）。
    pub fn list_members(&self, chat_group_id: &str) -> Result<Vec<GroupMember>> {
        ensure!(!chat_group_id.trim().is_empty(), "群 id 不能为空");
        {
            let guard = self
                .members_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((at, members)) = guard.get(chat_group_id)
                && at.elapsed() < MEMBERS_TTL
            {
                return Ok(members.clone());
            }
        }
        self.session.ensure_login()?;
        let value: Value = self
            .http()
            .get(format!("{CONTACTS}/pc/contacts/getChatgroupMembers"))
            .query(&[
                ("chatgroupId", chat_group_id.to_owned()),
                ("pageSize", "500".to_owned()),
                ("page", "0".to_owned()),
            ])
            .header("Referer", format!("{CONTACTS}/pc/contacts/home"))
            .header("X-Requested-With", "XMLHttpRequest")
            .send()
            .context("学习通群成员请求失败")?
            .json()
            .context("学习通群成员响应不是 JSON")?;
        ensure!(
            value.get("result").and_then(Value::as_i64) == Some(1),
            "学习通群成员失败: {}",
            value
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        let mut out = Vec::new();
        if let Some(list) = value.pointer("/msg/list").and_then(Value::as_array) {
            for item in list {
                let (Some(uid), Some(puid)) =
                    (json_str(item.get("uid")), json_str(item.get("puid")))
                else {
                    continue;
                };
                out.push(GroupMember {
                    uid,
                    puid,
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    avatar: item
                        .get("pic")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                });
            }
        }
        let mut guard = self
            .members_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(chat_group_id.to_owned(), (Instant::now(), out.clone()));
        Ok(out)
    }

    /// 新建群聊（只传群名；成员邀请走 App/WebIM，暂不开放 HTTP）。
    pub fn create_group(&self, name: &str) -> Result<CreatedGroup> {
        self.invalidate_groups();
        let name = name.trim();
        ensure!(!name.is_empty(), "群名不能为空");
        ensure!(name.chars().count() <= 100, "群名过长");
        self.session.ensure_login()?;
        let token = self.im_token()?;
        let before: std::collections::BTreeSet<String> = self
            .list_groups()?
            .into_iter()
            .map(|group| group.id)
            .collect();
        let value: Value = self
            .http()
            .post(format!("{LEARN}/apis/im/creatChatGroupsForH5"))
            .query(&[
                ("puid", token.puid.clone()),
                ("token", token.hx_token.clone()),
                ("owner", token.puid.clone()),
            ])
            .form(&[("groupname", name)])
            .header("Referer", "https://fe.chaoxing.com/front/webim/")
            .send()
            .context("学习通建群请求失败")?
            .json()
            .context("学习通建群响应不是 JSON")?;
        ensure!(
            value.get("result").and_then(Value::as_i64) == Some(1),
            "学习通建群失败: {}",
            value
                .get("errorMsg")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        let em_group_id = value
            .pointer("/msg/groupid")
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .or_else(|| value.get("msg").and_then(Value::as_str).map(str::to_owned))
            .context("建群响应缺少 groupid")?;
        // 建群后通讯录可能稍有延迟；找不到就返回 group=None，前端刷新列表即可。
        let group = self.list_groups().ok().and_then(|groups| {
            groups
                .into_iter()
                .find(|group| group.name == name && !before.contains(&group.id))
        });
        Ok(CreatedGroup { em_group_id, group })
    }

    /// 改群名；`em_group_id` 是建群返回的 Easemob 数字 id。
    pub fn rename_group(&self, em_group_id: &str, name: &str) -> Result<()> {
        self.invalidate_groups();
        let name = name.trim();
        ensure!(!name.is_empty(), "群名不能为空");
        ensure!(!em_group_id.trim().is_empty(), "群 id 不能为空");
        self.session.ensure_login()?;
        let token = self.im_token()?;
        let value: Value = self
            .http()
            .post(format!("{LEARN}/apis/im/updatetChatGroupName"))
            .query(&[
                ("puid", token.puid.clone()),
                ("token", token.hx_token.clone()),
                ("groupid", em_group_id.to_owned()),
            ])
            .form(&[("groupname", name)])
            .header("Referer", "https://fe.chaoxing.com/front/webim/")
            .send()
            .context("学习通改群名请求失败")?
            .json()
            .context("学习通改群名响应不是 JSON")?;
        ensure!(
            value.get("result").and_then(Value::as_i64) == Some(1),
            "学习通改群名失败: {}",
            value
                .get("errorMsg")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        Ok(())
    }

    /// 群历史消息（Easemob 漫游）。`em_group_id` 用 Easemob 数字 id。
    /// 返回最近 `limit` 条文本消息，按时间升序。
    pub fn history(&self, em_group_id: &str, days: i64, limit: usize) -> Result<Vec<ChatMessage>> {
        ensure!(!em_group_id.trim().is_empty(), "群 id 不能为空");
        self.session.ensure_login()?;
        let token = self.im_token()?;
        let now = chrono::Utc::now().timestamp_millis();
        let start = now - days.max(1) * 24 * 3600 * 1000;
        let value: Value = self
            .http()
            .post(format!("{EASEMOB}/users/{}/messageroaming", token.uid))
            .header("Authorization", format!("Bearer {}", token.hx_token))
            .header("User-Agent", "Easemob-SDK(Android) 4.9.0.1")
            .json(&json!({
                "end": now,
                "queue": format!("{em_group_id}@conference.easemob.com"),
                "start": start,
            }))
            .send()
            .context("学习通群历史请求失败")?
            .json()
            .context("学习通群历史响应不是 JSON")?;
        let mut out = Vec::new();
        if let Some(list) = value.pointer("/data/msgs").and_then(Value::as_array) {
            for item in list {
                let Some(raw) = item.get("msg").and_then(Value::as_str) else {
                    continue;
                };
                if let Some(msg) = decode_roaming_message(raw) {
                    out.push(msg);
                }
            }
        }
        out.sort_by_key(|m| m.timestamp);
        if out.len() > limit {
            out.drain(..out.len() - limit);
        }
        Ok(out)
    }

    /// 下载附件（环信 chatfiles）：Bearer hxToken + share-secret。
    /// 白名单校验含重定向逐跳；单文件上限 [`MEDIA_MAX_BYTES`]。
    pub fn download_media(&self, attachment: &MediaAttachment) -> Result<MediaPayload> {
        let url = url::Url::parse(&attachment.url).context("附件 url 非法")?;
        ensure!(media_host_allowed("chaoxing", &url), "附件域名不在白名单");
        self.session.ensure_login()?;
        let token = self.im_token()?;
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() >= 4 {
                    attempt.stop()
                } else if media_host_allowed("chaoxing", attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .context("构建媒体下载 client 失败")?;
        let mut request = client
            .get(url)
            .header("Authorization", format!("Bearer {}", token.hx_token))
            .header("User-Agent", "Easemob-SDK(Android) 4.9.0.1");
        if let Some(secret) = &attachment.secret {
            request = request.header("share-secret", secret.clone());
        }
        let response = request.send().context("学习通附件下载失败")?;
        ensure!(
            response.status().is_success(),
            "学习通附件上游返回 {}",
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
        let bytes = response.bytes().context("学习通附件读取失败")?;
        ensure!(bytes.len() <= MEDIA_MAX_BYTES, "附件超过大小上限");
        Ok(MediaPayload {
            content_type,
            bytes: bytes.to_vec(),
        })
    }

    /// 解散群（群主）。`em_group_id` 用 Easemob 数字 id；只应对自建群调用。
    pub fn dissolve_group(&self, em_group_id: &str) -> Result<()> {
        self.invalidate_groups();
        ensure!(!em_group_id.trim().is_empty(), "群 id 不能为空");
        self.session.ensure_login()?;
        let token = self.im_token()?;
        let resource = format!(
            "webim_webim_web_{:032x}-{}",
            rand::random::<u128>(),
            token.uid
        );
        let value: Value = self
            .http()
            .delete(format!("{EASEMOB}/chatgroups/{em_group_id}"))
            .query(&[("version", "v3"), ("resource", resource.as_str())])
            .header("Authorization", format!("Bearer {}", token.hx_token))
            .header("User-Agent", "Easemob-SDK(Android) 4.9.0.1")
            .send()
            .context("学习通解散群请求失败")?
            .json()
            .context("学习通解散群响应不是 JSON")?;
        ensure!(
            value.pointer("/data/success").and_then(Value::as_bool) == Some(true),
            "学习通解散群失败: {}",
            value
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        Ok(())
    }

    /// 发一条群文本消息。走环信 WebSocket（没有 REST）。
    pub fn send_text(&self, em_group_id: &str, text: &str) -> Result<ChatMessage> {
        ensure!(!em_group_id.trim().is_empty(), "群 id 不能为空");
        ensure!(!text.trim().is_empty(), "消息内容不能为空");
        self.session.ensure_login()?;
        let token = self.im_token()?;
        let encrypt_str = self.encrypt_str(&token, em_group_id)?;
        let uid = token.uid.clone();
        let hx_token = token.hx_token.clone();
        let group = em_group_id.to_owned();
        let body = text.to_owned();
        let sent = crate::adapters::chaoxing::im::block_on(async move {
            crate::adapters::chaoxing::im::send_text(&uid, &hx_token, &encrypt_str, &group, &body)
                .await
        })?;
        Ok(ChatMessage {
            id: sent.id,
            from: token.uid,
            to: em_group_id.to_owned(),
            timestamp: sent.timestamp,
            text: text.to_owned(),
            kind: MessageKind::Text,
            attachment: None,
        })
    }

    /// 撤回群消息。`message_id` 用历史接口返回的服务端 id。
    pub fn recall_message(&self, em_group_id: &str, message_id: &str) -> Result<()> {
        ensure!(!em_group_id.trim().is_empty(), "群 id 不能为空");
        ensure!(!message_id.trim().is_empty(), "消息 id 不能为空");
        self.session.ensure_login()?;
        let token = self.im_token()?;
        let target = self
            .history(em_group_id, 30, 500)?
            .into_iter()
            .find(|msg| msg.id == message_id)
            .with_context(|| format!("最近 30 天找不到消息 {message_id}"))?;
        let encrypt_str = self.encrypt_str(&token, em_group_id)?;
        let uid = token.uid.clone();
        let hx_token = token.hx_token.clone();
        let group = em_group_id.to_owned();
        let id = target.id.clone();
        let timestamp = target.timestamp;
        crate::adapters::chaoxing::im::block_on(async move {
            crate::adapters::chaoxing::im::recall(
                &uid,
                &hx_token,
                &encrypt_str,
                &group,
                &id,
                timestamp,
            )
            .await
        })?;
        // 环信是异步落库；给一点时间再确认消息确实从漫游里消失。
        for _ in 0..3 {
            let gone = !self
                .history(em_group_id, 30, 500)?
                .iter()
                .any(|msg| msg.id == message_id);
            if gone {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        bail!("撤回已发送，但消息仍在最近历史里（可能超过可撤回时限）")
    }

    /// WebIM 发消息/撤回都要带 `encryptStr`（按群领取）。
    fn encrypt_str(&self, token: &ImToken, em_group_id: &str) -> Result<String> {
        let value: Value = self
            .http()
            .post("https://im.chaoxing.com/webim/message/getEncryptStrList?crossOrigin=true")
            .header("Referer", "https://fe.chaoxing.com/front/webim/")
            .json(&json!({
                "chatList": [{"chatId": em_group_id, "isGroup": true}],
            }))
            .send()
            .context("学习通获取消息加密串失败")?
            .json()
            .context("学习通获取消息加密串响应不是 JSON")?;
        let encrypt_str = value
            .pointer("/data/list/0/encryptStr")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .with_context(|| {
                format!(
                    "学习通没有返回消息加密串（登录态可能失效）: uid={}",
                    token.uid
                )
            })?;
        Ok(encrypt_str)
    }

    /// 邀请成员（**未做生产测试**：请用另一个账号/测试群验证）。
    /// `uids` 是群成员接口返回的 Easemob `uid`，不是 puid。
    pub fn add_members(&self, em_group_id: &str, uids: &[String]) -> Result<()> {
        self.invalidate_members(em_group_id);
        ensure!(!em_group_id.trim().is_empty(), "群 id 不能为空");
        ensure!(!uids.is_empty(), "成员列表不能为空");
        self.session.ensure_login()?;
        let token = self.im_token()?;
        let resource = format!(
            "webim_webim_web_{:032x}-{}",
            rand::random::<u128>(),
            token.uid
        );
        let value: Value = self
            .http()
            .post(format!("{EASEMOB}/chatgroups/{em_group_id}/users"))
            .query(&[("resource", resource.as_str())])
            .header("Authorization", format!("Bearer {}", token.hx_token))
            .header("User-Agent", "Easemob-SDK(Android) 4.9.0.1")
            .header("Content-Type", "application/json")
            .json(&json!({ "usernames": uids }))
            .send()
            .context("学习通邀请群成员请求失败")?
            .json()
            .context("学习通邀请群成员响应不是 JSON")?;
        ensure!(
            value.get("error").is_none(),
            "学习通邀请群成员失败: {}",
            value
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        Ok(())
    }

    /// 移除成员（**未做生产测试**：请用另一个账号/测试群验证）。
    /// `uid` 是 Easemob uid；群主不能移除自己（解散用 dissolve）。
    pub fn remove_member(&self, em_group_id: &str, uid: &str) -> Result<()> {
        self.invalidate_members(em_group_id);
        ensure!(!em_group_id.trim().is_empty(), "群 id 不能为空");
        ensure!(!uid.trim().is_empty(), "成员 uid 不能为空");
        self.session.ensure_login()?;
        let token = self.im_token()?;
        let resource = format!(
            "webim_webim_web_{:032x}-{}",
            rand::random::<u128>(),
            token.uid
        );
        let value: Value = self
            .http()
            .delete(format!("{EASEMOB}/chatgroups/{em_group_id}/users/{uid}"))
            .query(&[("resource", resource.as_str())])
            .header("Authorization", format!("Bearer {}", token.hx_token))
            .header("User-Agent", "Easemob-SDK(Android) 4.9.0.1")
            .send()
            .context("学习通移除群成员请求失败")?
            .json()
            .context("学习通移除群成员响应不是 JSON")?;
        ensure!(
            value.get("error").is_none(),
            "学习通移除群成员失败: {}",
            value
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("未知原因")
        );
        Ok(())
    }

    /// 建群 / 改名都需要 Easemob token；调试时可直接看。
    pub fn debug_im_token(&self) -> Result<(String, String)> {
        self.session.ensure_login()?;
        let token = self.im_token()?;
        Ok((token.puid, token.hx_token))
    }
}

/// 通讯录群原始字段（`groupname` 可能是成员姓名拼接，`pic` 是成员头像拼接）。
struct ContactRaw {
    id: String,
    name: String,
    avatar: Option<String>,
    disabled: bool,
}

/// Easemob 群原始字段（真实群名/课程名/群头像在这里）。
struct EmRaw {
    id: String,
    name: String,
    course_name: String,
    image_url: Option<String>,
    /// 群主 uid：通讯录成员表含群主，Easemob users 表不含，配对时要容忍。
    owner: String,
    disabled: bool,
}

/// 通讯录 ↔ Easemob 配对：先群名/课程名，再成员 uid 集合相等。
/// 名字优先 Easemob `name` → 课程名 → 通讯录名；头像优先课程图 → 通讯录首图。
fn merge_groups(
    contacts: Vec<ContactRaw>,
    ems: Vec<EmRaw>,
    contact_uids: &HashMap<String, Vec<String>>,
    em_uids: &HashMap<String, Vec<String>>,
) -> Vec<ChatGroup> {
    let mut em_used = vec![false; ems.len()];
    let mut links: Vec<Option<usize>> = vec![None; contacts.len()];
    for (ci, contact) in contacts.iter().enumerate() {
        if contact.name.trim().is_empty() {
            continue;
        }
        for (ei, em) in ems.iter().enumerate() {
            if em_used[ei] {
                continue;
            }
            if (!em.name.is_empty() && em.name == contact.name)
                || (!em.course_name.is_empty() && em.course_name == contact.name)
            {
                em_used[ei] = true;
                links[ci] = Some(ei);
                break;
            }
        }
    }
    let sorted = |uids: &[String]| {
        let mut v = uids.to_vec();
        v.sort();
        v.dedup();
        v
    };
    for (ci, contact) in contacts.iter().enumerate() {
        if links[ci].is_some() {
            continue;
        }
        let Some(cuids) = contact_uids.get(&contact.id) else {
            continue;
        };
        let cset = sorted(cuids);
        if cset.is_empty() {
            continue;
        }
        for (ei, em) in ems.iter().enumerate() {
            if em_used[ei] {
                continue;
            }
            let Some(euids) = em_uids.get(&em.id) else {
                continue;
            };
            let eset = sorted(euids);
            // 群主可能只出现在一边：两种补群主后的集合也认。
            let with_owner = |set: &[String]| {
                let mut v = set.to_vec();
                if !em.owner.is_empty() {
                    v.push(em.owner.clone());
                    v.sort();
                    v.dedup();
                }
                v
            };
            if eset == cset || with_owner(&eset) == cset || eset == with_owner(&cset) {
                em_used[ei] = true;
                links[ci] = Some(ei);
                break;
            }
        }
    }
    let mut out = Vec::new();
    for (ci, contact) in contacts.iter().enumerate() {
        let em = links[ci].map(|ei| &ems[ei]);
        let name = em
            .map(|e| {
                if !e.name.is_empty() {
                    e.name.clone()
                } else if !e.course_name.is_empty() {
                    e.course_name.clone()
                } else {
                    contact.name.clone()
                }
            })
            .unwrap_or_else(|| contact.name.clone());
        out.push(ChatGroup {
            id: contact.id.clone(),
            em_group_id: em.map(|e| e.id.clone()),
            name,
            avatar: em
                .and_then(|e| e.image_url.clone())
                .or_else(|| contact.avatar.clone()),
            disabled: contact.disabled || em.map(|e| e.disabled).unwrap_or(false),
        });
    }
    // 通讯录里没有的 Easemob 群也保留（历史/收发仍可用，成员接口缺 32 位 id）。
    for (ei, em) in ems.iter().enumerate() {
        if em_used[ei] {
            continue;
        }
        let name = if !em.name.is_empty() {
            em.name.clone()
        } else {
            em.course_name.clone()
        };
        if name.is_empty() {
            continue;
        }
        out.push(ChatGroup {
            id: em.id.clone(),
            em_group_id: Some(em.id.clone()),
            name,
            avatar: em.image_url.clone(),
            disabled: em.disabled,
        });
    }
    out
}

fn json_str(value: Option<&Value>) -> Option<String> {
    value.and_then(|v| {
        v.as_str()
            .map(str::to_owned)
            .or_else(|| v.as_i64().map(|n| n.to_string()))
            .or_else(|| v.as_u64().map(|n| n.to_string()))
    })
}

/// 一条群历史消息。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatMessage {
    pub id: String,
    pub from: String,
    pub to: String,
    /// Unix 毫秒（Easemob Meta.timestamp）。
    pub timestamp: i64,
    pub text: String,
    pub kind: MessageKind,
    /// 附件原始信息（内部流转；统一接口只暴露不透明 media id）。
    #[serde(skip)]
    pub attachment: Option<MediaAttachment>,
}

/// 解一条 Easemob 漫游消息（Base64 → Meta → MessageBody → contents）。
fn decode_roaming_message(raw: &str) -> Option<ChatMessage> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(raw).ok()?;
    let mut pos = 0usize;
    let mut id = 0u64;
    let mut from = String::new();
    let mut to = String::new();
    let mut timestamp = 0u64;
    let mut payload = Vec::new();
    while pos < bytes.len() {
        let tag = read_varint(&bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 7;
        match (field, wire) {
            (1, 0) => id = read_varint(&bytes, &mut pos)?,
            // from/to 是嵌套 Peer（appkey/uid/domain/resource），不是纯字符串。
            (2, 2) => {
                let nested = read_bytes(&bytes, &mut pos)?;
                from = parse_easemob_peer(&nested)?;
            }
            (3, 2) => {
                let nested = read_bytes(&bytes, &mut pos)?;
                to = parse_easemob_peer(&nested)
                    .or_else(|| std::str::from_utf8(&nested).ok().map(str::to_owned))
                    .unwrap_or_default();
            }
            (4, 0) => timestamp = read_varint(&bytes, &mut pos)?,
            (6, 2) => payload = read_bytes(&bytes, &mut pos)?,
            _ => skip_field(&bytes, &mut pos, wire)?,
        }
    }
    if payload.is_empty() || from.is_empty() {
        return None;
    }
    let mut text = String::new();
    let mut kind = MessageKind::Other;
    let mut attachment: Option<MediaAttachment> = None;
    let mut p = 0usize;
    while p < payload.len() {
        let tag = read_varint(&payload, &mut p)?;
        let field = tag >> 3;
        let wire = tag & 7;
        if field == 4 && wire == 2 {
            let content = read_bytes(&payload, &mut p)?;
            let parsed = parse_content(&content)?;
            // 多段 contents：撤回/系统优先；否则保留更具体的媒体 kind；文本可拼接。
            if matches!(parsed.kind, MessageKind::Recalled | MessageKind::System) {
                kind = parsed.kind;
                text = parsed.text;
            } else if matches!(parsed.kind, MessageKind::Text) {
                if !parsed.text.is_empty() {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(&parsed.text);
                }
                if kind == MessageKind::Other {
                    kind = MessageKind::Text;
                }
            } else if !matches!(kind, MessageKind::Recalled | MessageKind::System) {
                kind = parsed.kind;
                if text.is_empty() && !parsed.text.is_empty() {
                    text = parsed.text;
                }
            }
            if attachment.is_none() {
                attachment = parsed.attachment;
            }
        } else {
            skip_field(&payload, &mut p, wire)?;
        }
    }
    let text = ensure_message_text(kind, text);
    Some(ChatMessage {
        id: id.to_string(),
        from,
        to,
        timestamp: timestamp as i64,
        text,
        kind,
        attachment,
    })
}

/// Easemob Meta 里的 Peer：field1=appkey, field2=uid, field3=domain, …
/// 成员表与发送都用这里的 uid。
fn parse_easemob_peer(bytes: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    let mut uid = None;
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 7;
        match (field, wire) {
            (2, 2) => uid = Some(read_string(bytes, &mut pos)?),
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }
    uid.filter(|s| !s.is_empty())
}

/// 环信 Content.type（见 Easemob ContentType）：0 文本 / 1 图 / 2 视频 / 3 位置 /
/// 4 语音 / 5 文件 / 6 透传 / 7 自定义 / 8 合并。
struct ParsedContent {
    kind: MessageKind,
    text: String,
    attachment: Option<MediaAttachment>,
}

fn parse_content(bytes: &[u8]) -> Option<ParsedContent> {
    let mut pos = 0usize;
    let mut type_code = 0u64;
    let mut text = String::new();
    let mut strings: Vec<(u64, String)> = Vec::new();
    let mut numbers: Vec<(u64, u64)> = Vec::new();
    while pos < bytes.len() {
        let tag = read_varint(bytes, &mut pos)?;
        let field = tag >> 3;
        let wire = tag & 7;
        match (field, wire) {
            (1, 0) => type_code = read_varint(bytes, &mut pos)?,
            (2, 2) => text = read_string(bytes, &mut pos)?,
            (_, 2) => {
                if let Ok(s) = String::from_utf8(read_bytes(bytes, &mut pos)?)
                    && !s.is_empty()
                {
                    strings.push((field, s));
                }
            }
            (_, 0) => {
                if let Some(value) = read_varint(bytes, &mut pos) {
                    numbers.push((field, value));
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }
    // 透传里常见撤回标记（环信撤回后原文常消失；若漫游仍留标记则落 recalled）。
    if type_code == 6 && strings.iter().any(|(_, s)| s.contains("REVOKE")) {
        return Some(ParsedContent {
            kind: MessageKind::Recalled,
            text: String::new(),
            attachment: None,
        });
    }
    let (kind, placeholder) = match type_code {
        0 => (MessageKind::Text, ""),
        1 => (MessageKind::Image, "[图片]"),
        2 => (MessageKind::Video, "[视频]"),
        3 => (MessageKind::Other, "[位置]"),
        4 => (MessageKind::Audio, "[语音]"),
        5 => (MessageKind::File, "[文件]"),
        6 => (MessageKind::Other, "[指令消息]"),
        7 => (MessageKind::Other, "[卡片]"),
        8 => (MessageKind::Other, "[聊天记录]"),
        _ => (MessageKind::Other, "[非文本消息]"),
    };
    if type_code == 0 {
        return Some(ParsedContent {
            kind,
            text,
            attachment: None,
        });
    }
    // 附件字段（图片实测：6=文件名 7=url 8=secret 9=字节数；同一 Content 结构）。
    // url 取第一个 http(s) 串，secret 取紧随其后的字段，兼容字段号微调。
    let attachment = if matches!(type_code, 1 | 2 | 4 | 5) {
        strings
            .iter()
            .find(|(_, s)| s.starts_with("http"))
            .map(|(url_field, url)| {
                let secret = strings
                    .iter()
                    .find(|(f, s)| *f == url_field + 1 && !s.starts_with("http"))
                    .map(|(_, s)| s.clone());
                let name = strings
                    .iter()
                    .find(|(f, s)| *f == 6 && !s.trim().is_empty())
                    .map(|(_, s)| s.clone());
                let size = numbers.iter().find(|(f, _)| *f == 9).map(|(_, v)| *v);
                let mime = name
                    .as_deref()
                    .and_then(crate::ports::messaging::mime_from_filename)
                    .map(str::to_owned);
                MediaAttachment {
                    url: url.clone(),
                    secret,
                    name,
                    size,
                    mime,
                }
            })
    } else {
        None
    };
    // 附件类：正文常是文件名；没有就用占位。
    let label = if !text.trim().is_empty() {
        text
    } else if let Some((_, extra)) = strings.iter().find(|(_, s)| !s.starts_with("http")) {
        extra.clone()
    } else {
        placeholder.to_owned()
    };
    Some(ParsedContent {
        kind,
        text: if label.trim().is_empty() {
            placeholder.to_owned()
        } else {
            // 文件名或已有占位都直接用；kind 已标明类型。
            label
        },
        attachment,
    })
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let mut value = 0u64;
    let mut shift = 0;
    while *pos < bytes.len() {
        let byte = bytes[*pos];
        *pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
    None
}

fn read_bytes(bytes: &[u8], pos: &mut usize) -> Option<Vec<u8>> {
    let len = usize::try_from(read_varint(bytes, pos)?).ok()?;
    if *pos + len > bytes.len() {
        return None;
    }
    let out = bytes[*pos..*pos + len].to_vec();
    *pos += len;
    Some(out)
}

fn read_string(bytes: &[u8], pos: &mut usize) -> Option<String> {
    String::from_utf8(read_bytes(bytes, pos)?).ok()
}

fn skip_field(bytes: &[u8], pos: &mut usize, wire: u64) -> Option<()> {
    match wire {
        0 => {
            read_varint(bytes, pos)?;
        }
        1 => *pos += 8,
        2 => {
            let len = usize::try_from(read_varint(bytes, pos)?).ok()?;
            *pos += len;
        }
        5 => *pos += 4,
        _ => return None,
    }
    (*pos <= bytes.len()).then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_group_list_shape() {
        let value: Value = serde_json::from_str(
            r#"{"result":1,"msg":{"lastPage":1,"list":[
                {"groupid":"72B4F53B2D32C0EA4E7A76B96DE169F8","groupname":"课程群",
                 "pic":"https://a;https://b","disabled":"false"},
                {"groupid":"B8F099AF64E430F295EEE67ACA82B7B3","groupname":"自建群",
                 "pic":"","disabled":"true"}
            ]}}"#,
        )
        .unwrap();
        let list = value
            .pointer("/msg/list")
            .and_then(Value::as_array)
            .unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(
            json_str(list[0].get("groupid")).unwrap(),
            "72B4F53B2D32C0EA4E7A76B96DE169F8"
        );
        assert_eq!(
            json_str(list[1].get("groupid")).unwrap(),
            "B8F099AF64E430F295EEE67ACA82B7B3"
        );
    }

    #[test]
    fn parses_member_shape() {
        let value: Value = serde_json::from_str(
            r#"{"result":1,"msg":{"list":[
                {"uid":423706177,"puid":473292060,"name":"成员","pic":"https://p"}
            ]}}"#,
        )
        .unwrap();
        let item = &value.pointer("/msg/list").unwrap()[0];
        assert_eq!(json_str(item.get("uid")).unwrap(), "423706177");
        assert_eq!(json_str(item.get("puid")).unwrap(), "473292060");
    }

    fn put_varint(out: &mut Vec<u8>, mut value: u64) {
        while value >= 0x80 {
            out.push((value as u8 & 0x7f) | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn put_num(out: &mut Vec<u8>, field: u64, value: u64) {
        put_varint(out, field << 3);
        put_varint(out, value);
    }

    fn put_field(out: &mut Vec<u8>, field: u64, wire: u64, bytes: &[u8]) {
        put_varint(out, (field << 3) | wire);
        if wire == 2 {
            put_varint(out, bytes.len() as u64);
        }
        out.extend_from_slice(bytes);
    }

    #[test]
    fn decodes_text_roaming_message() {
        use base64::Engine;
        // MessageBody: contents = [Content{type:0, text:"hello"}]
        let mut content = Vec::new();
        put_num(&mut content, 1, 0);
        put_field(&mut content, 2, 2, b"hello");
        let mut body = Vec::new();
        put_field(&mut body, 4, 2, &content);
        // Peer: appkey / uid / domain
        let mut from_peer = Vec::new();
        put_field(&mut from_peer, 1, 2, b"cx-dev#cxstudy");
        put_field(&mut from_peer, 2, 2, b"423706177");
        put_field(&mut from_peer, 3, 2, b"easemob.com");
        let mut to_peer = Vec::new();
        put_field(&mut to_peer, 1, 2, b"cx-dev#cxstudy");
        put_field(&mut to_peer, 2, 2, b"327294933598210");
        put_field(&mut to_peer, 3, 2, b"conference.easemob.com");
        // Meta: id/from/to/timestamp/payload(body)
        let mut meta = Vec::new();
        put_num(&mut meta, 1, 123);
        put_field(&mut meta, 2, 2, &from_peer);
        put_field(&mut meta, 3, 2, &to_peer);
        put_num(&mut meta, 4, 456);
        put_field(&mut meta, 6, 2, &body);
        let raw = base64::engine::general_purpose::STANDARD.encode(&meta);
        let msg = decode_roaming_message(&raw).unwrap();
        assert_eq!(msg.id, "123");
        assert_eq!(msg.from, "423706177");
        assert_eq!(msg.to, "327294933598210");
        assert_eq!(msg.timestamp, 456);
        assert_eq!(msg.text, "hello");
        assert_eq!(msg.kind, MessageKind::Text);
    }

    #[test]
    fn decodes_image_roaming_message_with_placeholder() {
        use base64::Engine;
        // Content{type:1 IMAGE, text:""}
        let mut content = Vec::new();
        put_num(&mut content, 1, 1);
        let mut body = Vec::new();
        put_field(&mut body, 4, 2, &content);
        let mut from_peer = Vec::new();
        put_field(&mut from_peer, 2, 2, b"423706177");
        let mut to_peer = Vec::new();
        put_field(&mut to_peer, 2, 2, b"327294933598210");
        let mut meta = Vec::new();
        put_num(&mut meta, 1, 99);
        put_field(&mut meta, 2, 2, &from_peer);
        put_field(&mut meta, 3, 2, &to_peer);
        put_num(&mut meta, 4, 1000);
        put_field(&mut meta, 6, 2, &body);
        let raw = base64::engine::general_purpose::STANDARD.encode(&meta);
        let msg = decode_roaming_message(&raw).unwrap();
        assert_eq!(msg.kind, MessageKind::Image);
        assert_eq!(msg.text, "[图片]");
        assert!(msg.attachment.is_none());
    }

    #[test]
    fn decodes_image_attachment_url_secret_name_size() {
        use base64::Engine;
        // 实测字段：6=文件名 7=url 8=secret 9=字节数
        let mut content = Vec::new();
        put_num(&mut content, 1, 1);
        put_field(&mut content, 6, 2, b"img_o_abc");
        put_field(
            &mut content,
            7,
            2,
            b"https://a1-vip6.easemob.com/cx-dev/cxstudy/chatfiles/x",
        );
        put_field(&mut content, 8, 2, b"SECRET123");
        put_num(&mut content, 9, 25788);
        let mut body = Vec::new();
        put_field(&mut body, 4, 2, &content);
        let mut from_peer = Vec::new();
        put_field(&mut from_peer, 2, 2, b"423706177");
        let mut to_peer = Vec::new();
        put_field(&mut to_peer, 2, 2, b"327294933598210");
        let mut meta = Vec::new();
        put_num(&mut meta, 1, 100);
        put_field(&mut meta, 2, 2, &from_peer);
        put_field(&mut meta, 3, 2, &to_peer);
        put_num(&mut meta, 4, 1000);
        put_field(&mut meta, 6, 2, &body);
        let raw = base64::engine::general_purpose::STANDARD.encode(&meta);
        let msg = decode_roaming_message(&raw).unwrap();
        assert_eq!(msg.kind, MessageKind::Image);
        let attachment = msg.attachment.expect("attachment");
        assert_eq!(
            attachment.url,
            "https://a1-vip6.easemob.com/cx-dev/cxstudy/chatfiles/x"
        );
        assert_eq!(attachment.secret.as_deref(), Some("SECRET123"));
        assert_eq!(attachment.name.as_deref(), Some("img_o_abc"));
        assert_eq!(attachment.size, Some(25788));
    }

    fn contact(id: &str, name: &str) -> ContactRaw {
        ContactRaw {
            id: id.into(),
            name: name.into(),
            avatar: Some("https://photo.chaoxing.com/p/1_120".into()),
            disabled: false,
        }
    }

    fn em(id: &str, name: &str, course: &str) -> EmRaw {
        EmRaw {
            id: id.into(),
            name: name.into(),
            course_name: course.into(),
            image_url: Some("https://p.ananas.chaoxing.com/star3/origin/x.jpg".into()),
            owner: String::new(),
            disabled: false,
        }
    }

    #[test]
    fn merge_prefers_easemob_name_and_course_avatar() {
        let groups = merge_groups(
            vec![contact("AA", "大学英语20261011")],
            vec![em(
                "327294933598210",
                "大学英语20261011",
                "大学英语20261011",
            )],
            &HashMap::new(),
            &HashMap::new(),
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].id, "AA");
        assert_eq!(groups[0].em_group_id.as_deref(), Some("327294933598210"));
        assert_eq!(groups[0].name, "大学英语20261011");
        assert_eq!(
            groups[0].avatar.as_deref(),
            Some("https://p.ananas.chaoxing.com/star3/origin/x.jpg")
        );
    }

    #[test]
    fn merge_unnamed_class_group_by_member_set_and_course_name() {
        // 通讯录给成员姓名拼接 + 成员头像；Easemob name 空、课程名才是真群名。
        let mut contact_uids = HashMap::new();
        contact_uids.insert("BB".to_owned(), vec!["u1".into(), "u2".into()]);
        let mut em_uids = HashMap::new();
        em_uids.insert("327778309308417".to_owned(), vec!["u2".into(), "u1".into()]);
        let groups = merge_groups(
            vec![contact("BB", "蔡承峰、李俊宏")],
            vec![em("327778309308417", "", "大学英语新视野")],
            &contact_uids,
            &em_uids,
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "大学英语新视野");
        assert_eq!(groups[0].em_group_id.as_deref(), Some("327778309308417"));
        assert_eq!(groups[0].id, "BB");
    }

    #[test]
    fn merge_tolerates_owner_only_in_contacts_members() {
        let mut contact_uids = HashMap::new();
        contact_uids.insert("BB".to_owned(), vec!["u1".into(), "owner1".into()]);
        let mut em_uids = HashMap::new();
        em_uids.insert("999".to_owned(), vec!["u1".into()]);
        let mut e = em("999", "", "课程群");
        e.owner = "owner1".into();
        let groups = merge_groups(
            vec![contact("BB", "成员甲、成员乙")],
            vec![e],
            &contact_uids,
            &em_uids,
        );
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "课程群");
        assert_eq!(groups[0].em_group_id.as_deref(), Some("999"));
    }

    #[test]
    fn merge_member_set_mismatch_keeps_contacts_name() {
        let mut contact_uids = HashMap::new();
        contact_uids.insert("BB".to_owned(), vec!["u1".into()]);
        let mut em_uids = HashMap::new();
        em_uids.insert("999".to_owned(), vec!["u9".into()]);
        let groups = merge_groups(
            vec![contact("BB", "自建群")],
            vec![em("999", "别的群", "")],
            &contact_uids,
            &em_uids,
        );
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "自建群");
        assert!(groups[0].em_group_id.is_none());
        assert_eq!(groups[1].id, "999");
        assert_eq!(groups[1].em_group_id.as_deref(), Some("999"));
    }

    #[test]
    fn parse_easemob_peer_extracts_uid() {
        let mut peer = Vec::new();
        put_field(&mut peer, 1, 2, b"cx-dev#cxstudy");
        put_field(&mut peer, 2, 2, b"423706177");
        put_field(&mut peer, 3, 2, b"easemob.com");
        assert_eq!(parse_easemob_peer(&peer).as_deref(), Some("423706177"));
    }

    #[test]
    fn json_str_handles_numbers_and_strings() {
        assert_eq!(json_str(Some(&serde_json::json!(123))).unwrap(), "123");
        assert_eq!(json_str(Some(&serde_json::json!("abc"))).unwrap(), "abc");
    }
}
