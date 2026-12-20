//! 凭据托管应用服务：唯一标识寻址、真值注入、输出掩码与使用审计。
//!
//! 这是 `ru41 secret` CLI 与 Rust SDK 共用的实现；入口层只做参数解析与打印，
//! 不再各自复刻寻址/掩码/审计逻辑。
//!
//! ## 安全边界
//!
//! - [`SecretService::plaintext`] 会把真值交给调用方（网关出站解封、人工排查）；
//!   **给模型用的路径不要调它**，模型侧只应拿到标识并用 [`SecretService::exec`]。
//! - `exec` 把真值注入子进程环境变量，stdout/stderr 里的真值一律掩码；
//!   审计只记标识、命令（同样掩码后截断）与退出码。

use crate::{domain::credential as cred, ports::storage::TaskStore};
use anyhow::{Context, Result, bail};
use std::{process::Stdio, sync::Arc};
use tokio::process::Command as TokioCommand;

/// stdout/stderr 里真值的替换文本。
pub const MASK: &str = "••••••••";
/// 使用审计的记录类别。
pub const AUDIT_KIND: &str = "credential_audit";

/// 凭据名单里的一行：只有标识与标签，不含真值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretEntry {
    pub id: String,
    pub label: String,
}

/// 一次凭据使用审计。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    /// Unix 秒。
    pub at: i64,
    pub credential_ids: Vec<String>,
    pub command: String,
    pub exit_code: Option<i32>,
}

/// 一次 `exec` 的结果：输出已掩码，调用方可以直接展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutcome {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    /// 本次注入的凭据标识（顺序与 `--id` 一致）。
    pub credential_ids: Vec<String>,
}

/// 凭据服务：无状态，围绕 [`TaskStore`] 的 `credential` 记录工作。
#[derive(Clone)]
pub struct SecretService {
    store: Arc<dyn TaskStore>,
}

impl SecretService {
    pub fn new(store: Arc<dyn TaskStore>) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &Arc<dyn TaskStore> {
        &self.store
    }

    /// 按标识、唯一标签或别名解析一条凭据的元信息。
    ///
    /// 重复标签/别名返回歧义错误（宁可不给，也不拿错一条）。
    pub fn resolve(&self, selector: &str) -> Result<Option<SecretEntry>> {
        Ok(self.resolve_document(selector)?.map(|doc| SecretEntry {
            id: doc.id,
            label: doc.value["label"].as_str().unwrap_or_default().to_owned(),
        }))
    }

    /// 新增一条凭据，返回生成的唯一标识。
    pub fn set(&self, label: &str, value: &str) -> Result<String> {
        let label = label.trim();
        if value.is_empty() {
            bail!("凭据值不能为空");
        }
        let id = cred::new_id();
        self.store.put_document(
            cred::KIND,
            &id,
            None,
            &serde_json::json!({
                "value": value,
                "label": label,
                "updated_at": crate::util::now(),
            }),
        )?;
        Ok(id)
    }

    /// 列出全部有效凭据的「标识 + 标签」，按标识排序。
    pub fn list(&self) -> Result<Vec<SecretEntry>> {
        let mut rows: Vec<SecretEntry> = self
            .store
            .documents(cred::KIND, 500)?
            .into_iter()
            .filter(is_live)
            .map(|doc| SecretEntry {
                id: doc.id,
                label: doc.value["label"].as_str().unwrap_or_default().to_owned(),
            })
            .collect();
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(rows)
    }

    /// 删除一条凭据（墓碑标记，立刻对 `resolve`/`list`/解封不可见）。
    pub fn delete(&self, selector: &str) -> Result<String> {
        let doc = self
            .resolve_document(selector)?
            .with_context(|| format!("凭据不存在或已删除：{selector}"))?;
        self.store.put_document(
            cred::KIND,
            &doc.id,
            Some(doc.revision),
            &serde_json::json!({
                "deleted": true,
                "label": doc.value["label"].clone(),
                "updated_at": crate::util::now(),
            }),
        )?;
        Ok(doc.id)
    }

    /// 取真值明文。
    ///
    /// ⚠️ 只给网关出站解封、`secret get --allow-plain` 这类宿主/人工路径用。
    /// 模型上下文里只该有标识；模型执行命令请走 [`Self::exec`]。
    pub fn plaintext(&self, selector: &str) -> Result<String> {
        let doc = self
            .resolve_document(selector)?
            .with_context(|| format!("凭据不存在或已删除：{selector}"))?;
        let value = doc.value["value"].as_str().unwrap_or_default().to_owned();
        if value.is_empty() {
            bail!("凭据为空：{}", doc.id);
        }
        Ok(value)
    }

    /// 出站解封：把文本里的凭据标识换成真值。
    ///
    /// 与网关出站走**同一份**实现（`domain::credential::unseal_text`）。
    pub fn unseal(&self, text: &str) -> String {
        cred::unseal_text(self.store.as_ref(), text)
    }

    /// 凭据使用审计，按时间倒序，最多 `limit` 条。
    pub fn audit(&self, limit: usize) -> Result<Vec<AuditEntry>> {
        let mut rows: Vec<AuditEntry> = self
            .store
            .documents(AUDIT_KIND, 500)?
            .into_iter()
            .map(|doc| AuditEntry {
                at: doc.value["at"].as_i64().unwrap_or_default(),
                credential_ids: doc.value["credential_ids"]
                    .as_array()
                    .map(|ids| {
                        ids.iter()
                            .filter_map(|v| v.as_str())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default(),
                command: doc.value["command"].as_str().unwrap_or_default().to_owned(),
                exit_code: doc.value["exit_code"]
                    .as_i64()
                    .and_then(|code| i32::try_from(code).ok()),
            })
            .collect();
        rows.sort_by_key(|a| std::cmp::Reverse(a.at));
        rows.truncate(limit);
        Ok(rows)
    }

    /// 用凭据执行命令：真值注入环境变量，stdout/stderr 掩码，写审计。
    ///
    /// 第一条进 `RU41_SECRET`，其余进 `RU41_SECRET_2`、`RU41_SECRET_3`…
    /// 另外注入 `RU41_SECRET_ID` / `RU41_SECRET_IDS` 便于子进程识别。
    ///
    /// 第一条命令是 `sh`/`bash`/`zsh` 时按原样执行；否则按 `sh -c "<join>"`
    /// 执行，保留管道、重定向与变量展开。
    pub async fn exec(&self, selectors: &[String], command: &[String]) -> Result<ExecOutcome> {
        if command.is_empty() {
            bail!("用法：secret exec --id <标识> -- <命令>");
        }
        let docs = self.load_for_exec(selectors)?;
        let (values, ids) = split_values(&docs);

        let mut cmd = tokio_command(command);
        inject(&mut cmd, &values, &ids);
        let output = cmd.output().await.context("执行命令失败")?;
        let stdout = scrub(&String::from_utf8_lossy(&output.stdout), &values);
        let stderr = scrub(&String::from_utf8_lossy(&output.stderr), &values);
        let exit_code = output.status.code().unwrap_or(1);
        self.record_audit(&ids, command, &values, output.status.code())?;
        Ok(ExecOutcome {
            stdout,
            stderr,
            exit_code,
            credential_ids: ids,
        })
    }

    /// [`Self::exec`] 的阻塞版本：不依赖调用方已有 tokio runtime，
    /// 适合普通 Rust 程序/同步 CLI。语义与掩码规则完全一致。
    pub fn exec_blocking(&self, selectors: &[String], command: &[String]) -> Result<ExecOutcome> {
        if command.is_empty() {
            bail!("用法：secret exec --id <标识> -- <命令>");
        }
        let docs = self.load_for_exec(selectors)?;
        let (values, ids) = split_values(&docs);

        let mut cmd = std_command(command);
        inject_std(&mut cmd, &values, &ids);
        let output = cmd.output().context("执行命令失败")?;
        let stdout = scrub(&String::from_utf8_lossy(&output.stdout), &values);
        let stderr = scrub(&String::from_utf8_lossy(&output.stderr), &values);
        let exit_code = output.status.code().unwrap_or(1);
        self.record_audit(&ids, command, &values, output.status.code())?;
        Ok(ExecOutcome {
            stdout,
            stderr,
            exit_code,
            credential_ids: ids,
        })
    }

    fn resolve_document(&self, selector: &str) -> Result<Option<crate::domain::records::Document>> {
        let doc = cred::resolve(self.store.as_ref(), selector)?;
        Ok(doc.filter(is_live))
    }

    fn load_for_exec(&self, selectors: &[String]) -> Result<Vec<crate::domain::records::Document>> {
        if selectors.is_empty() {
            bail!("至少给一条凭据：--id <标识>");
        }
        let mut docs = Vec::with_capacity(selectors.len());
        for selector in selectors {
            let Some(doc) = self.resolve_document(selector)? else {
                bail!("凭据不存在或已删除：{selector}");
            };
            if doc.value["value"].as_str().is_none_or(str::is_empty) {
                bail!("凭据为空：{}", doc.id);
            }
            docs.push(doc);
        }
        Ok(docs)
    }

    fn record_audit(
        &self,
        ids: &[String],
        command: &[String],
        values: &[String],
        exit_code: Option<i32>,
    ) -> Result<()> {
        let audit_id = format!("{}-{}", crate::util::now(), ids.join("_"));
        let command = scrub(&command.join(" "), values)
            .chars()
            .take(200)
            .collect::<String>();
        // 审计是旁路：写失败不应该把「命令已经执行成功」改写成失败。
        // 但静默失败不可接受——至少把原因打到 stderr（调用方可见）。
        if let Err(error) = self.store.put_document(
            AUDIT_KIND,
            &audit_id,
            None,
            &serde_json::json!({
                "credential_ids": ids,
                "command": command,
                "at": crate::util::now(),
                "exit_code": exit_code,
            }),
        ) {
            eprintln!("[secret] 审计写入失败：{error:#}");
        }
        Ok(())
    }
}

fn is_live(doc: &crate::domain::records::Document) -> bool {
    doc.value["deleted"].as_bool() != Some(true)
}

fn split_values(docs: &[crate::domain::records::Document]) -> (Vec<String>, Vec<String>) {
    let values: Vec<String> = docs
        .iter()
        .map(|doc| doc.value["value"].as_str().unwrap_or_default().to_owned())
        .collect();
    let ids: Vec<String> = docs.iter().map(|doc| doc.id.clone()).collect();
    (values, ids)
}

fn tokio_command(command: &[String]) -> TokioCommand {
    match command.first().map(String::as_str) {
        Some("sh") | Some("bash") | Some("zsh") => {
            let mut cmd = TokioCommand::new(&command[0]);
            cmd.args(&command[1..]);
            cmd
        }
        _ => {
            let mut cmd = TokioCommand::new("sh");
            cmd.arg("-c").arg(command.join(" "));
            cmd
        }
    }
}

fn std_command(command: &[String]) -> std::process::Command {
    match command.first().map(String::as_str) {
        Some("sh") | Some("bash") | Some("zsh") => {
            let mut cmd = std::process::Command::new(&command[0]);
            cmd.args(&command[1..]);
            cmd
        }
        _ => {
            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c").arg(command.join(" "));
            cmd
        }
    }
}

fn inject(cmd: &mut TokioCommand, values: &[String], ids: &[String]) {
    cmd.env("RU41_SECRET_ID", ids.first().cloned().unwrap_or_default());
    cmd.env("RU41_SECRET_IDS", ids.join(","));
    for (index, value) in values.iter().enumerate() {
        cmd.env(secret_var(index), value);
    }
    cmd.stdin(Stdio::null());
}

fn inject_std(cmd: &mut std::process::Command, values: &[String], ids: &[String]) {
    cmd.env("RU41_SECRET_ID", ids.first().cloned().unwrap_or_default());
    cmd.env("RU41_SECRET_IDS", ids.join(","));
    for (index, value) in values.iter().enumerate() {
        cmd.env(secret_var(index), value);
    }
    cmd.stdin(Stdio::null());
}

fn secret_var(index: usize) -> String {
    if index == 0 {
        "RU41_SECRET".to_owned()
    } else {
        format!("RU41_SECRET_{}", index + 1)
    }
}

fn scrub(text: &str, values: &[String]) -> String {
    let mut out = text.to_owned();
    for value in values {
        if !value.is_empty() {
            out = out.replace(value, MASK);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::database::sqlite::SqliteTaskStore;

    fn fixture() -> (SecretService, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn TaskStore> =
            Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
        (SecretService::new(store), dir)
    }

    #[test]
    fn set_list_delete_roundtrip() {
        let (service, _dir) = fixture();
        let id = service.set("ftp", "s3cret-pw").unwrap();
        assert!(crate::domain::credential::is_id(&id));

        let listed = service.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].label, "ftp");

        assert_eq!(service.plaintext(&id).unwrap(), "s3cret-pw");
        assert_eq!(service.plaintext("ftp").unwrap(), "s3cret-pw");

        assert_eq!(service.delete("ftp").unwrap(), id);
        assert!(service.resolve(&id).unwrap().is_none());
        assert!(service.list().unwrap().is_empty());
        assert!(service.plaintext(&id).is_err());
    }

    #[test]
    fn unseal_replaces_identifier_only() {
        let (service, _dir) = fixture();
        let id = service.set("上传作业", "s3cret-pw").unwrap();
        let out = service.unseal(&format!("密码是 {id}，标签「上传作业」不动"));
        assert!(out.contains("s3cret-pw"));
        assert!(out.contains("标签「上传作业」不动"));
    }

    #[test]
    fn exec_blocking_injects_and_masks() {
        let (service, _dir) = fixture();
        let id = service.set("token", "top-secret").unwrap();
        let outcome = service
            .exec_blocking(
                std::slice::from_ref(&id),
                &[
                    "sh".into(),
                    "-c".into(),
                    "printf %s \"$RU41_SECRET\"; printf %s \"$RU41_SECRET_ID\" >&2".into(),
                ],
            )
            .unwrap();
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.stdout, MASK);
        assert_eq!(outcome.stderr, id);
        assert_eq!(outcome.credential_ids, vec![id.clone()]);

        let audit = service.audit(10).unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].credential_ids, vec![id]);
        assert!(!audit[0].command.contains("top-secret"));
    }

    #[test]
    fn exec_requires_existing_credentials() {
        let (service, _dir) = fixture();
        let err = service
            .exec_blocking(&["cred_aaaaaaaaaaaa".into()], &["true".into()])
            .unwrap_err();
        assert!(err.to_string().contains("不存在"));
    }
}
