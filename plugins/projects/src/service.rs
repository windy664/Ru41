//! 项目库管理：扫描 02-Projects 下的项目笔记，对有 `repo:`  frontmatter 的
//! GitHub 项目同步 README 与元数据，让 vault 里的项目目录始终带着仓库现状。
//!
//! 读写纪律：扫描/读笔记走文件系统直读（同 obsidian 索引器）；写 vault 必须
//! 经 `Vault` 端口（单一写入者，git 闭环）。项目笔记是人写的，机器只拥有
//! `Repo-GitHub.md` 一个文件。

use anyhow::Result;
use ru41::adapters::sources::github::{Conditional, GithubClient, GithubRepoMeta};
use ru41::ports::{storage::TaskStore, vault::Vault};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::docs::{DOCS_DIR, DocsClient, render_doc};

/// projects 同步运行时配置（由 ProjectsSection::resolved 解析产出）。
#[derive(Debug, Clone)]
pub struct ProjectsConfig {
    /// vault 根（容器内挂载路径），直读扫描用。
    pub vault_root: PathBuf,
    /// Vault 内项目库根目录（相对路径）。
    pub projects_dir: String,
    pub interval_secs: u64,
    /// GitHub 账号：配置后每日全量同步该账号公开仓库。
    pub github_user: Option<String>,
    /// 仓库最后更新超过该天数自动归入 Archived-已归档。
    pub archive_after_days: u64,
    /// 是否同步仓库里的 markdown 文档（根目录 + doc/、docs/ 下）。
    pub docs_enabled: bool,
}

/// 进行中分组目录名（顶层 英文-中文 约定）。
pub const ACTIVE_DIR: &str = "Active-进行中";
/// 归档分组目录名。
pub const ARCHIVED_DIR: &str = "Archived-已归档";
/// 账号同步的机器文件名（frontmatter 元数据 + README 正文）。
pub const REPO_FILE: &str = "README.md";

/// 一个项目目录 + 它的 GitHub 锚点。
#[derive(Debug, Clone)]
pub struct ProjectEntry {
    /// 目录名即项目名。
    pub name: String,
    /// 相对 vault 的项目目录路径。
    pub rel_dir: String,
    /// 含 `repo:` 行的笔记相对路径（人写，只读）。
    pub note_rel: String,
    /// (owner, repo)。
    pub repo: (String, String),
}

#[derive(Debug, Serialize)]
pub struct ProjectsSyncReport {
    pub scanned: usize,
    pub github_projects: usize,
    /// README 或元数据发生覆写的项目名。
    pub updated: Vec<String>,
    pub errors: Vec<String>,
    pub committed: bool,
}

/// 项目库同步器：低频（默认每日）扫描 + GitHub 拉取 + Vault 覆写。
#[derive(Clone)]
pub struct ProjectsTracker {
    config: ProjectsConfig,
    vault: Arc<dyn Vault>,
    store: Arc<dyn TaskStore>,
    github: GithubClient,
    docs: DocsClient,
}

/// ETag 缓存的 records kind：GitHub 条件请求的配额救生圈。
/// 101 个仓库每轮裸拉是 ~102 次 API 调用，免鉴权配额只有 60 次/时；
/// 带 If-None-Match 后没变的仓库返回 304（不计配额），一轮实际消耗
/// 只剩有变动的仓库。2026-11 之前每轮必打满配额、一半仓库 403。
const ETAG_KIND: &str = "projects_etag";

impl ProjectsTracker {
    pub fn new(config: ProjectsConfig, vault: Arc<dyn Vault>, store: Arc<dyn TaskStore>) -> Self {
        Self {
            config,
            vault,
            store,
            github: GithubClient::new(),
            docs: DocsClient::new(),
        }
    }

    /// 读缓存的 (etag, 缓存负载)；没有缓存或损坏都为 None。
    fn etag_load(&self, id: &str) -> Option<(Option<String>, serde_json::Value)> {
        let doc = self.store.document(ETAG_KIND, id).ok()??;
        let etag = doc.value["etag"].as_str().map(str::to_owned);
        Some((etag, doc.value["payload"].clone()))
    }

    /// 写缓存；冲突/失败只记日志——下一轮重新拉取兜底，不阻断同步。
    fn etag_save(&self, id: &str, etag: Option<&str>, payload: serde_json::Value) {
        let revision = self
            .store
            .document(ETAG_KIND, id)
            .ok()
            .flatten()
            .map(|doc| doc.revision);
        let value = serde_json::json!({ "etag": etag, "payload": payload });
        if let Err(error) = self.store.put_document(ETAG_KIND, id, revision, &value) {
            eprintln!("[projects] etag 缓存写入失败 {id}: {error:#}");
        }
    }

    pub async fn poll_once(&self) -> Result<ProjectsSyncReport> {
        let mut updated = Vec::new();
        let mut errors = Vec::new();
        let mut github_projects = 0usize;
        // 账号同步：配置 github_user 时全量拉取，按 pushed_at 自动分组。
        if let Some(user) = self.config.github_user.clone() {
            match self.sync_account(&user, &mut updated).await {
                Ok(count) => github_projects += count,
                Err(error) => errors.push(format!("account {user}: {error:#}")),
            }
        }
        // 锚点扫描：手工维护的 repo: 笔记（非本账号项目也支持）。
        let entries = self.scan_projects().unwrap_or_else(|error| {
            eprintln!("[projects] scan failed: {error:#}");
            Vec::new()
        });
        github_projects += entries.len();
        for entry in &entries {
            match self.sync_one(entry).await {
                Ok(true) => updated.push(entry.name.clone()),
                Ok(false) => {}
                Err(error) => errors.push(format!("{}: {error:#}", entry.name)),
            }
        }
        let committed = if updated.is_empty() {
            false
        } else {
            self.vault.commit_all("[ru41] projects GitHub 同步")?
        };
        if committed {
            self.vault.push()?;
        }
        Ok(ProjectsSyncReport {
            scanned: self.count_project_dirs().unwrap_or(0),
            github_projects,
            updated,
            errors,
            committed,
        })
    }

    /// 账号全量同步：列出用户公开仓库，按 pushed_at 是否超过
    /// archive_after_days 决定落 Active-进行中 还是 Archived-已归档；
    /// 已在另一组的目录先写新位置再删旧文件（git mv 语义）。
    /// 返回成功同步的仓库数。
    async fn sync_account(&self, user: &str, updated: &mut Vec<String>) -> Result<usize> {
        let cache_id = format!("user:{user}");
        let cached = self.etag_load(&cache_id);
        let outcome = self
            .github
            .list_user_repos_conditional(user, cached.as_ref().and_then(|(e, _)| e.as_deref()))
            .await;
        // 限流等错误有缓存就降级沿用——清单一天前的也够用，报错空转才是浪费。
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                let Some((_, payload)) = cached.clone() else {
                    return Err(error);
                };
                eprintln!("[projects] 仓库清单拉取失败，沿用缓存清单: {error:#}");
                Conditional::Fresh(serde_json::from_value(payload)?, None)
            }
        };
        let repos = match outcome {
            Conditional::Fresh(repos, new_etag) => {
                self.etag_save(
                    &cache_id,
                    new_etag.as_deref(),
                    serde_json::to_value(&repos)?,
                );
                repos
            }
            Conditional::NotModified => {
                let Some((_, payload)) = cached else {
                    anyhow::bail!("304 但本地无缓存（缓存被清？），下轮重新拉取");
                };
                serde_json::from_value(payload)?
            }
        };
        let cutoff = ru41::util::now() - (self.config.archive_after_days as i64) * 86_400;
        let mut synced = 0usize;
        for meta in &repos {
            let name = meta
                .full_name
                .rsplit('/')
                .next()
                .unwrap_or(&meta.full_name)
                .to_owned();
            // 分组判定的 pushed_at：新鲜元数据优先；限流期（API/HTML 都受限）
            // 回退读已同步 README.md 的 frontmatter——分类在限流 drought 里保持稳定，
            // 不会因为取不到时间戳把一切默认成"进行中"。
            let pushed_at = if meta.pushed_at.is_empty() {
                self.vault
                    .read_file(&format!(
                        "{}/{ACTIVE_DIR}/{name}/{REPO_FILE}",
                        self.config.projects_dir
                    ))?
                    .and_then(|text| frontmatter_value(&text, "pushed_at"))
                    .or_else(|| {
                        self.vault
                            .read_file(&format!(
                                "{}/{ARCHIVED_DIR}/{name}/{REPO_FILE}",
                                self.config.projects_dir
                            ))
                            .ok()
                            .flatten()
                            .and_then(|text| frontmatter_value(&text, "pushed_at"))
                    })
                    .unwrap_or_default()
            } else {
                meta.pushed_at.clone()
            };
            let stale = if pushed_at.is_empty() {
                false
            } else {
                chrono::DateTime::parse_from_rfc3339(&pushed_at)
                    .map(|dt| dt.timestamp() < cutoff)
                    .unwrap_or(false)
            };
            let group = if meta.archived || stale {
                ARCHIVED_DIR
            } else {
                ACTIVE_DIR
            };
            let entry = ProjectEntry {
                rel_dir: format!("{}/{group}/{name}", self.config.projects_dir),
                note_rel: "github-account".into(),
                repo: {
                    let mut parts = meta.full_name.split('/');
                    (
                        parts.next().unwrap_or(user).to_owned(),
                        parts.next().unwrap_or_default().to_owned(),
                    )
                },
                name,
            };
            let other = if group == ACTIVE_DIR {
                ARCHIVED_DIR
            } else {
                ACTIVE_DIR
            };
            let stale_path = format!(
                "{}/{other}/{}/{REPO_FILE}",
                self.config.projects_dir, entry.name
            );
            let mut write_ok = false;
            match self.sync_one(&entry).await {
                Ok(true) => {
                    updated.push(entry.name.clone());
                    write_ok = true;
                }
                Ok(false) => write_ok = true,
                Err(error) => {
                    eprintln!("[projects] {} 同步失败: {error:#}", entry.name);
                    // 同步失败（限流等）但旧位置有内容：原样搬到新分组，
                    // 保证迁移不丢数据；元数据下次限流缓解时再刷新。
                    if let Ok(Some(content)) = self.vault.read_file(&stale_path) {
                        let target = format!("{}/{REPO_FILE}", entry.rel_dir);
                        if self.vault.write_file(&target, &content).is_ok() {
                            write_ok = true;
                        }
                    }
                }
            }
            synced += 1;
            // 分组迁移：只有新位置确认有内容后才动旧目录——先删后写会把
            // 限流期的仓库内容整个抹掉。整目录搬迁（GitHub-Docs、人写笔记
            // 一起带走），不是只删 README.md。
            if write_ok && self.migrate_group(&entry, other)? {
                updated.push(format!("{}（移至 {group}）", entry.name));
            }
        }
        Ok(synced)
    }

    /// 分组迁移：把旧分组目录的全部剩余文件搬到新位置（GitHub-Docs、人写
    /// 笔记一起带走），再清掉旧目录。此前只删 README.md，剩下的文件让旧
    /// 目录死而复生——Active/Archived 两边各挂一份（2026-11-08 实测服务器
    /// 上 37 个重复目录）。目标已有同名文件时保留新位置版本，不互相覆盖。
    /// 返回是否有实际文件搬迁（空幽灵目录只清理不算迁移）。
    fn migrate_group(&self, entry: &ProjectEntry, other: &str) -> Result<bool> {
        let old_rel = format!("{}/{other}/{}", self.config.projects_dir, entry.name);
        let old_root = self.config.vault_root.join(&old_rel);
        if !old_root.is_dir() {
            return Ok(false);
        }
        let mut migrated = false;
        let mut stack = vec![old_root.clone()];
        while let Some(dir) = stack.pop() {
            for item in std::fs::read_dir(&dir)?.flatten() {
                let path = item.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path
                    .strip_prefix(&old_root)
                    .map_err(anyhow::Error::from)?
                    .to_string_lossy()
                    .replace('\\', "/");
                let data = std::fs::read(&path)?;
                let target = format!("{}/{rel}", entry.rel_dir);
                if self.vault.read_bytes(&target)?.is_none() {
                    self.vault.write_bytes(&target, &data)?;
                }
                self.vault.remove_file(&format!("{old_rel}/{rel}"))?;
                migrated = true;
            }
        }
        // 清残余空目录：git 不跟踪空目录，但服务器工作区会留幽灵目录。
        let _ = std::fs::remove_dir_all(&old_root);
        Ok(migrated)
    }

    /// 扫描项目库：projects_dir/<分组>/<项目>/ 下找带 `repo:` 的手工锚点笔记。
    /// 账号同步的目录没有锚点笔记，不会被扫到，互不干扰。
    fn scan_projects(&self) -> Result<Vec<ProjectEntry>> {
        let mut entries = Vec::new();
        for group in [ACTIVE_DIR, ARCHIVED_DIR] {
            let root = self
                .config
                .vault_root
                .join(&self.config.projects_dir)
                .join(group);
            let Ok(projects) = std::fs::read_dir(&root) else {
                continue;
            };
            for project in projects.flatten() {
                if !project.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let name = project.file_name().to_string_lossy().into_owned();
                let found =
                    find_repo_note(&project.path(), &self.config.projects_dir, group, &name);
                let Some((note_rel, repo)) = found else {
                    continue;
                };
                entries.push(ProjectEntry {
                    rel_dir: format!("{}/{group}/{name}", self.config.projects_dir),
                    name,
                    note_rel,
                    repo,
                });
            }
        }
        entries.sort_by(|a, b| a.rel_dir.cmp(&b.rel_dir));
        Ok(entries)
    }

    fn count_project_dirs(&self) -> Result<usize> {
        let mut count = 0usize;
        for group in [ACTIVE_DIR, ARCHIVED_DIR] {
            let root = self
                .config
                .vault_root
                .join(&self.config.projects_dir)
                .join(group);
            let Ok(projects) = std::fs::read_dir(&root) else {
                continue;
            };
            count += projects
                .flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .count();
        }
        Ok(count)
    }

    /// 同步单个项目：README + 元数据渲染后与 vault 现状比对，变化才覆写。
    /// 返回 true 表示发生了写入。
    /// 元数据拉取失败（api.github.com 限流等）不致命：保留旧 frontmatter
    /// 元数据只更新 README；首次同步没有旧文件兜底才算失败。
    async fn sync_one(&self, entry: &ProjectEntry) -> Result<bool> {
        let (owner, repo) = &entry.repo;
        let target = format!("{}/{REPO_FILE}", entry.rel_dir);
        let existing = self.vault.read_file(&target)?;
        let cache_id = format!("{owner}/{repo}");
        let cached = self.etag_load(&cache_id);
        let mut not_modified = false;
        let meta = match self
            .github
            .repo_meta_conditional(owner, repo, cached.as_ref().and_then(|(e, _)| e.as_deref()))
            .await
        {
            Ok(Conditional::Fresh(meta, new_etag)) => {
                self.etag_save(
                    &cache_id,
                    new_etag.as_deref(),
                    serde_json::to_value(&meta)?,
                );
                Some(meta)
            }
            Ok(Conditional::NotModified) => {
                not_modified = true;
                cached
                    .and_then(|(_, payload)| serde_json::from_value(payload).ok())
            }
            Err(error) => {
                eprintln!(
                    "[projects] {} meta 拉取失败，沿用旧元数据: {error:#}",
                    entry.name
                );
                None
            }
        };
        // 304 且 vault 已有成品：README/文档也不可能变（pushed_at 没动），
        // 整仓跳过——这一轮对它的配额与流量消耗归零。
        if not_modified && existing.is_some() {
            return Ok(false);
        }
        let default_branch = meta
            .as_ref()
            .map(|m| m.default_branch.as_str())
            .unwrap_or("main");
        let readme = self
            .github
            .readme(owner, repo, default_branch)
            .await
            .unwrap_or_else(|error| {
                eprintln!("[projects] {} readme skipped: {error:#}", entry.name);
                String::new()
            });
        let rendered = match &meta {
            Some(meta) => render_repo_note(&entry.note_rel, owner, repo, meta, &readme),
            None => {
                let Some(current) = &existing else {
                    anyhow::bail!("github meta 拉取失败且无历史文件兜底");
                };
                // 保留旧 frontmatter（元数据可能过时，但比报错强），只换正文。
                let frontmatter = current
                    .split_once("\n---\n")
                    .map(|(head, _)| head.to_owned())
                    .unwrap_or_else(|| current.clone());
                format!("{frontmatter}\n---\n\n{readme}\n")
            }
        };
        let mut changed = false;
        if existing.as_deref() != Some(rendered.as_str()) {
            self.vault.write_file(&target, &rendered)?;
            changed = true;
        }
        // 仓库文档：根目录与 doc/、docs/ 下的 markdown 一起抓下来。
        // 文档同步失败不拖累 README——两者是独立的东西。
        if self.config.docs_enabled {
            match self.sync_repo_docs(entry, default_branch).await {
                Ok(doc_changed) => changed |= doc_changed,
                Err(error) => eprintln!("[projects] {} 文档同步失败: {error:#}", entry.name),
            }
        }
        Ok(changed)
    }

    /// 同步仓库里的 markdown 文档到项目的 `GitHub-Docs/` 子目录。
    ///
    /// 目录是机器专属：人写的笔记落项目目录的其他文件，不会被覆盖。
    /// 上游删掉的文件这里也跟着删——否则 vault 里会攒一堆僵尸文档。
    async fn sync_repo_docs(&self, entry: &ProjectEntry, branch: &str) -> Result<bool> {
        let (owner, repo) = &entry.repo;
        // 清单与正文必须同一个分支：清单接口会自动落到能用的分支上。
        let (branch, paths) = self.docs.list_markdown(owner, repo, branch).await?;
        let mut changed = false;
        let mut wanted: Vec<String> = Vec::new();
        for path in &paths {
            let body = match self.docs.fetch(owner, repo, &branch, path).await {
                Ok(body) => body,
                Err(error) => {
                    eprintln!("[projects] {} 文档 {path} 抓取失败: {error:#}", entry.name);
                    continue;
                }
            };
            wanted.push(path.clone());
            let relative = format!("{}/{}/{path}", entry.rel_dir, DOCS_DIR);
            let rendered = render_doc(&format!("{owner}/{repo}"), &branch, path, &body);
            if self.vault.read_file(&relative)?.as_deref() == Some(rendered.as_str()) {
                continue;
            }
            self.vault.write_file(&relative, &rendered)?;
            changed = true;
        }
        // 清理上游已删除的文档
        let prefix = format!("{}/{}/", entry.rel_dir, DOCS_DIR);
        if let Ok(head) = self.vault.remote_head()
            && let Ok(existing) = self.vault.list_files(&head, &prefix)
        {
            for file in existing {
                let relative = file.trim_start_matches('/');
                let Some(sub) = relative.strip_prefix(&prefix) else {
                    continue;
                };
                if !wanted.iter().any(|w| w == sub) && self.vault.remove_file(relative)? {
                    changed = true;
                }
            }
        }
        Ok(changed)
    }
}

impl ru41::ingress::schedule::SimplePollJob for ProjectsTracker {
    type Report = ProjectsSyncReport;

    fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.config.interval_secs)
    }

    async fn poll(&self) -> anyhow::Result<Self::Report> {
        self.poll_once().await
    }
}

/// 在项目目录里找第一个 frontmatter 带 `repo: https://github.com/...` 的笔记。
/// 跳过机器拥有的 Repo-GitHub.md。
fn find_repo_note(
    project_dir: &Path,
    projects_dir: &str,
    group: &str,
    name: &str,
) -> Option<(String, (String, String))> {
    let notes = std::fs::read_dir(project_dir).ok()?.flatten();
    for note in notes {
        let file_name = note.file_name().to_string_lossy().into_owned();
        if !file_name.ends_with(".md")
            || matches!(file_name.as_str(), "Repo-GitHub.md" | "README.md")
        {
            continue;
        }
        let text = std::fs::read_to_string(note.path()).ok()?;
        let Some(repo_url) = frontmatter_repo(&text) else {
            continue;
        };
        let Some(repo) = GithubClient::parse_repo(&repo_url) else {
            continue;
        };
        return Some((format!("{projects_dir}/{group}/{name}/{file_name}"), repo));
    }
    None
}

/// 从 frontmatter 提取任意字段值（容忍引号）。
fn frontmatter_value(text: &str, key: &str) -> Option<String> {
    let body = text.strip_prefix("---")?;
    let end = body.find("\n---")?;
    let prefix = format!("{key}:");
    for line in body[..end].lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix(&prefix) {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// 从笔记文本的 frontmatter 提取 `repo:` 值（容忍引号）；无 frontmatter 或无该行返回 None。
fn frontmatter_repo(text: &str) -> Option<String> {
    let body = text.strip_prefix("---")?;
    let end = body.find("\n---")?;
    for line in body[..end].lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("repo:") {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// Repo-GitHub.md 渲染：机器元数据 frontmatter + README 原文。
fn render_repo_note(
    note_rel: &str,
    owner: &str,
    repo: &str,
    meta: &GithubRepoMeta,
    readme: &str,
) -> String {
    let mut out = String::new();
    out.push_str("---\n");
    out.push_str(&format!("project_note: {note_rel}\n"));
    out.push_str(&format!("repo: https://github.com/{owner}/{repo}\n"));
    if let Some(desc) = &meta.description {
        out.push_str(&format!("description: {}\n", desc.replace('\n', " ")));
    }
    out.push_str(&format!("stars: {}\n", meta.stargazers_count));
    out.push_str(&format!("open_issues: {}\n", meta.open_issues_count));
    out.push_str(&format!("pushed_at: {}\n", meta.pushed_at));
    out.push_str(&format!("archived: {}\n", meta.archived));
    out.push_str(&format!("default_branch: {}\n", meta.default_branch));
    out.push_str("---\n\n");
    out.push_str(
        "> 本文件由 Ru41 从 GitHub 自动同步（README + 仓库元数据），请勿手改；\n\
         > 项目目标、进度、你的思考写在本目录其他笔记。\n\n",
    );
    out.push_str(&format!("# {} · GitHub 快照\n\n", meta.full_name));
    out.push_str(readme.trim_end());
    out.push('\n');
    out
}

#[cfg(test)]
mod tests {
    use super::{find_repo_note, frontmatter_repo};

    #[test]
    fn frontmatter_repo_extracts_github_url() {
        let text =
            "---\nname: Ru41\nrepo: https://github.com/windy664/Ru41\nstatus: active\n---\n# 正文";
        assert_eq!(
            frontmatter_repo(text).as_deref(),
            Some("https://github.com/windy664/Ru41")
        );
        let quoted = "---\nrepo: \"https://github.com/o/r\"\n---\n";
        assert_eq!(
            frontmatter_repo(quoted).as_deref(),
            Some("https://github.com/o/r")
        );
        assert!(frontmatter_repo("# 没有 frontmatter").is_none());
        assert!(frontmatter_repo("---\nname: x\n---\n").is_none());
    }

    #[test]
    fn repo_note_skips_machine_file_and_non_github() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Repo-GitHub.md"),
            "---\nrepo: https://github.com/o/r\n---\n",
        )
        .unwrap();
        // 机器文件被跳过 → None。
        assert!(find_repo_note(dir.path(), "P", "G", "n").is_none());
        std::fs::write(
            dir.path().join("笔记.md"),
            "---\nrepo: https://example.com/a/b\n---\n",
        )
        .unwrap();
        // 非 GitHub 链接不算 GitHub 项目。
        assert!(find_repo_note(dir.path(), "P", "G", "n").is_none());
        std::fs::write(
            dir.path().join("项目笔记.md"),
            "---\nrepo: https://github.com/o/r\n---\n# Ru41\n",
        )
        .unwrap();
        let (rel, repo) = find_repo_note(dir.path(), "P", "G", "n").unwrap();
        assert_eq!(rel, "P/G/n/项目笔记.md");
        assert_eq!(repo, ("o".to_string(), "r".to_string()));
    }
}
