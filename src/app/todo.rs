use crate::{
    domain::{
        NotifyRoute,
        records::Document,
        todo::{
            TODO_KIND, TodoInput, TodoItem, TodoOptions, TodoOverview, TodoPriority, TodoStatus,
            TodoView, due_label, local_date,
        },
    },
    ports::{channel::ProactiveChannel, storage::TaskStore},
};
use anyhow::{Context, Result, ensure};

/// 数据版本文档：每次变更 +1（kind 独立，不进 todo 列表查询）。
const VERSION_KIND: &str = "todo_meta";
const VERSION_ID: &str = "version";

/// 到点提醒的单轮发送：汇总应提醒条目，经通知渠道送达后成功才去重；
/// 发送失败不记录，由调度循环下一轮重试。
///
/// 走**主动推送投递口**：主渠道 + fanout 渠道都发（提醒类消息同样要双投），
/// 并按渠道分别记账——某个渠道失败重试时，已送达的渠道不重发。
pub async fn send_due_reminders(
    service: &TodoService,
    deliverer: &dyn ProactiveChannel,
    route: &NotifyRoute,
    options: TodoOptions,
) -> Result<serde_json::Value> {
    let now = crate::util::now();
    let due = service.due_reminders(now, 20)?;
    if due.is_empty() {
        return Ok(serde_json::json!({"due": 0, "sent": false}));
    }
    // 投递 id：这一轮最早那条的提醒时间（同一轮重试 id 不变，跨轮各条分开）。
    let anchor = due
        .iter()
        .filter_map(|item| item.remind_at)
        .min()
        .unwrap_or(now);
    deliverer
        .deliver(
            route,
            &format!("todo:{anchor}"),
            &format_reminder(&due, now, options),
        )
        .await?;
    // 只有全部渠道都送达后才记录，失败会在下一轮重试（只补没送达的渠道）。
    for item in &due {
        service.mark_reminded(&item.id, now)?;
    }
    Ok(serde_json::json!({"due": due.len(), "sent": true}))
}

/// 主动提醒的 QQ markdown 文本；与 `/待办` 列表保持一致。
pub fn format_reminder(items: &[TodoItem], now: i64, options: TodoOptions) -> String {
    let mut lines = vec![format!("## 📋 待办提醒（{}）", items.len())];
    for item in items {
        lines.push(format!(
            "- **{}** — {}",
            item.title,
            due_label(item.due_at, now, options, true)
        ));
    }
    lines.join("\n")
}

/// 私人常驻待办用例；与一次性 Agent Task 不同，Todo 关注长期承诺、截止和逾期。
#[derive(Clone)]
pub struct TodoService {
    store: std::sync::Arc<dyn TaskStore>,
    options: TodoOptions,
}

/// 待办部分更新；`None` 表示不修改，`Some(None)` 表示清空时间。
#[derive(Clone, Debug, Default)]
pub struct TodoEdit {
    pub title: Option<String>,
    pub priority: Option<TodoPriority>,
    pub labels: Option<Vec<String>>,
    pub due_at: Option<Option<i64>>,
    pub remind_at: Option<Option<i64>>,
}

impl TodoService {
    pub fn new(store: std::sync::Arc<dyn TaskStore>, options: TodoOptions) -> Self {
        Self { store, options }
    }

    pub fn options(&self) -> TodoOptions {
        self.options
    }

    pub fn store(&self) -> &std::sync::Arc<dyn TaskStore> {
        &self.store
    }

    /// 当前数据版本（无变更历史时为 0）；obsidian 待办视图用它做渲染闸门。
    pub fn data_version(&self) -> Result<u64> {
        Ok(self
            .store
            .document(VERSION_KIND, VERSION_ID)?
            .and_then(|doc| doc.value["v"].as_u64())
            .unwrap_or(0))
    }

    /// 每次变更推进版本；失败只记日志——版本停进最坏是视图晚一轮刷新，不阻断业务。
    fn bump_version(&self) {
        if let Err(error) = self.bump_version_try() {
            eprintln!("[todo] version bump failed: {error:#}");
        }
    }

    fn bump_version_try(&self) -> Result<()> {
        for _ in 0..2 {
            let current = self.store.document(VERSION_KIND, VERSION_ID)?;
            let revision = current.as_ref().map(|doc| doc.revision);
            let next = current.and_then(|doc| doc.value["v"].as_u64()).unwrap_or(0) + 1;
            if self.store.put_document(
                VERSION_KIND,
                VERSION_ID,
                revision,
                &serde_json::json!({ "v": next }),
            )? {
                return Ok(());
            }
            // 并发撞车：重读 revision 再来一次；再撞放弃，下一次变更自然推进。
        }
        Ok(())
    }

    /// 按完整 id 取单条（路径参数用；不做短 id/标题匹配）。
    pub fn get(&self, id: &str) -> Result<TodoItem> {
        let id = id.trim();
        ensure!(!id.is_empty(), "todo id is required");
        self.entries()?
            .into_iter()
            .find(|(document, _)| document.id == id)
            .map(|(_, item)| item)
            .with_context(|| format!("todo item not found: {id}"))
    }

    /// 部分更新：只改传入字段；due/remind 可显式清空。
    pub fn edit(&self, id: &str, edit: TodoEdit, now: i64) -> Result<TodoItem> {
        self.update_exact(id, now, |item| {
            if let Some(title) = edit.title {
                item.title = title.trim().to_owned();
            }
            if let Some(priority) = edit.priority {
                item.priority = priority;
            }
            if let Some(labels) = edit.labels {
                let mut unique = Vec::new();
                for label in labels {
                    let label = label.trim().to_owned();
                    if !label.is_empty() && !unique.contains(&label) {
                        unique.push(label);
                    }
                }
                item.labels = unique;
            }
            if let Some(due_at) = edit.due_at {
                item.due_at = due_at;
            }
            if let Some(remind_at) = edit.remind_at {
                item.remind_at = remind_at;
                // 改提醒时间后重新触发（last_reminded_at 只用于去重）。
                item.last_reminded_at = None;
            }
            Ok(())
        })
    }

    pub fn add(&self, input: TodoInput, now: i64) -> Result<TodoItem> {
        let mut labels = Vec::new();
        for label in input.labels {
            let label = label.trim().to_owned();
            if !labels.contains(&label) {
                labels.push(label);
            }
        }
        let item = TodoItem {
            id: new_todo_id(now),
            title: input.title.trim().to_owned(),
            status: TodoStatus::Active,
            priority: input.priority,
            labels,
            due_at: input.due_at,
            remind_at: input.remind_at,
            last_reminded_at: None,
            completed_at: None,
            created_at: now,
            updated_at: now,
            source: input.source,
        };
        item.validate()?;
        self.store
            .put_document(TODO_KIND, &item.id, None, &serde_json::to_value(&item)?)?;
        self.bump_version();
        Ok(item)
    }

    pub fn list(&self, view: TodoView, now: i64, limit: usize) -> Result<Vec<TodoItem>> {
        ensure!(
            (1..=1000).contains(&limit),
            "todo list limit must be 1..1000"
        );
        let mut items = Vec::new();
        for (_, item) in self.entries()? {
            // 平台作业不进个人待办视图，作业走 /作业 聚合与平台自有提醒。
            if item.is_homework() {
                continue;
            }
            let include = match view {
                TodoView::All => true,
                TodoView::Today => self.bucket(&item, now) == Some(TodoBucket::Today),
                TodoView::Recent => self.bucket(&item, now) == Some(TodoBucket::Recent),
                TodoView::LongTerm => self.bucket(&item, now) == Some(TodoBucket::LongTerm),
                TodoView::Overdue => self.bucket(&item, now) == Some(TodoBucket::Overdue),
                TodoView::Inbox => self.bucket(&item, now) == Some(TodoBucket::Inbox),
                TodoView::Completed => item.status == TodoStatus::Completed,
            };
            if include {
                items.push(item);
            }
        }
        if view == TodoView::Completed {
            // 「最近完成的 N 条」：按完成时间倒序。这里全是历史条目，
            // 不适用 sort_active（那是未完成的截止时间序），也不做未完成优先。
            items.sort_by(|a, b| {
                b.completed_at
                    .unwrap_or(b.updated_at)
                    .cmp(&a.completed_at.unwrap_or(a.updated_at))
                    .then_with(|| b.created_at.cmp(&a.created_at))
                    .then_with(|| a.id.cmp(&b.id))
            });
        } else {
            sort_active(&mut items);
            // 未完成条目优先占配额：已完成/已取消的历史条目会把 limit 挤满，
            // 刚记下或还没做的条目直接被截断掉——清单里看不见（2026-12-09 生产实测）。
            // sort_by_key 是稳定排序：两个组内部保持 sort_active 的顺序。
            items.sort_by_key(|item| item.status != TodoStatus::Active);
        }
        items.truncate(limit);
        Ok(items)
    }

    /// 今日、近期、长期、收件箱和逾期在读取时计算，不把会过期的分类写进数据。
    pub fn overview(&self, now: i64, limit: usize) -> Result<TodoOverview> {
        let mut overview = TodoOverview::default();
        for (_, item) in self.entries()? {
            // 与 list 一致：平台作业不进个人待办概览。
            if item.is_homework() {
                continue;
            }
            match self.bucket(&item, now) {
                Some(TodoBucket::Overdue) => overview.overdue.push(item),
                Some(TodoBucket::Today) => overview.today.push(item),
                Some(TodoBucket::Recent) => overview.recent.push(item),
                Some(TodoBucket::LongTerm) => overview.long_term.push(item),
                Some(TodoBucket::Inbox) => overview.inbox.push(item),
                None => {}
            }
        }
        for items in [
            &mut overview.overdue,
            &mut overview.today,
            &mut overview.recent,
            &mut overview.long_term,
            &mut overview.inbox,
        ] {
            sort_active(items);
            items.truncate(limit);
        }
        Ok(overview)
    }

    pub fn complete(&self, selector: &str, now: i64) -> Result<TodoItem> {
        self.update(selector, now, |item| {
            ensure!(item.status == TodoStatus::Active, "todo item is not active");
            item.status = TodoStatus::Completed;
            item.completed_at = Some(now);
            Ok(())
        })
    }

    pub fn cancel(&self, selector: &str, now: i64) -> Result<TodoItem> {
        self.update(selector, now, |item| {
            ensure!(item.status == TodoStatus::Active, "todo item is not active");
            item.status = TodoStatus::Cancelled;
            Ok(())
        })
    }

    pub fn restore(&self, selector: &str, now: i64) -> Result<TodoItem> {
        self.update(selector, now, |item| {
            ensure!(
                matches!(item.status, TodoStatus::Completed | TodoStatus::Cancelled),
                "todo item is already active"
            );
            item.status = TodoStatus::Active;
            item.completed_at = None;
            Ok(())
        })
    }

    pub fn postpone(&self, selector: &str, due_text: &str, now: i64) -> Result<TodoItem> {
        let due_at = crate::domain::todo::parse_due(due_text, now, &self.options)?;
        self.update(selector, now, |item| {
            ensure!(item.status == TodoStatus::Active, "todo item is not active");
            item.due_at = Some(due_at);
            item.remind_at = Some(due_at);
            item.last_reminded_at = None;
            Ok(())
        })
    }

    /// Obsidian 视图里的标题编辑按锚点 id 写回：只改标题，不动状态与时间。
    pub fn rename(&self, id: &str, title: &str, now: i64) -> Result<TodoItem> {
        let title = title.trim();
        ensure!(!title.is_empty(), "todo title is required");
        self.update_exact(id, now, |item| {
            item.title = title.to_owned();
            Ok(())
        })
    }

    /// 已到提醒时间且本提醒尚未送达的活跃事项。
    pub fn due_reminders(&self, now: i64, limit: usize) -> Result<Vec<TodoItem>> {
        ensure!(
            (1..=200).contains(&limit),
            "todo reminder limit must be 1..200"
        );
        let mut items: Vec<TodoItem> = self
            .entries()?
            .into_iter()
            .map(|(_, item)| item)
            .filter(|item| {
                // 平台作业的临期提醒由各自平台服务负责，todo-remind 只管个人待办。
                !item.is_homework()
                    && item.status == TodoStatus::Active
                    && item.remind_at.is_some_and(|remind_at| remind_at <= now)
                    && item.last_reminded_at.unwrap_or(0) < item.remind_at.unwrap_or(0)
            })
            .collect();
        items.sort_by(|a, b| {
            a.remind_at
                .unwrap_or(i64::MAX)
                .cmp(&b.remind_at.unwrap_or(i64::MAX))
                .then_with(|| a.id.cmp(&b.id))
        });
        items.truncate(limit);
        Ok(items)
    }

    /// 同一提醒必须先送达成功再调用；发送失败时保留状态供下一轮重试。
    pub fn mark_reminded(&self, id: &str, now: i64) -> Result<()> {
        self.update_exact(id, now, |item| {
            item.last_reminded_at = Some(now);
            Ok(())
        })?;
        Ok(())
    }

    fn entries(&self) -> Result<Vec<(Document, TodoItem)>> {
        let mut entries = Vec::new();
        for document in self.store.documents(TODO_KIND, 10_000)? {
            let item: TodoItem = serde_json::from_value(document.value.clone())
                .with_context(|| format!("invalid todo item {}", document.id))?;
            item.validate()?;
            entries.push((document, item));
        }
        Ok(entries)
    }

    fn bucket(&self, item: &TodoItem, now: i64) -> Option<TodoBucket> {
        if item.status != TodoStatus::Active {
            return None;
        }
        let Some(due_at) = item.due_at else {
            return Some(TodoBucket::Inbox);
        };
        if due_at < now {
            return Some(TodoBucket::Overdue);
        }
        let today = local_date(now, self.options.offset_seconds);
        if local_date(due_at, self.options.offset_seconds) == today {
            return Some(TodoBucket::Today);
        }
        if due_at <= now + self.options.recent_days * 86_400 {
            return Some(TodoBucket::Recent);
        }
        Some(TodoBucket::LongTerm)
    }

    fn update_exact(
        &self,
        id: &str,
        now: i64,
        mutate: impl FnOnce(&mut TodoItem) -> Result<()>,
    ) -> Result<TodoItem> {
        let Some((document, mut item)) = self
            .entries()?
            .into_iter()
            .find(|(document, _)| document.id == id)
        else {
            anyhow::bail!("todo item not found: {id}");
        };
        mutate(&mut item)?;
        item.updated_at = now;
        item.validate()?;
        ensure!(
            self.store.put_document(
                TODO_KIND,
                &document.id,
                Some(document.revision),
                &serde_json::to_value(&item)?,
            )?,
            "todo item changed concurrently"
        );
        self.bump_version();
        Ok(item)
    }

    fn update(
        &self,
        selector: &str,
        now: i64,
        mutate: impl FnOnce(&mut TodoItem) -> Result<()>,
    ) -> Result<TodoItem> {
        let selector = selector.trim();
        ensure!(!selector.is_empty(), "todo selector is required");
        let matches: Vec<(Document, TodoItem)> = self
            .entries()?
            .into_iter()
            .filter(|(_, item)| selector_matches(item, selector))
            .collect();
        ensure!(!matches.is_empty(), "todo item not found: {selector}");
        ensure!(
            matches.len() == 1,
            "todo selector is ambiguous: {selector} matches {} items",
            matches.len()
        );
        let (document, mut item) = matches.into_iter().next().expect("checked one match");
        mutate(&mut item)?;
        item.updated_at = now;
        item.validate()?;
        ensure!(
            self.store.put_document(
                TODO_KIND,
                &document.id,
                Some(document.revision),
                &serde_json::to_value(&item)?,
            )?,
            "todo item changed concurrently"
        );
        self.bump_version();
        Ok(item)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TodoBucket {
    Overdue,
    Today,
    Recent,
    LongTerm,
    Inbox,
}

fn selector_matches(item: &TodoItem, selector: &str) -> bool {
    item.id == selector || item.short_id() == selector || item.short_id().starts_with(selector)
}

fn sort_active(items: &mut [TodoItem]) {
    items.sort_by(|a, b| {
        a.due_at
            .unwrap_or(i64::MAX)
            .cmp(&b.due_at.unwrap_or(i64::MAX))
            .then_with(|| b.priority.cmp(&a.priority))
            // 同一天没排期的条目：新记下的排前面（降序）。
            // 原来升序，最新一条永远垫底，一截断就整条消失。
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn new_todo_id(now: i64) -> String {
    format!("todo_{now:010}_{:016x}", rand::random::<u64>())
}

#[allow(dead_code)]
fn priority_is_used(_: TodoPriority) {}
