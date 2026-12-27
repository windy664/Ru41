//! Vault 的 **gix 只读/历史子集**（git→gitoxide 迁移第一步）。
//!
//! 现状：GitVault 全部走 `git` 子进程。本实现用 `gix` 直接读对象库，
//! 覆盖「读历史 / 列文件 / 读某提交的文件 / 祖先判断」、本地提交（commit_all）
//! 与 **fetch**；`push` 仍委托 GitVault —— **gix 0.91 还没有 push 实现**
//! （只有 `push.default` 配置枚举），等上游支持再接管。
//! rebase/merge 也仍走 CLI（冲突语义需要专门回归）。
//!
//! 迁移开关（实验）：`RU41_VAULT_BACKEND=gix`。默认仍是 CLI 实现，
//! 避免在没跑过对照回归前改变生产语义。对照测试：`tests/vault_gix.rs`
//! 对同一个仓库逐项比较两个实现的结果。
//!
//! 下一步（未做）：把 `commit_all`（暂存 + 提交）与 `changed_*` 之外的历史
//! 遍历迁到 gix，再逐个接管 fetch/push/rebase/merge。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use gix::bstr::{BStr, BString};

use super::vault::GitVault;
use crate::ports::vault::{InboxMove, SyncOutcome, Vault};

pub struct GixVault {
    /// 委托实现：写文件（带锁）、提交、同步、远端都还走它。
    cli: GitVault,
    path: PathBuf,
    remote: String,
}

impl GixVault {
    pub fn new(
        path: impl Into<PathBuf>,
        remote: impl Into<String>,
        branch: impl Into<String>,
    ) -> Self {
        let path = path.into();
        let remote = remote.into();
        Self {
            cli: GitVault::new(path.clone(), remote.clone(), branch),
            path,
            remote,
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
    /// `commit_all` 的 gix 实现：dirwalk（应用 .gitignore）→ 写 blob/tree → 提交
    /// → 用新 tree 重建 index（保证后续 `git` 命令看到的暂存区一致）。
    /// gix 的 fetch：连接 remote、拉 ref map、下载 pack、更新远端跟踪引用。
    fn fetch_gix(&self) -> Result<()> {
        let repo = self.repo()?;
        let remote = match repo.find_remote(&self.remote) {
            Ok(remote) => remote,
            Err(_) => repo
                .remote_at(gix::bstr::BStr::new(self.remote.as_str()))
                .context("gix 打开 remote 失败（既不是已配置的 remote 也不是 URL）")?,
        };
        let connection = remote
            .connect(gix::remote::Direction::Fetch)
            .context("gix 连接远端失败")?;
        // 只开 blocking-network-client 时 bisync 生成的是同步版本。
        let interrupt = std::sync::atomic::AtomicBool::new(false);
        let prepared = connection
            .prepare_fetch(gix::progress::Discard, Default::default())
            .context("gix 准备 fetch 失败")?;
        prepared
            .receive(gix::progress::Discard, &interrupt)
            .context("gix 下载 pack 失败")?;
        Ok(())
    }

    fn commit_all_locked_gix(&self, message: &str) -> Result<bool> {
        let repo = self.repo()?;
        let workdir = repo
            .workdir()
            .context("Vault 不是工作区仓库，无法 commit_all")?
            .to_path_buf();
        let mut files: Vec<WorktreeFile> = Vec::new();
        // 尊重 .gitignore / .git/info/exclude / 全局 ignore：用 ripgrep 的 ignore
        // crate 做目录遍历（纯 Rust），避免自己实现 gitignore 语义。
        let walker = ignore::WalkBuilder::new(&workdir)
            .hidden(false)
            .git_ignore(true)
            .git_exclude(true)
            .git_global(true)
            .require_git(false)
            .build();
        for entry in walker {
            let entry = entry.with_context(|| format!("遍历 {} 失败", workdir.display()))?;
            let Some(file_type) = entry.file_type() else {
                continue;
            };
            if !(file_type.is_file() || file_type.is_symlink()) {
                continue;
            }
            let absolute = entry.path();
            let relative = absolute
                .strip_prefix(&workdir)
                .with_context(|| format!("{} 不在 Vault 根目录下", absolute.display()))?;
            let relative = relative.to_string_lossy().replace('\\', "/");
            // `.git` 永远不进 tree（ignore crate 在 require_git(false) 下不保证跳过）。
            if relative.split('/').any(|component| component == ".git") {
                continue;
            }
            let metadata = std::fs::symlink_metadata(absolute)
                .with_context(|| format!("读取 {relative} 的元数据失败"))?;
            let (data, mode) = if metadata.file_type().is_symlink() {
                let target = std::fs::read_link(absolute)
                    .with_context(|| format!("读取符号链接 {relative} 失败"))?;
                (
                    target.to_string_lossy().into_owned().into_bytes(),
                    gix::objs::tree::EntryKind::Link,
                )
            } else {
                let data =
                    std::fs::read(absolute).with_context(|| format!("读取 {relative} 失败"))?;
                let executable = {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        metadata.permissions().mode() & 0o111 != 0
                    }
                    #[cfg(not(unix))]
                    {
                        false
                    }
                };
                (
                    data,
                    if executable {
                        gix::objs::tree::EntryKind::BlobExecutable
                    } else {
                        gix::objs::tree::EntryKind::Blob
                    },
                )
            };
            let oid = repo.write_blob(&data)?.detach();
            files.push(WorktreeFile {
                components: relative
                    .split('/')
                    .map(|part| BString::from(part))
                    .collect(),
                oid,
                mode,
            });
        }

        let refs: Vec<&WorktreeFile> = files.iter().collect();
        let tree_id = write_tree(&repo, &refs, 0)?;

        let head = repo.head_commit().ok();
        if let Some(head) = &head
            && head.tree_id()?.detach() == tree_id
        {
            return Ok(false);
        }
        let parents: Vec<gix::ObjectId> = head
            .map(|commit| commit.id().detach())
            .into_iter()
            .collect();
        repo.commit("HEAD", message, tree_id, parents)
            .context("gix 写入提交失败")?;

        // 同步暂存区：后续 rebase/push 等 CLI 路径看到的工作区状态必须一致。
        // gix::fs 未公开，这里写临时文件再原子 rename（我们已持有仓库 flock）。
        let index = repo
            .index_from_tree(&tree_id)
            .context("gix 从新 tree 重建 index 失败")?;
        let mut bytes = Vec::new();
        index
            .write_to(&mut bytes, gix::index::write::Options::default())
            .context("序列化 index 失败")?;
        let index_path = repo.index_path();
        let tmp = index_path.with_extension("ru41-index-tmp");
        std::fs::write(&tmp, &bytes)
            .with_context(|| format!("写临时 index 失败：{}", tmp.display()))?;
        std::fs::rename(&tmp, &index_path)
            .with_context(|| format!("替换 index 失败：{}", index_path.display()))?;
        Ok(true)
    }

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

/// 工作区里一个待提交文件：路径分量 + blob oid + git mode。
struct WorktreeFile {
    components: Vec<BString>,
    oid: gix::ObjectId,
    mode: gix::objs::tree::EntryKind,
}

/// 按 git tree 规则逐层写 tree 对象（目录名参与排序时视为带 `/`）。
fn write_tree(
    repo: &gix::Repository,
    files: &[&WorktreeFile],
    depth: usize,
) -> Result<gix::ObjectId> {
    let mut blobs: Vec<(BString, &WorktreeFile)> = Vec::new();
    let mut dirs: BTreeMap<BString, Vec<&WorktreeFile>> = BTreeMap::new();
    for file in files {
        match file.components.get(depth) {
            Some(name) if file.components.len() == depth + 1 => {
                blobs.push((name.clone(), file));
            }
            Some(name) => dirs.entry(name.clone()).or_default().push(file),
            None => anyhow::bail!("空的仓库相对路径（不应发生）"),
        }
    }
    let mut entries: Vec<gix::objs::tree::Entry> = Vec::new();
    for (name, file) in blobs {
        entries.push(gix::objs::tree::Entry {
            mode: file.mode.into(),
            filename: name,
            oid: file.oid,
        });
    }
    for (name, children) in dirs {
        let oid = write_tree(repo, &children, depth + 1)?;
        entries.push(gix::objs::tree::Entry {
            mode: gix::objs::tree::EntryKind::Tree.into(),
            filename: name,
            oid,
        });
    }
    // git 的排序规则：目录按「名字 + /」参与比较。
    entries.sort_by(|a, b| {
        let key = |entry: &gix::objs::tree::Entry| {
            let mut key = entry.filename.to_vec();
            if entry.mode.kind() == gix::objs::tree::EntryKind::Tree {
                key.push(b'/');
            }
            key
        };
        key(a).cmp(&key(b))
    });
    let tree = gix::objs::Tree { entries };
    Ok(repo.write_object(&tree)?.detach())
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

    // ---- fetch 已用 gix（push 尚无 gix 实现，见文件头） ------------------
    fn fetch(&self) -> Result<()> {
        // 与其它写操作共用仓库锁，避免和 CLI 路径并发改引用。
        self.cli.locked(|_| self.fetch_gix())
    }
    fn remote_head(&self) -> Result<String> {
        self.cli.remote_head()
    }
    fn checkout_hard(&self, sha: &str) -> Result<()> {
        self.cli.checkout_hard(sha)
    }
    fn commit_all(&self, message: &str) -> Result<bool> {
        // 与 GitVault 共用同一把仓库锁（flock 不可重入）。
        self.cli.locked(|_| self.commit_all_locked_gix(message))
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
