//! 学习通群聊服务：群列表、群成员、建群、改名、历史、解散、发消息、撤回。
//!
//! 发消息/撤回走环信 WebSocket（`adapters::chaoxing::im`），其余走 REST。
//! 凭证复用 `[sources.chaoxing]` 的 phone/password/cookie_path。

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

use crate::{
    adapters::chaoxing::group::{
        ChaoxingGroupClient, ChatGroup, ChatMessage, CreatedGroup, GroupMember,
    },
    app::media::MediaRegistry,
    bootstrap::config::Config,
    ports::messaging::{
        Conversation, ConversationKind, ConversationMember, ConversationMessage, HISTORY_POOL_CAP,
        HistoryPage, MediaPayload, MediaRef, MessageMedia, MessagePerson, MessagingBackend,
        MessagingCapabilities, paginate_messages, person_match_rank,
    },
};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ChaoxingSection {
    phone: Option<String>,
    password: Option<String>,
    cookie_path: Option<String>,
}

type PeopleCache = Arc<std::sync::Mutex<Option<(std::time::Instant, Vec<MessagePerson>)>>>;

/// 学习通群聊服务。
pub struct ChaoxingGroupService {
    client: ChaoxingGroupClient,
    media: Arc<MediaRegistry>,
    /// 跨群成员聚合缓存（找人入口用，避免每次打 N 个群）。
    people_cache: PeopleCache,
}

impl ChaoxingGroupService {
    /// 从 `[sources.chaoxing]` 构建；没有凭证且没有 Cookie 缓存时返回 `None`。
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        Self::from_config_with_media(config, Arc::new(MediaRegistry::new()))
    }

    /// 同 [`Self::from_config`]，但共享统一消息服务的媒体注册表。
    pub fn from_config_with_media(
        config: &Config,
        media: Arc<MediaRegistry>,
    ) -> Result<Option<Self>> {
        let section: ChaoxingSection = config
            .sources
            .get("chaoxing")
            .context("解析 [sources.chaoxing] 失败")?;
        let phone = std::env::var("RU41_XXT_PHONE")
            .ok()
            .or(section.phone)
            .filter(|v| !v.trim().is_empty());
        let password = std::env::var("RU41_XXT_PASSWORD")
            .ok()
            .or(section.password)
            .filter(|v| !v.trim().is_empty());
        let cookie_path = section
            .cookie_path
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| {
                crate::bootstrap::config::Config::resolve_data_dir()
                    .join("chaoxing/cookies.json")
                    .to_string_lossy()
                    .into_owned()
            });
        let client = ChaoxingGroupClient::new(phone, password, cookie_path);
        if !client.can_open() {
            return Ok(None);
        }
        Ok(Some(Self {
            client,
            media,
            people_cache: Arc::new(std::sync::Mutex::new(None)),
        }))
    }

    pub fn list_groups(&self) -> Result<Vec<ChatGroup>> {
        self.client.list_groups()
    }

    pub fn list_members(&self, chat_group_id: &str) -> Result<Vec<GroupMember>> {
        self.client.list_members(chat_group_id)
    }

    pub fn create_group(&self, name: &str) -> Result<CreatedGroup> {
        self.client.create_group(name)
    }

    pub fn rename_group(&self, em_group_id: &str, name: &str) -> Result<()> {
        self.client.rename_group(em_group_id, name)
    }

    pub fn history(&self, em_group_id: &str, days: i64, limit: usize) -> Result<Vec<ChatMessage>> {
        self.client.history(em_group_id, days, limit)
    }

    pub fn dissolve_group(&self, em_group_id: &str) -> Result<()> {
        self.client.dissolve_group(em_group_id)
    }

    pub fn send_text(&self, em_group_id: &str, text: &str) -> Result<ChatMessage> {
        self.client.send_text(em_group_id, text)
    }

    pub fn recall_message(&self, em_group_id: &str, message_id: &str) -> Result<()> {
        self.client.recall_message(em_group_id, message_id)
    }

    /// 未做生产测试：请用另一个账号/测试群验证。
    pub fn add_members(&self, em_group_id: &str, uids: &[String]) -> Result<()> {
        self.client.add_members(em_group_id, uids)
    }

    /// 未做生产测试：请用另一个账号/测试群验证。
    pub fn remove_member(&self, em_group_id: &str, uid: &str) -> Result<()> {
        self.client.remove_member(em_group_id, uid)
    }

    /// 统一会话 id（Easemob 数字 id 或 32 位群 id）→ 群记录。
    fn resolve_group(&self, conversation_id: &str) -> Result<ChatGroup> {
        self.client
            .list_groups()?
            .into_iter()
            .find(|g| g.em_group_id.as_deref() == Some(conversation_id) || g.id == conversation_id)
            .with_context(|| format!("找不到学习通群 {conversation_id}"))
    }

    /// 统一会话 id → Easemob 数字 id（发消息/历史/解散用）。
    fn em_group_id(&self, conversation_id: &str) -> Result<String> {
        if !conversation_id.is_empty() && conversation_id.chars().all(|c| c.is_ascii_digit()) {
            return Ok(conversation_id.to_owned());
        }
        self.resolve_group(conversation_id)?
            .em_group_id
            .with_context(|| format!("群 {conversation_id} 没有 Easemob id，无法执行该操作"))
    }

    /// 跨群成员聚合（按环信 uid 去重，sources 记出现的会话 id）。
    fn people(&self) -> Result<Vec<MessagePerson>> {
        {
            let guard = self
                .people_cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((at, people)) = guard.as_ref()
                && at.elapsed() < std::time::Duration::from_secs(60)
            {
                return Ok(people.clone());
            }
        }
        let mut by_id: HashMap<String, MessagePerson> = HashMap::new();
        // 群间并行拉成员（blocking client + 线程 scope），冷刷新不再串行叠加。
        let client = self.client.clone();
        let groups = self.client.list_groups()?;
        let fetched: Vec<(String, Vec<crate::adapters::chaoxing::group::GroupMember>)> =
            std::thread::scope(|scope| {
                let handles: Vec<_> = groups
                    .iter()
                    .map(|group| {
                        let client = client.clone();
                        let gid = group.id.clone();
                        let conv = group
                            .em_group_id
                            .clone()
                            .unwrap_or_else(|| group.id.clone());
                        scope.spawn(move || (conv, client.list_members(&gid).unwrap_or_default()))
                    })
                    .collect();
                handles.into_iter().filter_map(|h| h.join().ok()).collect()
            });
        for (conversation_id, members) in fetched {
            for member in members {
                let entry = by_id
                    .entry(member.uid.clone())
                    .or_insert_with(|| MessagePerson {
                        platform: "chaoxing".to_owned(),
                        id: member.uid.clone(),
                        native_id: Some(member.puid.clone()),
                        name: member.name.clone(),
                        nick: None,
                        avatar: member.avatar.clone(),
                        sources: Vec::new(),
                        direct: false,
                        email: None,
                    });
                if !entry.sources.contains(&conversation_id) {
                    entry.sources.push(conversation_id.clone());
                }
            }
        }
        let people: Vec<MessagePerson> = by_id.into_values().collect();
        let mut guard = self
            .people_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some((std::time::Instant::now(), people.clone()));
        Ok(people)
    }

    /// 成员 uid → 姓名，用来给历史消息补 `sender_name`。
    fn sender_names(&self, conversation_id: &str) -> Result<HashMap<String, String>> {
        let group = self.resolve_group(conversation_id)?;
        Ok(self
            .client
            .list_members(&group.id)?
            .into_iter()
            .filter(|member| !member.name.trim().is_empty())
            .map(|member| (member.uid, member.name))
            .collect())
    }
}

impl MessagingBackend for ChaoxingGroupService {
    fn platform(&self) -> &str {
        "chaoxing"
    }

    fn display_name(&self) -> &str {
        "学习通"
    }

    fn capabilities(&self) -> MessagingCapabilities {
        MessagingCapabilities {
            members: true,
            history: true,
            send_text: true,
            recall: true,
            create_conversation: true,
            rename_conversation: true,
            dissolve_conversation: true,
            // 邀请/移除代码已有但未做真实测试，默认声明为可用前先留 false。
            add_members: false,
            remove_members: false,
            direct: false,
            people_search: true,
        }
    }

    fn list_conversations(&self) -> Result<Vec<Conversation>> {
        Ok(self
            .list_groups()?
            .into_iter()
            .map(conversation_from_group)
            .collect())
    }

    fn list_members(&self, conversation_id: &str) -> Result<Vec<ConversationMember>> {
        let group = self.resolve_group(conversation_id)?;
        Ok(ChaoxingGroupService::list_members(self, &group.id)?
            .into_iter()
            .map(member_from_group)
            .collect())
    }

    fn history(
        &self,
        conversation_id: &str,
        days: i64,
        limit: usize,
        before_id: Option<&str>,
    ) -> Result<HistoryPage> {
        let em_group_id = self.em_group_id(conversation_id)?;
        let names = self.sender_names(conversation_id).unwrap_or_default();
        // 先拉 days 窗口内的候选池，再按 before_id / limit 切片（TG 式分页）。
        let pool = ChaoxingGroupService::history(self, &em_group_id, days, HISTORY_POOL_CAP)?
            .into_iter()
            .map(|msg| {
                let mut message = message_from_group(&self.media, &em_group_id, msg);
                message.sender_name = names.get(&message.sender_id).cloned();
                message
            })
            .collect();
        Ok(paginate_messages(pool, limit, before_id))
    }

    fn send_text(&self, conversation_id: &str, text: &str) -> Result<ConversationMessage> {
        let em_group_id = self.em_group_id(conversation_id)?;
        Ok(message_from_group(
            &self.media,
            &em_group_id,
            ChaoxingGroupService::send_text(self, &em_group_id, text)?,
        ))
    }

    fn recall(&self, conversation_id: &str, message_id: &str) -> Result<()> {
        let em_group_id = self.em_group_id(conversation_id)?;
        self.recall_message(&em_group_id, message_id)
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

    fn create_conversation(&self, name: &str) -> Result<Conversation> {
        let created = ChaoxingGroupService::create_group(self, name)?;
        Ok(created
            .group
            .map(conversation_from_group)
            .unwrap_or_else(|| Conversation {
                platform: "chaoxing".to_owned(),
                id: created.em_group_id.clone(),
                native_id: None,
                name: name.to_owned(),
                avatar: None,
                kind: ConversationKind::Group,
                member_count: Some(1),
                disabled: false,
            }))
    }

    fn rename_conversation(&self, conversation_id: &str, name: &str) -> Result<()> {
        let em_group_id = self.em_group_id(conversation_id)?;
        ChaoxingGroupService::rename_group(self, &em_group_id, name)
    }

    fn dissolve_conversation(&self, conversation_id: &str) -> Result<()> {
        let em_group_id = self.em_group_id(conversation_id)?;
        ChaoxingGroupService::dissolve_group(self, &em_group_id)
    }

    fn add_members(&self, conversation_id: &str, member_ids: &[String]) -> Result<()> {
        let em_group_id = self.em_group_id(conversation_id)?;
        ChaoxingGroupService::add_members(self, &em_group_id, member_ids)
    }

    fn remove_member(&self, conversation_id: &str, member_id: &str) -> Result<()> {
        let em_group_id = self.em_group_id(conversation_id)?;
        ChaoxingGroupService::remove_member(self, &em_group_id, member_id)
    }
}

fn conversation_from_group(group: ChatGroup) -> Conversation {
    Conversation {
        platform: "chaoxing".to_owned(),
        id: group
            .em_group_id
            .clone()
            .unwrap_or_else(|| group.id.clone()),
        native_id: Some(group.id),
        name: group.name,
        avatar: group.avatar,
        kind: ConversationKind::Group,
        member_count: None,
        disabled: group.disabled,
    }
}

fn member_from_group(member: GroupMember) -> ConversationMember {
    ConversationMember {
        platform: "chaoxing".to_owned(),
        id: member.uid,
        native_id: Some(member.puid),
        name: member.name,
        nick: None,
        avatar: member.avatar,
        role: None,
    }
}

fn message_from_group(
    media: &MediaRegistry,
    conversation_id: &str,
    message: ChatMessage,
) -> ConversationMessage {
    let media_ref = message.attachment.map(|attachment| {
        let name = attachment.name.clone();
        let size = attachment.size;
        let mime = attachment.mime.clone();
        let id = media.register("chaoxing", message.kind, attachment);
        MessageMedia {
            id,
            name,
            size,
            mime,
        }
    });
    ConversationMessage {
        platform: "chaoxing".to_owned(),
        id: message.id,
        conversation_id: conversation_id.to_owned(),
        sender_id: message.from,
        sender_name: None,
        timestamp: message.timestamp,
        kind: message.kind,
        text: message.text,
        media: media_ref,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn group(em: Option<&str>) -> ChatGroup {
        ChatGroup {
            id: "A2EB13E97439CEB16733672FDFDB031F".to_owned(),
            em_group_id: em.map(str::to_owned),
            name: "测试群".to_owned(),
            avatar: None,
            disabled: false,
        }
    }

    #[test]
    fn conversation_prefers_easemob_id_and_keeps_native_id() {
        let conversation = conversation_from_group(group(Some("334191922315265")));
        assert_eq!(conversation.id, "334191922315265");
        assert_eq!(
            conversation.native_id.as_deref(),
            Some("A2EB13E97439CEB16733672FDFDB031F")
        );
        assert_eq!(conversation.platform, "chaoxing");
        assert_eq!(conversation.kind, ConversationKind::Group);
    }

    #[test]
    fn conversation_falls_back_to_chaoxing_id_without_easemob_id() {
        let conversation = conversation_from_group(group(None));
        assert_eq!(conversation.id, "A2EB13E97439CEB16733672FDFDB031F");
        assert_eq!(
            conversation.native_id.as_deref(),
            Some("A2EB13E97439CEB16733672FDFDB031F")
        );
    }

    #[test]
    fn message_maps_text_and_media_kind() {
        let registry = MediaRegistry::new();
        let text = message_from_group(
            &registry,
            "334191922315265",
            ChatMessage {
                id: "1".to_owned(),
                from: "423706177".to_owned(),
                to: "334191922315265".to_owned(),
                timestamp: 1798116450243,
                text: "你好".to_owned(),
                kind: crate::ports::messaging::MessageKind::Text,
                attachment: None,
            },
        );
        assert_eq!(text.kind, crate::ports::messaging::MessageKind::Text);
        assert_eq!(text.id, "1");
        assert_eq!(text.sender_id, "423706177");

        let image = message_from_group(
            &registry,
            "334191922315265",
            ChatMessage {
                id: "2".to_owned(),
                from: "423706177".to_owned(),
                to: "334191922315265".to_owned(),
                timestamp: 1,
                text: "[图片]".to_owned(),
                kind: crate::ports::messaging::MessageKind::Image,
                attachment: None,
            },
        );
        assert_eq!(image.kind, crate::ports::messaging::MessageKind::Image);
        assert_eq!(image.text, "[图片]");
    }

    #[test]
    fn attachment_registers_opaque_media_id() {
        let registry = MediaRegistry::new();
        let message = message_from_group(
            &registry,
            "334191922315265",
            ChatMessage {
                id: "3".to_owned(),
                from: "423706177".to_owned(),
                to: "334191922315265".to_owned(),
                timestamp: 1,
                text: "img_o_abc".to_owned(),
                kind: crate::ports::messaging::MessageKind::Image,
                attachment: Some(crate::ports::messaging::MediaAttachment {
                    url: "https://a1-vip6.easemob.com/cx-dev/cxstudy/chatfiles/x".to_owned(),
                    secret: Some("s".to_owned()),
                    name: Some("img_o_abc".to_owned()),
                    size: Some(10),
                    mime: Some("image/jpeg".to_owned()),
                }),
            },
        );
        let media = message.media.clone().expect("media");
        assert!(media.id.starts_with("m_"));
        assert_eq!(media.size, Some(10));
        let reference = registry.get(&media.id).expect("registered");
        assert_eq!(reference.platform, "chaoxing");
        assert_eq!(reference.attachment.secret.as_deref(), Some("s"));
        // 序列化不允许泄漏上游直链。
        let json = serde_json::to_string(&message).unwrap();
        assert!(!json.contains("easemob.com"));
    }
}
