//! 统一消息服务：按平台 id 路由到 [`MessagingBackend`]。
//!
//! 当前注册学习通（群聊）；智慧树聊天以后实现同一个 trait 直接注册即可，
//! HTTP/SDK 面不需要变。

use anyhow::{Result, bail};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[cfg(feature = "mail")]
use crate::app::mail_chat::MailChatService;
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

/// 找人全量缓存条目：SWR——过期先回旧数据，后台刷新，请求不等上游。
struct PeopleEntry {
    at: Instant,
    people: Vec<MessagePerson>,
    refreshing: bool,
}

const PEOPLE_TTL: Duration = Duration::from_secs(60);

/// 多平台消息服务。
#[derive(Default)]
pub struct MessageService {
    backends: BTreeMap<String, Arc<dyn MessagingBackend>>,
    media: Arc<MediaRegistry>,
    /// 平台 → 找人全量（关键词在内存里滤，避免每键一击打上游）。
    people_cache: Arc<Mutex<HashMap<String, PeopleEntry>>>,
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
        if let Some(zhihuishu) =
            ZhihuishuChatService::from_config_with_media(config, media.clone())?
        {
            service.register(Arc::new(zhihuishu));
        }
        // 广软邮件（亿邮）：IMAP 只读拉取 + SMTP 发信，和另外两个平台同一套接口。
        #[cfg(feature = "mail")]
        if let Some(mail) = MailChatService::from_config_with_media(config, media)? {
            service.register(Arc::new(mail));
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
    /// 全量列表走 SWR 缓存：命中/过期都立即返回（过期后台刷新），
    /// 关键词在内存里匹配；平台间并行。空查询 = 列全量（选择器用）。
    pub fn search_people(&self, platform: Option<&str>, query: &str) -> Result<Vec<MessagePerson>> {
        if let Some(platform) = platform {
            self.backend(platform)?;
        }
        let selected: Vec<Arc<dyn MessagingBackend>> = self
            .backends
            .values()
            .filter(|backend| {
                platform.is_none_or(|p| p == backend.platform())
                    && backend.capabilities().people_search
            })
            .cloned()
            .collect();
        let cache = self.people_cache.clone();
        let lists: Vec<Vec<MessagePerson>> = std::thread::scope(|scope| {
            let handles: Vec<_> = selected
                .into_iter()
                .map(|backend| {
                    let cache = cache.clone();
                    scope.spawn(move || swr_people(&cache, backend))
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap_or_default())
                .collect()
        });
        let mut ranked: Vec<(u8, MessagePerson)> = Vec::new();
        for people in lists {
            for person in people {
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

/// SWR：新鲜→直接回；过期→回旧数据并后台刷新；没有→同步冷拉一次。
/// 后台刷新失败保留旧数据（下轮再试），不让找人入口变 500。
fn swr_people(
    cache: &Arc<Mutex<HashMap<String, PeopleEntry>>>,
    backend: Arc<dyn MessagingBackend>,
) -> Vec<MessagePerson> {
    let platform = backend.platform().to_owned();
    {
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = guard.get_mut(&platform) {
            if entry.at.elapsed() < PEOPLE_TTL {
                return entry.people.clone();
            }
            let stale = entry.people.clone();
            if !entry.refreshing {
                entry.refreshing = true;
                let cache = cache.clone();
                std::thread::spawn(move || {
                    let fetched = backend.search_people("");
                    let mut guard = cache
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    match fetched {
                        Ok(people) => {
                            guard.insert(
                                platform,
                                PeopleEntry {
                                    at: Instant::now(),
                                    people,
                                    refreshing: false,
                                },
                            );
                        }
                        Err(error) => {
                            eprintln!("[messages] people refresh {platform}: {error:#}");
                            if let Some(entry) = guard.get_mut(&platform) {
                                entry.refreshing = false;
                            }
                        }
                    }
                });
            }
            return stale;
        }
    }
    let people = backend.search_people("").unwrap_or_default();
    let mut guard = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.insert(
        platform,
        PeopleEntry {
            at: Instant::now(),
            people: people.clone(),
            refreshing: false,
        },
    );
    people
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

    struct Counting {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl MessagingBackend for Counting {
        fn platform(&self) -> &str {
            "count"
        }
        fn display_name(&self) -> &str {
            "计数平台"
        }
        fn capabilities(&self) -> MessagingCapabilities {
            let mut caps = MessagingCapabilities::chat_only();
            caps.people_search = true;
            caps
        }
        fn list_conversations(&self) -> Result<Vec<Conversation>> {
            Ok(Vec::new())
        }
        fn list_members(&self, _conversation_id: &str) -> Result<Vec<ConversationMember>> {
            Ok(Vec::new())
        }
        fn history(
            &self,
            _conversation_id: &str,
            _days: i64,
            _limit: usize,
            _before_id: Option<&str>,
        ) -> Result<HistoryPage> {
            Ok(paginate_messages(Vec::new(), 10, None))
        }
        fn send_text(&self, _conversation_id: &str, _text: &str) -> Result<ConversationMessage> {
            anyhow::bail!("unsupported")
        }
        fn recall(&self, _conversation_id: &str, _message_id: &str) -> Result<()> {
            Ok(())
        }
        fn search_people(&self, _query: &str) -> Result<Vec<MessagePerson>> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(vec![MessagePerson {
                platform: "count".into(),
                id: "u1".into(),
                native_id: None,
                name: "何毅".into(),
                nick: None,
                avatar: None,
                sources: vec![],
                direct: false,
                email: None,
            }])
        }
    }

    #[test]
    fn people_swr_serves_stale_immediately_and_refreshes_in_background() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut service = MessageService::new();
        let calls = Arc::new(AtomicUsize::new(0));
        service.register(Arc::new(Counting {
            calls: calls.clone(),
        }));
        // 冷：同步拉一次。
        assert_eq!(service.search_people(None, "").unwrap().len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // 新鲜：内存滤，不再打后端。
        assert_eq!(service.search_people(None, "何毅").unwrap().len(), 1);
        assert_eq!(service.search_people(None, "不存在").unwrap().len(), 0);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // 过期：立即回旧数据，不等后台刷新。
        {
            let mut guard = service.people_cache.lock().unwrap();
            guard.get_mut("count").unwrap().at = Instant::now() - Duration::from_secs(120);
        }
        let started = Instant::now();
        assert_eq!(service.search_people(None, "").unwrap().len(), 1);
        // 旧数据立即回：远小于假后端 80ms 的上游耗时（同步等刷新会 >=80ms）。
        assert!(started.elapsed() < Duration::from_millis(50));
        // 后台刷新已启动（计数在 fetch 开头加）。⚠️ 有界等待而不是立刻断言：
        // 这里是**另一个线程**在跑，CI 上并行跑 300+ 个测试时线程可能还没被调度，
        // 立刻断言会随机挂（2026-12-27 两轮 CI 实测；本地 0.03s 全过）。
        // 「旧数据已经立刻回来了」由上面那条 <50ms 保证，这条只证明刷新确实启动了。
        let deadline = Instant::now() + Duration::from_secs(2);
        while calls.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        // 刷新最终落地（缓存时间戳被重置）。
        for _ in 0..100 {
            let fresh = service
                .people_cache
                .lock()
                .unwrap()
                .get("count")
                .is_some_and(|entry| entry.at.elapsed() < Duration::from_secs(1));
            if fresh {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            service
                .people_cache
                .lock()
                .unwrap()
                .get("count")
                .is_some_and(|entry| entry.at.elapsed() < Duration::from_secs(1))
        );
        // 刷新后又新鲜：不再打。
        let _ = service.search_people(None, "").unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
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
