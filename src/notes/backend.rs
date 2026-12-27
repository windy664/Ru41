//! 笔记后端注册表与配置装配。
//!
//! `ru41 notes sync` 按 `[notes].backend` 选择通道；插件与调度只需要调用
//! [`sync_from_config`]，不关心背后是学习通还是别的笔记体系。
use crate::adapters::notes::{ChaoxingNotes, GitNotes};
use crate::bootstrap::config::{Config, NotesSection, ObsidianSection};
use crate::ingress::cli::Cli;
use crate::ports::notes::{NotesBackend, NotesSyncRequest};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::PathBuf;

/// 已实现的笔记后端（不含未来规划）。
pub fn list_backends() -> Value {
    json!({
        "backends": [
            {"name": "chaoxing", "status": "active", "note": "学习通云笔记 + 云盘附件，加密"},
            {"name": "git", "status": "archived", "note": "本地 Vault 工作副本 pull --rebase + push"},
            {"name": "none", "status": "disabled", "note": "不启用任何笔记同步"}
        ],
    })
}

pub(crate) fn vault_path(config: &Config) -> Result<PathBuf> {
    let raw = config
        .notes
        .vault_path
        .as_deref()
        .or(config.obsidian.vault_path.as_deref())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .context("缺少 [notes].vault_path（或 [obsidian].vault_path）")?;
    Ok(PathBuf::from(raw))
}

pub(crate) fn build(config: &Config) -> Result<Box<dyn NotesBackend>> {
    let name = config.notes.backend_name();
    Ok(match name {
        "chaoxing" => Box::new(ChaoxingNotes {
            folder: config
                .notes
                .folder
                .clone()
                .unwrap_or_default()
                .trim()
                .to_string(),
            depth: config.notes.depth.unwrap_or(NotesSection::DEFAULT_DEPTH),
            session: chaoxing_notes::Session {
                cdp: config
                    .notes
                    .cdp
                    .clone()
                    .unwrap_or_else(|| NotesSection::DEFAULT_CDP.to_string()),
                spawn_browser: config.notes.spawn_browser.unwrap_or(false),
                headless: config.notes.headless.unwrap_or(true),
                profile_dir: config.notes.profile_dir.as_ref().map(PathBuf::from),
                cookies: config.notes.cookies.as_ref().map(PathBuf::from),
            },
        }),
        "git" => Box::new(GitNotes {
            vault: vault_path(config)?,
            remote: config
                .obsidian
                .remote
                .clone()
                .unwrap_or_else(|| ObsidianSection::DEFAULT_REMOTE.to_string()),
            branch: config
                .obsidian
                .branch
                .clone()
                .unwrap_or_else(|| ObsidianSection::DEFAULT_BRANCH.to_string()),
        }),
        "none" => anyhow::bail!("[notes].backend = \"none\"：未启用笔记同步"),
        other => anyhow::bail!("未知笔记后端 {other:?}（可用：chaoxing / git / none）"),
    })
}

/// 按配置同步一轮，返回统一报告。
pub async fn sync_from_config(cli: &Cli, full: bool) -> Result<Value> {
    let (config, _path) = Config::load(cli.config.as_deref())?;
    sync_with_config(&config, full).await
}

/// 已解析配置的同步入口（定时任务复用）。
pub async fn sync_with_config(config: &Config, full: bool) -> Result<Value> {
    let backend = build(config)?;
    let request = NotesSyncRequest {
        vault: vault_path(config)?,
        full,
    };
    let report = backend.sync(&request).await?;
    Ok(serde_json::to_value(report)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(raw: &str) -> Config {
        toml::from_str(raw).expect("config")
    }

    #[test]
    fn lists_three_backends() {
        let v = list_backends();
        let names: Vec<&str> = v["backends"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["chaoxing", "git", "none"]);
    }

    #[test]
    fn defaults_to_chaoxing() {
        let c = cfg("");
        assert_eq!(c.notes.backend_name(), "chaoxing");
        let b = build(&c).unwrap();
        assert_eq!(b.name(), "chaoxing");
    }

    #[test]
    fn git_requires_vault_path() {
        let c = cfg("[notes]\nbackend = \"git\"\n");
        assert!(build(&c).is_err());
        let c = cfg("[notes]\nbackend = \"git\"\nvault_path = \"/tmp/v\"\n");
        assert_eq!(build(&c).unwrap().name(), "git");
    }

    #[test]
    fn none_and_unknown_are_rejected() {
        assert!(build(&cfg("[notes]\nbackend = \"none\"\n")).is_err());
        assert!(build(&cfg("[notes]\nbackend = \"onenote\"\n")).is_err());
    }

    #[test]
    fn vault_falls_back_to_obsidian() {
        let c = cfg("[obsidian]\nvault_path = \"/tmp/obs\"\n[notes]\nbackend = \"git\"\n");
        let b = build(&c).unwrap();
        assert_eq!(b.name(), "git");
    }
}
