//! 统一消息平台抽象：群聊 / 单聊的会话、成员、历史、发送、撤回。
//!
//! 学习通（环信）是第一个实现；后续智慧树聊天等只需实现 [`MessagingBackend`]
//! 并注册到 `app::messages::MessageService`，HTTP 与 SDK 面不用再改。
//!
//! 与 [`crate::ports::ingress::ChatMessage`] 的区别：
//! - `ingress::ChatMessage` 是**入站**（平台消息 → 任务队列）；
//! - 本模块是**会话读写**（前端查看/发送/撤回），不参与任务调度。

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

/// 会话类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConversationKind {
    Group,
    Direct,
}

/// 消息类型；前后端约定见 `docs/frontend-messages-api.md`。
/// `other` 须带可读 text；`recalled` 的 text 可空（前端用 sender 拼「撤回了一条消息」）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Text,
    Image,
    File,
    Audio,
    Video,
    /// 系统提示（入群/退群等）：居中灰条，不带头像。
    System,
    /// 已撤回占位：保留原 id / 发送者，text 空。
    Recalled,
    Other,
}

/// 按文件名后缀猜媒体 kind；认不出返回 `None`。
pub fn message_kind_from_filename(name: &str) -> Option<MessageKind> {
    let ext = name
        .rsplit('.')
        .next()
        .filter(|s| !s.is_empty() && s.len() <= 8)?
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "heic" | "heif" | "svg" => {
            Some(MessageKind::Image)
        }
        "mp4" | "mov" | "mkv" | "webm" | "avi" | "m4v" | "3gp" => Some(MessageKind::Video),
        "mp3" | "m4a" | "aac" | "wav" | "amr" | "ogg" | "flac" | "opus" | "wma" => {
            Some(MessageKind::Audio)
        }
        _ => None,
    }
}

/// 某 kind 的默认占位文案（text 为空时必须填，避免前端显示「非文本消息」空白）。
/// `recalled` 故意返回空：前端按 sender 拼撤回提示。
pub fn message_kind_placeholder(kind: MessageKind) -> &'static str {
    match kind {
        MessageKind::Text => "",
        MessageKind::Image => "[图片]",
        MessageKind::File => "[文件]",
        MessageKind::Audio => "[语音]",
        MessageKind::Video => "[视频]",
        MessageKind::System => "[系统消息]",
        MessageKind::Recalled => "",
        MessageKind::Other => "[非文本消息]",
    }
}

/// text 为空时补占位；已有正文则原样返回。
/// `recalled` 始终允许空 text。
pub fn ensure_message_text(kind: MessageKind, text: String) -> String {
    if matches!(kind, MessageKind::Recalled) {
        return String::new();
    }
    if text.trim().is_empty() {
        message_kind_placeholder(kind).to_owned()
    } else {
        text
    }
}

/// 一个会话（群聊或单聊）。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Conversation {
    pub platform: String,
    /// 统一主 id：历史 / 发消息 / 撤回都用它。
    pub id: String,
    /// 平台内部辅助 id（学习通是 32 位群 id，查成员用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    pub kind: ConversationKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_count: Option<usize>,
    #[serde(default)]
    pub disabled: bool,
}

/// 会话成员。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ConversationMember {
    pub platform: String,
    /// 平台成员 id（学习通是环信 uid）。
    pub id: String,
    /// 平台内部辅助 id（学习通是 puid）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    pub name: String,
    /// 平台昵称（智慧树 = 微信昵称）；真名在 `name`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nick: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
}

/// 附件元数据（对外 JSON）：`id` 是不透明 token，前端用
/// `GET /api/v1/messages/media/{id}` 取字节。**上游直链永不暴露**。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MessageMedia {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
}

/// 适配器解出的附件原始信息（内部流转，不进 JSON）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaAttachment {
    pub url: String,
    /// 环信 chatfiles 的 share-secret（其它平台为 None）。
    pub secret: Option<String>,
    pub name: Option<String>,
    pub size: Option<u64>,
    pub mime: Option<String>,
}

/// 注册表里的附件引用：平台 + 原始信息 + 消息类型（决定下载时的 disposition）。
#[derive(Clone, Debug)]
pub struct MediaRef {
    pub platform: String,
    pub kind: MessageKind,
    pub attachment: MediaAttachment,
}

/// 后端下载回来的附件字节。
#[derive(Clone, Debug)]
pub struct MediaPayload {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// 媒体下载单文件上限（50MB）。
pub const MEDIA_MAX_BYTES: usize = 50 * 1024 * 1024;

/// 媒体代理的域名白名单（防 SSRF）：只允许 https、443、无账号密码，
/// 主机名按平台后缀匹配；重定向逐跳也要过这一关。
pub fn media_host_allowed(platform: &str, url: &url::Url) -> bool {
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || !url.port_or_known_default().is_some_and(|port| port == 443)
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let suffixes: &[&str] = match platform {
        "chaoxing" => &[".easemob.com"],
        "zhihuishu" => &[
            ".polymas.com",
            ".zhihuishu.com",
            ".myqcloud.com",
            ".qcloud.com",
            ".qpic.cn",
        ],
        _ => return false,
    };
    suffixes
        .iter()
        .any(|suffix| host.ends_with(suffix) && host.len() > suffix.len())
}

/// 按文件名后缀给常见附件补 MIME（上游 Content-Type 不可靠时用）。
pub fn mime_from_filename(name: &str) -> Option<&'static str> {
    let ext = name
        .rsplit('.')
        .next()
        .filter(|s| !s.is_empty() && s.len() <= 8)?
        .to_ascii_lowercase();
    Some(match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        "amr" => "audio/amr",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "txt" | "md" => "text/plain; charset=utf-8",
        _ => return None,
    })
}

/// 一条会话消息。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ConversationMessage {
    pub platform: String,
    /// 平台服务端消息 id（撤回时用它）。
    pub id: String,
    pub conversation_id: String,
    pub sender_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sender_name: Option<String>,
    /// Unix 毫秒。
    pub timestamp: i64,
    pub text: String,
    pub kind: MessageKind,
    /// 附件（image/file/audio/video 才可能有）：只给不透明 id，不给上游直链。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media: Option<MessageMedia>,
}

/// 历史分页（TG 式：按条数 + `before_id` 游标，不一次全量下发）。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct HistoryPage {
    /// 时间升序（旧 → 新）。
    pub messages: Vec<ConversationMessage>,
    /// 是否还有更旧的消息可拉。
    pub has_more: bool,
    /// 下一页上翻应传的 `before_id`（本页最旧一条）；没有更旧时为 `null`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_before_id: Option<String>,
}

/// 历史拉取默认 / 上限（与 HTTP 层一致，贴近 TG/TIM 单页量级）。
pub const HISTORY_DEFAULT_LIMIT: usize = 50;
pub const HISTORY_MAX_LIMIT: usize = 100;
/// 后端为分页准备的候选池上限（再在内存里按 `before_id` 切片）。
pub const HISTORY_POOL_CAP: usize = 500;

/// 把已按时间升序（或未排序）的候选消息切成一页。
///
/// - 无 `before_id`：取最新 `limit` 条；
/// - 有 `before_id`：取该 id **之前**（更旧）的最新 `limit` 条；
/// - 锚点不在池里：返回空页（`has_more=false`）。
pub fn paginate_messages(
    mut pool: Vec<ConversationMessage>,
    limit: usize,
    before_id: Option<&str>,
) -> HistoryPage {
    let limit = limit.max(1);
    pool.sort_by(|a, b| a.timestamp.cmp(&b.timestamp).then_with(|| a.id.cmp(&b.id)));
    if let Some(before) = before_id.map(str::trim).filter(|id| !id.is_empty()) {
        match pool.iter().position(|message| message.id == before) {
            Some(pos) => pool.truncate(pos),
            None => {
                return HistoryPage {
                    messages: Vec::new(),
                    has_more: false,
                    next_before_id: None,
                };
            }
        }
    }
    let has_more = pool.len() > limit;
    if pool.len() > limit {
        let skip = pool.len() - limit;
        pool.drain(..skip);
    }
    let next_before_id = pool.first().map(|message| message.id.clone());
    HistoryPage {
        messages: pool,
        has_more,
        next_before_id,
    }
}

/// 后端能力；前端据此决定显示哪些按钮。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MessagingCapabilities {
    pub members: bool,
    pub history: bool,
    pub send_text: bool,
    pub recall: bool,
    pub create_conversation: bool,
    pub rename_conversation: bool,
    pub dissolve_conversation: bool,
    pub add_members: bool,
    pub remove_members: bool,
    pub direct: bool,
    /// 统一找人入口（`/messages/people`）是否可用。
    pub people_search: bool,
}

impl MessagingCapabilities {
    /// 只支持查看与文本收发、不支持管理。
    pub fn chat_only() -> Self {
        Self {
            members: true,
            history: true,
            send_text: true,
            recall: false,
            create_conversation: false,
            rename_conversation: false,
            dissolve_conversation: false,
            add_members: false,
            remove_members: false,
            direct: false,
            people_search: false,
        }
    }
}

/// 统一「找人」结果：跨群/通讯录聚合后的一个人。
/// `sources` 是此人出现的会话 id（学习通跨群聚合填；智慧树通讯录不含群 id，留空）。
/// `email` 为后续 email 找人预留：有值时 also 参与匹配。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MessagePerson {
    pub platform: String,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_id: Option<String>,
    /// 真名（学习通成员名 / 智慧树 friendNickName）。
    pub name: String,
    /// 昵称（智慧树微信昵称）；无则省略。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nick: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    /// 能否直接私聊（智慧树真人同学 true）。
    #[serde(default)]
    pub direct: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

/// 找人匹配秩：`None` 不匹配；0 = id 精确/前缀，1 = 名字/昵称前缀，2 = 子串。
/// 空查询匹配所有人（秩 2），供选择器列全量。
pub fn person_match_rank(person: &MessagePerson, query: &str) -> Option<u8> {
    let q = query.trim();
    if q.is_empty() {
        return Some(2);
    }
    if person.id == q
        || person.id.starts_with(q)
        || person
            .native_id
            .as_deref()
            .is_some_and(|n| n == q || n.starts_with(q))
    {
        return Some(0);
    }
    let lower = q.to_lowercase();
    let starts = |s: &str| s.to_lowercase().starts_with(&lower);
    let contains = |s: &str| s.to_lowercase().contains(&lower);
    if starts(&person.name) || person.nick.as_deref().is_some_and(starts) {
        return Some(1);
    }
    if contains(&person.name)
        || person.nick.as_deref().is_some_and(contains)
        || person.email.as_deref().is_some_and(contains)
    {
        return Some(2);
    }
    None
}

/// 平台描述。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct MessagePlatform {
    pub id: String,
    pub name: String,
    pub capabilities: MessagingCapabilities,
}

/// 一个消息平台后端。
///
/// 管理类方法有默认实现（返回“不支持”），平台只实现自己支持的即可。
pub trait MessagingBackend: Send + Sync {
    /// 平台 id（`chaoxing` / `zhihuishu`…），HTTP 路径与 SDK 都用它寻址。
    fn platform(&self) -> &str;

    /// 给人看的名字。
    fn display_name(&self) -> &str;

    fn capabilities(&self) -> MessagingCapabilities;

    fn list_conversations(&self) -> Result<Vec<Conversation>>;

    fn list_members(&self, conversation_id: &str) -> Result<Vec<ConversationMember>>;

    fn history(
        &self,
        conversation_id: &str,
        days: i64,
        limit: usize,
        before_id: Option<&str>,
    ) -> Result<HistoryPage>;

    fn send_text(&self, conversation_id: &str, text: &str) -> Result<ConversationMessage>;

    fn recall(&self, conversation_id: &str, message_id: &str) -> Result<()>;

    /// 下载附件字节（服务端用自己的凭证/Referer 访问上游，前端不直连）。
    /// 默认不支持；实现方必须校验 [`media_host_allowed`]（含重定向逐跳）。
    fn download_media(&self, _reference: &MediaRef) -> Result<MediaPayload> {
        Err(anyhow!("平台 {} 不支持媒体下载", self.platform()))
    }

    fn create_conversation(&self, _name: &str) -> Result<Conversation> {
        Err(anyhow!("平台 {} 不支持建会话", self.platform()))
    }

    fn rename_conversation(&self, _conversation_id: &str, _name: &str) -> Result<()> {
        Err(anyhow!("平台 {} 不支持改会话名", self.platform()))
    }

    fn dissolve_conversation(&self, _conversation_id: &str) -> Result<()> {
        Err(anyhow!("平台 {} 不支持解散会话", self.platform()))
    }

    fn add_members(&self, _conversation_id: &str, _member_ids: &[String]) -> Result<()> {
        Err(anyhow!("平台 {} 不支持邀请成员", self.platform()))
    }

    fn remove_member(&self, _conversation_id: &str, _member_id: &str) -> Result<()> {
        Err(anyhow!("平台 {} 不支持移除成员", self.platform()))
    }

    /// 统一找人：id/真名/昵称（/email）多轴匹配；默认空（不支持）。
    fn search_people(&self, _query: &str) -> Result<Vec<MessagePerson>> {
        Ok(Vec::new())
    }

    /// 平台描述（`MessageService` 汇总用）。
    fn platform_info(&self) -> MessagePlatform {
        MessagePlatform {
            id: self.platform().to_owned(),
            name: self.display_name().to_owned(),
            capabilities: self.capabilities(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, ts: i64) -> ConversationMessage {
        ConversationMessage {
            platform: "t".into(),
            id: id.into(),
            conversation_id: "c".into(),
            sender_id: "u".into(),
            sender_name: None,
            timestamp: ts,
            text: id.into(),
            kind: MessageKind::Text,
            media: None,
        }
    }

    #[test]
    fn paginate_takes_newest_page_first() {
        let page = paginate_messages(vec![msg("a", 1), msg("b", 2), msg("c", 3)], 2, None);
        assert_eq!(
            page.messages
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "c"]
        );
        assert!(page.has_more);
        assert_eq!(page.next_before_id.as_deref(), Some("b"));
    }

    #[test]
    fn paginate_before_id_loads_older() {
        let page = paginate_messages(vec![msg("a", 1), msg("b", 2), msg("c", 3)], 2, Some("b"));
        assert_eq!(
            page.messages
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a"]
        );
        assert!(!page.has_more);
        assert_eq!(page.next_before_id.as_deref(), Some("a"));
    }

    #[test]
    fn paginate_unknown_before_id_is_empty() {
        let page = paginate_messages(vec![msg("a", 1)], 10, Some("missing"));
        assert!(page.messages.is_empty());
        assert!(!page.has_more);
        assert!(page.next_before_id.is_none());
    }

    fn url(raw: &str) -> url::Url {
        url::Url::parse(raw).unwrap()
    }

    #[test]
    fn media_whitelist_allows_platform_cdns() {
        assert!(media_host_allowed(
            "chaoxing",
            &url("https://a1-vip6.easemob.com/cx-dev/cxstudy/chatfiles/x")
        ));
        assert!(media_host_allowed(
            "zhihuishu",
            &url("https://prod-polymas-oss.polymas.com/a.jpg")
        ));
        assert!(media_host_allowed(
            "zhihuishu",
            &url("https://down-cn.im.qcloud.com/x")
        ));
        assert!(media_host_allowed(
            "zhihuishu",
            &url("https://abc.cos.ap-shanghai.myqcloud.com/x")
        ));
    }

    #[test]
    fn media_whitelist_rejects_lookalikes_and_intranet() {
        for bad in [
            "https://easemob.com.evil.com/x",
            "https://evil.com/?x=easemob.com",
            "http://a1-vip6.easemob.com/x",
            "https://user:pass@a1-vip6.easemob.com/x",
            "https://127.0.0.1/x",
            "https://192.168.50.1/x",
            "https://[::1]/x",
            "https://easemob.com/x",
        ] {
            assert!(!media_host_allowed("chaoxing", &url(bad)), "{bad}");
        }
        assert!(!media_host_allowed(
            "zhihuishu",
            &url("https://polymas.com.evil.com/x")
        ));
        assert!(!media_host_allowed(
            "unknown",
            &url("https://a.easemob.com/x")
        ));
    }

    fn person(name: &str, nick: Option<&str>) -> MessagePerson {
        MessagePerson {
            platform: "t".into(),
            id: "PKaQP6z7ra".into(),
            native_id: Some("473292060".into()),
            name: name.into(),
            nick: nick.map(str::to_owned),
            avatar: None,
            sources: vec![],
            direct: false,
            email: None,
        }
    }

    #[test]
    fn person_match_axes_and_ranks() {
        let p = person("何毅", Some("在何之洲"));
        assert_eq!(person_match_rank(&p, "PKaQP6z7ra"), Some(0));
        assert_eq!(person_match_rank(&p, "PKaQ"), Some(0));
        assert_eq!(person_match_rank(&p, "473292060"), Some(0));
        assert_eq!(person_match_rank(&p, "何毅"), Some(1));
        assert_eq!(person_match_rank(&p, "在何"), Some(1));
        assert_eq!(person_match_rank(&p, "之洲"), Some(2));
        assert_eq!(person_match_rank(&p, "不存在"), None);
        assert_eq!(person_match_rank(&p, "  "), Some(2));
        let mut e = person("张三", None);
        e.email = Some("zhangsan@example.com".into());
        assert_eq!(person_match_rank(&e, "ZhangSan@Example"), Some(2));
    }

    #[test]
    fn mime_from_filename_covers_common_attachments() {
        assert_eq!(mime_from_filename("a.jpg"), Some("image/jpeg"));
        assert_eq!(mime_from_filename("a.PNG"), Some("image/png"));
        assert_eq!(mime_from_filename("v.mp4"), Some("video/mp4"));
        assert_eq!(mime_from_filename("x.amr"), Some("audio/amr"));
        assert_eq!(mime_from_filename("noext"), None);
    }
}
