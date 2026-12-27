//! 笔记后端实现（同步通道）：chaoxing（当前）与 git（归档，默认关闭）。
//!
//! 新增后端（如 OneNote）时：在这里实现 [`NotesBackend`]，再到
//! [`crate::notes::backend`] 的注册表加一行。
use crate::ports::notes::{NotesBackend, NotesSyncReport, NotesSyncRequest};
use crate::ports::vault::SyncOutcome;
use anyhow::{Context, Result};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

/// 学习通：调用独立 crate `chaoxing-notes` 的引擎。
///
/// ⚠️ 引擎只在 unix 上编译（依赖 `flock` / 进程组 / `std::os::unix`）。
/// 非 unix 平台保留这个类型以便配置与后端列表一致，`sync` 明确返回不支持。
#[cfg_attr(not(unix), allow(dead_code))]
pub struct ChaoxingNotes {
    pub folder: String,
    pub depth: u32,
    pub cdp: String,
    pub spawn_browser: bool,
    pub headless: bool,
    pub profile_dir: Option<PathBuf>,
    /// cookies.json 路径：给了就纯 HTTP，不启动浏览器。
    pub cookies: Option<PathBuf>,
}

#[cfg(unix)]
impl NotesBackend for ChaoxingNotes {
    fn name(&self) -> &'static str {
        "chaoxing"
    }

    fn sync<'a>(
        &'a self,
        request: &'a NotesSyncRequest,
    ) -> Pin<Box<dyn Future<Output = Result<NotesSyncReport>> + Send + 'a>> {
        Box::pin(async move {
            anyhow::ensure!(
                !self.folder.trim().is_empty(),
                "学习通笔记后端缺少 [notes].folder（Vault 笔记本 cid）"
            );
            let guard = if self.cookies.is_none() && self.spawn_browser {
                Some(chaoxing_notes::browser::spawn(
                    self.headless,
                    self.profile_dir.clone(),
                )?)
            } else {
                None
            };
            let cdp = guard
                .as_ref()
                .map(|g| g.cdp.clone())
                .unwrap_or_else(|| self.cdp.clone());
            let command = chaoxing_notes::Command::Run {
                folder: self.folder.clone(),
                vault: request.vault.clone(),
                depth: self.depth,
                images_only: false,
                full: request.full,
            };
            let value = match self.cookies.as_deref() {
                Some(path) => chaoxing_notes::cli_run_with_cookies(&cdp, path, &command).await?,
                None => chaoxing_notes::cli_run(&cdp, &command).await?,
            };
            drop(guard);
            let num = |key: &str| value.get(key).and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let conflicts = value
                .get("conflicts")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Ok(NotesSyncReport {
                backend: "chaoxing".into(),
                pushed: num("pushed"),
                pulled: num("pulled"),
                deleted: num("deleted"),
                conflicts,
                detail: value,
            })
        })
    }
}

/// 非 unix：引擎（`chaoxing-notes`）没有编译进来，同步直接报「不支持」。
/// 保留这个实现是为了让后端列表（`ru41 notes backends`）与配置校验在各平台一致。
#[cfg(not(unix))]
impl NotesBackend for ChaoxingNotes {
    fn name(&self) -> &'static str {
        "chaoxing"
    }

    fn sync<'a>(
        &'a self,
        _request: &'a NotesSyncRequest,
    ) -> Pin<Box<dyn Future<Output = Result<NotesSyncReport>> + Send + 'a>> {
        Box::pin(async {
            anyhow::bail!(
                "学习通笔记同步只在 unix 上可用（当前平台 {}/{} 未编译 chaoxing-notes 引擎）",
                std::env::consts::OS,
                std::env::consts::ARCH
            )
        })
    }
}

/// git（归档）：本地 Vault 工作副本的 pull --rebase + push。
/// 已从生产切换掉，仅保留给「临时回退」或历史归档仓库用。
pub struct GitNotes {
    pub vault: PathBuf,
    pub remote: String,
    pub branch: String,
}

impl NotesBackend for GitNotes {
    fn name(&self) -> &'static str {
        "git"
    }

    fn sync<'a>(
        &'a self,
        _request: &'a NotesSyncRequest,
    ) -> Pin<Box<dyn Future<Output = Result<NotesSyncReport>> + Send + 'a>> {
        Box::pin(async move {
            let vault = self.vault.clone();
            let remote = self.remote.clone();
            let branch = self.branch.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                use crate::ports::vault::Vault;
                let v = crate::adapters::vault::GitVault::new(vault, remote, branch);
                v.sync().context("git 笔记后端同步失败")
            })
            .await??;
            let mut report = NotesSyncReport {
                backend: "git".into(),
                ..Default::default()
            };
            match outcome {
                SyncOutcome::Clean => {}
                SyncOutcome::Pushed => report.pushed = 1,
                SyncOutcome::Conflict(files) => report.conflicts = files,
            }
            Ok(report)
        })
    }
}
