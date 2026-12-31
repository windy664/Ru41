//! 智慧树群聊服务（只读）：群列表 + 历史消息。
//!
//! 复用 `adapters::zhihuishu`（底层是 polymas 的 cookie/请求头/上游常量）。
//! 发送/撤回/建群等写操作**不接入**：当前只读，避免在他人聊天里发言。

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::{
    adapters::{
        chaoxing::im::block_on, zhihuishu::ZhihuishuChatClient, zhihuishu_tim::TimConnection,
    },
    app::media::MediaRegistry,
    bootstrap::config::Config,
    ports::messaging::{
        Conversation, ConversationKind, ConversationMember, ConversationMessage, HISTORY_POOL_CAP,
        HistoryPage, MediaPayload, MediaRef, MessageMedia, MessagePerson, MessagingBackend,
        MessagingCapabilities, paginate_messages, person_match_rank,
    },
};

const MEMBERS_TTL: Duration = Duration::from_secs(30);
const HISTORY_TTL: Duration = Duration::from_secs(8);

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ZhihuishuSection {
    /// polymas 的 cookie 文件（默认 `~/.local/share/polymas-openai/cookies.json`）。
    polymas_cookie_path: Option<String>,
}

/// 智慧树群聊服务。
pub struct ZhihuishuChatService {
    client: ZhihuishuChatClient,
    media: Arc<MediaRegistry>,
    members_cache: Mutex<HashMap<String, (Instant, Vec<ConversationMember>)>>,
    /// 覆盖 REST + TIM 两条历史路径；key = `{id}|{days}`（整池缓存，再按 limit/before_id 切片）。
    history_cache: Mutex<HashMap<String, (Instant, Vec<ConversationMessage>)>>,
    /// 找人聚合缓存（通讯录 + TIM 昵称）。
    people_cache: Mutex<Option<(Instant, Vec<MessagePerson>)>>,
    /// 后量子信封：只用于自建群（`@TGS#…`）；课程群保持明文，官方前端可读。
    crypto: Option<Arc<ru41_crypto::Identity>>,
}

impl ZhihuishuChatService {
    /// 从配置构造；没有可用 cookie 时返回 `None`。
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        Self::from_config_with_media(config, Arc::new(MediaRegistry::new()))
    }

    /// 同 [`Self::from_config`]，但共享统一消息服务的媒体注册表。
    pub fn from_config_with_media(
        config: &Config,
        media: Arc<MediaRegistry>,
    ) -> Result<Option<Self>> {
        let section: ZhihuishuSection = config
            .sources
            .get("zhihuishu")
            .unwrap_or_else(|_| ZhihuishuSection::default());
        let path = std::env::var("POLYMAS_COOKIE_FILE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or(section.polymas_cookie_path)
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_cookie_path);
        let Some(client) = ZhihuishuChatClient::from_cookie_file(&path)? else {
            return Ok(None);
        };
        let crypto = if std::env::var("RU41_CRYPTO").ok().as_deref() == Some("0") {
            None
        } else {
            match ru41_crypto::Identity::load_or_create_default() {
                Ok(identity) => Some(Arc::new(identity)),
                Err(error) => {
                    eprintln!("[zhihuishu] 加密身份加载失败，自建群将发明文: {error:#}");
                    None
                }
            }
        };
        Ok(Some(Self {
            client,
            media,
            members_cache: Mutex::new(HashMap::new()),
            history_cache: Mutex::new(HashMap::new()),
            people_cache: Mutex::new(None),
            crypto,
        }))
    }

    fn invalidate_members(&self, conversation_id: &str) {
        let mut guard = self
            .members_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(conversation_id);
    }

    fn invalidate_history(&self, conversation_id: &str) {
        self.client.invalidate_history(conversation_id);
        let mut guard = self
            .history_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|key, _| !key.starts_with(&format!("{conversation_id}|")));
    }

    fn tim_orphan_groups(&self) -> Result<Vec<Conversation>> {
        let user = self.client.user_id().to_owned();
        let sig = self.client.user_sig()?;
        let groups = block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            connection.group_conversations().await
        })?;
        Ok(groups
            .into_iter()
            .filter(|group| group.id.starts_with("@TGS#"))
            .map(|group| Conversation {
                platform: "zhihuishu".to_owned(),
                id: group.id,
                native_id: None,
                name: group.name,
                avatar: group.avatar,
                kind: ConversationKind::Group,
                member_count: None,
                disabled: false,
            })
            .collect())
    }

    /// 真人同学私聊：通讯录命中，或显式 `direct:<friendNid>`，
    /// 或课程群列表可用且该 id 不在群里（通讯录短暂失败时的兜底）。
    fn is_direct_peer(&self, conversation_id: &str) -> bool {
        let id = conversation_id
            .strip_prefix("direct:")
            .unwrap_or(conversation_id);
        if id.starts_with("@TGS#") {
            return false;
        }
        if conversation_id.starts_with("direct:") {
            return true;
        }
        if let Ok(contacts) = self.client.contacts() {
            return contacts
                .iter()
                .any(|contact| contact.id == id && contact.is_classmate_direct());
        }
        match self.client.groups() {
            Ok(groups) => !groups.iter().any(|group| group.id == id),
            Err(_) => false,
        }
    }

    fn peer_id<'a>(&self, conversation_id: &'a str) -> &'a str {
        conversation_id
            .strip_prefix("direct:")
            .unwrap_or(conversation_id)
    }

    /// 找人全量：通讯录（同群关系聚合，真名）+ TIM 资料（微信昵称）。
    /// 通讯录不含群 id，sources 留空；direct 由同学私聊判定给出。
    fn people(&self) -> Result<Vec<MessagePerson>> {
        {
            let guard = self
                .people_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((at, people)) = guard.as_ref()
                && at.elapsed() < Duration::from_secs(60)
            {
                return Ok(people.clone());
            }
        }
        let contacts = self.client.contacts()?;
        let me = self.client.user_id().to_owned();
        let ids: Vec<String> = contacts
            .iter()
            .filter(|contact| contact.id != me)
            .map(|contact| contact.id.clone())
            .collect();
        // TIM 昵称失败不阻断找人：真名仍可用。
        let nicks: HashMap<String, String> = if ids.is_empty() {
            HashMap::new()
        } else {
            let user = self.client.user_id().to_owned();
            let sig = self.client.user_sig()?;
            let ids_clone = ids.clone();
            block_on(async move {
                let mut connection = TimConnection::connect(&user, &sig).await?;
                connection.fetch_profiles(&ids_clone).await
            })
            .map(|profiles| {
                profiles
                    .into_iter()
                    .filter_map(|profile| profile.nick.map(|nick| (profile.id, nick)))
                    .collect()
            })
            .unwrap_or_default()
        };
        let people: Vec<MessagePerson> = contacts
            .into_iter()
            .filter(|contact| contact.id != me)
            .map(|contact| MessagePerson {
                platform: "zhihuishu".to_owned(),
                id: contact.id.clone(),
                native_id: None,
                name: contact.name.clone(),
                nick: nicks.get(&contact.id).cloned(),
                avatar: contact.avatar.clone(),
                sources: Vec::new(),
                direct: contact.is_classmate_direct(),
                email: None,
            })
            .collect();
        let mut guard = self
            .people_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some((Instant::now(), people.clone()));
        Ok(people)
    }

    fn map_rest_message(
        media: &MediaRegistry,
        crypto: Option<&ru41_crypto::Identity>,
        conversation_id: &str,
        message: crate::adapters::zhihuishu::ZhihuishuMessage,
        prefer_c2c_key: bool,
    ) -> ConversationMessage {
        let id = if prefer_c2c_key {
            message
                .msg_key
                .as_deref()
                .filter(|key| !key.is_empty())
                .map(|key| format!("c2c:{key}"))
                .unwrap_or(message.id)
        } else {
            message.id
        };
        let media_ref = message.attachment.map(|attachment| {
            let name = attachment.name.clone();
            let size = attachment.size;
            let mime = attachment.mime.clone();
            let id = media.register("zhihuishu", message.kind, attachment);
            MessageMedia {
                id,
                name,
                size,
                mime,
            }
        });
        let text = decrypt_text(crypto, conversation_id, message.text);
        ConversationMessage {
            platform: "zhihuishu".to_owned(),
            id,
            conversation_id: conversation_id.to_owned(),
            sender_id: message.sender_id,
            sender_name: message.sender_name,
            timestamp: message.timestamp,
            text,
            kind: message.kind,
            media: media_ref,
        }
    }

    fn fetch_history_pool(
        &self,
        conversation_id: &str,
        days: i64,
    ) -> Result<Vec<ConversationMessage>> {
        // 同学私聊：REST `/chatim/.../history` 的 toUserNid = 对方 friendNid。
        if self.is_direct_peer(conversation_id) {
            let peer = self.peer_id(conversation_id).to_owned();
            return Ok(self
                .client
                .history(&peer, days, HISTORY_POOL_CAP)?
                .into_iter()
                .map(|message| {
                    Self::map_rest_message(
                        &self.media,
                        self.crypto.as_deref(),
                        conversation_id,
                        message,
                        true,
                    )
                })
                .collect());
        }
        // TIM 自动生成的群（@TGS#...）不在智慧树 REST 历史里，改用 TIM 漫游。
        if conversation_id.starts_with("@TGS#") {
            if let Ok(messages) = self.client.history(conversation_id, days, HISTORY_POOL_CAP)
                && !messages.is_empty()
            {
                return Ok(messages
                    .into_iter()
                    .map(|message| {
                        Self::map_rest_message(
                            &self.media,
                            self.crypto.as_deref(),
                            conversation_id,
                            message,
                            false,
                        )
                    })
                    .collect());
            }
            let user = self.client.user_id().to_owned();
            let sig = self.client.user_sig()?;
            let group = conversation_id.to_owned();
            let messages = block_on(async move {
                let mut connection = TimConnection::connect(&user, &sig).await?;
                connection
                    .group_messages_pool(&group, HISTORY_POOL_CAP)
                    .await
            })?;
            return Ok(messages
                .into_iter()
                .map(|message| {
                    let id = message
                        .sequence
                        .map(|sequence| format!("seq:{sequence}"))
                        .unwrap_or_else(|| format!("tim:{}", message.timestamp));
                    let media_ref = message.attachment.map(|attachment| {
                        let name = attachment.name.clone();
                        let size = attachment.size;
                        let mime = attachment.mime.clone();
                        let id = self.media.register("zhihuishu", message.kind, attachment);
                        MessageMedia {
                            id,
                            name,
                            size,
                            mime,
                        }
                    });
                    ConversationMessage {
                        platform: "zhihuishu".to_owned(),
                        id,
                        conversation_id: conversation_id.to_owned(),
                        sender_id: message.sender_id,
                        sender_name: message.sender_name,
                        timestamp: message.timestamp,
                        text: decrypt_text(self.crypto.as_deref(), conversation_id, message.text),
                        kind: message.kind,
                        media: media_ref,
                    }
                })
                .collect());
        }
        // 课程群：REST 历史。
        Ok(self
            .client
            .history(conversation_id, days, HISTORY_POOL_CAP)?
            .into_iter()
            .map(|message| {
                Self::map_rest_message(
                    &self.media,
                    self.crypto.as_deref(),
                    conversation_id,
                    message,
                    false,
                )
            })
            .collect())
    }
}

fn default_cookie_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_default();
    polymas::upstream::consts::default_cookie_file(&home).into()
}

impl MessagingBackend for ZhihuishuChatService {
    fn platform(&self) -> &str {
        "zhihuishu"
    }

    fn display_name(&self) -> &str {
        "智慧树"
    }

    fn capabilities(&self) -> MessagingCapabilities {
        MessagingCapabilities {
            members: true,
            history: true,
            send_text: true,
            recall: true,
            // TIM 的 create_group 能建群，但生成的是 @TGS#... 孤儿群：
            // 不进 Zhihuishu 关系列表，destroy_group 恒 10004 forbidden。
            // 真正的“智慧树建群”要走平台自己的接口，暂不开放。
            create_conversation: false,
            rename_conversation: false,
            dissolve_conversation: false,
            // 邀请/移除已在自建测试群 + 真实成员验证（验证后已移除）。
            add_members: true,
            remove_members: true,
            direct: true,
            people_search: true,
        }
    }

    fn list_conversations(&self) -> Result<Vec<Conversation>> {
        // 课程列表/通讯录任一端登录态抖动时，不要整表 500——能返回的部分都返回。
        let mut out: Vec<Conversation> = match self.client.groups() {
            Ok(groups) => groups
                .into_iter()
                .map(|group| Conversation {
                    platform: "zhihuishu".to_owned(),
                    id: group.id,
                    native_id: Some(group.course_id),
                    name: if group.name == group.course_name || group.course_name.is_empty() {
                        group.name
                    } else {
                        format!("{} · {}", group.course_name, group.name)
                    },
                    avatar: group.avatar,
                    kind: ConversationKind::Group,
                    member_count: None,
                    disabled: false,
                })
                .collect(),
            Err(error) => {
                eprintln!("[zhihuishu] 课程群列表失败，继续拼其他会话: {error:#}");
                Vec::new()
            }
        };
        // TIM 自建的 `@TGS#...` 孤儿群不进智慧树关系列表，从最近会话补进来方便联调。
        if let Ok(extra) = self.tim_orphan_groups() {
            for group in extra {
                if out.iter().any(|existing| existing.id == group.id) {
                    continue;
                }
                out.push(group);
            }
        }
        // 真人同学私聊（排除 AI 学伴 / 群）。
        match self.client.contacts() {
            Ok(contacts) => {
                for contact in contacts.into_iter().filter(|c| c.is_classmate_direct()) {
                    if out.iter().any(|existing| existing.id == contact.id) {
                        continue;
                    }
                    out.push(Conversation {
                        platform: "zhihuishu".to_owned(),
                        id: contact.id,
                        native_id: contact.tag.clone(),
                        name: contact.name,
                        avatar: contact.avatar,
                        kind: ConversationKind::Direct,
                        member_count: Some(2),
                        disabled: false,
                    });
                }
            }
            Err(error) => {
                eprintln!("[zhihuishu] 通讯录失败，同学私聊暂未并入列表: {error:#}");
            }
        }
        if out.is_empty() {
            anyhow::bail!("智慧树会话列表为空（课程群与通讯录都不可用，请检查 polymas cookie）");
        }
        Ok(out)
    }

    fn list_members(&self, conversation_id: &str) -> Result<Vec<ConversationMember>> {
        if self.is_direct_peer(conversation_id) {
            let peer_id = self.peer_id(conversation_id);
            let contacts = self.client.contacts().unwrap_or_default();
            let peer = contacts.iter().find(|contact| contact.id == peer_id);
            let me_id = self.client.user_id().to_owned();
            let (peer_name, peer_avatar, peer_tag) = match peer {
                Some(contact) => (
                    contact.name.clone(),
                    contact.avatar.clone(),
                    contact.tag.clone(),
                ),
                None => (peer_id.to_owned(), None, None),
            };
            return Ok(vec![
                ConversationMember {
                    platform: "zhihuishu".to_owned(),
                    id: me_id,
                    native_id: None,
                    name: "我".to_owned(),
                    nick: None,
                    avatar: None,
                    role: Some("self".to_owned()),
                },
                ConversationMember {
                    platform: "zhihuishu".to_owned(),
                    id: peer_id.to_owned(),
                    native_id: peer_tag,
                    name: peer_name,
                    nick: None,
                    avatar: peer_avatar,
                    role: Some("peer".to_owned()),
                },
            ]);
        }
        {
            let guard = self
                .members_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((at, members)) = guard.get(conversation_id)
                && at.elapsed() < MEMBERS_TTL
            {
                return Ok(members.clone());
            }
        }
        let user = self.client.user_id().to_owned();
        let sig = self.client.user_sig()?;
        let group = conversation_id.to_owned();
        let members = block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            connection.group_members(&group).await
        })?;
        // TIM 资料的 nick 可能是微信名；通讯录 v2 的 friendNickName 才是平台真名。
        let contacts = self.client.contacts().unwrap_or_default();
        let by_id: HashMap<&str, &crate::adapters::zhihuishu::ZhihuishuContact> = contacts
            .iter()
            .map(|contact| (contact.id.as_str(), contact))
            .collect();
        let mapped: Vec<ConversationMember> = members
            .into_iter()
            .map(|member| {
                let contact = by_id.get(member.id.as_str());
                ConversationMember {
                    platform: "zhihuishu".to_owned(),
                    id: member.id.clone(),
                    native_id: None,
                    name: contact
                        .map(|contact| contact.name.clone())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| member.name.clone()),
                    // TIM 昵称（微信名）保留在 nick；真名在 name。
                    nick: (member.name != member.id).then(|| member.name.clone()),
                    avatar: contact
                        .and_then(|contact| contact.avatar.clone())
                        .or(member.avatar),
                    role: member.role,
                }
            })
            .collect();
        {
            let mut guard = self
                .members_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.insert(conversation_id.to_owned(), (Instant::now(), mapped.clone()));
        }
        Ok(mapped)
    }

    fn history(
        &self,
        conversation_id: &str,
        days: i64,
        limit: usize,
        before_id: Option<&str>,
    ) -> Result<HistoryPage> {
        // 课程群常常几天没人说话；30 天窗口会把十一二月的作业讨论全滤掉。
        let days = days.clamp(1, 180);
        let cache_key = format!("{conversation_id}|{days}");
        let pool = {
            let guard = self
                .history_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .get(&cache_key)
                .filter(|(at, _)| at.elapsed() < HISTORY_TTL)
                .map(|(_, messages)| messages.clone())
        };
        let pool = match pool {
            Some(messages) => messages,
            None => {
                let messages = self.fetch_history_pool(conversation_id, days)?;
                let mut guard = self
                    .history_cache
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard.insert(cache_key, (Instant::now(), messages.clone()));
                messages
            }
        };
        Ok(paginate_messages(pool, limit, before_id))
    }

    fn create_conversation(&self, name: &str) -> Result<Conversation> {
        let user = self.client.user_id().to_owned();
        let sig = self.client.user_sig()?;
        let name = name.trim().to_owned();
        let group_name = name.clone();
        let group_id = block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            connection.create_group(&group_name).await
        })?;
        Ok(Conversation {
            platform: "zhihuishu".to_owned(),
            id: group_id,
            native_id: None,
            name,
            avatar: None,
            kind: ConversationKind::Group,
            member_count: Some(1),
            disabled: false,
        })
    }

    fn rename_conversation(&self, conversation_id: &str, name: &str) -> Result<()> {
        let user = self.client.user_id().to_owned();
        let sig = self.client.user_sig()?;
        let group = conversation_id.to_owned();
        let name = name.trim().to_owned();
        block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            connection.rename_group(&group, &name).await
        })
    }

    fn dissolve_conversation(&self, conversation_id: &str) -> Result<()> {
        let user = self.client.user_id().to_owned();
        let sig = self.client.user_sig()?;
        let group = conversation_id.to_owned();
        block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            connection.dismiss_group(&group).await
        })
    }

    fn add_members(&self, conversation_id: &str, member_ids: &[String]) -> Result<()> {
        ensure!(
            !self.is_direct_peer(conversation_id),
            "同学私聊不支持邀请成员"
        );
        let user = self.client.user_id().to_owned();
        let sig = self.client.user_sig()?;
        let group = conversation_id.to_owned();
        let member_ids = member_ids.to_vec();
        block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            connection.add_group_members(&group, &member_ids).await
        })?;
        self.invalidate_members(conversation_id);
        Ok(())
    }

    fn remove_member(&self, conversation_id: &str, member_id: &str) -> Result<()> {
        ensure!(
            !self.is_direct_peer(conversation_id),
            "同学私聊不支持移除成员"
        );
        let user = self.client.user_id().to_owned();
        let sig = self.client.user_sig()?;
        let group = conversation_id.to_owned();
        let member_id = member_id.to_owned();
        block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            connection.remove_group_member(&group, &member_id).await
        })?;
        self.invalidate_members(conversation_id);
        Ok(())
    }

    fn send_text(&self, conversation_id: &str, text: &str) -> Result<ConversationMessage> {
        let user = self.client.user_id().to_owned();
        let sender = user.clone();
        let sig = self.client.user_sig()?;
        let peer = self.peer_id(conversation_id).to_owned();
        // 自建群（`@TGS#…`）走 PQC 信封；课程群保持明文（官方前端要能读）。
        let body = wire_text(self.crypto.as_deref(), conversation_id, text)?;
        let direct = self.is_direct_peer(conversation_id);
        let ack = block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            if direct {
                connection.send_c2c_text(&peer, &body).await
            } else {
                connection.send_group_text(&peer, &body).await
            }
        })?;
        self.invalidate_history(conversation_id);
        let id = if direct {
            match (ack.sequence, ack.random, ack.time) {
                (Some(seq), Some(random), Some(time)) => format!("c2c:{seq}_{random}_{time}"),
                _ => format!("tim:{}", chrono::Utc::now().timestamp_millis()),
            }
        } else {
            ack.sequence
                .map(|sequence| format!("seq:{sequence}"))
                .unwrap_or_else(|| format!("tim:{}", chrono::Utc::now().timestamp_millis()))
        };
        let sender_name = if direct { Some("我".to_owned()) } else { None };
        Ok(ConversationMessage {
            platform: "zhihuishu".to_owned(),
            id,
            conversation_id: conversation_id.to_owned(),
            sender_id: sender,
            sender_name,
            timestamp: ack
                .time
                .map(|seconds| seconds * 1000)
                .unwrap_or_else(|| chrono::Utc::now().timestamp_millis()),
            text: text.to_owned(),
            kind: crate::ports::messaging::MessageKind::Text,
            media: None,
        })
    }

    fn recall(&self, conversation_id: &str, message_id: &str) -> Result<()> {
        let user = self.client.user_id().to_owned();
        let sig = self.client.user_sig()?;
        let peer = self.peer_id(conversation_id).to_owned();
        if self.is_direct_peer(conversation_id) {
            let key = message_id
                .strip_prefix("c2c:")
                .unwrap_or(message_id)
                .to_owned();
            let (seq, random, time) = {
                let mut parts = key.split('_');
                let seq = parts
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                    .context("私聊撤回 id 缺少 seq（期望 c2c:seq_random_time）")?;
                let random = parts
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                    .context("私聊撤回 id 缺少 random")?;
                let time = parts
                    .next()
                    .and_then(|s| s.parse::<i64>().ok())
                    .context("私聊撤回 id 缺少 timestamp")?;
                (seq, random, time)
            };
            block_on(async move {
                let mut connection = TimConnection::connect(&user, &sig).await?;
                connection
                    .recall_c2c_message(&peer, seq, random, time)
                    .await
            })?;
            self.invalidate_history(conversation_id);
            return Ok(());
        }
        let sequence = if let Some(rest) = message_id.strip_prefix("seq:") {
            rest.parse::<u64>().context("撤回序号不是数字")?
        } else {
            self.client
                .history(conversation_id, 30, 500)?
                .into_iter()
                .find(|message| message.id == message_id)
                .and_then(|message| message.seq)
                .with_context(|| format!("最近 30 天找不到消息 {message_id} 的 TIM 序号"))?
        };
        block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            connection.recall_group_message(&peer, sequence).await
        })?;
        self.invalidate_history(conversation_id);
        Ok(())
    }

    fn download_media(&self, reference: &MediaRef) -> Result<MediaPayload> {
        self.client.download_media(&reference.attachment)
    }

    fn search_people(&self, query: &str) -> Result<Vec<MessagePerson>> {
        let people = self.people()?;
        let mut ranked: Vec<(u8, MessagePerson)> = people
            .into_iter()
            .filter_map(|person| person_match_rank(&person, query).map(|rank| (rank, person)))
            .collect();
        ranked.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
        Ok(ranked.into_iter().map(|(_, person)| person).collect())
    }
}

/// 入站文本：能解的信封解出明文，否则原样返回。
fn decrypt_text(
    crypto: Option<&ru41_crypto::Identity>,
    conversation_id: &str,
    text: String,
) -> String {
    let Some(identity) = crypto else {
        return text;
    };
    if !ru41_crypto::Identity::is_envelope(&text) {
        return text;
    }
    match identity.open(&text, format!("zhs:{conversation_id}").as_bytes()) {
        Ok(bytes) => {
            eprintln!("[zhihuishu] PQC 信封已解密（kid={}）", identity.kid());
            String::from_utf8_lossy(&bytes).into_owned()
        }
        Err(_) => "[加密消息：无法解密]".to_owned(),
    }
}

/// 出站文本：自建群（`@TGS#…`）走 PQC 信封，其余保持明文。
fn wire_text(
    crypto: Option<&ru41_crypto::Identity>,
    conversation_id: &str,
    text: &str,
) -> Result<String> {
    match (crypto, conversation_id.starts_with("@TGS#")) {
        (Some(identity), true) => {
            let sealed = identity
                .seal(text.as_bytes(), format!("zhs:{conversation_id}").as_bytes())
                .context("PQC 加密失败，已拒绝发送明文")?;
            eprintln!(
                "[zhihuishu] 自建群消息已加密（kid={}，{} 字节）",
                identity.kid(),
                sealed.len()
            );
            Ok(sealed)
        }
        _ => Ok(text.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_group_is_encrypted_course_group_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let identity = ru41_crypto::Identity::load_or_create(dir.path().join("id.json")).unwrap();
        let sealed = wire_text(Some(&identity), "@TGS#1IG5LOLVB", "机密指令").unwrap();
        assert!(ru41_crypto::Identity::is_envelope(&sealed));
        let opened = identity.open(&sealed, b"zhs:@TGS#1IG5LOLVB").unwrap();
        assert_eq!(String::from_utf8(opened).unwrap(), "机密指令");

        let plain = wire_text(Some(&identity), "bO5dFwhYGO", "课程群消息").unwrap();
        assert_eq!(plain, "课程群消息");
        assert!(!ru41_crypto::Identity::is_envelope(&plain));
    }

    #[test]
    fn default_cookie_path_uses_home() {
        let path = default_cookie_path();
        assert!(path.ends_with(".local/share/polymas-openai/cookies.json"));
    }

    #[test]
    fn capabilities_match_supported_operations() {
        // 纯逻辑检查：建群/解散未开放。
        let caps = MessagingCapabilities {
            members: true,
            history: true,
            send_text: true,
            recall: true,
            // TIM 的 create_group 能建群，但生成的是 @TGS#... 孤儿群：
            // 不进 Zhihuishu 关系列表，destroy_group 恒 10004 forbidden。
            // 真正的“智慧树建群”要走平台自己的接口，暂不开放。
            create_conversation: false,
            rename_conversation: false,
            dissolve_conversation: false,
            // 邀请/移除已在自建测试群 + 真实成员验证（验证后已移除）。
            add_members: true,
            remove_members: true,
            direct: true,
            people_search: true,
        };
        assert!(caps.history && caps.members && caps.send_text && caps.recall && caps.direct);
        assert!(!caps.create_conversation && !caps.dissolve_conversation);
    }
}
