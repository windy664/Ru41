//! 内建 notes 模块：把「本地 Vault ↔ 笔记后端」的同步挂到统一调度里。
//!
//! `ru41 schedule run notes` 常驻按 `[notes].interval_secs` 轮询；
//! 单轮也可直接 `ru41 notes sync`。插件仍然只写本地 Vault 文件。
use crate::bootstrap::config::NotesSection;
use crate::modules::{JobSchedule, ModuleDef, no_cli, no_image_consumers};
use crate::notes::backend;
use crate::ports::notes::{NotesBackend, NotesSyncRequest};
use linkme::distributed_slice;
use ru41_plugin_api::schedule::PollJob;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

struct NotesJob {
    backend: Option<Box<dyn NotesBackend>>,
    vault: std::path::PathBuf,
    interval: Duration,
    reason: Option<String>,
}

impl PollJob for NotesJob {
    fn job_interval(&self) -> Duration {
        self.interval
    }

    fn poll_json(
        &self,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<serde_json::Value>> + Send + '_>> {
        Box::pin(async move {
            let Some(backend) = self.backend.as_ref() else {
                anyhow::bail!(
                    "{}",
                    self.reason
                        .clone()
                        .unwrap_or_else(|| "笔记后端未就绪".into())
                );
            };
            let request = NotesSyncRequest {
                vault: self.vault.clone(),
                full: false,
            };
            let report = backend.sync(&request).await?;
            Ok(serde_json::to_value(report)?)
        })
    }
}

#[distributed_slice(crate::modules::MODULES)]
pub static DEF: ModuleDef = ModuleDef {
    name: "notes",
    priority: crate::modules::DEFAULT_PRIORITY,
    config_key: None,
    schedule: |config| {
        let ready = config
            .notes
            .sync_ready(config.obsidian.vault_path.as_deref());
        let reason = (!ready).then(|| {
            "[notes] 未就绪：需要 vault_path（或 [obsidian].vault_path）且 backend != none".into()
        });
        vec![JobSchedule::simple(
            "notes",
            config
                .notes
                .interval_secs
                .unwrap_or(NotesSection::DEFAULT_INTERVAL_SECS),
            ready,
            reason,
        )]
    },
    tracker: |config, _store, name| {
        if name != "notes" {
            return Ok(None);
        }
        let ready = config
            .notes
            .sync_ready(config.obsidian.vault_path.as_deref());
        let (backend, vault, reason) = if ready {
            match (backend::build(config), backend::vault_path(config)) {
                (Ok(b), Ok(v)) => (Some(b), v, None),
                (Err(e), _) | (_, Err(e)) => (None, Default::default(), Some(e.to_string())),
            }
        } else {
            (
                None,
                Default::default(),
                Some(
                    "[notes] 未就绪：需要 vault_path（或 [obsidian].vault_path）且 backend != none"
                        .to_string(),
                ),
            )
        };
        Ok(Some(Box::new(NotesJob {
            backend,
            vault,
            interval: Duration::from_secs(
                config
                    .notes
                    .interval_secs
                    .unwrap_or(NotesSection::DEFAULT_INTERVAL_SECS),
            ),
            reason,
        })))
    },
    qq_handlers: |_, _| Ok(Vec::new()),
    image_consumers: no_image_consumers,
    cli: no_cli,
};

#[cfg(test)]
mod tests {
    #[test]
    fn registered_in_slice() {
        let names: Vec<&str> = crate::modules::MODULES.iter().map(|d| d.name).collect();
        assert!(names.contains(&"notes"), "MODULES={names:?}");
    }
}
