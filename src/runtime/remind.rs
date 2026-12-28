//! `todo-remind` 作为可调度 job。
//!
//! 以前这段逻辑只存在于 `main.rs` 的 `run_todo_remind_loop` 里（`schedule run
//! todo-remind` 专用），单进程引擎没法复用。现在抽成 `PollJob`：
//! 容器里跑一轮的 `todo remind --once`、`schedule run todo-remind` 与
//! `ru41 engine` 里的 `todo-remind` 共用同一份实现。
//!
//! 「启动补发错过的课程提醒」只在**第一轮**做一次：这是进程重启后的
//! catch-up 语义，每轮都做就变成重复推送。

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use anyhow::Result;
use serde_json::Value;

use crate::{
    app::{
        schedule::{ScheduleService, send_missed_class_reminders},
        todo::{TodoService, send_due_reminders},
    },
    domain::todo::TodoOptions,
    runtime::proactive::ProactiveDispatcher,
};

use crate::domain::NotifyRoute;

/// 待办提醒：到点待办 + （仅首轮）停机期间错过的课程提醒。
pub struct TodoRemindJob {
    service: TodoService,
    deliverer: Arc<ProactiveDispatcher>,
    route: NotifyRoute,
    options: TodoOptions,
    interval_secs: u64,
    catch_up: AtomicBool,
}

impl TodoRemindJob {
    pub fn new(
        service: TodoService,
        deliverer: Arc<ProactiveDispatcher>,
        route: NotifyRoute,
        options: TodoOptions,
        interval_secs: u64,
    ) -> Self {
        Self {
            service,
            deliverer,
            route,
            options,
            interval_secs,
            catch_up: AtomicBool::new(true),
        }
    }
}

impl crate::ingress::schedule::PollJob for TodoRemindJob {
    fn job_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.interval_secs)
    }

    fn poll_json(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value>> + Send + '_>> {
        Box::pin(async move {
            let mut report = serde_json::Map::new();
            if self.catch_up.swap(false, Ordering::SeqCst) {
                let events = ScheduleService::new(self.service.store().clone(), self.options);
                match send_missed_class_reminders(
                    &events,
                    self.deliverer.as_ref(),
                    &self.route,
                    self.options,
                )
                .await
                {
                    Ok((count, sent)) => {
                        report.insert("missed_classes".into(), Value::from(count));
                        report.insert("missed_sent".into(), Value::from(sent));
                    }
                    Err(error) => {
                        // 补发失败不算本轮失败：到点提醒才是主路径，下一轮还会再试。
                        eprintln!("[todo-remind] missed-class catch-up failed: {error:#}");
                        report.insert("missed_error".into(), Value::from(format!("{error:#}")));
                    }
                }
            }
            let due = send_due_reminders(
                &self.service,
                self.deliverer.as_ref(),
                &self.route,
                self.options,
            )
            .await?;
            report.insert("todo".into(), due);
            Ok(Value::Object(report))
        })
    }
}
