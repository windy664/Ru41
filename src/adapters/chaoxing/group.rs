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
//! - `em_group_id`（数字）= 建群/改名/解散用。
//!
//! 解散没有可用的 HTTP 接口（`dissolveChatGroup` 恒 803001），
//! 要么走环信 SDK，要么由用户在 App 里解散；本模块不提供解散。

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

use super::calendar::ChaoxingCalendarClient;

const CONTACTS: &str = "https://contactsyd.chaoxing.com";
const LEARN: &str = "https://learn.chaoxing.com";

/// 学习通群聊（课程班级群 + 自建群）。
#[derive(Clone, Debug, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ChatGroup {
    /// Chaoxing 32 位群 id（成员接口用）。
    pub id: String,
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
    hx_token: String,
}

/// 学习通群聊客户端；会话复用 `ChaoxingCalendarClient` 的 Cookie/登录。
#[derive(Clone)]
pub struct ChaoxingGroupClient {
    session: ChaoxingCalendarClient,
}

impl ChaoxingGroupClient {
    pub fn new(
        phone: Option<String>,
        password: Option<String>,
        cookie_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            session: ChaoxingCalendarClient::new(phone, password, cookie_path),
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
        let hx_token = msg
            .get("hxToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("缺少 hxToken")?
            .to_owned();
        Ok(ImToken { puid, hx_token })
    }

    /// 已加入的群（课程班级群 + 自建群）。
    pub fn list_groups(&self) -> Result<Vec<ChatGroup>> {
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
        let mut out = Vec::new();
        if let Some(list) = value.pointer("/msg/list").and_then(Value::as_array) {
            for item in list {
                let Some(id) = json_str(item.get("groupid")) else {
                    continue;
                };
                let name = item
                    .get("groupname")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let avatar = item
                    .get("pic")
                    .and_then(Value::as_str)
                    .and_then(|s| s.split(';').next())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                let disabled = item
                    .get("disabled")
                    .map(|v| match v {
                        Value::Bool(b) => *b,
                        Value::String(s) => s == "true",
                        _ => false,
                    })
                    .unwrap_or(false);
                out.push(ChatGroup {
                    id,
                    name,
                    avatar,
                    disabled,
                });
            }
        }
        Ok(out)
    }

    /// 群成员；必须传 Chaoxing 32 位群 id（不是 Easemob 数字 id）。
    pub fn list_members(&self, chat_group_id: &str) -> Result<Vec<GroupMember>> {
        ensure!(!chat_group_id.trim().is_empty(), "群 id 不能为空");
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
        Ok(out)
    }

    /// 新建群聊（只传群名；成员邀请走 App/WebIM，暂不开放 HTTP）。
    pub fn create_group(&self, name: &str) -> Result<CreatedGroup> {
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

    /// 建群 / 改名都需要 Easemob token；调试时可直接看。
    pub fn debug_im_token(&self) -> Result<(String, String)> {
        self.session.ensure_login()?;
        let token = self.im_token()?;
        Ok((token.puid, token.hx_token))
    }
}

fn json_str(value: Option<&Value>) -> Option<String> {
    value.and_then(|v| {
        v.as_str()
            .map(str::to_owned)
            .or_else(|| v.as_i64().map(|n| n.to_string()))
            .or_else(|| v.as_u64().map(|n| n.to_string()))
    })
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

    #[test]
    fn json_str_handles_numbers_and_strings() {
        assert_eq!(json_str(Some(&serde_json::json!(123))).unwrap(), "123");
        assert_eq!(json_str(Some(&serde_json::json!("abc"))).unwrap(), "abc");
    }
}
