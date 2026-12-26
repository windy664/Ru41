//! 统一消息服务：按平台 id 路由到 [`MessagingBackend`]。
//!
//! 当前注册学习通（群聊）；智慧树聊天以后实现同一个 trait 直接注册即可，
//! HTTP/SDK 面不需要变。

use anyhow::{Result, bail};
use std::{collections::BTreeMap, sync::Arc};

use crate::{
    app::chaoxing_group::ChaoxingGroupService,
    app::media::MediaRegistry,
    app::zhihuishu_chat::ZhihuishuChatService,
    bootstrap::config::Config,
    ports::messaging::{
        Conversation, ConversationMember, ConversationMessage, HistoryPage, MediaPayload, MediaRef,
        MessagePerson, MessagePlatform, MessagingBackend, person_match_rank,
    },
};

/// 多平台消息服务。
#[derive(Default)]
pub struct MessageService {
    backends: BTreeMap<String, Arc<dyn MessagingBackend>>,
    media: Arc<MediaRegistry>,
}

impl MessageService {
    pub fn new() -> Self {
        Self::default()
    }

    /// 按配置注册可用的平台；未配置凭证的平台不会出现。
    /// 所有平台共享一份媒体注册表（历史登记的附件 id 在 media 接口可还原）。
    pub fn from_config(config: &Config) -> Result<Self> {
        let mut service = Self::new();
        let media = service.media.clone();
        if let Some(chaoxing) = ChaoxingGroupService::from_config_with_media(config, media.clone())?
        {
            service.register(Arc::new(chaoxing));
        }
        if let Some(zhihuishu) = ZhihuishuChatService::from_config_with_media(config, media)? {
            service.register(Arc::new(zhihuishu));
        }
        Ok(service)
    }

    pub fn register(&mut self, backend: Arc<dyn MessagingBackend>) {
        self.backends.insert(backend.platform().to_owned(), backend);
    }

    /// 媒体注册表（自定义后端登记附件用）。
    pub fn media_registry(&self) -> Arc<MediaRegistry> {
        self.media.clone()
    }

    /// 不透明媒体 id → 上游引用；未知/过期返回 None（HTTP 层落 404）。
    pub fn media_ref(&self, id: &str) -> Option<MediaRef> {
        self.media.get(id)
    }

    /// 下载附件：按引用里的平台路由到对应后端（后端自带凭证与白名单校验）。
    pub fn download_media(&self, reference: &MediaRef) -> Result<MediaPayload> {
        self.backend(&reference.platform)?.download_media(reference)
    }

    /// 已注册的平台（含能力声明）。
    pub fn platforms(&self) -> Vec<MessagePlatform> {
        self.backends
            .values()
            .map(|backend| backend.platform_info())
            .collect()
    }

    pub fn backend(&self, platform: &str) -> Result<&Arc<dyn MessagingBackend>> {
        self.backends
            .get(platform)
            .ok_or_else(|| anyhow::anyhow!("未知消息平台: {platform}"))
    }

    pub fn list_conversations(&self, platform: &str) -> Result<Vec<Conversation>> {
        self.backend(platform)?.list_conversations()
    }

    pub fn list_members(
        &self,
        platform: &str,
        conversation_id: &str,
    ) -> Result<Vec<ConversationMember>> {
        self.backend(platform)?.list_members(conversation_id)
    }

    pub fn history(
        &self,
        platform: &str,
        conversation_id: &str,
        days: i64,
        limit: usize,
        before_id: Option<&str>,
    ) -> Result<HistoryPage> {
        let backend = self.backend(platform)?;
        if !backend.capabilities().history {
            bail!("平台 {platform} 不支持拉取历史");
        }
        backend.history(conversation_id, days, limit, before_id)
    }

    /// 统一找人：跨平台聚合（platform 可选过滤），按匹配秩排序。
    /// 空查询 = 列全量（选择器用）；未声明 people_search 的平台跳过。
    pub fn search_people(&self, platform: Option<&str>, query: &str) -> Result<Vec<MessagePerson>> {
        if let Some(platform) = platform {
            self.backend(platform)?;
        }
        let mut ranked: Vec<(u8, MessagePerson)> = Vec::new();
        for backend in self.backends.values() {
            if platform.is_some_and(|p| p != backend.platform()) {
                continue;
            }
            if !backend.capabilities().people_search {
                continue;
            }
            for person in backend.search_people(query)? {
                if let Some(rank) = person_match_rank(&person, query) {
                    ranked.push((rank, person));
                }
            }
        }
        ranked.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.platform.cmp(&b.1.platform))
                .then_with(|| a.1.name.cmp(&b.1.name))
        });
        Ok(ranked.into_iter().map(|(_, person)| person).collect())
    }

    pub fn send_text(
        &self,
        platform: &str,
        conversation_id: &str,
        text: &str,
    ) -> Result<ConversationMessage> {
        let backend = self.backend(platform)?;
        if !backend.capabilities().send_text {
            bail!("平台 {platform} 不支持发消息");
        }
        backend.send_text(conversation_id, text)
    }

    pub fn recall(&self, platform: &str, conversation_id: &str, message_id: &str) -> Result<()> {
        let backend = self.backend(platform)?;
        if !backend.capabilities().recall {
            bail!("平台 {platform} 不支持撤回消息");
        }
        backend.recall(conversation_id, message_id)
    }

    pub fn create_conversation(&self, platform: &str, name: &str) -> Result<Conversation> {
        let backend = self.backend(platform)?;
        if !backend.capabilities().create_conversation {
            bail!("平台 {platform} 不支持建会话");
        }
        backend.create_conversation(name)
    }

    pub fn rename_conversation(
        &self,
        platform: &str,
        conversation_id: &str,
        name: &str,
    ) -> Result<()> {
        let backend = self.backend(platform)?;
        if !backend.capabilities().rename_conversation {
            bail!("平台 {platform} 不支持改会话名");
        }
        backend.rename_conversation(conversation_id, name)
    }

    pub fn dissolve_conversation(&self, platform: &str, conversation_id: &str) -> Result<()> {
        let backend = self.backend(platform)?;
        if !backend.capabilities().dissolve_conversation {
            bail!("平台 {platform} 不支持解散会话");
        }
        backend.dissolve_conversation(conversation_id)
    }

    pub fn add_members(
        &self,
        platform: &str,
        conversation_id: &str,
        member_ids: &[String],
    ) -> Result<()> {
        let backend = self.backend(platform)?;
        if !backend.capabilities().add_members {
            bail!("平台 {platform} 不支持邀请成员");
        }
        backend.add_members(conversation_id, member_ids)
    }

    pub fn remove_member(
        &self,
        platform: &str,
        conversation_id: &str,
        member_id: &str,
    ) -> Result<()> {
        let backend = self.backend(platform)?;
        if !backend.capabilities().remove_members {
            bail!("平台 {platform} 不支持移除成员");
        }
        backend.remove_member(conversation_id, member_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::messaging::{
        ConversationKind, ConversationMessage, HistoryPage, MessageKind, MessagingCapabilities,
        paginate_messages,
    };

    struct Fake;

    impl MessagingBackend for Fake {
        fn platform(&self) -> &str {
            "fake"
        }
        fn display_name(&self) -> &str {
            "测试平台"
        }
        fn capabilities(&self) -> MessagingCapabilities {
            MessagingCapabilities::chat_only()
        }
        fn list_conversations(&self) -> Result<Vec<Conversation>> {
            Ok(vec![Conversation {
                platform: "fake".into(),
                id: "c1".into(),
                native_id: None,
                name: "群一".into(),
                avatar: None,
                kind: ConversationKind::Group,
                member_count: None,
                disabled: false,
            }])
        }
        fn list_members(&self, _conversation_id: &str) -> Result<Vec<ConversationMember>> {
            Ok(Vec::new())
        }
        fn history(
            &self,
            conversation_id: &str,
            _days: i64,
            limit: usize,
            before_id: Option<&str>,
        ) -> Result<HistoryPage> {
            Ok(paginate_messages(
                vec![ConversationMessage {
                    platform: "fake".into(),
                    id: "m1".into(),
                    conversation_id: conversation_id.into(),
                    sender_id: "u1".into(),
                    sender_name: None,
                    timestamp: 1,
                    text: "hi".into(),
                    kind: MessageKind::Text,
                    media: None,
                }],
                limit,
                before_id,
            ))
        }
        fn send_text(&self, conversation_id: &str, text: &str) -> Result<ConversationMessage> {
            Ok(ConversationMessage {
                platform: "fake".into(),
                id: "m2".into(),
                conversation_id: conversation_id.into(),
                sender_id: "me".into(),
                sender_name: None,
                timestamp: 2,
                text: text.into(),
                kind: MessageKind::Text,
                media: None,
            })
        }
        fn recall(&self, _conversation_id: &str, _message_id: &str) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn routes_by_platform() {
        let mut service = MessageService::new();
        service.register(Arc::new(Fake));
        assert_eq!(service.platforms()[0].id, "fake");
        assert_eq!(service.list_conversations("fake").unwrap()[0].id, "c1");
        assert_eq!(service.send_text("fake", "c1", "yo").unwrap().text, "yo");
    }

    #[test]
    fn unknown_platform_is_error() {
        let service = MessageService::new();
        assert!(service.list_conversations("nope").is_err());
    }

    #[test]
    fn unsupported_management_is_rejected_before_backend() {
        let mut service = MessageService::new();
        service.register(Arc::new(Fake));
        assert!(service.create_conversation("fake", "x").is_err());
        assert!(service.recall("fake", "c1", "m1").is_err());
    }
}
