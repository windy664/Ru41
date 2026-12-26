//! 腾讯云 IM（TIM）WebSocket 客户端：智慧树群聊的发消息 / 撤回 / 群成员。
//!
//! 2026-12-25 按官方 `@tencentcloud/chat` 3.6.7 的线上帧逐字段复刻：
//! - `wss://wss.im.qcloud.com/info?...`，JSON 文本帧；
//! - 登录 `im_open_status.wslogin`，之后 head 用 `a2`/`tinyid`；
//! - 非登录请求 `head.cs` = 请求体 JSON 字节的 CRC32；
//! - 发群消息 `group_open_http_svc.send_group_msg`；
//! - 撤回 `group_open_http_svc.group_msg_recall`；
//! - 群成员先取 `get_group_self_member_info`，再 `get_group_member_info`。
//!
//! ⚠️ 发消息/撤回只在自己的测试群里验证过；**不要往别人/课程群里发言**。
//! 登录、成员、拉取消息都用真实账号验证过。

use anyhow::{Context, Result, bail, ensure};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::ports::messaging::{MediaAttachment, MessageKind, mime_from_filename};

/// 智慧树使用的腾讯云 IM SDKAppID（从 UserSig 的 `TLS.sdkappid` 解出）。
pub const SDKAPPID: i64 = 1_600_078_850;
const WEBSDKAPPID: i64 = 537_048_168;
const WEBSDKVERSION: &str = "1.7.3";
const SDKVERSION: &str = "3.6.7";
const SDKABILITY: i64 = 75_689_843;
const PLATFORM_WEB: i64 = 7;
const WS_URL: &str = "wss://wss.im.qcloud.com/info";

const CREATE_GROUP: &str = "group_open_http_svc.create_group";
const DESTROY_GROUP: &str = "group_open_http_svc.destroy_group";
const MODIFY_GROUP: &str = "group_open_http_svc.modify_group_base_info";
const ADD_GROUP_MEMBER: &str = "group_open_http_svc.add_group_member";
const DELETE_GROUP_MEMBER: &str = "group_open_http_svc.delete_group_member";
const GROUP_MSG_GET: &str = "group_open_http_svc.group_msg_get";
const SEND_C2C_MSG: &str = "openim.sendmsg";
const RECALL_C2C_MSG: &str = "openim.msgwithdraw";
const SEND_GROUP_MSG: &str = "group_open_http_svc.send_group_msg";
const RECALL_GROUP_MSG: &str = "group_open_http_svc.group_msg_recall";
const SELF_MEMBER_INFO: &str = "group_open_http_svc.get_group_self_member_info";
const GROUP_MEMBER_INFO: &str = "group_open_http_svc.get_group_member_info";
const PROFILE_GET_ALL: &str = "profile.portrait_get_all";
const RECENT_CONTACT_PAGE: &str = "recentcontact.page_get";
const LOGIN: &str = "im_open_status.wslogin";

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 一条群成员（TIM 侧）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimMember {
    pub id: String,
    pub name: String,
    pub avatar: Option<String>,
    pub role: Option<String>,
}

/// TIM 资料（昵称=微信名 / 头像）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimProfile {
    pub id: String,
    pub nick: Option<String>,
    pub avatar: Option<String>,
}

/// 一条 TIM 群消息（拉取用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimMessage {
    pub sequence: Option<u64>,
    pub sender_id: String,
    pub sender_name: Option<String>,
    pub timestamp: i64,
    pub text: String,
    pub kind: MessageKind,
    /// 附件原始信息（内部流转；统一接口只暴露不透明 media id）。
    pub attachment: Option<MediaAttachment>,
}

/// TIM 最近会话里的一条群聊（用于补齐 `@TGS#` 孤儿群）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TimGroupConversation {
    pub id: String,
    pub name: String,
    pub avatar: Option<String>,
}

/// 发送回执。
#[derive(Clone, Debug, Default)]
pub struct TimSendAck {
    pub sequence: Option<u64>,
    pub random: Option<u32>,
    pub time: Option<i64>,
}

/// 一条已登录的 TIM 连接。
pub struct TimConnection {
    ws: Ws,
    user_id: String,
    user_sig: String,
    sdkappid: i64,
    seq: u64,
    a2: String,
    tinyid: String,
    instance_id: i64,
}

impl TimConnection {
    pub async fn connect(user_id: &str, user_sig: &str) -> Result<Self> {
        Self::connect_with_appid(user_id, user_sig, SDKAPPID).await
    }

    pub async fn connect_with_appid(user_id: &str, user_sig: &str, sdkappid: i64) -> Result<Self> {
        ensure!(!user_id.is_empty(), "TIM userID 不能为空");
        ensure!(!user_sig.is_empty(), "TIM userSig 不能为空");
        let url = format!(
            "{WS_URL}?sdkappid={sdkappid}&instanceid=0&random=0.5&platform={PLATFORM_WEB}\
             &host=web&version=-1&sdkversion={SDKVERSION}"
        );
        let (ws, _) = connect_async(&url)
            .await
            .context("连接腾讯云 IM WebSocket 失败")?;
        let mut connection = Self {
            ws,
            user_id: user_id.to_owned(),
            user_sig: user_sig.to_owned(),
            sdkappid,
            seq: random_seq(),
            a2: String::new(),
            tinyid: String::new(),
            instance_id: 0,
        };
        connection.login().await?;
        Ok(connection)
    }

    async fn login(&mut self) -> Result<()> {
        let body = json!({
            "State": "Online",
            "is_web_uniapp": 0,
            "InstType": 0,
            "CustomInfo": ""
        });
        let response = self.request(LOGIN, body).await?;
        self.a2 = stringish(&response, &["A2Key", "a2Key", "a2"]);
        self.tinyid = stringish(&response, &["TinyId", "tinyID", "tinyid"]);
        self.instance_id = intish(&response, &["InstId", "instanceID", "InstanceId"]).unwrap_or(0);
        ensure!(!self.a2.is_empty(), "TIM 登录没有返回 A2Key");
        ensure!(!self.tinyid.is_empty(), "TIM 登录没有返回 TinyId");
        Ok(())
    }

    fn next_seq(&mut self) -> u64 {
        let seq = self.seq;
        self.seq += 1;
        if self.seq >= 2_415_919_103 {
            self.seq = random_seq();
        }
        seq
    }

    fn head(&self, servcmd: &str, seq: u64, checksum: u32) -> Value {
        let mut head = Map::new();
        head.insert("ver".into(), json!("v4"));
        head.insert("platform".into(), json!(PLATFORM_WEB));
        head.insert("websdkappid".into(), json!(WEBSDKAPPID));
        head.insert("websdkversion".into(), json!(WEBSDKVERSION));
        head.insert("sdkappid".into(), json!(self.sdkappid));
        head.insert("contenttype".into(), json!("json"));
        head.insert("reqtime".into(), json!(chrono::Utc::now().timestamp()));
        head.insert("sdkability".into(), json!(SDKABILITY));
        head.insert("sdkability_ext".into(), json!(""));
        head.insert("cappid".into(), json!(0));
        head.insert("cs".into(), json!(checksum));
        head.insert("servcmd".into(), json!(servcmd));
        head.insert("seq".into(), json!(seq));
        if self.a2.is_empty() {
            head.insert("identifier".into(), json!(self.user_id));
            head.insert("usersig".into(), json!(self.user_sig));
            head.insert("status_instid".into(), json!(0));
        } else {
            head.insert("a2".into(), json!(self.a2));
            head.insert("tinyid".into(), json!(self.tinyid));
            head.insert("status_instid".into(), json!(self.instance_id));
        }
        Value::Object(head)
    }

    async fn request(&mut self, servcmd: &str, body: Value) -> Result<Value> {
        let seq = self.next_seq();
        let body_text = serde_json::to_string(&body).context("序列化 TIM 请求体失败")?;
        let checksum = if servcmd == LOGIN
            || servcmd == "heartbeat.alive"
            || servcmd == "im_open_status.wslogout"
        {
            0
        } else {
            crc32(body_text.as_bytes())
        };
        let frame = json!({
            "head": self.head(servcmd, seq, checksum),
            "body": body,
        });
        self.ws
            .send(Message::Text(frame.to_string().into()))
            .await
            .context("发送 TIM 请求失败")?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            ensure!(!remaining.is_zero(), "TIM 请求超时: {servcmd}");
            let message = match tokio::time::timeout(remaining, self.ws.next()).await {
                Ok(Some(Ok(message))) => message,
                Ok(Some(Err(error))) => return Err(error).context("读取 TIM 响应失败"),
                Ok(None) => bail!("TIM 连接在等待 {servcmd} 时关闭"),
                Err(_) => bail!("TIM 请求超时: {servcmd}"),
            };
            let Some(text) = message_text(message) else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<Value>(&text) else {
                continue;
            };
            let head = value.get("head").cloned().unwrap_or(Value::Null);
            if head.get("servcmd").and_then(Value::as_str) != Some(servcmd)
                || head.get("seq").and_then(Value::as_u64) != Some(seq)
            {
                continue;
            }
            let body = value.get("body").cloned().unwrap_or(Value::Null);
            let code = body
                .get("ErrorCode")
                .or_else(|| body.get("errorCode"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            if code != 0 {
                let info = body
                    .get("ErrorInfo")
                    .or_else(|| body.get("errorInfo"))
                    .and_then(Value::as_str)
                    .unwrap_or("未知错误");
                bail!("TIM 请求 {servcmd} 失败（{code}）：{info}");
            }
            return Ok(body);
        }
    }

    async fn self_group_info(&mut self, group_id: &str) -> Result<Value> {
        self.request(
            SELF_MEMBER_INFO,
            json!({
                "GroupIdList": [group_id],
                "ResponseFilter": {
                    "GroupBaseInfoFilter": [
                        "Type", "Name", "Introduction", "Notification", "FaceUrl",
                        "Owner_Account", "CreateTime", "InfoSeq", "LastInfoTime",
                        "LastMsgTime", "MemberNum", "MaxMemberNum", "ApplyJoinOption",
                        "NextMsgSeq", "ShutUpAllMember", "InviteJoinOption"
                    ],
                    "MemberInfoFilter": ["Role", "JoinTime", "MsgSeq", "MsgFlag", "NameCard"]
                }
            }),
        )
        .await
    }

    /// 群成员（含昵称/头像）。
    pub async fn group_members(&mut self, group_id: &str) -> Result<Vec<TimMember>> {
        ensure!(!group_id.trim().is_empty(), "群 id 不能为空");
        // 与官方 SDK 一致：先拉一次 self member info，再拉成员列表。
        let _ = self.self_group_info(group_id).await?;
        let mut members = Vec::new();
        let mut offset = 0i64;
        loop {
            let body = self
                .request(
                    GROUP_MEMBER_INFO,
                    json!({
                        "GroupId": group_id,
                        "Limit": 100,
                        "Offset": offset,
                        "MemberInfoFilter": ["Role", "JoinTime", "NameCard", "ShutUpUntil", "OnlineStatus"]
                    }),
                )
                .await?;
            let list = body
                .get("MemberList")
                .or_else(|| body.get("memberList"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if list.is_empty() {
                break;
            }
            let batch_len = list.len() as i64;
            for item in list {
                let Some(id) = item
                    .get("Member_Account")
                    .or_else(|| item.get("userID"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                members.push(TimMember {
                    id: id.to_owned(),
                    name: id.to_owned(),
                    avatar: None,
                    role: item
                        .get("Role")
                        .or_else(|| item.get("role"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
            let total = intish(&body, &["MemberNum", "memberNum"]).unwrap_or(0);
            offset += batch_len;
            if batch_len == 0 || (total > 0 && offset >= total) {
                break;
            }
        }
        self.fill_profiles(&mut members).await?;
        Ok(members)
    }

    /// 批量拉 TIM 资料（微信昵称/头像）；找人入口与成员列表共用。
    pub async fn fetch_profiles(&mut self, ids: &[String]) -> Result<Vec<TimProfile>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let user_items: Vec<Value> = ids
            .iter()
            .map(|id| {
                json!({
                    "To_Account": id,
                    "StandardSequence": 0,
                    "CustomSequence": 0
                })
            })
            .collect();
        let body = self
            .request(
                PROFILE_GET_ALL,
                json!({
                    "From_Account": self.user_id,
                    "UserItem": user_items
                }),
            )
            .await?;
        let items = body
            .get("UserProfileItem")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for item in items {
            let Some(account) = item.get("To_Account").and_then(Value::as_str) else {
                continue;
            };
            let mut profile = TimProfile {
                id: account.to_owned(),
                nick: None,
                avatar: None,
            };
            if let Some(entries) = item.get("ProfileItem").and_then(Value::as_array) {
                for entry in entries {
                    let tag = entry.get("Tag").and_then(Value::as_str).unwrap_or_default();
                    let value = entry
                        .get("Value")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match tag {
                        "Tag_Profile_IM_Nick" if !value.is_empty() => {
                            profile.nick = Some(value.to_owned());
                        }
                        "Tag_Profile_IM_Image" if !value.is_empty() => {
                            profile.avatar = Some(value.to_owned());
                        }
                        _ => {}
                    }
                }
            }
            out.push(profile);
        }
        Ok(out)
    }

    async fn fill_profiles(&mut self, members: &mut [TimMember]) -> Result<()> {
        if members.is_empty() {
            return Ok(());
        }
        let ids: Vec<String> = members.iter().map(|m| m.id.clone()).collect();
        let profiles = self.fetch_profiles(&ids).await?;
        for member in members.iter_mut() {
            let Some(profile) = profiles.iter().find(|p| p.id == member.id) else {
                continue;
            };
            if let Some(nick) = &profile.nick {
                member.name = nick.clone();
            }
            if profile.avatar.is_some() {
                member.avatar = profile.avatar.clone();
            }
        }
        Ok(())
    }

    /// 发一条 C2C 文本消息（`to` 用 TIM userID）。
    pub async fn send_c2c_text(&mut self, to_user: &str, text: &str) -> Result<TimSendAck> {
        ensure!(!to_user.trim().is_empty(), "接收者 id 不能为空");
        ensure!(!text.trim().is_empty(), "消息内容不能为空");
        let random = rand::random::<u32>();
        let client_time = chrono::Utc::now().timestamp();
        let body = self
            .request(
                SEND_C2C_MSG,
                json!({
                    "From_Account": self.user_id,
                    "To_Account": to_user,
                    "MsgSeq": 1,
                    "MsgRandom": random,
                    "MsgBody": [{"MsgType": "TIMTextElem", "MsgContent": {"Text": text}}],
                    "CloudCustomData": "",
                    "From_AccountNick": "",
                    "From_AccountHeadurl": "",
                    "OfflinePushInfo": {
                        "PushFlag": 0, "Title": "", "Desc": "", "Ext": "",
                        "ApnsInfo": {"Sound": "", "BadgeMode": 0, "Image": "", "InterruptionLevel": "active", "ContentAvailable": 0},
                        "AndroidInfo": {"Sound": "", "XiaoMiChannelID": "", "OPPOChannelID": "", "GoogleChannelID": "", "VIVOClassification": 1, "VIVOCategory": "", "HuaWeiCategory": "", "OPPOCategory": "", "HuaWeiImage": "", "HonorImage": "", "GoogleImage": "", "HonorImportance": ""}
                    },
                    "SendMsgControl": [],
                    "MsgClientTime": client_time,
                    "IsNeedReadReceipt": 0,
                    "SupportMessageExtension": 0,
                    "IsRelayMsg": 0
                }),
            )
            .await?;
        // C2C 回执常见字段：MsgKey = `{seq}_{random}_{timestamp}`；MsgSeq 常缺失。
        // 请求里固定 MsgSeq=1，历史 msgKey 也是 `1_<random>_<time>`，回执缺省时用本地值拼撤回 id。
        let msg_key = stringish(&body, &["MsgKey", "msgKey"]);
        let (key_seq, key_random, key_time) = parse_c2c_msg_key(&msg_key);
        Ok(TimSendAck {
            sequence: intish(&body, &["MsgSeq", "msgSeq"])
                .map(|v| v as u64)
                .or(key_seq)
                .or(Some(1)),
            random: intish(&body, &["MsgRandom", "msgRandom"])
                .map(|v| v as u32)
                .or(key_random)
                .or(Some(random)),
            time: intish(&body, &["MsgTimeStamp", "MsgTime", "msgTime"])
                .or(key_time)
                .or(Some(client_time)),
        })
    }

    /// 撤回一条 C2C 消息（需要发送时/回执里的 seq、random、时间）。
    pub async fn recall_c2c_message(
        &mut self,
        to_user: &str,
        sequence: u64,
        random: u32,
        timestamp: i64,
    ) -> Result<()> {
        ensure!(!to_user.trim().is_empty(), "接收者 id 不能为空");
        ensure!(sequence > 0, "消息序号不能为 0");
        self.request(
            RECALL_C2C_MSG,
            json!({
                "MsgInfo": {
                    "From_Account": self.user_id,
                    "To_Account": to_user,
                    "MsgSeq": sequence,
                    "MsgRandom": random,
                    "MsgTimeStamp": timestamp
                }
            }),
        )
        .await?;
        Ok(())
    }

    /// 发一条群文本消息（只在自建测试群验证过）。
    pub async fn send_group_text(&mut self, group_id: &str, text: &str) -> Result<TimSendAck> {
        ensure!(!group_id.trim().is_empty(), "群 id 不能为空");
        ensure!(!text.trim().is_empty(), "消息内容不能为空");
        let body = self
            .request(
                SEND_GROUP_MSG,
                json!({
                    "From_Account": self.user_id,
                    "GroupId": group_id,
                    "Random": rand::random::<u32>(),
                    "ClientSeq": rand::random::<u32>(),
                    "MsgPriority": "Normal",
                    "MsgBody": [{"MsgType": "TIMTextElem", "MsgContent": {"Text": text}}],
                    "CloudCustomData": "",
                    "OnlineOnlyFlag": 0,
                    "OfflinePushInfo": {
                        "PushFlag": 0,
                        "Title": "",
                        "Desc": "",
                        "Ext": "",
                        "ApnsInfo": {
                            "Sound": "",
                            "BadgeMode": 0,
                            "Image": "",
                            "InterruptionLevel": "active",
                            "ContentAvailable": 0
                        },
                        "AndroidInfo": {
                            "Sound": "",
                            "XiaoMiChannelID": "",
                            "OPPOChannelID": "",
                            "GoogleChannelID": "",
                            "VIVOClassification": 1,
                            "VIVOCategory": "",
                            "HuaWeiCategory": "",
                            "OPPOCategory": "",
                            "HuaWeiImage": "",
                            "HonorImage": "",
                            "GoogleImage": "",
                            "HonorImportance": ""
                        }
                    },
                    "GroupAtInfo": [],
                    "SendMsgControl": [],
                    "MsgClientTime": chrono::Utc::now().timestamp(),
                    "NeedReadReceipt": 0,
                    "SupportMessageExtension": 0,
                    "IsRelayMsg": 0
                }),
            )
            .await?;
        Ok(TimSendAck {
            sequence: intish(&body, &["MsgSeq", "msgSeq", "sequence"]).map(|v| v as u64),
            random: intish(&body, &["MsgRandom", "msgRandom"]).map(|v| v as u32),
            time: intish(&body, &["MsgTime", "msgTime", "time"]),
        })
    }

    /// 最近会话里的群聊（含 TIM 自建的 `@TGS#...` 孤儿群）。
    pub async fn group_conversations(&mut self) -> Result<Vec<TimGroupConversation>> {
        let mut out = Vec::new();
        let mut time_stamp = 0i64;
        let mut start_index = 0i64;
        for _ in 0..10 {
            let body = self
                .request(
                    RECENT_CONTACT_PAGE,
                    json!({
                        "From_Account": self.user_id,
                        "TimeStamp": time_stamp,
                        "StartIndex": start_index,
                        "TopTimeStamp": 0,
                        "TopStartIndex": 0,
                        "AssistFlags": 31,
                        "MsgAssistFlags": 15
                    }),
                )
                .await?;
            let list = body
                .get("SessionItem")
                .or_else(|| body.get("sessionItem"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if list.is_empty() {
                break;
            }
            for item in &list {
                // Type: 1=C2C, 2=Group（官方 recentcontact）
                let kind = intish(item, &["Type", "type"]).unwrap_or(0);
                if kind != 2 {
                    continue;
                }
                let Some(id) = item
                    .get("ToAccount")
                    .or_else(|| item.get("To_Account"))
                    .or_else(|| item.get("groupID"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let mut name = item
                    .get("GroupName")
                    .or_else(|| item.get("Name"))
                    .or_else(|| item.get("Remark"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("")
                    .to_owned();
                let mut avatar = item
                    .get("FaceUrl")
                    .or_else(|| item.get("GroupFaceUrl"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                // 最近会话里常常没有群名；再问一次 self member info。
                if (name.is_empty() || name == id)
                    && let Ok(info) = self.self_group_info(&id).await
                {
                    let group = info
                        .get("GroupInfo")
                        .and_then(Value::as_array)
                        .and_then(|v| v.first())
                        .cloned()
                        .unwrap_or(Value::Null);
                    if let Some(better) = group
                        .get("Name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        name = better.to_owned();
                    }
                    if avatar.is_none() {
                        avatar = group
                            .get("FaceUrl")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                    }
                }
                if name.is_empty() {
                    name = id.clone();
                }
                if out
                    .iter()
                    .any(|existing: &TimGroupConversation| existing.id == id)
                {
                    continue;
                }
                out.push(TimGroupConversation { id, name, avatar });
            }
            let complete = body
                .get("CompleteFlag")
                .or_else(|| body.get("completeFlag"))
                .and_then(Value::as_i64)
                .unwrap_or(1);
            time_stamp = intish(&body, &["TimeStamp", "timeStamp"]).unwrap_or(time_stamp);
            start_index = intish(&body, &["StartIndex", "startIndex"]).unwrap_or(start_index + 1);
            if complete == 1 {
                break;
            }
        }
        Ok(out)
    }

    /// 拉取群漫游消息（最近的 `limit` 条，按时间升序）。
    pub async fn group_messages(
        &mut self,
        group_id: &str,
        limit: usize,
    ) -> Result<Vec<TimMessage>> {
        self.group_messages_pool(group_id, limit).await
    }

    /// 为分页准备候选池：从最新往旧多拉几页，直到凑满 `limit` 或没有更旧消息。
    /// TIM 单次最多约 100 条，所以大池会循环 `ReqMsgSeq`。
    pub async fn group_messages_pool(
        &mut self,
        group_id: &str,
        limit: usize,
    ) -> Result<Vec<TimMessage>> {
        ensure!(!group_id.trim().is_empty(), "群 id 不能为空");
        let limit = limit.max(1);
        let info = self.self_group_info(group_id).await?;
        let group = info
            .get("GroupInfo")
            .and_then(Value::as_array)
            .and_then(|v| v.first())
            .cloned()
            .unwrap_or(Value::Null);
        let mut req_seq = intish(&group, &["NextMsgSeq", "nextMsgSeq"])
            .or_else(|| intish(&group, &["MsgSeq", "msgSeq"]).map(|seq| seq + 1))
            .unwrap_or(1);
        let mut out: Vec<TimMessage> = Vec::new();
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        while out.len() < limit && req_seq > 0 {
            let batch_n = (limit - out.len()).clamp(1, 100);
            let body = self
                .request(
                    GROUP_MSG_GET,
                    json!({
                        "WithRecalledMsg": 0,
                        "GroupId": group_id,
                        "ReqMsgNumber": batch_n,
                        "ReqMsgSeq": req_seq
                    }),
                )
                .await?;
            let list = body
                .get("RspMsgList")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if list.is_empty() {
                break;
            }
            let mut oldest_seq: Option<u64> = None;
            let mut added = 0usize;
            for item in list {
                let Some(message) = parse_tim_group_message(&item) else {
                    continue;
                };
                if let Some(seq) = message.sequence {
                    if !seen.insert(seq) {
                        continue;
                    }
                    oldest_seq = Some(oldest_seq.map_or(seq, |cur| cur.min(seq)));
                }
                out.push(message);
                added += 1;
            }
            if added == 0 {
                break;
            }
            let Some(oldest) = oldest_seq else {
                break;
            };
            // 下一页：只要严格更旧的 seq。
            let next = oldest.saturating_sub(1) as i64;
            if next <= 0 || next >= req_seq {
                break;
            }
            req_seq = next;
        }
        out.sort_by_key(|message| message.timestamp);
        if out.len() > limit {
            out.drain(..out.len() - limit);
        }
        Ok(out)
    }

    /// 建一个群（**会真实创建**；测试后请用 [`Self::dismiss_group`] 解散）。
    pub async fn create_group(&mut self, name: &str) -> Result<String> {
        ensure!(!name.trim().is_empty(), "群名不能为空");
        let body = self
            .request(
                CREATE_GROUP,
                json!({
                    "Type": "Private",
                    "Name": name,
                    "Owner_Account": self.user_id,
                    "WebPushFlag": 1,
                    "FaceUrl": ""
                }),
            )
            .await?;
        let group_id = stringish(&body, &["GroupId", "groupID", "GroupID"]);
        ensure!(!group_id.is_empty(), "TIM 建群没有返回 GroupId");
        Ok(group_id)
    }

    /// 解散群（群主）。
    pub async fn dismiss_group(&mut self, group_id: &str) -> Result<()> {
        ensure!(!group_id.trim().is_empty(), "群 id 不能为空");
        self.request(DESTROY_GROUP, json!({ "GroupId": group_id }))
            .await?;
        Ok(())
    }

    /// 改群名。
    pub async fn rename_group(&mut self, group_id: &str, name: &str) -> Result<()> {
        ensure!(!group_id.trim().is_empty(), "群 id 不能为空");
        ensure!(!name.trim().is_empty(), "群名不能为空");
        self.request(MODIFY_GROUP, json!({ "GroupId": group_id, "Name": name }))
            .await?;
        Ok(())
    }

    /// 邀请成员（**未做真实邀请测试**）。
    pub async fn add_group_members(&mut self, group_id: &str, user_ids: &[String]) -> Result<()> {
        ensure!(!group_id.trim().is_empty(), "群 id 不能为空");
        ensure!(!user_ids.is_empty(), "成员列表不能为空");
        let members: Vec<Value> = user_ids
            .iter()
            .map(|id| json!({ "Member_Account": id }))
            .collect();
        self.request(
            ADD_GROUP_MEMBER,
            json!({ "GroupId": group_id, "MemberList": members }),
        )
        .await?;
        Ok(())
    }

    /// 移除成员（**未做真实移除测试**）。
    pub async fn remove_group_member(&mut self, group_id: &str, user_id: &str) -> Result<()> {
        ensure!(!group_id.trim().is_empty(), "群 id 不能为空");
        ensure!(!user_id.trim().is_empty(), "成员 id 不能为空");
        self.request(
            DELETE_GROUP_MEMBER,
            json!({ "GroupId": group_id, "MemberToDel_Account": [user_id] }),
        )
        .await?;
        Ok(())
    }

    /// 撤回一条群消息（只在自建测试群验证过）。
    pub async fn recall_group_message(&mut self, group_id: &str, sequence: u64) -> Result<()> {
        ensure!(!group_id.trim().is_empty(), "群 id 不能为空");
        ensure!(sequence > 0, "消息序号不能为 0");
        self.request(
            RECALL_GROUP_MSG,
            json!({
                "GroupId": group_id,
                "MsgSeqList": [{"MsgSeq": sequence}],
                "TopicId": ""
            }),
        )
        .await?;
        Ok(())
    }
}

fn message_text(message: Message) -> Option<String> {
    match message {
        Message::Text(text) => Some(text.to_string()),
        Message::Binary(bytes) => String::from_utf8(bytes.to_vec()).ok(),
        _ => None,
    }
}

fn random_seq() -> u64 {
    rand::random::<u64>() % 2_415_919_103
}

/// 解析 C2C `MsgKey`：`{seq}_{random}_{timestampSeconds}`。
fn parse_c2c_msg_key(msg_key: &str) -> (Option<u64>, Option<u32>, Option<i64>) {
    let mut parts = msg_key.split('_');
    let seq = parts.next().and_then(|s| s.parse::<u64>().ok());
    let random = parts.next().and_then(|s| s.parse::<u32>().ok());
    let time = parts.next().and_then(|s| s.parse::<i64>().ok());
    (seq, random, time)
}

fn stringish(body: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(value) = body.get(*key) {
            if let Some(text) = value.as_str() {
                return text.to_owned();
            }
            if let Some(number) = value.as_i64() {
                return number.to_string();
            }
        }
    }
    String::new()
}

fn parse_tim_group_message(item: &Value) -> Option<TimMessage> {
    let group_info = item.get("GroupInfo").cloned().unwrap_or(Value::Null);
    let mut sender_id = item
        .get("From_Account")
        .and_then(Value::as_str)
        .or_else(|| group_info.get("From_Account").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned();
    let sender_name = group_info
        .get("From_AccountNick")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let timestamp = intish(item, &["MsgTimeStamp", "MsgTime", "MsgClientTime"])
        .map(|seconds| seconds * 1000)
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis());
    let sequence = intish(item, &["MsgSeq", "MsgSequence", "sequence"]).map(|v| v as u64);

    // TIM 撤回墓碑：保留原发送者，text 空。
    let revoked = item
        .get("IsRevoked")
        .or_else(|| item.get("isRevoked"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if revoked {
        return Some(TimMessage {
            sequence,
            sender_id,
            sender_name,
            timestamp,
            text: String::new(),
            kind: MessageKind::Recalled,
            attachment: None,
        });
    }

    let element = item
        .get("MsgBody")
        .and_then(Value::as_array)
        .and_then(|v| v.first())?;
    let msg_type = element
        .get("MsgType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let content = element.get("MsgContent").cloned().unwrap_or(Value::Null);
    let text = content
        .get("Text")
        .and_then(Value::as_str)
        .or_else(|| content.get("Desc").and_then(Value::as_str))
        .or_else(|| content.get("FileName").and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned();
    let (kind, text) = match msg_type {
        "TIMTextElem" => (MessageKind::Text, text),
        "TIMImageElem" => (
            MessageKind::Image,
            if text.is_empty() {
                "[图片]".to_owned()
            } else {
                text
            },
        ),
        "TIMSoundElem" => (
            MessageKind::Audio,
            if text.is_empty() {
                "[语音]".to_owned()
            } else {
                text
            },
        ),
        "TIMVideoFileElem" => (
            MessageKind::Video,
            if text.is_empty() {
                "[视频]".to_owned()
            } else {
                text
            },
        ),
        "TIMFileElem" => {
            let name = content
                .get("FileName")
                .and_then(Value::as_str)
                .unwrap_or(text.as_str());
            let kind = crate::ports::messaging::message_kind_from_filename(name)
                .unwrap_or(MessageKind::File);
            let label = if name.is_empty() {
                crate::ports::messaging::message_kind_placeholder(kind).to_owned()
            } else {
                name.to_owned()
            };
            (kind, label)
        }
        "TIMFaceElem" => (
            MessageKind::Other,
            if text.is_empty() {
                "[表情]".to_owned()
            } else {
                text
            },
        ),
        "TIMLocationElem" => (
            MessageKind::Other,
            if text.is_empty() {
                "[位置]".to_owned()
            } else {
                text
            },
        ),
        "TIMCustomElem" => (
            MessageKind::Other,
            if text.is_empty() {
                "[卡片]".to_owned()
            } else {
                text
            },
        ),
        "TIMGroupTipElem" => (MessageKind::System, group_tip_text(&content, text)),
        _ if !text.is_empty() => (MessageKind::Text, text),
        _ => (MessageKind::Other, "[非文本消息]".to_owned()),
    };
    if matches!(kind, MessageKind::System) {
        // 系统条发送者 = 动作主体；From_Account 缺时从 MsgContent 补
        // （Operator_Account = 操作者，MemberList = 被操作/加入成员）。
        if sender_id.is_empty() {
            sender_id = content
                .get("Operator_Account")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
        }
        if sender_id.is_empty() {
            sender_id = content
                .get("MemberList")
                .and_then(Value::as_array)
                .and_then(|list| list.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
        }
    }
    let attachment = tim_attachment(msg_type, &content);
    Some(TimMessage {
        sequence,
        sender_id,
        sender_name,
        timestamp,
        text: crate::ports::messaging::ensure_message_text(kind, text),
        kind,
        attachment,
    })
}

/// 群提示文案：上游给 Text 就用；否则按 GroupTipType 补动作（主语由前端拼）。
fn group_tip_text(content: &Value, text: String) -> String {
    if !text.trim().is_empty() {
        return text;
    }
    match intish(content, &["GroupTipType"]) {
        Some(1) => "加入群聊".to_owned(),
        Some(2) => "退出群聊".to_owned(),
        Some(3) => "被移出群聊".to_owned(),
        _ => "[系统消息]".to_owned(),
    }
}

/// 从 TIM 消息体解附件下载地址（官方 SDK 的 MsgContent 结构）。
/// 图片取 URLArray 里 Size 最大的一档（原图）；语音/视频/文件取各自 Url。
fn tim_attachment(msg_type: &str, content: &Value) -> Option<MediaAttachment> {
    let (url, size, name) = match msg_type {
        "TIMImageElem" => {
            let (size, url) = content
                .get("URLArray")
                .and_then(Value::as_array)?
                .iter()
                .filter_map(|entry| {
                    let url = entry.get("URL").and_then(Value::as_str)?;
                    Some((intish(entry, &["Size"]).unwrap_or(0), url.to_owned()))
                })
                .max_by_key(|(size, _)| *size)?;
            (url, (size > 0).then_some(size as u64), None)
        }
        "TIMFileElem" => (
            content.get("Url").and_then(Value::as_str)?.to_owned(),
            intish(content, &["FileSize"]).map(|v| v as u64),
            content
                .get("FileName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
        ),
        "TIMSoundElem" => (
            content.get("Url").and_then(Value::as_str)?.to_owned(),
            intish(content, &["Size"]).map(|v| v as u64),
            None,
        ),
        "TIMVideoFileElem" => (
            content.get("VideoUrl").and_then(Value::as_str)?.to_owned(),
            intish(content, &["VideoSize"]).map(|v| v as u64),
            None,
        ),
        _ => return None,
    };
    if !url.starts_with("http") {
        return None;
    }
    let mime = name
        .as_deref()
        .and_then(mime_from_filename)
        .or_else(|| url.rsplit('/').next().and_then(mime_from_filename))
        .map(str::to_owned);
    Some(MediaAttachment {
        url,
        secret: None,
        name,
        size,
        mime,
    })
}

fn intish(body: &Value, keys: &[&str]) -> Option<i64> {
    for key in keys {
        if let Some(value) = body.get(*key) {
            if let Some(number) = value.as_i64() {
                return Some(number);
            }
            if let Some(text) = value.as_str()
                && let Ok(number) = text.parse::<i64>()
            {
                return Some(number);
            }
        }
    }
    None
}

/// 标准 CRC32（多项式 0xEDB88320），与 TIM Web SDK 的 `_calcCheckSum` 一致。
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            if crc & 1 == 1 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn parses_image_message_with_largest_url() {
        let item = json!({
            "From_Account": "u1",
            "MsgTimeStamp": 1798204972i64,
            "MsgSeq": 7,
            "MsgBody": [{
                "MsgType": "TIMImageElem",
                "MsgContent": {
                    "UUID": "abc",
                    "ImageFormat": 1,
                    "URLArray": [
                        {"URL": "https://down-cn.im.qcloud.com/thumb.jpg", "Size": 1024},
                        {"URL": "https://down-cn.im.qcloud.com/orig.jpg", "Size": 204800}
                    ]
                }
            }]
        });
        let message = parse_tim_group_message(&item).expect("image");
        assert_eq!(message.kind, MessageKind::Image);
        let attachment = message.attachment.expect("attachment");
        assert_eq!(attachment.url, "https://down-cn.im.qcloud.com/orig.jpg");
        assert_eq!(attachment.size, Some(204800));
        assert_eq!(attachment.mime.as_deref(), Some("image/jpeg"));
    }

    #[test]
    fn parses_file_message_attachment() {
        let item = json!({
            "From_Account": "u1",
            "MsgTimeStamp": 1798204972i64,
            "MsgSeq": 8,
            "MsgBody": [{
                "MsgType": "TIMFileElem",
                "MsgContent": {
                    "Url": "https://abc.cos.ap-shanghai.myqcloud.com/doc.pdf",
                    "FileName": "doc.pdf",
                    "FileSize": 999
                }
            }]
        });
        let message = parse_tim_group_message(&item).expect("file");
        assert_eq!(message.kind, MessageKind::File);
        let attachment = message.attachment.expect("attachment");
        assert_eq!(attachment.name.as_deref(), Some("doc.pdf"));
        assert_eq!(attachment.size, Some(999));
        assert_eq!(attachment.mime.as_deref(), Some("application/pdf"));
    }

    #[test]
    fn group_tip_keeps_actor_and_maps_type() {
        let item = json!({
            "From_Account": "",
            "MsgTimeStamp": 1793367499i64,
            "MsgSeq": 86,
            "MsgBody": [{
                "MsgType": "TIMGroupTipElem",
                "MsgContent": {"GroupTipType": 1, "MemberList": ["PKaQP6z7ra"]}
            }]
        });
        let message = parse_tim_group_message(&item).expect("tip");
        assert_eq!(message.kind, MessageKind::System);
        assert_eq!(message.text, "加入群聊");
        assert_eq!(message.sender_id, "PKaQP6z7ra");
    }

    #[test]
    fn parses_login_keys() {
        let body = json!({
            "A2Key": "a2",
            "TinyId": "144115254069644956",
            "InstId": 265026655
        });
        assert_eq!(stringish(&body, &["A2Key", "a2Key"]), "a2");
        assert_eq!(
            stringish(&body, &["TinyId", "tinyID"]),
            "144115254069644956"
        );
        assert_eq!(intish(&body, &["InstId"]), Some(265026655));
    }
}
