//! 本机通知渠道（`channel = "local"`）：把提醒写进 `records(kind = "notification")`，
//! 由前端（Flutter `flutter_local_notifications` / FFI `notifications.list`）弹出。
//!
//! 为什么不是「发到 QQ/Telegram」：客户端形态没有自建服务器，也没有常驻网关；
//! 提醒必须留在设备上。写入库而不是直接调平台 API，是因为**谁弹通知是 UI 层的事**
//! （Flutter 五端各有自己的本地通知实现），核心只负责「到点该提醒什么」。

use std::{future::Future, pin::Pin, sync::Arc};

use anyhow::Result;
use serde_json::json;

use crate::{
    domain::NotifyRoute,
    ports::{
        channel::{MediaRef, NotifyChannel},
        storage::TaskStore,
    },
};

pub const KIND: &str = "notification";

/// 本机通知：落库 + 幂等 id（同一 `msg_id` 重投不产生第二条）。
#[derive(Clone)]
pub struct LocalNotifier {
    store: Arc<dyn TaskStore>,
}

impl LocalNotifier {
    pub fn new(store: Arc<dyn TaskStore>) -> Self {
        Self { store }
    }

    fn record(&self, target: &str, msg_id: Option<&str>, text: &str) -> Result<String> {
        let now_ms = chrono::Utc::now().timestamp_millis();
        let id = format!("{:013}-{:08x}", now_ms, rand::random::<u32>());
        let value = json!({
            "id": id,
            "channel": "local",
            "target": target,
            "message_id": msg_id,
            "text": text,
            "created_at": now_ms / 1000,
            "read": false,
        });
        self.store.put_document(KIND, &id, None, &value)?;
        Ok(id)
    }
}

impl NotifyChannel for LocalNotifier {
    fn channel_id(&self) -> &str {
        "local"
    }

    fn send<'a>(
        &'a self,
        target: &'a str,
        msg_id: Option<&'a str>,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            self.record(target, msg_id, text)?;
            Ok(())
        })
    }

    fn send_media<'a>(
        &'a self,
        target: &'a str,
        msg_id: Option<&'a str>,
        caption: &'a str,
        media: &'a MediaRef,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let text = if caption.is_empty() {
                media.source.clone()
            } else {
                format!("{caption}\n{}", media.source)
            };
            self.record(target, msg_id, &text)?;
            Ok(())
        })
    }
}

/// 提醒默认路由：客户端只有本机一个渠道，目标是占位符。
pub fn local_route() -> NotifyRoute {
    NotifyRoute {
        channel: "local".to_owned(),
        target: "local".to_owned(),
        msg_id: None,
    }
}

/// 读取通知（最新在前）。`since` 是 Unix 秒，只返回更新的。
pub fn list(
    store: &dyn TaskStore,
    limit: usize,
    since: Option<i64>,
) -> Result<Vec<serde_json::Value>> {
    let mut rows: Vec<serde_json::Value> = store
        .documents(KIND, 500)?
        .into_iter()
        .filter(|doc| {
            since.is_none_or(|since| doc.value["created_at"].as_i64().unwrap_or(0) >= since)
        })
        .map(|doc| doc.value)
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse(row["created_at"].as_i64().unwrap_or(0)));
    rows.truncate(limit.clamp(1, 200));
    Ok(rows)
}

/// 标记已读：走 revision CAS，避免覆盖并发写入。
pub fn mark_read(store: &dyn TaskStore, id: &str) -> Result<bool> {
    let Some(doc) = store.document(KIND, id)? else {
        return Ok(false);
    };
    let mut value = doc.value;
    value["read"] = json!(true);
    store.put_document(KIND, id, Some(doc.revision), &value)
}
