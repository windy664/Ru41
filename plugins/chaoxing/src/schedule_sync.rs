//! 本地日程/课表 → 学习通云端日程的单向镜像。
//!
//! 设计见 `docs/calendar-integration.md`：
//! - 读本地 `event`（含 jwxt 生成的事件），展开 occurrence；
//! - 调 `adapters::chaoxing::calendar::ChaoxingCalendarClient` 写 office 日程；
//! - 用 `chaoxing_schedule_state/links` 记录 `本地 key -> 云端 id`，保证幂等；
//! - 反向：云端里没有 outbound link 的条目镜像回本地（`source.channel="chaoxing"`）；
//! - outbound 跳过 `source.channel="chaoxing"`，防止反向镜像成环；
//! - 只删“未来”的 link，过去只删映射，不抹历史。
//!
//! 该任务默认 10 分钟一轮，`schedule_sync = false` 可关闭。

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{Duration as ChronoDuration, FixedOffset, NaiveDate, NaiveTime, TimeZone};
use serde::{Deserialize, Serialize};

use ru41::{
    adapters::chaoxing::calendar::{ChaoxingCalendarClient, format_local, parse_local},
    domain::{
        schedule::{EVENT_KIND, EventItem, EventSource, EventStatus},
        timetable::{TimetableSnapshot, snapshot_meetings},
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
    pub pulled: usize,
    pub pulled_cancelled: usize,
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
        pulled: 0,
        pulled_cancelled: 0,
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

    // 5. 反向镜像：学习通里手建的日程 → 本地 event（source.channel="chaoxing"）。
    //    outbound 刚增删过外部条目，重新拉一次保证看到的是当前云端状态。
    let fresh = client.list_range(window_start, window_end, offset_seconds)?;
    let linked_external: BTreeSet<String> = state
        .links
        .values()
        .map(|link| link.external_id.clone())
        .collect();
    let (pulled, pulled_cancelled) = mirror_cloud_events(
        &store,
        &fresh,
        &linked_external,
        now,
        window_start,
        window_end,
        offset_seconds,
    )?;
    report.pulled = pulled;
    report.pulled_cancelled = pulled_cancelled;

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

/// 学习通云端 → 本地 event 的只读镜像。
///
/// - 只镜像窗口内、且没有 outbound link 的云端条目；
/// - 稳定 id `evt_cx_<external_id>`，重复同步只做 CAS 更新；
/// - 本地 `source.channel="chaoxing"` 的镜像在云端消失时取消；
/// - outbound 镜像会跳过 `chaoxing` 来源，不会成环。
#[allow(clippy::too_many_arguments)]
fn mirror_cloud_events(
    store: &Arc<dyn TaskStore>,
    cloud: &[ru41::adapters::chaoxing::calendar::OfficeEvent],
    linked_external: &BTreeSet<String>,
    now: i64,
    window_start: i64,
    window_end: i64,
    offset_seconds: i32,
) -> Result<(usize, usize)> {
    let cloud_ids: BTreeSet<String> = cloud.iter().map(|event| event.id.clone()).collect();
    let class_keys = timetable_keys(store, window_start, window_end, offset_seconds)?;
    let mut pulled = 0;
    for event in cloud {
        if linked_external.contains(&event.id) {
            continue;
        }
        let Some(starts_at) = parse_local(&event.start_time, offset_seconds) else {
            continue;
        };
        let Some(ends_at) = parse_local(&event.end_time, offset_seconds) else {
            continue;
        };
        if ends_at <= starts_at || ends_at - starts_at > 3 * 24 * 3600 {
            continue;
        }
        if class_keys.contains(&(event.title.clone(), starts_at)) {
            continue;
        }
        let title: String = event.title.chars().take(500).collect();
        if title.trim().is_empty() {
            continue;
        }
        let id = format!("evt_cx_{}", event.id);
        let document = store.document(EVENT_KIND, &id)?;
        let revision = document.as_ref().map(|doc| doc.revision);
        let old: Option<EventItem> = document
            .as_ref()
            .and_then(|doc| serde_json::from_value(doc.value.clone()).ok());
        if old.as_ref().is_some_and(|item| {
            item.status == EventStatus::Active
                && item.title == title
                && item.starts_at == starts_at
                && item.ends_at == ends_at
        }) {
            continue;
        }
        let created_at = old.as_ref().map_or(now, |item| item.created_at);
        let reminded_starts = old.map(|item| item.reminded_starts).unwrap_or_default();
        let item = EventItem {
            id: id.clone(),
            title,
            status: EventStatus::Active,
            starts_at,
            ends_at,
            location: None,
            recurrence: ru41::domain::schedule::EventRecurrence::None,
            reminded_starts,
            created_at,
            updated_at: now,
            source: Some(EventSource {
                channel: "chaoxing".into(),
                source_id: Some(event.id.clone()),
            }),
        };
        anyhow::ensure!(
            store.put_document(EVENT_KIND, &id, revision, &serde_json::to_value(&item)?)?,
            "写入云端日程镜像 {id} 失败（可能并发更新）"
        );
        pulled += 1;
    }

    let mut cancelled = 0;
    for document in store.documents(EVENT_KIND, 10_000)? {
        let Ok(item) = serde_json::from_value::<EventItem>(document.value) else {
            continue;
        };
        if item.status != EventStatus::Active {
            continue;
        }
        let Some(source) = &item.source else {
            continue;
        };
        if source.channel != "chaoxing" {
            continue;
        }
        let Some(external_id) = &source.source_id else {
            continue;
        };
        if item.starts_at < window_start || item.starts_at >= window_end {
            continue;
        }
        // 课表类条目由 jwxt/本地事件负责，不要保留云端镜像副本。
        if class_keys.contains(&(item.title.clone(), item.starts_at)) {
            let mut item = item;
            item.status = EventStatus::Cancelled;
            item.updated_at = now;
            anyhow::ensure!(
                store.put_document(
                    EVENT_KIND,
                    &document.id,
                    Some(document.revision),
                    &serde_json::to_value(&item)?,
                )?,
                "取消课表镜像 {} 失败（可能并发更新）",
                document.id
            );
            cancelled += 1;
            continue;
        }
        if cloud_ids.contains(external_id) {
            continue;
        }
        let mut item = item;
        item.status = EventStatus::Cancelled;
        item.updated_at = now;
        anyhow::ensure!(
            store.put_document(
                EVENT_KIND,
                &document.id,
                Some(document.revision),
                &serde_json::to_value(&item)?,
            )?,
            "取消云端日程镜像 {} 失败（可能并发更新）",
            document.id
        );
        cancelled += 1;
    }
    Ok((pulled, cancelled))
}

/// 从 `jwxt_timetable` + `jwxt_meta` 算出窗口内的课表键 `(课程 @教室, 开始秒)`。
/// 用于反向镜像去重：课表类云端条目由本地课表/事件负责，不再抄一份本地镜像。
fn timetable_keys(
    store: &Arc<dyn TaskStore>,
    window_start: i64,
    window_end: i64,
    offset_seconds: i32,
) -> Result<BTreeSet<(String, i64)>> {
    let mut out = BTreeSet::new();
    let Some(meta_doc) = store.document("jwxt_meta", "reader")? else {
        return Ok(out);
    };
    let meta: serde_json::Value = serde_json::from_value(meta_doc.value)?;
    let Some(semester_start) = meta
        .get("semester_start")
        .and_then(serde_json::Value::as_str)
        .and_then(|text| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok())
    else {
        return Ok(out);
    };
    let Some(times) = meta
        .get("section_times")
        .and_then(serde_json::Value::as_array)
    else {
        return Ok(out);
    };
    let times: Vec<NaiveTime> = times
        .iter()
        .filter_map(|value| value.as_str())
        .filter_map(|text| NaiveTime::parse_from_str(text, "%H:%M").ok())
        .collect();
    if times.is_empty() {
        return Ok(out);
    }
    let Some(offset) = FixedOffset::east_opt(offset_seconds) else {
        return Ok(out);
    };
    for document in store.documents("jwxt_timetable", 20)? {
        let Ok(snapshot) = serde_json::from_value::<TimetableSnapshot>(document.value) else {
            continue;
        };
        for meeting in snapshot_meetings(&snapshot) {
            let (Some(first), Some(_last)) = (meeting.start_section, meeting.end_section) else {
                continue;
            };
            let Some(start_time) = times.get(first as usize - 1) else {
                continue;
            };
            for week in meeting.weeks {
                let date = semester_start
                    + ChronoDuration::days((week as i64 - 1) * 7 + meeting.weekday as i64 - 1);
                let Some(starts_at) = offset
                    .from_local_datetime(&date.and_time(*start_time))
                    .single()
                    .map(|dt| dt.timestamp())
                else {
                    continue;
                };
                if starts_at < window_start || starts_at >= window_end {
                    continue;
                }
                let title = if meeting.classroom.trim().is_empty() {
                    meeting.course.clone()
                } else {
                    format!("{} @{}", meeting.course, meeting.classroom)
                };
                out.insert((title, starts_at));
            }
        }
    }
    Ok(out)
}
