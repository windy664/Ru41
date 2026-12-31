//! 跨进程的单写者租约：同一 job 在任意时刻只允许一个进程执行。
//!
//! 为什么需要：客户端形态下，前台 `local.start` 的常驻引擎、平台后台的
//! `ru41_engine_run_once`（Android WorkManager / iOS BGTask）、以及 CLI/容器
//! 可能共用同一份 SQLite。没有互斥就会重复抓取、重复提醒、账本互相覆盖。
//!
//! 实现刻意简单：`records(kind = "engine_lock", id = job 名)` 里存
//! `{owner, expires_at, pid}`，用 `put_document(expected_revision)` 做 CAS。
//! - 两条读-改-写同时发生时，只有一条能拿到 revision（SQLite 是单写者）；
//! - 持有者进程崩溃时，租约在 `expires_at` 后自动失效（TTL = 单轮超时 + 余量）；
//! - 正常结束走 Drop 把 `expires_at` 置 0（等价释放），不需要删除记录。

use std::sync::Arc;

use anyhow::Result;
use serde_json::json;

use crate::ports::storage::TaskStore;
use crate::runtime::engine::unix_now;

pub const KIND: &str = "engine_lock";

/// 一次持有。Drop 即释放（尽力而为；失败也会在 TTL 后过期）。
pub struct EngineLease {
    store: Arc<dyn TaskStore>,
    name: String,
    owner: String,
}

impl EngineLease {
    /// 尝试取得 `name` 的执行权；被别人持有且未过期时返回 `Ok(None)`。
    ///
    /// `owner` 必须**每次引擎运行唯一**（pid + 启动时刻），否则同进程的两个
    /// 引擎会把对方的租约当成自己的。
    pub fn acquire(
        store: Arc<dyn TaskStore>,
        name: &str,
        owner: &str,
        ttl_secs: u64,
    ) -> Result<Option<Self>> {
        let expires_at = unix_now() + ttl_secs.max(30) as i64;
        for _ in 0..4 {
            let current = store.document(KIND, name)?;
            let value = json!({
                "owner": owner,
                "pid": std::process::id(),
                "expires_at": expires_at,
            });
            let acquired = match &current {
                Some(document) => {
                    let holder = document.value["owner"].as_str().unwrap_or_default();
                    let held_until = document.value["expires_at"].as_i64().unwrap_or(0);
                    if held_until > unix_now() && holder != owner {
                        return Ok(None);
                    }
                    store.put_document(KIND, name, Some(document.revision), &value)?
                }
                None => store.put_document(KIND, name, None, &value)?,
            };
            if acquired {
                return Ok(Some(Self {
                    store,
                    name: name.to_owned(),
                    owner: owner.to_owned(),
                }));
            }
        }
        Ok(None)
    }

    /// 显式释放；Drop 会再试一次，重复释放无害。
    pub fn release(&self) -> Result<()> {
        let Some(document) = self.store.document(KIND, &self.name)? else {
            return Ok(());
        };
        if document.value["owner"].as_str() != Some(self.owner.as_str()) {
            // 已被别人接管（自己超时了）：不要去改别人的记录。
            return Ok(());
        }
        let value = json!({
            "owner": self.owner,
            "pid": std::process::id(),
            "expires_at": 0,
        });
        self.store
            .put_document(KIND, &self.name, Some(document.revision), &value)?;
        Ok(())
    }
}

impl Drop for EngineLease {
    fn drop(&mut self) {
        let _ = self.release();
    }
}
