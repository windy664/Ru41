//! 邮箱密码自动维护：ehall 申请 → 取回平台重置密码 → 网页改密 → 落盘。
//!
//! 背景（2026-12-30）：学校邮箱主密码有 85 天修改提醒，独立密码开关关闭后
//! IMAP/SMTP 直接用主密码。每次改密都靠人工走「办事大厅申请 → 等审批 →
//! 抄 BPM 审批意见里的重置密码 → 网页改密」太麻烦，这里把它做成可调度 job：
//!
//! 1. 现有密码能登录 IMAP → 什么都不做；
//! 2. 不能登录 → 在 ehall 提交「修改邮箱密码申请」（表单只有一个确认勾选）；
//! 3. 轮询「我发起的流程」/ BPM rule 页，取审批意见里的重置密码；
//! 4. 用重置密码登录网页邮箱，改成一个随机强密码，并关闭「客户端独立密码」；
//! 5. 密码写入 `data/mail/password.txt`（0600）与凭据库，邮件后端下一次连接即生效。
//!
//! 任何一步失败都保留 pending 状态，下一轮接着查，不重复提交申请。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};

use crate::{
    adapters::{
        ehall::{EhallClient, EhallConfig},
        mail::{MailAccount, save_password_to_file},
        smail::{SmailClient, generate_password},
    },
    app::{affairs::AffairsService, secret::SecretService},
    bootstrap::config::Config,
    ports::storage::TaskStore,
};

/// 办事大厅里「修改邮箱密码申请」的卡片 id（`#/affairs/copyAllAffairs/guide/...`）。
pub const AFFAIR_ID: &str = "e0bd7c01-b175-4fc1-bf55-829ce86bc34d";
/// 卡片名（按名字兜底查找）。
pub const AFFAIR_NAME: &str = "修改邮箱密码申请";
/// 审批意见所在的 BPM 规则号。
pub const RULE_WF_NUM: &str = "R_S003_B062";
/// 内部状态记录。
const STATE_KIND: &str = "mail_password";
const STATE_ID: &str = "state";
/// 凭据库里的标签。
pub const SECRET_LABEL: &str = "mail-password";

#[derive(Clone, Copy, Debug, Default)]
pub struct MailPasswordOptions {
    /// 只检查/报告，不提交申请、不改密。
    pub dry_run: bool,
    /// 现有密码可用也强制走一遍改密。
    pub force: bool,
}

/// 自动改密流程。
pub struct MailPasswordService {
    account: MailAccount,
    ehall: EhallClient,
    affairs: AffairsService,
    smail: SmailClient,
    store: Arc<dyn TaskStore>,
}

impl MailPasswordService {
    pub fn from_config(config: &Config, store: Arc<dyn TaskStore>) -> Result<Self> {
        let account = MailAccount::from_config(config)?
            .context("邮件后端未注册（缺账号或密码），无法自动维护密码")?;
        let ehall = EhallClient::new(EhallConfig::from_config(config)?);
        let affairs = AffairsService::from_config(config)?;
        Ok(Self {
            account,
            ehall,
            affairs,
            smail: SmailClient::from_env_or_default(),
            store,
        })
    }

    pub fn account(&self) -> &MailAccount {
        &self.account
    }

    /// 跑一轮；成功返回可读报告（JSON）。
    pub async fn run_once(&self, options: MailPasswordOptions) -> Result<Value> {
        let current = self.account.current_password().ok();
        let password_ok = current
            .as_deref()
            .is_some_and(|password| self.account.probe_password(password).is_ok());

        if password_ok && !options.force {
            if self.pending()?.is_some() {
                self.clear_pending()?;
            }
            return Ok(json!({
                "status": "ok",
                "message": "邮箱密码可用，无需改密",
            }));
        }

        if options.dry_run {
            return Ok(json!({
                "status": "dry_run",
                "password_ok": password_ok,
                "pending": self.pending()?,
                "message": "dry-run：未提交申请、未改密",
            }));
        }

        let pending = match self.pending()? {
            Some(pending) => pending,
            None => self.submit_application().await?,
        };

        let candidates = self.candidates(&pending).await?;
        if candidates.is_empty() {
            return Ok(json!({
                "status": "waiting",
                "doc_unid": pending.doc_unid,
                "message": "申请已提交，审批意见里还没有重置密码",
            }));
        }

        // 每轮只试一个候选：亿邮连续输错 3 次会锁号，宁可下一轮再试。
        let Some(candidate) = candidates.first() else {
            return Ok(json!({
                "status": "waiting",
                "doc_unid": pending.doc_unid,
                "message": "审批意见里还没有可用的重置密码",
            }));
        };
        match self.adopt(candidate).await {
            Ok(outcome) => {
                self.clear_pending()?;
                Ok(json!({
                    "status": "rotated",
                    "doc_unid": pending.doc_unid,
                    "password_file": outcome.password_file,
                    "secret_id": outcome.secret_id,
                    "changed": outcome.changed,
                    "standalone_closed": outcome.standalone_closed,
                    "message": "邮箱密码已更新并落盘",
                }))
            }
            Err(error) => Ok(json!({
                "status": "waiting",
                "doc_unid": pending.doc_unid,
                "message": "候选密码登录不上，下一轮重试（不重复尝试，避免锁号）",
                "error": format!("{error:#}"),
            })),
        }
    }

    /// 提交「修改邮箱密码申请」，返回 pending 状态。
    async fn submit_application(&self) -> Result<Pending> {
        let card = self
            .affairs
            .list(None, Some(AFFAIR_NAME), 1, 50)
            .await?
            .items
            .into_iter()
            .find(|card| card.id == AFFAIR_ID || card.name == AFFAIR_NAME)
            .context("办事大厅里找不到「修改邮箱密码申请」")?;
        let schema = self
            .affairs
            .form(&card.id)
            .await
            .map_err(|error| anyhow!("打开申请表单失败: {error:?}"))?;
        let mut values = serde_json::Map::new();
        for field in &schema.fields {
            if field.kind == "checkbox" {
                values.insert(field.key.clone(), Value::Bool(true));
            }
        }
        let result = self.affairs.submit(&card.id, &values).await;
        ensure!(
            result.ok,
            "提交邮箱密码修改申请失败: {}",
            result
                .message
                .or_else(|| result.errors.map(|errors| format!("{errors:?}")))
                .unwrap_or_else(|| "上游没有返回原因".to_owned())
        );
        let doc_unid = result
            .instance_id
            .filter(|value| !value.trim().is_empty())
            .context("申请已提交但上游没有返回流程实例 id")?;
        let pending = Pending {
            doc_unid,
            submitted_at: crate::util::now(),
        };
        self.save_pending(&pending)?;
        Ok(pending)
    }

    /// 候选重置密码：先看本次流程的 rule 页，再看「我发起的流程」里最新的几条。
    async fn candidates(&self, pending: &Pending) -> Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        if let Ok(html) = self
            .ehall
            .bpm_rule_html(RULE_WF_NUM, &pending.doc_unid)
            .await
            && let Some(password) = extract_password_from_rule_html(&html)
        {
            out.push(password);
        }
        // 兜底：申请列表（orunid 就是 rule 页的 wf_docunid）。
        let listed = self
            .ehall
            .my_apply_tasks(30)
            .await
            .map(|value| newest_apply_docunids(&value, AFFAIR_NAME, pending.submitted_at, 8))
            .unwrap_or_default();
        for doc in listed {
            if doc == pending.doc_unid || out.contains(&doc) {
                continue;
            }
            if let Ok(html) = self.ehall.bpm_rule_html(RULE_WF_NUM, &doc).await
                && let Some(password) = extract_password_from_rule_html(&html)
                && !out.contains(&password)
            {
                out.push(password);
            }
        }
        Ok(out)
    }

    /// 用候选密码接管邮箱：验证 → 改随机密码 → 关闭独立密码 → 落盘。
    async fn adopt(&self, candidate: &str) -> Result<AdoptOutcome> {
        let imap_ok = self.account.probe_password(candidate).is_ok();
        let session = self
            .smail
            .login(&self.account.user, candidate)
            .await
            .map_err(|error| {
                anyhow!("候选密码既不能登录 IMAP（{imap_ok}）也不能登录网页邮箱: {error:#}")
            })?;

        // 登录网页后先确保客户端独立密码是关的（关闭后客户端才认主密码）。
        let standalone_closed = match session.close_standalone().await {
            Ok(()) => true,
            Err(error) => {
                eprintln!("[mail-password] 关闭客户端独立密码失败（继续）: {error:#}");
                false
            }
        };

        let new_password = generate_password(16);
        let changed = match session.change_password(candidate, &new_password).await {
            Ok(()) => true,
            Err(error) => {
                // 改密失败时退回重置密码（它本身能登录网页；IMAP 可能可用）。
                eprintln!("[mail-password] 网页改密失败，退回重置密码: {error:#}");
                false
            }
        };
        let final_password = if changed { &new_password } else { candidate };

        // 改密后 IMAP 可能有一小段生效延迟，重试几次。
        let mut imap_ok_final = false;
        for attempt in 0..5 {
            if self.account.probe_password(final_password).is_ok() {
                imap_ok_final = true;
                break;
            }
            if attempt < 4 {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        }

        let password_file = save_password_to_file(final_password)?;
        let secret_id = self.save_secret(final_password).ok();
        if !imap_ok_final {
            bail!("密码已写盘，但 IMAP 仍登录不上（已保存新密码；下一轮会再验证）");
        }
        Ok(AdoptOutcome {
            changed,
            standalone_closed,
            password_file: password_file.display().to_string(),
            secret_id,
            imap_ok: imap_ok_final,
        })
    }

    fn save_secret(&self, password: &str) -> Result<String> {
        let secrets = SecretService::new(self.store.clone());
        for entry in secrets.list()? {
            if entry.label == SECRET_LABEL
                && let Err(error) = secrets.delete(&entry.id)
            {
                eprintln!("[mail-password] 删除旧凭据 {} 失败: {error:#}", entry.id);
            }
        }
        secrets.set(SECRET_LABEL, password)
    }

    fn pending(&self) -> Result<Option<Pending>> {
        let Some(doc) = self.store.document(STATE_KIND, STATE_ID)? else {
            return Ok(None);
        };
        let doc_unid = doc.value["doc_unid"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        if doc_unid.is_empty() {
            return Ok(None);
        }
        Ok(Some(Pending {
            doc_unid,
            submitted_at: doc.value["submitted_at"].as_i64().unwrap_or_default(),
        }))
    }

    fn save_pending(&self, pending: &Pending) -> Result<()> {
        let revision = self
            .store
            .document(STATE_KIND, STATE_ID)?
            .map(|doc| doc.revision);
        let value = json!({
            "doc_unid": pending.doc_unid,
            "submitted_at": pending.submitted_at,
        });
        self.store
            .put_document(STATE_KIND, STATE_ID, revision, &value)?;
        Ok(())
    }

    fn clear_pending(&self) -> Result<()> {
        let revision = self
            .store
            .document(STATE_KIND, STATE_ID)?
            .map(|doc| doc.revision);
        self.store
            .put_document(STATE_KIND, STATE_ID, revision, &json!({}))?;
        Ok(())
    }
}

/// 待处理的申请。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Pending {
    pub doc_unid: String,
    pub submitted_at: i64,
}

pub struct AdoptOutcome {
    pub changed: bool,
    pub standalone_closed: bool,
    pub password_file: String,
    pub secret_id: Option<String>,
    #[allow(dead_code)]
    pub imap_ok: bool,
}

/// 从 BPM rule 页提取重置密码。
///
/// 审批意见的形状（已脱敏）：
/// `审批意见 DTm&gt;U7|z这是您的邮箱重置密码（共8位,不含空格...）`
pub fn extract_password_from_rule_html(html: &str) -> Option<String> {
    let text = plain_text(html);
    let marker = "这是您的邮箱重置密码";
    let index = text.find(marker)?;
    let before = &text[..index];
    let start = before.rfind("审批意见")? + "审批意见".len();
    let token = before[start..]
        .split_whitespace()
        .next_back()?
        .trim_matches(|ch: char| !ch.is_ascii_graphic());
    if (6..=32).contains(&token.len()) && token.chars().all(|ch| ch.is_ascii_graphic()) {
        Some(token.to_owned())
    } else {
        None
    }
}

/// 「我发起的流程」里指定事项的最新 `orunid`（= `wf_docunid`），按创建时间倒序。
pub fn newest_apply_docunids(
    value: &Value,
    process_name: &str,
    since: i64,
    limit: usize,
) -> Vec<String> {
    let mut rows: Vec<(String, String)> = value["data"]["list"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["processName"].as_str() == Some(process_name))
        .filter_map(|row| {
            let doc = row["orunid"].as_str()?.trim().to_owned();
            if doc.is_empty() {
                return None;
            }
            let created = row["createTime"].as_str().unwrap_or_default().to_owned();
            let created_at = parse_apply_time(&created)?;
            // 只认本次提交之后的申请：老申请里的重置密码早已作废，
            // 拿去登录只会白白消耗「连错 3 次锁号」的额度。
            if created_at < since.saturating_sub(600) {
                return None;
            }
            Some((created, doc))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.into_iter().map(|(_, doc)| doc).take(limit).collect()
}

/// ehall `createTime`（`YYYY-MM-DD HH:MM`，东八区）→ Unix 秒。
fn parse_apply_time(text: &str) -> Option<i64> {
    let naive = chrono::NaiveDateTime::parse_from_str(text.trim(), "%Y-%m-%d %H:%M").ok()?;
    Some(naive.and_utc().timestamp() - 8 * 3600)
}

/// HTML → 纯文本（去 script/style、解常见实体、压空白）。
fn plain_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find('>') else {
            break;
        };
        out.push(' ');
        let tag = &rest[start + 1..start + end];
        let tag_lower = tag.to_ascii_lowercase();
        if tag_lower.starts_with("script") || tag_lower.starts_with("style") {
            let close = if tag_lower.starts_with("script") {
                "</script>"
            } else {
                "</style>"
            };
            if let Some(close_at) = rest[start + end..].to_ascii_lowercase().find(close) {
                rest = &rest[start + end + close_at + close.len()..];
                continue;
            }
        }
        rest = &rest[start + end + 1..];
    }
    out.push_str(rest);
    let decoded = decode_entities(&out);
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let Some(end) = tail.find(';').filter(|end| *end <= 10) else {
            out.push('&');
            rest = &rest[start + 1..];
            continue;
        };
        let entity = &tail[1..end];
        let decoded = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| {
                    entity
                        .strip_prefix('#')
                        .and_then(|dec| dec.parse::<u32>().ok())
                })
                .and_then(char::from_u32),
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[start + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_password_from_rule_html() {
        let html = r#"<div>审批意见
            DTm&gt;U7|z这是您的邮箱重置密码（共8位,不含空格，含逗号），请及时删除
            手机企业微信的广软邮件帐号后，在电脑端登录更改密码。</div>"#;
        assert_eq!(
            extract_password_from_rule_html(html).as_deref(),
            Some("DTm>U7|z")
        );
    }

    #[test]
    fn missing_or_malformed_password_returns_none() {
        assert_eq!(extract_password_from_rule_html("<p>没有审批意见</p>"), None);
        assert_eq!(
            extract_password_from_rule_html("审批意见 这是您的邮箱重置密码"),
            None
        );
        // 太短的不当作密码。
        assert_eq!(
            extract_password_from_rule_html("审批意见 abcd这是您的邮箱重置密码"),
            None
        );
    }

    #[test]
    fn password_with_html_wrapper_still_extracts() {
        let html = "<p>审批意见 <span>Zz9!aaQq</span>这是您的邮箱重置密码</p>";
        assert_eq!(
            extract_password_from_rule_html(html).as_deref(),
            Some("Zz9!aaQq")
        );
    }

    #[test]
    fn apply_docs_are_newest_first_and_filtered() {
        let value = json!({"data": {"list": [
            {"processName": "修改邮箱密码申请", "orunid": "old", "createTime": "2026-01-01 08:00"},
            {"processName": "其他事项", "orunid": "skip", "createTime": "2026-03-01 08:00"},
            {"processName": "修改邮箱密码申请", "orunid": "new", "createTime": "2026-12-23 22:12"},
        ]}});
        let since = parse_apply_time("2025-12-01 00:00").unwrap();
        assert_eq!(
            newest_apply_docunids(&value, AFFAIR_NAME, since, 5),
            vec!["new".to_owned(), "old".to_owned()]
        );
        // 本次提交之后的申请才算候选；更早的整条丢掉。
        let later = parse_apply_time("2026-12-01 00:00").unwrap();
        assert_eq!(
            newest_apply_docunids(&value, AFFAIR_NAME, later, 5),
            vec!["new".to_owned()]
        );
        assert!(newest_apply_docunids(&json!({}), AFFAIR_NAME, 0, 5).is_empty());
    }

    #[test]
    fn plain_text_decodes_entities_and_drops_scripts() {
        let text = plain_text("<style>a{b:c}</style><p>A&amp;B &lt;x&gt; &#65;</p>");
        assert_eq!(text, "A&B <x> A");
    }
}
