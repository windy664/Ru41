//! 笔记后端（笔记体系）抽象：管的是「本地 Vault ↔ 云端笔记」的同步通道。
//!
//! 现状：git（归档、默认关闭）与学习通（chaoxing，当前生产）两个实现；
//! 以后接 OneNote 等只需新增一个 [`NotesBackend`] 实现并在
//! [`crate::notes::backend`] 的注册表里加一行，调用方不感知。
//!
//! 注意：插件写笔记仍然只写本地文件（`ports::vault`），本 trait 负责把本地
//! 文件同步到选定的云端笔记体系——两者是「存储」与「传输」的分工。
use anyhow::Result;
use serde::Serialize;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;

/// 一次同步的输入。
#[derive(Debug, Clone)]
pub struct NotesSyncRequest {
    /// 本地 Vault 根目录。
    pub vault: PathBuf,
    /// 全量模式（重新上传全部附件/正文）；后端可按需忽略。
    pub full: bool,
}

/// 一次同步的结果（统一口径，供 CLI / 定时任务 / 未来 API 复用）。
#[derive(Debug, Clone, Default, Serialize)]
pub struct NotesSyncReport {
    pub backend: String,
    #[serde(default)]
    pub pushed: usize,
    #[serde(default)]
    pub pulled: usize,
    #[serde(default)]
    pub deleted: usize,
    #[serde(default)]
    pub conflicts: Vec<String>,
    /// 后端原始返回，便于排查。
    #[serde(default)]
    pub detail: serde_json::Value,
}

/// 笔记后端：一个后端 = 一条同步通道。
pub trait NotesBackend: Send + Sync {
    /// 稳定标识（配置里写这个）。
    fn name(&self) -> &'static str;

    /// 执行一轮同步。
    fn sync<'a>(
        &'a self,
        request: &'a NotesSyncRequest,
    ) -> Pin<Box<dyn Future<Output = Result<NotesSyncReport>> + Send + 'a>>;
}
