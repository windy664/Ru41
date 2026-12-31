//! ehall BPM 人员选择器（表单「传阅」「下一步选人」弹窗）的数据源。
//!
//! 表单里的传阅按钮调 `seluser('WF_SelCopyUser')`，弹窗是
//! `/bpm/page?wf_num=P_S007_001&FdName=...`；弹窗左侧组织树读
//! `/bpm/rule?wf_num=R_S007_B001`，右侧用户列表读
//! `/bpm/r?wf_num=D_S007_J001&wf_gridnum=V_S007_G001`（按部门则是
//! `D_S007_J002` / `V_S007_G002`，带 `OrgClass` + `Folderid`）。
//!
//! 因此不需要真的开表单点按钮：登录后直接请求数据源就能拿到同一份名单。
//! 本模块只做 JSON 解析与类型归一化，不联网；网络方法在
//! [`crate::adapters::ehall::EhallClient`]。
//!
//! 注意：服务端 `searchStr` 只按 `Userid` 前缀匹配，**不匹配中文名**；
//! 要按姓名搜索需要先全量拉取再在本地过滤（见 `ru41 affairs users --all`）。

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// 组织架构树（人员选择器左侧）。
pub const ORG_TREE_PATH: &str = "/bpm/rule?wf_num=R_S007_B001";
/// 全部用户数据源（人员选择器「所有用户列表」）。
pub const ALL_USERS_PATH: &str = "/bpm/r?wf_num=D_S007_J001&wf_gridnum=V_S007_G001";
/// 按部门用户数据源；需要 `OrgClass` 与 `Folderid` 参数。
pub const DEPARTMENT_USERS_PATH: &str = "/bpm/r?wf_num=D_S007_J002&wf_gridnum=V_S007_G002";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BpmOrgNode {
    #[serde(rename(deserialize = "id"), default)]
    pub id: String,
    #[serde(rename(deserialize = "text"), default)]
    pub text: String,
    #[serde(
        rename(deserialize = "OrgClass"),
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub org_class: String,
    #[serde(
        rename(deserialize = "dtype"),
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub dtype: String,
    /// `open` / `closed`；closed 表示还有子节点，需再请求一次。
    #[serde(rename(deserialize = "state"), default)]
    pub state: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<BpmOrgNode>,
}

impl BpmOrgNode {
    /// 子节点是否需要单独请求（`state=closed` 且没有内联 children）。
    pub fn has_hidden_children(&self) -> bool {
        self.state == "closed" && self.children.is_empty()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BpmUser {
    #[serde(rename(deserialize = "Userid"), default)]
    pub userid: String,
    #[serde(rename(deserialize = "CnName"), default)]
    pub name: String,
    #[serde(rename(deserialize = "JobTitle"), default)]
    pub job_title: String,
    #[serde(rename(deserialize = "FolderName"), default)]
    pub department: String,
    #[serde(
        rename(deserialize = "Folderid"),
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub folder_id: String,
    #[serde(
        rename(deserialize = "PhoneNumber"),
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub phone: String,
    #[serde(
        rename(deserialize = "WF_OrUnid"),
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub or_unid: String,
    #[serde(
        rename(deserialize = "WF_LastModified"),
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub last_modified: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BpmUserPage {
    pub total: usize,
    #[serde(default)]
    pub rows: Vec<BpmUser>,
}

/// 解析组织树响应。空响应（某些角色/分组节点）返回空列表。
pub fn parse_org_nodes(body: &str) -> Result<Vec<BpmOrgNode>> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let sanitized = escape_json_control_chars(trimmed);
    serde_json::from_str(&sanitized).with_context(|| {
        format!(
            "组织架构树不是合法 JSON（前 120 字符：{}）",
            trimmed.chars().take(120).collect::<String>()
        )
    })
}

/// 解析用户列表响应（easyui datagrid 的 `{total, rows}`）。
pub fn parse_user_page(body: &str) -> Result<BpmUserPage> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        bail!("用户列表响应为空（会话可能已失效）");
    }
    // 上游的人员字段里偶尔带裸换行/制表符（不是合法 JSON），直接 serde 会
    // 报 `control character found`。在大页（2000 条）上实测必现，所以先转义。
    let sanitized = escape_json_control_chars(trimmed);
    let page: BpmUserPage = serde_json::from_str(&sanitized).with_context(|| {
        format!(
            "用户列表不是合法 JSON（前 120 字符：{}）",
            trimmed.chars().take(120).collect::<String>()
        )
    })?;
    Ok(page)
}

/// 把 JSON 字符串里的裸控制字符转成 `\u00XX`，字符串外只保留空白。
fn escape_json_control_chars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in input.chars() {
        if in_string {
            if escaped {
                out.push(ch);
                escaped = false;
                continue;
            }
            match ch {
                '\\' => {
                    out.push(ch);
                    escaped = true;
                }
                '"' => {
                    out.push(ch);
                    in_string = false;
                }
                c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                c => out.push(c),
            }
        } else if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if (ch as u32) < 0x20 {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_org_tree_root_and_children() {
        let root = r#"[{"id":"12618","text":"广州软件学院","OrgClass":"-1","state":"closed"},{"id":"1#001","text":"角色体系","state":"closed","dtype":"Role"}]"#;
        let nodes = parse_org_nodes(root).unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0].id, "12618");
        assert_eq!(nodes[0].org_class, "-1");
        assert!(nodes[0].has_hidden_children());
        assert_eq!(nodes[1].dtype, "Role");

        let children = r#"[{"id":"023","text":"教务处","OrgClass":"","state":"open"}]"#;
        let nodes = parse_org_nodes(children).unwrap();
        assert_eq!(nodes[0].id, "023");
        assert!(!nodes[0].has_hidden_children());

        assert!(parse_org_nodes("").unwrap().is_empty());
    }

    #[test]
    fn parses_user_page_with_missing_optional_fields() {
        let body = r#"{"total":27211,"rows":[
            {"SortNumber":"1","WF_LastModified":"2025-09-02 12:07","JobTitle":"学生","FolderName":"23级国际经济与贸易1班","WF_OrUnid":"2340812137","Userid":"2340812137","CnName":"周哲宇"},
            {"SortNumber":"1","JobTitle":"教职工","FolderName":"教务处","Userid":"90746","CnName":"赖淑丽","PhoneNumber":"00000000000"}
        ]}"#;
        let page = parse_user_page(body).unwrap();
        assert_eq!(page.total, 27211);
        assert_eq!(page.rows.len(), 2);
        assert_eq!(page.rows[0].userid, "2340812137");
        assert_eq!(page.rows[0].name, "周哲宇");
        assert!(page.rows[0].folder_id.is_empty());
        assert_eq!(page.rows[1].phone, "00000000000");
    }

    #[test]
    fn rejects_non_json_user_page() {
        let error = parse_user_page("<html>login</html>")
            .unwrap_err()
            .to_string();
        assert!(error.contains("不是合法 JSON"), "{error}");
        assert!(parse_user_page("").is_err());
    }

    #[test]
    fn tolerates_raw_control_chars_inside_strings() {
        // 上游人员字段里真的出现过裸换行（2000 条/页时必现）。
        let body = "{\"total\":1,\"rows\":[{\"Userid\":\"1\",\"CnName\":\"张\n三\",\"JobTitle\":\"教\t职工\"}]}";
        let page = parse_user_page(body).unwrap();
        assert_eq!(page.rows[0].name, "张\n三");
        assert_eq!(page.rows[0].job_title, "教\t职工");
    }
}
