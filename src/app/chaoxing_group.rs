//! 学习通群聊服务：群列表、群成员、建群、改名、历史、解散、发消息、撤回。
//!
//! 发消息/撤回走环信 WebSocket（`adapters::chaoxing::im`），其余走 REST。
//! 凭证复用 `[sources.chaoxing]` 的 phone/password/cookie_path。

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::{
    adapters::chaoxing::group::{
        ChaoxingGroupClient, ChatGroup, ChatMessage, CreatedGroup, GroupMember,
    },
    bootstrap::config::Config,
};

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ChaoxingSection {
    phone: Option<String>,
    password: Option<String>,
    cookie_path: Option<String>,
}

/// 学习通群聊服务。
pub struct ChaoxingGroupService {
    client: ChaoxingGroupClient,
}

impl ChaoxingGroupService {
    /// 从 `[sources.chaoxing]` 构建；没有凭证且没有 Cookie 缓存时返回 `None`。
    pub fn from_config(config: &Config) -> Result<Option<Self>> {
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
            .unwrap_or_else(|| ".ru41/chaoxing/cookies.json".to_owned());
        let client = ChaoxingGroupClient::new(phone, password, cookie_path);
        if !client.can_open() {
            return Ok(None);
        }
        Ok(Some(Self { client }))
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
}
