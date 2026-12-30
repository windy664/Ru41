//! `mail-password` 作为可调度 job：一轮检查/申请/取回/改密。
//!
//! 复用 [`MailPasswordService::run_once`]，`ru41 mail-password run`、
//! `ru41 schedule run mail-password` 与引擎里的 `mail-password` 共用同一份实现。

use std::time::Duration;

use anyhow::Result;
use serde_json::Value;

use crate::app::mail_password::{MailPasswordOptions, MailPasswordService};

pub struct MailPasswordJob {
    service: MailPasswordService,
    options: MailPasswordOptions,
    interval_secs: u64,
}

impl MailPasswordJob {
    pub fn new(
        service: MailPasswordService,
        options: MailPasswordOptions,
        interval_secs: u64,
    ) -> Self {
        Self {
            service,
            options,
            interval_secs,
        }
    }
}

impl crate::ingress::schedule::PollJob for MailPasswordJob {
    fn job_interval(&self) -> Duration {
        Duration::from_secs(self.interval_secs)
    }

    fn poll_json(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move { self.service.run_once(self.options).await })
    }
}
