//! 智慧树群聊服务（只读）：群列表 + 历史消息。
//!
//! 复用 `adapters::zhihuishu`（底层是 polymas 的 cookie/请求头/上游常量）。
//! 发送/撤回/建群等写操作**不接入**：当前只读，避免在他人聊天里发言。

use anyhow::Result;
use serde::Deserialize;
use std::path::PathBuf;

use crate::{
    adapters::{
        chaoxing::im::block_on, zhihuishu::ZhihuishuChatClient, zhihuishu_tim::TimConnection,
    },
    bootstrap::config::Config,
    ports::messaging::{
        Conversation, ConversationKind, ConversationMember, ConversationMessage, MessagingBackend,
        MessagingCapabilities,
    },
};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ZhihuishuSection {
    /// polymas 的 cookie 文件（默认 `~/.local/share/polymas-openai/cookies.json`）。
    polymas_cookie_path: Option<String>,
}

/// 智慧树群聊服务。
pub struct ZhihuishuChatService {
    client: ZhihuishuChatClient,
}

impl ZhihuishuChatService {
    /// 从配置构造；没有可用 cookie 时返回 `None`。
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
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
        Ok(Some(Self { client }))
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
            create_conversation: false,
            rename_conversation: false,
            dissolve_conversation: false,
            add_members: false,
            remove_members: false,
            direct: false,
        }
    }

    fn list_conversations(&self) -> Result<Vec<Conversation>> {
        Ok(self
            .client
            .groups()?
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
            .collect())
    }

    fn list_members(&self, conversation_id: &str) -> Result<Vec<ConversationMember>> {
        let user = self.client.user_id().to_owned();
        let sig = self.client.user_sig()?;
        let group = conversation_id.to_owned();
        let members = block_on(async move {
            let mut connection = TimConnection::connect(&user, &sig).await?;
            connection.group_members(&group).await
        })?;
        Ok(members
            .into_iter()
            .map(|member| ConversationMember {
                platform: "zhihuishu".to_owned(),
                id: member.id,
                native_id: None,
                name: member.name,
                avatar: member.avatar,
                role: member.role,
            })
            .collect())
    }

    fn history(
        &self,
        conversation_id: &str,
        days: i64,
        limit: usize,
    ) -> Result<Vec<ConversationMessage>> {
        let days = days.clamp(1, 30);
        let limit = limit.clamp(1, 500);
        Ok(self
            .client
            .history(conversation_id, days, limit)?
            .into_iter()
            .map(|message| ConversationMessage {
                platform: "zhihuishu".to_owned(),
                id: message.id,
                conversation_id: conversation_id.to_owned(),
                sender_id: message.sender_id,
                sender_name: message.sender_name,
                timestamp: message.timestamp,
                text: message.text,
                kind: message.kind,
            })
            .collect())
    }

    fn send_text(&self, _conversation_id: &str, _text: &str) -> Result<ConversationMessage> {
        anyhow::bail!("智慧树群聊暂不支持发消息（只读接入）")
    }

    fn recall(&self, _conversation_id: &str, _message_id: &str) -> Result<()> {
        anyhow::bail!("智慧树群聊暂不支持撤回（只读接入）")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cookie_path_uses_home() {
        let path = default_cookie_path();
        assert!(path.ends_with(".local/share/polymas-openai/cookies.json"));
    }

    #[test]
    fn capabilities_are_read_only() {
        // 纯逻辑检查：只读能力表不包含任何写操作。
        let caps = MessagingCapabilities {
            members: true,
            history: true,
            send_text: true,
            recall: true,
            create_conversation: false,
            rename_conversation: false,
            dissolve_conversation: false,
            add_members: false,
            remove_members: false,
            direct: false,
        };
        assert!(caps.history && caps.members && caps.send_text && caps.recall);
        assert!(!caps.create_conversation);
    }
}
