//! Vault 的 **gix 只读/历史子集**（git→gitoxide 迁移第一步）。
//!
//! 现状：GitVault 全部走 `git` 子进程。本实现用 `gix` 直接读对象库，
//! 覆盖「读历史 / 列文件 / 读某提交的文件 / 祖先判断」这组只读操作；
//! **写、远端、rebase/merge 仍委托 GitVault**（`git` CLI），行为与原来一致。
//!
//! 迁移开关（实验）：`RU41_VAULT_BACKEND=gix`。默认仍是 CLI 实现，
//! 避免在没跑过对照回归前改变生产语义。对照测试：`tests/vault_gix.rs`
//! 对同一个仓库逐项比较两个实现的结果。
//!
//! 下一步（未做）：把 `commit_all`（暂存 + 提交）与 `changed_*` 之外的历史
//! 遍历迁到 gix，再逐个接管 fetch/push/rebase/merge。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use gix::bstr::BStr;

use super::vault::GitVault;
use crate::ports::vault::{InboxMove, SyncOutcome, Vault};

pub struct GixVault {
    /// 委托实现：写文件（带锁）、提交、同步、远端都还走它。
    cli: GitVault,
    path: PathBuf,
}

impl GixVault {
    pub fn new(
        path: impl Into<PathBuf>,
        remote: impl Into<String>,
        branch: impl Into<String>,
    ) -> Self {
        let path = path.into();
        Self {
            cli: GitVault::new(path.clone(), remote, branch),
            path,
        }
    }

    fn repo(&self) -> Result<gix::Repository> {
        gix::open(&self.path)
            .with_context(|| format!("gix 打开 Vault 失败：{}", self.path.display()))
    }

    fn tree_at<'a>(&self, repo: &'a gix::Repository, at: &str) -> Result<gix::Tree<'a>> {
        let id = repo
            .rev_parse_single(BStr::new(at))
            .with_context(|| format!("gix 解析引用失败：{at}"))?;
        repo.find_commit(id)?
            .tree()
            .with_context(|| format!("gix 读取 {at} 的 tree 失败"))
    }
}

impl GixVault {
    /// `rewrites=true` 对应 git 默认的重命名检测，`false` 对应 `--no-renames`。
    fn diff_entries(&self, from: &str, to: &str, rewrites: bool) -> Result<Vec<(String, bool)>> {
        let repo = self.repo()?;
        let old = self.tree_at(&repo, from)?;
        let new = self.tree_at(&repo, to)?;
        let mut options = gix::diff::Options::default();
        if rewrites {
            options.track_rewrites(Some(gix::diff::Rewrites::default()));
        }
        let changes = repo.diff_tree_to_tree(Some(&old), Some(&new), Some(options))?;
        let mut out = Vec::with_capacity(changes.len());
        for change in changes {
            let path = path_string(change.location());
            // tree diff 会给出目录级条目；`git diff --name-only` 只列文件。
            let is_blob = |tree: &gix::Tree<'_>| -> bool {
                tree.lookup_entry_by_path(Path::new(&path))
                    .ok()
                    .flatten()
                    .is_some_and(|entry| entry.mode().is_blob())
            };
            if !is_blob(&new) && !is_blob(&old) {
                continue;
            }
            let deleted = matches!(
                change,
                gix::object::tree::diff::ChangeDetached::Deletion { .. }
            );
            out.push((path, deleted));
        }
        Ok(out)
    }
}

fn path_string(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

impl Vault for GixVault {
    // ---- gix 实现（只读/历史子集） ------------------------------------
    fn head_sha(&self) -> Result<String> {
        let repo = self.repo()?;
        Ok(repo
            .head_id()
            .context("gix 读取 HEAD 失败（仓库可能还没有提交）")?
            .to_string())
    }

    fn head_subject(&self, sha: &str) -> Result<String> {
        let repo = self.repo()?;
        let id = repo
            .rev_parse_single(BStr::new(sha))
            .with_context(|| format!("gix 解析提交失败：{sha}"))?;
        let commit = repo.find_commit(id)?;
        let raw = commit.message_raw()?;
        Ok(String::from_utf8_lossy(raw)
            .lines()
            .next()
            .map(|line| line.trim().to_owned())
            .unwrap_or_default())
    }

    fn changed_files(&self, from: &str, to: &str) -> Result<Vec<String>> {
        // `git diff --name-only` 默认开重命名检测：只列新路径。
        Ok(self
            .diff_entries(from, to, true)?
            .into_iter()
            .map(|(path, _)| path)
            .collect())
    }

    fn changed_entries(&self, from: &str, to: &str) -> Result<Vec<(String, bool)>> {
        // `git diff --name-status --no-renames`：重命名 = 旧路径删除 + 新路径新增。
        self.diff_entries(from, to, false)
    }

    fn list_files(&self, at: &str, prefix: &str) -> Result<Vec<String>> {
        let repo = self.repo()?;
        let tree = self.tree_at(&repo, at)?;
        let mut files: Vec<String> = tree
            .traverse()
            .breadthfirst
            .files()?
            .into_iter()
            .filter(|entry| entry.mode.is_blob())
            .map(|entry| path_string(&entry.filepath))
            .filter(|path| prefix.is_empty() || path.starts_with(prefix))
            .collect();
        files.sort();
        Ok(files)
    }

    fn read_file_at(&self, at: &str, relative: &str) -> Result<Option<String>> {
        let repo = self.repo()?;
        let tree = self.tree_at(&repo, at)?;
        let Some(entry) = tree.lookup_entry_by_path(Path::new(relative))? else {
            return Ok(None);
        };
        let object = entry.object()?;
        let Ok(blob) = object.try_into_blob() else {
            return Ok(None);
        };
        Ok(Some(String::from_utf8_lossy(&blob.data).into_owned()))
    }

    fn is_ancestor(&self, ancestor: &str, other: &str) -> Result<bool> {
        let repo = self.repo()?;
        let ancestor = repo
            .rev_parse_single(BStr::new(ancestor))
            .with_context(|| format!("gix 解析提交失败：{ancestor}"))?
            .detach();
        let other = repo
            .rev_parse_single(BStr::new(other))
            .with_context(|| format!("gix 解析提交失败：{other}"))?
            .detach();
        repo.is_ancestor(ancestor, other)
            .context("gix 祖先判断失败")
    }

    // ---- 其余全部委托 GitVault（行为不变） -----------------------------
    fn fetch(&self) -> Result<()> {
        self.cli.fetch()
    }
    fn remote_head(&self) -> Result<String> {
        self.cli.remote_head()
    }
    fn checkout_hard(&self, sha: &str) -> Result<()> {
        self.cli.checkout_hard(sha)
    }
    fn commit_all(&self, message: &str) -> Result<bool> {
        self.cli.commit_all(message)
    }
    fn push(&self) -> Result<()> {
        self.cli.push()
    }
    fn sync(&self) -> Result<SyncOutcome> {
        self.cli.sync()
    }
    fn resolve_conflict(&self, relative: &str, merged: &str) -> Result<()> {
        self.cli.resolve_conflict(relative, merged)
    }
    fn rebase_continue(&self) -> Result<Vec<String>> {
        self.cli.rebase_continue()
    }
    fn rebase_abort(&self) -> Result<()> {
        self.cli.rebase_abort()
    }
    fn read_file(&self, relative: &str) -> Result<Option<String>> {
        self.cli.read_file(relative)
    }
    fn read_bytes(&self, relative: &str) -> Result<Option<Vec<u8>>> {
        self.cli.read_bytes(relative)
    }
    fn write_file(&self, relative: &str, content: &str) -> Result<()> {
        self.cli.write_file(relative, content)
    }
    fn write_bytes(&self, relative: &str, data: &[u8]) -> Result<()> {
        self.cli.write_bytes(relative, data)
    }
    fn remove_file(&self, relative: &str) -> Result<bool> {
        self.cli.remove_file(relative)
    }
    fn append_inbox_note(
        &self,
        inbox_dir: &str,
        text: &str,
        now: i64,
        offset_seconds: i32,
    ) -> Result<String> {
        self.cli
            .append_inbox_note(inbox_dir, text, now, offset_seconds)
    }
    fn recent_inbox_moves(&self, inbox_dir: &str, days: u32) -> Result<Vec<InboxMove>> {
        self.cli.recent_inbox_moves(inbox_dir, days)
    }
    fn remote_branch_sha(&self, branch: &str) -> Result<Option<String>> {
        self.cli.remote_branch_sha(branch)
    }
    fn push_head_to(&self, remote_ref: &str, force: bool) -> Result<()> {
        self.cli.push_head_to(remote_ref, force)
    }
    fn delete_remote_branch(&self, branch: &str) -> Result<()> {
        self.cli.delete_remote_branch(branch)
    }
    fn merge_commit(&self, sha: &str) -> Result<SyncOutcome> {
        self.cli.merge_commit(sha)
    }
    fn merge_continue(&self) -> Result<()> {
        self.cli.merge_continue()
    }
    fn merge_abort(&self) -> Result<()> {
        self.cli.merge_abort()
    }
    fn conflict_files(&self) -> Result<Vec<String>> {
        self.cli.conflict_files()
    }
}
