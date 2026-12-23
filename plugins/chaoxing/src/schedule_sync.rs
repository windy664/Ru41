//! 本地日程/课表 → 学习通云端日程的单向镜像。
//!
//! 设计见 `docs/calendar-integration.md`：
//! - 读本地 `event`（含 jwxt 生成的事件），展开 occurrence；
//! - 调 `adapters::chaoxing::calendar::ChaoxingCalendarClient` 写 office 日程；
//! - 用 `chaoxing_schedule_state/links` 记录 `本地 key -> 云端 id`，保证幂等；
//! - 跳过 `source.channel="chaoxing"`，防止反向镜像成环；
//! - 只删“未来”的 link，过去只删映射，不抹历史。
//!
//! 该任务默认 10 分钟一轮，`schedule_sync = false` 可关闭。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use ru41::{
    adapters::chaoxing::calendar::{ChaoxingCalendarClient, format_local, parse_local},
    domain::{
        schedule::{EVENT_KIND, EventItem, EventStatus},
        todo::TodoOptions,
    },
    ports::storage::TaskStore,
};

const STATE_KIND: &str = "chaoxing_schedule_state";
const STATE_ID: &str = "links";

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct SyncState {
    #[serde(default)]
    links: BTreeMap<String, Link>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Link {
    external_id: String,
    title: String,
    start: String,
    end: String,
    synced_at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ScheduleSyncReport {
    pub desired: usize,
    pub created: usize,
    pub adopted: usize,
    pub updated: usize,
    pub deleted: usize,
    pub unchanged: usize,
    pub links: usize,
}

#[derive(Clone, Debug)]
struct Desired {
    title: String,
    start: String,
    end: String,
}

pub struct ChaoxingScheduleTracker {
    store: Arc<dyn TaskStore>,
    client: ChaoxingCalendarClient,
    offset_seconds: i32,
    interval_secs: u64,
    horizon_days: i64,
}

impl ChaoxingScheduleTracker {
    pub fn new(
        store: Arc<dyn TaskStore>,
        client: ChaoxingCalendarClient,
        options: TodoOptions,
        interval_secs: u64,
        horizon_days: i64,
    ) -> Self {
        Self {
            store,
            client,
            offset_seconds: options.offset_seconds,
            interval_secs,
            horizon_days,
        }
    }

    pub async fn poll_once(&self) -> Result<ScheduleSyncReport> {
        let store = self.store.clone();
        let client = self.client.clone();
        let offset = self.offset_seconds;
        let horizon = self.horizon_days;
        tokio::task::spawn_blocking(move || sync_once(store, client, offset, horizon)).await?
    }
}

impl ru41::ingress::schedule::PollJob for ChaoxingScheduleTracker {
    fn job_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.interval_secs)
    }

    fn poll_json(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<serde_json::Value>> + Send + '_>,
    > {
        let owned = self.clone_for_poll();
        ru41::plugins::bridge(async move { Ok(serde_json::to_value(owned.poll_once().await?)?) })
    }
}

impl ChaoxingScheduleTracker {
    fn clone_for_poll(&self) -> Self {
        Self {
            store: self.store.clone(),
            client: self.client.clone(),
            offset_seconds: self.offset_seconds,
            interval_secs: self.interval_secs,
            horizon_days: self.horizon_days,
        }
    }
}

fn sync_once(
    store: Arc<dyn TaskStore>,
    client: ChaoxingCalendarClient,
    offset_seconds: i32,
    horizon_days: i64,
) -> Result<ScheduleSyncReport> {
    let now = ru41::util::now();
    let window_start = now - 86400;
    let window_end = now + horizon_days.max(1) * 86400;

    // 1. 本地 desired：event records → occurrence
    let mut desired: BTreeMap<String, Desired> = BTreeMap::new();
    for document in store.documents(EVENT_KIND, 10_000)? {
        let Ok(item) = serde_json::from_value::<EventItem>(document.value) else {
            continue;
        };
        if item.status != EventStatus::Active {
            continue;
        }
        if item
            .source
            .as_ref()
            .is_some_and(|source| source.channel == "chaoxing")
        {
            continue;
        }
        for occurrence in item.occurrences_between(window_start, window_end, offset_seconds) {
            let title = match occurrence.location.as_deref() {
                Some(location) if !location.trim().is_empty() => {
                    format!("{} @{}", occurrence.title, location)
                }
                _ => occurrence.title.clone(),
            };
            let start = format_local(occurrence.starts_at, offset_seconds)
                .context("本地事件开始时间非法")?;
            let end =
                format_local(occurrence.ends_at, offset_seconds).context("本地事件结束时间非法")?;
            desired.insert(
                format!("{}@{}", occurrence.event_id, occurrence.starts_at),
                Desired { title, start, end },
            );
        }
    }

    // 2. 云端外部集 + 现有映射
    client.ensure_session()?;
    let external = client.list_range(window_start, window_end, offset_seconds)?;
    let mut by_id: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_key: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for (idx, event) in external.iter().enumerate() {
        by_id.insert(event.id.clone(), idx);
        by_key
            .entry((event.title.clone(), event.start_time.clone()))
            .or_default()
            .push(event.id.clone());
    }
    let mut existing_ids: Vec<String> = external.iter().map(|event| event.id.clone()).collect();

    let document = store.document(STATE_KIND, STATE_ID)?;
    let revision = document.as_ref().map(|doc| doc.revision);
    let mut state: SyncState = document
        .and_then(|doc| serde_json::from_value(doc.value).ok())
        .unwrap_or_default();

    let mut report = ScheduleSyncReport {
        desired: desired.len(),
        created: 0,
        adopted: 0,
        updated: 0,
        deleted: 0,
        unchanged: 0,
        links: 0,
    };
    let mut used: BTreeSet<String> = state
        .links
        .values()
        .map(|link| link.external_id.clone())
        .collect();

    // 3. 逐条 desired：adopt / create / update
    for (key, want) in &desired {
        if let Some(link) = state.links.get(key).cloned() {
            used.insert(link.external_id.clone());
            let same = link.title == want.title && link.start == want.start && link.end == want.end;
            if same && by_id.contains_key(&link.external_id) {
                report.unchanged += 1;
                continue;
            }
            // 变更或外部被删：先删旧（存在才删），再建新
            if by_id.contains_key(&link.external_id) {
                client.delete(&link.external_id)?;
            }
            let event = client.create(&want.title, &want.start, &want.end, &existing_ids)?;
            existing_ids.push(event.id.clone());
            used.insert(event.id.clone());
            if same {
                report.created += 1;
            } else {
                report.updated += 1;
            }
            state.links.insert(
                key.clone(),
                Link {
                    external_id: event.id,
                    title: want.title.clone(),
                    start: want.start.clone(),
                    end: want.end.clone(),
                    synced_at: now,
                },
            );
            continue;
        }

        // 没有映射：如果云端已有同 (title,start) 且未被别的 key 占用，直接认领
        if let Some(ids) = by_key.get(&(want.title.clone(), want.start.clone()))
            && let Some(id) = ids.iter().find(|id| !used.contains(*id))
        {
            used.insert(id.clone());
            report.adopted += 1;
            state.links.insert(
                key.clone(),
                Link {
                    external_id: id.clone(),
                    title: want.title.clone(),
                    start: want.start.clone(),
                    end: want.end.clone(),
                    synced_at: now,
                },
            );
            continue;
        }

        let event = client.create(&want.title, &want.start, &want.end, &existing_ids)?;
        existing_ids.push(event.id.clone());
        used.insert(event.id.clone());
        report.created += 1;
        state.links.insert(
            key.clone(),
            Link {
                external_id: event.id,
                title: want.title.clone(),
                start: want.start.clone(),
                end: want.end.clone(),
                synced_at: now,
            },
        );
    }

    // 4. 不在 desired 的 link：未来的删外部；过去的只删映射
    let stale: Vec<String> = state
        .links
        .keys()
        .filter(|key| !desired.contains_key(*key))
        .cloned()
        .collect();
    for key in stale {
        if let Some(link) = state.links.remove(&key) {
            let start = parse_local(&link.start, offset_seconds);
            if start.is_some_and(|ts| ts >= now) && by_id.contains_key(&link.external_id) {
                client.delete(&link.external_id)?;
                report.deleted += 1;
            }
        }
    }

    report.links = state.links.len();
    anyhow::ensure!(
        store.put_document(
            STATE_KIND,
            STATE_ID,
            revision,
            &serde_json::to_value(&state)?,
        )?,
        "写入 chaoxing_schedule_state 失败（可能并发更新）"
    );
    Ok(report)
}
