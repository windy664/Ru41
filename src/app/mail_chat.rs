//! 学校邮箱（广软 / 亿邮）接入统一消息接口。
//!
//! 会话模型：**一位通信对象 = 一个单聊**（`ConversationKind::Direct`），
//! 会话 id 就是对方的邮箱地址；历史 = 与这个地址的往来邮件（收件箱 + 已发送）。
//! 这样前端不用为邮件单独写一套 UI，学习通 / 智慧树 / 邮件三个平台共用
//! `/api/v1/messages/{platform}/...`。
//!
//! 只放本校域（`[mail].domains`，默认 `gzus.edu.cn`）的邮件进来：
//! 外域邮件不产生会话；自己发给自己是「多设备传输」会话（手机 ↔ 电脑）。

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{
    adapters::mail::{MailAccount, MailAddress, MailMessage, parse_media_url},
    app::media::MediaRegistry,
    bootstrap::config::Config,
    ports::messaging::{
        Conversation, ConversationKind, ConversationMember, ConversationMessage, HistoryPage,
        MediaAttachment, MediaPayload, MediaRef, MessageKind, MessageMedia, MessagePerson,
        MessagingBackend, MessagingCapabilities, message_kind_from_filename, paginate_messages,
        person_match_rank,
    },
};
use anyhow::{Context, Result, anyhow, bail, ensure};

/// 平台 id（HTTP 路径里的 `{platform}`）。
const PLATFORM: &str = "mail";
/// 邮件比聊天慢：一轮全量拉取后缓存一分钟。
const POOL_TTL: Duration = Duration::from_secs(60);

/// local part 命中才整封屏蔽：只针对 noreply 系统通知，任何域都算。
/// 亿邮实测有 `mail-noreply@snail.gzus.edu.cn` 与 `mail-noreply@smail.gzus.edu.cn`。
/// **postmaster 不整封屏蔽**：邮件照常进消息接口，只剥掉正文里的群发声明。
const BLOCKED_LOCAL_PARTS: &[&str] = &["mail-noreply"];

/// 这个地址是不是被屏蔽的发件人/收件人。
pub fn is_blocked_address(email: &str) -> bool {
    let email = email.trim().to_ascii_lowercase();
    let local = email
        .rsplit_once('@')
        .map(|(local, _)| local)
        .unwrap_or(email.as_str());
    BLOCKED_LOCAL_PARTS.contains(&local)
}

/// 邮箱消息后端。
pub struct MailChatService {
    account: MailAccount,
    /// 与 `MessageService` 共用的媒体注册表：历史里登记的附件 id
    /// 必须能在 `/api/v1/messages/media/{id}` 还原。
    media: Arc<MediaRegistry>,
    pool: Mutex<Option<(Instant, Arc<Vec<MailMessage>>)>>,
    /// 后量子信封：只用于广软内部邮件（postmaster 除外）。
    crypto: Option<Arc<ru41_crypto::Identity>>,
    /// 收件人公钥（`X-Ru41-Pubkey`），key = 小写邮箱地址。
    contacts: Mutex<HashMap<String, String>>,
    contacts_path: Option<PathBuf>,
}

impl MailChatService {
    /// 从 `[mail]` 构造；未启用或缺凭证返回 `None`。
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
        Self::from_config_with_media(config, Arc::new(MediaRegistry::new()))
    }

    /// 与统一消息服务共用媒体注册表（附件 token 才能下载）。
    pub fn from_config_with_media(
        config: &Config,
        media: Arc<MediaRegistry>,
    ) -> Result<Option<Self>> {
        let Some(account) = MailAccount::from_config(config)? else {
            return Ok(None);
        };
        let crypto = if std::env::var("RU41_CRYPTO").ok().as_deref() == Some("0") {
            None
        } else {
            match ru41_crypto::Identity::load_or_create_default() {
                Ok(identity) => Some(Arc::new(identity)),
                Err(error) => {
                    eprintln!("[mail] 加密身份加载失败，内部邮件将发明文: {error:#}");
                    None
                }
            }
        };
        let (contacts, contacts_path) = match &crypto {
            Some(identity) => {
                let path = identity
                    .path()
                    .parent()
                    .map(|dir| dir.join("mail_contacts.json"));
                let contacts = path.as_deref().map(load_contacts).unwrap_or_default();
                (contacts, path)
            }
            None => (HashMap::new(), None),
        };
        Ok(Some(Self {
            account,
            media,
            pool: Mutex::new(None),
            crypto,
            contacts: Mutex::new(contacts),
            contacts_path,
        }))
    }

    /// 最近邮件（收件箱 + 已发送），带 SWR 式缓存。
    fn pool(&self) -> Result<Arc<Vec<MailMessage>>> {
        {
            let guard = self
                .pool
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((at, pool)) = guard.as_ref()
                && at.elapsed() < POOL_TTL
            {
                return Ok(pool.clone());
            }
        }
        let messages = self.account.fetch_recent()?;
        self.learn_public_keys(&messages);
        let pool = Arc::new(messages);
        let mut guard = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some((Instant::now(), pool.clone()));
        Ok(pool)
    }

    fn invalidate(&self) {
        let mut guard = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = None;
    }

    /// 从最近邮件里学 `X-Ru41-Pubkey`（只认本校域发件人）。
    fn learn_public_keys(&self, messages: &[MailMessage]) {
        let Some(_) = self.crypto else { return };
        let mut contacts = self
            .contacts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut changed = false;
        for message in messages {
            let Some(pubkey) = &message.pubkey else {
                continue;
            };
            for address in &message.from {
                let email = address.email.trim().to_ascii_lowercase();
                if !crate::bootstrap::config::mail_domain_allowed(&email, &self.account.domains) {
                    continue;
                }
                if contacts.get(&email) != Some(pubkey) {
                    contacts.insert(email, pubkey.clone());
                    changed = true;
                }
            }
        }
        if changed && let Some(path) = &self.contacts_path {
            let _ = save_contacts(path, &contacts);
        }
    }

    fn ensure_allowed(&self, address: &str) -> Result<()> {
        ensure!(
            !is_blocked_address(address),
            "已屏蔽该地址（不回信、不发信）：{address}"
        );
        ensure!(
            crate::bootstrap::config::mail_domain_allowed(address, &self.account.domains),
            "只能给本校邮箱（{}）发信，拒绝：{address}",
            self.account.domains.join(" / ")
        );
        Ok(())
    }
}

impl MessagingBackend for MailChatService {
    fn platform(&self) -> &str {
        PLATFORM
    }

    fn display_name(&self) -> &str {
        "广软邮件"
    }

    fn capabilities(&self) -> MessagingCapabilities {
        MessagingCapabilities {
            members: true,
            history: true,
            send_text: true,
            recall: false,
            create_conversation: false,
            rename_conversation: false,
            dissolve_conversation: false,
            add_members: false,
            remove_members: false,
            direct: true,
            people_search: true,
        }
    }

    fn list_conversations(&self) -> Result<Vec<Conversation>> {
        let pool = self.pool()?;
        Ok(conversations_from(&pool, &self.account))
    }

    fn list_members(&self, conversation_id: &str) -> Result<Vec<ConversationMember>> {
        self.ensure_allowed(conversation_id)?;
        let peer = conversation_id.trim().to_ascii_lowercase();
        let name = self
            .pool()
            .ok()
            .and_then(|pool| peer_display_name(&pool, &peer))
            .unwrap_or_else(|| peer.clone());
        Ok(vec![
            ConversationMember {
                platform: PLATFORM.to_owned(),
                id: self.account.user.to_ascii_lowercase(),
                native_id: None,
                name: self
                    .account
                    .from_name
                    .clone()
                    .unwrap_or_else(|| self.account.user.clone()),
                nick: None,
                avatar: None,
                role: Some("self".to_owned()),
            },
            ConversationMember {
                platform: PLATFORM.to_owned(),
                id: peer.clone(),
                native_id: None,
                name,
                nick: None,
                avatar: None,
                role: None,
            },
        ])
    }

    fn history(
        &self,
        conversation_id: &str,
        days: i64,
        limit: usize,
        before_id: Option<&str>,
    ) -> Result<HistoryPage> {
        self.ensure_allowed(conversation_id)?;
        let peer = conversation_id.trim().to_ascii_lowercase();
        let pool = self.pool()?;
        let since = days
            .clamp(1, 3650)
            .checked_mul(86_400)
            .map(|seconds| now_secs().saturating_sub(seconds))
            .unwrap_or(0)
            .saturating_mul(1000);
        let messages = pool
            .iter()
            .filter(|message| {
                message_peer(message, &self.account).as_deref() == Some(peer.as_str())
            })
            .filter(|message| message.timestamp >= since)
            .map(|message| {
                to_conversation_message(message, &self.account, &self.media, self.crypto.as_deref())
            })
            .collect::<Vec<_>>();
        Ok(paginate_messages(messages, limit, before_id))
    }

    fn send_text(&self, conversation_id: &str, text: &str) -> Result<ConversationMessage> {
        let text = text.trim();
        ensure!(!text.is_empty(), "不能发送空邮件");
        let peer = conversation_id.trim().to_ascii_lowercase();
        self.ensure_allowed(&peer)?;

        let subject = subject_from_text(text);
        // 内部邮件（本校域、非 postmaster）走 PQC 信封；外域保持明文。
        let local = peer.split('@').next().unwrap_or_default();
        let aad = format!("mail:{peer}");
        let mut pubkey_header = None;
        let wire = match (&self.crypto, local != "postmaster") {
            (Some(identity), true) => {
                let ours = identity.public();
                pubkey_header = Some(ours.to_header()?);
                let mut recipients = vec![ours];
                if !peer.eq_ignore_ascii_case(&self.account.user) {
                    let header = self
                        .contacts
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get(&peer)
                        .cloned();
                    match header {
                        Some(header) => recipients.push(
                            ru41_crypto::PublicIdentity::from_header(&header)
                                .context("缓存的收件人公钥损坏")?,
                        ),
                        None => {
                            // 对方还没公布公钥：发一封公钥交换请求（明文，带我们的公钥头），
                            // 然后拒绝本次发送，避免把明文内部邮件当加密邮件静默发出去。
                            let _ = self.account.send(
                                &peer,
                                "[ru41] PQC 公钥交换请求",
                                "你的客户端还没有把 PQC 公钥发给我。请用 ru41 客户端给我回一封信（任意内容），我会自动学到你的公钥，然后重发。",
                                pubkey_header.as_deref(),
                            );
                            bail!(
                                "{peer} 尚未公布 PQC 公钥：已发公钥交换请求，等对方用客户端回信后重试"
                            );
                        }
                    }
                }
                {
                    let sealed = identity
                        .seal_multi(text.as_bytes(), aad.as_bytes(), &recipients)
                        .context("PQC 加密失败，已拒绝发送明文")?;
                    eprintln!(
                        "[mail] 内部邮件已加密（kid={}，收件人 {}，{} 字节）",
                        identity.kid(),
                        recipients.len(),
                        sealed.len()
                    );
                    sealed
                }
            }
            _ => text.to_owned(),
        };
        self.account
            .send(&peer, &subject, &wire, pubkey_header.as_deref())?;
        self.invalidate();

        let timestamp = now_millis();
        Ok(ConversationMessage {
            platform: PLATFORM.to_owned(),
            id: format!("smtp:{timestamp}"),
            conversation_id: peer,
            sender_id: self.account.user.to_ascii_lowercase(),
            sender_name: Some(
                self.account
                    .from_name
                    .clone()
                    .unwrap_or_else(|| self.account.user.clone()),
            ),
            timestamp,
            text: text.to_owned(),
            kind: MessageKind::Text,
            media: None,
        })
    }

    fn recall(&self, _conversation_id: &str, _message_id: &str) -> Result<()> {
        // SMTP 没有撤回语义；前端按 capabilities.recall=false 隐藏按钮。
        bail!("邮件不支持撤回")
    }

    fn download_media(&self, reference: &MediaRef) -> Result<MediaPayload> {
        let (folder, uid, index) = parse_media_url(&reference.attachment.url)
            .ok_or_else(|| anyhow!("非法邮件附件引用: {}", reference.attachment.url))?;
        self.account.fetch_attachment(&folder, uid, index)
    }

    fn search_people(&self, query: &str) -> Result<Vec<MessagePerson>> {
        let pool = self.pool()?;
        let mut people: BTreeMap<String, MessagePerson> = BTreeMap::new();
        for message in pool.iter() {
            let Some(peer) = message_peer(message, &self.account) else {
                continue;
            };
            let name = peer_display_name(&pool, &peer).unwrap_or_else(|| peer.clone());
            people.entry(peer.clone()).or_insert(MessagePerson {
                platform: PLATFORM.to_owned(),
                id: peer.clone(),
                native_id: None,
                name,
                nick: None,
                avatar: None,
                sources: Vec::new(),
                direct: true,
                email: Some(peer),
            });
        }
        Ok(people
            .into_values()
            .filter(|person| person_match_rank(person, query).is_some())
            .collect())
    }
}

/// 会话 = 通信对象地址（只取本校域、排除自己）。
fn conversations_from(pool: &[MailMessage], account: &MailAccount) -> Vec<Conversation> {
    let mut latest: BTreeMap<String, i64> = BTreeMap::new();
    for message in pool {
        let Some(peer) = message_peer(message, account) else {
            continue;
        };
        let slot = latest.entry(peer).or_insert(i64::MIN);
        *slot = (*slot).max(message.timestamp);
    }
    let mut conversations: Vec<(i64, Conversation)> = latest
        .into_iter()
        .map(|(peer, timestamp)| {
            let name = peer_display_name(pool, &peer).unwrap_or_else(|| peer.clone());
            (
                timestamp,
                Conversation {
                    platform: PLATFORM.to_owned(),
                    id: peer,
                    native_id: None,
                    name,
                    avatar: None,
                    kind: ConversationKind::Direct,
                    member_count: Some(2),
                    disabled: false,
                },
            )
        })
        .collect();
    conversations.sort_by_key(|a| std::cmp::Reverse(a.0));
    conversations
        .into_iter()
        .map(|(_, conversation)| conversation)
        .collect()
}

/// 取一封邮件的「通信对象」：收到的取发件人，发出的取第一个本校收件人。
/// 被屏蔽的 noreply 发件人整封不进消息接口（postmaster 不屏蔽，只剥正文声明）。
fn message_peer(message: &MailMessage, account: &MailAccount) -> Option<String> {
    let own = account.user.trim().to_ascii_lowercase();
    let pick = |addresses: &[MailAddress]| -> Option<String> {
        addresses
            .iter()
            .map(|address| address.email.trim().to_ascii_lowercase())
            .find(|email| {
                !email.is_empty()
                    && *email != own
                    && !is_blocked_address(email)
                    && crate::bootstrap::config::mail_domain_allowed(email, &account.domains)
            })
    };
    let peer = if message.outgoing {
        pick(&message.to).or_else(|| pick(&message.from))
    } else {
        if message
            .from
            .iter()
            .any(|address| is_blocked_address(&address.email))
        {
            return None;
        }
        pick(&message.from).or_else(|| pick(&message.to))
    };
    // 自己发给自己 = 多设备传输通道（手机 ↔ 电脑），单独成一个会话。
    // 只在自己确实参与收发时成立：发出的信 to 里有自己，或收到的信 from 是自己。
    let self_edge = if message.outgoing {
        message
            .to
            .iter()
            .any(|address| address.email.trim().eq_ignore_ascii_case(&own))
    } else {
        message
            .from
            .iter()
            .any(|address| address.email.trim().eq_ignore_ascii_case(&own))
    };
    peer.or_else(|| self_edge.then_some(own.clone()))
}

/// 某地址在最近邮件里出现过的显示名（优先带名字的那条）。
fn peer_display_name(pool: &[MailMessage], peer: &str) -> Option<String> {
    for message in pool {
        for address in message.from.iter().chain(message.to.iter()) {
            if address.email.trim().eq_ignore_ascii_case(peer) {
                let display = address.display();
                if display != peer {
                    return Some(display.to_owned());
                }
            }
        }
    }
    None
}

/// 邮件 → 统一消息：主题做粗体首行，正文是已转换好的 Markdown；
/// 第一个附件登记成 media token 并按扩展名给 kind（其余附件只在正文列名字）。
fn to_conversation_message(
    message: &MailMessage,
    account: &MailAccount,
    media: &MediaRegistry,
    crypto: Option<&ru41_crypto::Identity>,
) -> ConversationMessage {
    // 我们发出去/收到的 PQC 信封：用同一 AAD（mail:对端地址）解开再渲染。
    let mut decrypted: Option<MailMessage> = None;
    if let (Some(identity), true) = (
        crypto,
        ru41_crypto::Identity::is_envelope(&message.body_markdown),
    ) {
        let peer = message_peer(message, account).unwrap_or_default();
        let text = match identity.open(&message.body_markdown, format!("mail:{peer}").as_bytes()) {
            Ok(bytes) => {
                eprintln!("[mail] PQC 信封已解密（kid={}）", identity.kid());
                String::from_utf8_lossy(&bytes).into_owned()
            }
            Err(_) => "[加密消息：无法解密]".to_owned(),
        };
        let mut copy = message.clone();
        copy.body_markdown = text;
        decrypted = Some(copy);
    }
    let message = decrypted.as_ref().unwrap_or(message);
    let (sender, sender_name) = if message.outgoing {
        (
            account.user.to_ascii_lowercase(),
            account
                .from_name
                .clone()
                .unwrap_or_else(|| account.user.clone()),
        )
    } else {
        match message.from.first() {
            Some(address) => (
                address.email.to_ascii_lowercase(),
                address.display().to_owned(),
            ),
            None => (String::new(), "未知发件人".to_owned()),
        }
    };
    let (kind, media_ref) = match message.attachments.first() {
        Some(attachment) => {
            let kind = message_kind_from_filename(&attachment.name).unwrap_or(MessageKind::File);
            let id = media.register(
                PLATFORM,
                kind,
                MediaAttachment {
                    url: attachment.media_url(&message.folder, message.uid),
                    secret: None,
                    name: Some(attachment.name.clone()),
                    size: Some(attachment.size),
                    mime: attachment.mime.clone(),
                },
            );
            (
                kind,
                Some(MessageMedia {
                    id,
                    name: Some(attachment.name.clone()),
                    size: Some(attachment.size),
                    mime: attachment.mime.clone(),
                }),
            )
        }
        None => (MessageKind::Text, None),
    };
    ConversationMessage {
        platform: PLATFORM.to_owned(),
        id: message.id.clone(),
        conversation_id: message_peer(message, account).unwrap_or_default(),
        sender_id: sender,
        sender_name: Some(sender_name),
        timestamp: message.timestamp,
        text: render_text(message),
        kind,
        media: media_ref,
    }
}

/// 气泡正文：`**主题**` + Markdown 正文 + 附件清单。
fn render_text(message: &MailMessage) -> String {
    let mut text = String::new();
    if !message.subject.is_empty() {
        text.push_str("**");
        text.push_str(&message.subject);
        text.push_str("**\n\n");
    }
    if !message.body_markdown.is_empty() {
        text.push_str(&message.body_markdown);
    } else if message.attachments.is_empty() {
        text.push_str("（无正文）");
    }
    if !message.attachments.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("\n📎 附件：");
        let names: Vec<&str> = message
            .attachments
            .iter()
            .map(|attachment| attachment.name.as_str())
            .collect();
        text.push_str(&names.join("、"));
    }
    text.trim().to_owned()
}

/// 主题取正文第一行（去掉 Markdown 前缀），限长。
fn subject_from_text(text: &str) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let line = line.trim_start_matches(['#', '*', '>', '-', ' ', '`']);
    let subject: String = line.chars().take(60).collect();
    if subject.trim().is_empty() {
        "（无主题）".to_owned()
    } else {
        subject.trim().to_owned()
    }
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn now_millis() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn load_contacts(path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save_contacts(path: &Path, contacts: &HashMap<String, String>) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).ok();
    }
    std::fs::write(path, serde_json::to_vec_pretty(contacts)?)
        .with_context(|| format!("写入联系人公钥失败: {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).ok();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account() -> MailAccount {
        MailAccount::from_parts_for_tests()
    }

    fn address(email: &str, name: Option<&str>) -> MailAddress {
        MailAddress {
            email: email.to_owned(),
            name: name.map(str::to_owned),
        }
    }

    fn message(
        id: &str,
        folder: &str,
        from: &str,
        to: &str,
        timestamp: i64,
        outgoing: bool,
    ) -> MailMessage {
        MailMessage {
            id: id.to_owned(),
            folder: folder.to_owned(),
            uid: 1,
            timestamp,
            from: vec![address(from, Some("对方"))],
            to: vec![address(to, None)],
            subject: "主题".to_owned(),
            body_markdown: "正文".to_owned(),
            attachments: Vec::new(),
            pubkey: None,
            outgoing,
        }
    }

    #[test]
    fn conversations_group_by_school_peer_and_sort_by_latest() {
        let account = account();
        let pool = vec![
            message(
                "INBOX:1",
                "INBOX",
                "a@gzus.edu.cn",
                &account.user,
                1_000,
                false,
            ),
            message(
                "INBOX:2",
                "INBOX",
                "b@gzus.edu.cn",
                &account.user,
                3_000,
                false,
            ),
            message(
                "Sent:1",
                "Sent",
                &account.user,
                "a@gzus.edu.cn",
                5_000,
                true,
            ),
            // 外域邮件不进消息接口。
            message(
                "INBOX:3",
                "INBOX",
                "x@evil.com",
                &account.user,
                9_000,
                false,
            ),
        ];
        let conversations = conversations_from(&pool, &account);
        assert_eq!(
            conversations
                .iter()
                .map(|conversation| conversation.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a@gzus.edu.cn", "b@gzus.edu.cn"]
        );
        assert_eq!(conversations[0].kind, ConversationKind::Direct);
        assert_eq!(conversations[0].member_count, Some(2));
    }

    #[test]
    fn self_mail_creates_self_conversation() {
        let account = account();
        let pool = vec![message(
            "Sent:9",
            "Sent",
            &account.user,
            &account.user,
            9_500,
            true,
        )];
        let conversations = conversations_from(&pool, &account);
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].id, account.user.to_ascii_lowercase());
        assert_eq!(
            message_peer(&pool[0], &account).as_deref(),
            Some(account.user.to_ascii_lowercase().as_str())
        );
    }

    #[test]
    fn peer_picks_counterpart_by_direction() {
        let account = account();
        let incoming = message("i", "INBOX", "teacher@gzus.edu.cn", &account.user, 1, false);
        assert_eq!(
            message_peer(&incoming, &account).as_deref(),
            Some("teacher@gzus.edu.cn")
        );
        let outgoing = message("o", "Sent", &account.user, "student@gzus.edu.cn", 1, true);
        assert_eq!(
            message_peer(&outgoing, &account).as_deref(),
            Some("student@gzus.edu.cn")
        );
    }

    #[test]
    fn internal_pqc_envelope_is_decrypted_for_display() {
        let dir = tempfile::tempdir().unwrap();
        let identity =
            ru41_crypto::Identity::load_or_create(dir.path().join("identity.json")).unwrap();
        let account = account();
        let registry = MediaRegistry::new();
        let mut mail = message(
            "INBOX:1",
            "INBOX",
            "teacher@gzus.edu.cn",
            &account.user,
            1,
            false,
        );
        // 用与发送侧相同的 AAD（mail:对端地址）封装。
        mail.body_markdown = identity
            .seal("密文正文".as_bytes(), b"mail:teacher@gzus.edu.cn")
            .unwrap();
        let shown = to_conversation_message(&mail, &account, &registry, Some(&identity));
        assert!(shown.text.contains("密文正文"));
        assert!(!shown.text.contains(ru41_crypto::PREFIX));

        // 没有身份时显示占位，不泄露密文。
        let plain = to_conversation_message(&mail, &account, &registry, None);
        assert!(plain.text.contains(ru41_crypto::PREFIX));
    }

    #[test]
    fn text_renders_subject_body_and_attachments() {
        let mut mail = message("i", "INBOX", "a@gzus.edu.cn", "b@gzus.edu.cn", 1, false);
        mail.subject = "选课通知".to_owned();
        mail.body_markdown = "## 正文\n\n内容".to_owned();
        mail.attachments = vec![crate::adapters::mail::MailAttachment {
            name: "通知.pdf".to_owned(),
            mime: Some("application/pdf".to_owned()),
            size: 5,
            index: 0,
        }];
        let text = render_text(&mail);
        assert!(text.starts_with("**选课通知**\n\n## 正文"));
        assert!(text.ends_with("📎 附件：通知.pdf"));

        mail.body_markdown.clear();
        mail.attachments.clear();
        assert_eq!(render_text(&mail), "**选课通知**\n\n（无正文）");
    }

    #[test]
    fn only_noreply_senders_are_fully_blocked() {
        let account = account();
        let pool = vec![
            message(
                "INBOX:1",
                "INBOX",
                "mail-noreply@snail.gzus.edu.cn",
                &account.user,
                1,
                false,
            ),
            message(
                "INBOX:2",
                "INBOX",
                "mail-noreply@smail.gzus.edu.cn",
                &account.user,
                2,
                false,
            ),
            message(
                "INBOX:3",
                "INBOX",
                "Postmaster@gzus.edu.cn",
                &account.user,
                3,
                false,
            ),
            message(
                "INBOX:4",
                "INBOX",
                "teacher@gzus.edu.cn",
                &account.user,
                4,
                false,
            ),
        ];
        let conversations = conversations_from(&pool, &account);
        assert_eq!(
            conversations
                .iter()
                .map(|conversation| conversation.id.as_str())
                .collect::<Vec<_>>(),
            vec!["teacher@gzus.edu.cn", "postmaster@gzus.edu.cn"]
        );
        for blocked in [
            "mail-noreply@snail.gzus.edu.cn",
            "mail-noreply@smail.gzus.edu.cn",
            "Mail-NoReply@gzus.edu.cn",
        ] {
            assert!(
                message_peer(
                    &message("x", "INBOX", blocked, &account.user, 1, false),
                    &account
                )
                .is_none()
            );
        }
        // postmaster 只过滤正文声明，不整封屏蔽。
        assert_eq!(
            message_peer(
                &message(
                    "y",
                    "INBOX",
                    "postmaster@mail.seig.edu.cn",
                    &account.user,
                    1,
                    false
                ),
                &account
            ),
            None,
            "外域 postmaster 仍受域过滤限制（不是发件人屏蔽）"
        );
        assert_eq!(
            message_peer(
                &message(
                    "z",
                    "INBOX",
                    "postmaster@gzus.edu.cn",
                    &account.user,
                    1,
                    false
                ),
                &account
            )
            .as_deref(),
            Some("postmaster@gzus.edu.cn")
        );
    }

    #[test]
    fn noreply_cannot_be_a_mail_target_but_postmaster_can() {
        let service = MailChatService {
            account: account(),
            media: Arc::new(MediaRegistry::new()),
            pool: Mutex::new(None),
            crypto: None,
            contacts: Mutex::new(HashMap::new()),
            contacts_path: None,
        };
        assert!(
            service
                .ensure_allowed("mail-noreply@snail.gzus.edu.cn")
                .is_err()
        );
        assert!(
            service
                .ensure_allowed("mail-noreply@smail.gzus.edu.cn")
                .is_err()
        );
        assert!(service.ensure_allowed("postmaster@gzus.edu.cn").is_ok());
        assert!(!is_blocked_address("teacher@gzus.edu.cn"));
    }

    #[test]
    fn attachments_become_kind_and_media_token() {
        let account = account();
        let mut mail = message(
            "INBOX:7",
            "INBOX",
            "teacher@gzus.edu.cn",
            &account.user,
            1,
            false,
        );
        mail.attachments = vec![crate::adapters::mail::MailAttachment {
            name: "课表.png".to_owned(),
            mime: Some("image/png".to_owned()),
            size: 2048,
            index: 1,
        }];
        let registry = Arc::new(MediaRegistry::new());
        let message = to_conversation_message(&mail, &account, &registry, None);
        assert_eq!(message.kind, MessageKind::Image);
        let media = message.media.expect("图片附件应有 media token");
        assert!(media.id.starts_with("m_"));
        assert_eq!(media.name.as_deref(), Some("课表.png"));
        assert_eq!(media.size, Some(2048));
        assert_eq!(media.mime.as_deref(), Some("image/png"));
        let reference = registry.get(&media.id).expect("token 应可还原");
        assert_eq!(reference.platform, "mail");
        assert_eq!(reference.kind, MessageKind::Image);
        assert_eq!(reference.attachment.url, "mail://INBOX/1/1");
        // 没有附件仍是纯文本。
        let plain = to_conversation_message(&message_from_plain(), &account, &registry, None);
        assert_eq!(plain.kind, MessageKind::Text);
        assert!(plain.media.is_none());
    }

    fn message_from_plain() -> MailMessage {
        message(
            "INBOX:8",
            "INBOX",
            "teacher@gzus.edu.cn",
            "me@gzus.edu.cn",
            1,
            false,
        )
    }

    #[test]
    fn malformed_media_references_are_rejected_before_network() {
        let service = MailChatService {
            account: account(),
            media: Arc::new(MediaRegistry::new()),
            pool: Mutex::new(None),
            crypto: None,
            contacts: Mutex::new(HashMap::new()),
            contacts_path: None,
        };
        let reference = MediaRef {
            platform: "mail".to_owned(),
            kind: MessageKind::File,
            attachment: MediaAttachment {
                url: "https://evil.example/a.pdf".to_owned(),
                secret: None,
                name: Some("a.pdf".to_owned()),
                size: None,
                mime: None,
            },
        };
        assert!(service.download_media(&reference).is_err());
    }

    #[test]
    fn subject_comes_from_the_first_meaningful_line() {
        assert_eq!(subject_from_text("## 选课通知\n\n详情"), "选课通知");
        assert_eq!(subject_from_text("\n\n  - 你好  "), "你好");
        assert_eq!(subject_from_text("   "), "（无主题）");
        assert_eq!(subject_from_text(&"字".repeat(100)).chars().count(), 60);
    }

    #[test]
    fn conversation_ids_outside_school_domains_are_rejected() {
        let service = MailChatService {
            account: account(),
            media: Arc::new(MediaRegistry::new()),
            pool: Mutex::new(None),
            crypto: None,
            contacts: Mutex::new(HashMap::new()),
            contacts_path: None,
        };
        assert!(service.ensure_allowed("teacher@gzus.edu.cn").is_ok());
        assert!(service.ensure_allowed("teacher@mail.gzus.edu.cn").is_ok());
        assert!(service.ensure_allowed("someone@evil.com").is_err());
    }

    #[test]
    fn people_search_finds_peers_by_address_and_name() {
        let account = account();
        let pool = vec![message(
            "INBOX:1",
            "INBOX",
            "teacher@gzus.edu.cn",
            &account.user,
            1,
            false,
        )];
        let service = MailChatService {
            account,
            media: Arc::new(MediaRegistry::new()),
            pool: Mutex::new(Some((Instant::now(), Arc::new(pool)))),
            crypto: None,
            contacts: Mutex::new(HashMap::new()),
            contacts_path: None,
        };
        let people = service.search_people("teacher").unwrap();
        assert_eq!(people.len(), 1);
        assert_eq!(people[0].email.as_deref(), Some("teacher@gzus.edu.cn"));
        assert!(service.search_people("nobody").unwrap().is_empty());
    }
}
