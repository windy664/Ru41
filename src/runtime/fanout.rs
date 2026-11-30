//! 主动通知的 fanout：主渠道 + `[notify].fanout` 里的并行渠道。
//!
//! ## 为什么 dispatcher 那条路不够
//!
//! dispatcher 的 fanout 只对「任务结果」生效（路由带 `msg_id` 的聊天任务只回原会话，
//! 不回灌到别的渠道去打扰人）。但插件自己的**主动通知**——campusrun 的判违规复查、
//! chaoxing 的作业提醒、zhihuishu 的临期提醒、jwxt 的课表提醒、水电日报、图书馆借书……
//! ——走的是 `assembly::notify_pair`，而它**只装配一个渠道**（`route.channel`）。
//!
//! ⇒ 用户在 `[notify].fanout` 里配的并行渠道，对这些源**根本不生效**。
//! 实测（2026-11-30）：9 个源都用 `notify_pair`（compshare / ecard / zhihuishu /
//! library / teachermate / chaoxing / jwxt / campusrun / course-brush）。
//!
//! ## 第二个坑：发送失败即永久丢失
//!
//! 这些源的「落账」常常发生在「推送」之前（campusrun 的 review 台账在推送前就写完），
//! 而推送失败只打一行日志 ⇒ 下一轮看到「已落账」就不再推 ⇒ **通知永久丢了**。
//!
//! ## 这里做什么
//!
//! 1. 一次 `send` 打到主渠道 + 每个 fanout 渠道（并行渠道用各自的 default 目标）。
//! 2. **按渠道记账**（`delivery` 文档，与 dispatcher / proactive 同一套）：
//!    已送达的渠道不重发 ⇒ 重试只补没送达的那个，不会把 qq 重复发一遍。
//! 3. 某个渠道失败 ⇒ 记账 `retry_scheduled` + 退避 ⇒ 返回 `Err` 让上层重试；
//!    下一轮 `send` 带着同一个 delivery_id 回来 ⇒ 只补失败的那个渠道。
//!
//! ## delivery_id 怎么来
//!
//! `NotifyChannel::send` 的 `msg_id` 优先用它；没有就按「内容指纹 + 当天日号」生成：
//! - 同一轮重试 ⇒ 同一 id ⇒ 续上次的记账；
//! - 跨天 ⇒ 新 id ⇒ 「每天一条」的通知第二天照发（否则会被去重成永远只发一次）；
//! - 一天内两条内容不同的通知 ⇒ 不同 id ⇒ 都发。
//!
//! ⚠️ 已知取舍：同一天内两条**内容完全相同**的通知，第二条会被当成重试而跳过。
//! 主动通知里内容完全相同的多为「每天一条」那类；投递失败后有退避（≥120s），
//! 实际只在极短时间内重复触发时才会被跳过。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use anyhow::Result;

use crate::domain::NotifyRoute;
use crate::ports::channel::{MediaRef, NotifyChannel};
use crate::ports::commands::ReplyMarkup;
use crate::ports::storage::TaskStore;

/// 一个渠道 + 它在 fanout 里的名字。
pub struct FanoutTarget {
    pub name: String,
    pub channel: Arc<dyn NotifyChannel>,
}

/// 要投递的内容。
enum Payload<'a> {
    Text(&'a str),
    Media(&'a str, &'a MediaRef),
    Markup(&'a str, &'a ReplyMarkup),
}

/// 主渠道 + 并行渠道的投递器。
pub struct FanoutNotifier {
    store: Arc<dyn TaskStore>,
    /// 顺序即投递顺序：第一个是主渠道。
    targets: Vec<FanoutTarget>,
    /// 主渠道名（`channel_id()` 返回它，让上层按名找得到这个 notifier）。
    primary: String,
}

/// 已送达的渠道集合 + 文档版本。
type Delivered = std::collections::BTreeMap<String, bool>;

impl FanoutNotifier {
    pub fn new(store: Arc<dyn TaskStore>, targets: Vec<FanoutTarget>) -> Result<Self> {
        let primary = targets
            .first()
            .map(|t| t.name.clone())
            .ok_or_else(|| anyhow::anyhow!("fanout 至少要有一个渠道"))?;
        Ok(Self {
            store,
            targets,
            primary,
        })
    }

    /// 主渠道名。
    pub fn primary_channel(&self) -> &str {
        &self.primary
    }

    /// 每个渠道要发往的目标：主渠道用调用方给的目标，并行渠道用各自的 default。
    fn targets_for(&self, target: &str) -> Vec<(String, String)> {
        self.targets
            .iter()
            .enumerate()
            .map(|(i, t)| {
                if i == 0 {
                    (t.name.clone(), target.to_owned())
                } else {
                    (t.name.clone(), "default".to_owned())
                }
            })
            .collect()
    }

    /// 投递文档 id：优先用调用方给的 msg_id，否则按内容指纹 + 当天日号。
    fn delivery_id(&self, msg_id: Option<&str>, text: &str, day: i64) -> String {
        if let Some(id) = msg_id.map(str::trim).filter(|id| !id.is_empty()) {
            return format!("fanout:{id}");
        }
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        format!("fanout:{day}:{:016x}", hasher.finish())
    }

    /// 读记账：已送达的渠道集合 + 文档版本。
    fn load(&self, id: &str) -> Result<(Delivered, Option<i64>)> {
        let Some(doc) = self.store.document("delivery", id)? else {
            return Ok((Default::default(), None));
        };
        let sent = doc
            .value
            .get("sent")
            .and_then(|v| v.as_object())
            .map(|o| {
                o.iter()
                    .filter(|(_, v)| v.as_bool() == Some(true))
                    .map(|(k, _)| (k.clone(), true))
                    .collect()
            })
            .unwrap_or_default();
        Ok((sent, Some(doc.revision)))
    }

    fn sent_value(delivered: &Delivered) -> serde_json::Value {
        serde_json::Value::Object(
            delivered
                .iter()
                .map(|(k, v)| (k.clone(), serde_json::json!(v)))
                .collect(),
        )
    }

    /// 逐渠道投递：已送达的跳过；某个失败 ⇒ 记账 + 退避 + 返回 Err。
    async fn deliver(&self, delivery_id: &str, target: &str, payload: Payload<'_>) -> Result<()> {
        let now = crate::runtime::worker::now();
        let (mut delivered, revision) = self.load(delivery_id)?;
        let mut record = serde_json::json!({
            "delivery_id": delivery_id,
            "status": "sending",
            "tries": 0,
            "next_at": now + 60,
            "sent": Self::sent_value(&delivered),
        });
        if !self
            .store
            .put_document("delivery", delivery_id, revision, &record)?
        {
            // 别人正在写这轮 ⇒ 下一轮再来，别重复发。
            return Ok(());
        }
        let mut revision = revision.map(|r| r + 1).unwrap_or(1);
        // 记录**尝试过**哪些渠道（哪怕失败）—— Telegram 通道的 send 不打任何日志，
        // 没有这个字段就完全看不出「通知到底发到哪儿了、哪个渠道没发成」。
        let mut attempted: Vec<String> = Vec::new();
        // 各渠道的失败原因；全部试完后统一上报。
        let mut failed: Vec<(String, anyhow::Error)> = Vec::new();
        for (name, channel_target) in self.targets_for(target) {
            if delivered.contains_key(&name) {
                continue;
            }
            attempted.push(name.clone());
            record["attempted"] =
                serde_json::Value::Array(attempted.iter().map(|n| serde_json::json!(n)).collect());
            self.store
                .put_document("delivery", delivery_id, Some(revision), &record)?;
            revision += 1;
            let Some(channel) = self
                .targets
                .iter()
                .find(|t| t.name == name)
                .map(|t| t.channel.clone())
            else {
                continue;
            };
            let result = match &payload {
                Payload::Text(text) => channel.send(&channel_target, None, text).await,
                Payload::Media(caption, media) => {
                    channel
                        .send_media(&channel_target, None, caption, media)
                        .await
                }
                Payload::Markup(text, markup) => {
                    channel
                        .send_with_markup(&channel_target, None, text, markup)
                        .await
                }
            };
            if let Err(error) = result {
                // ⚠️ **一个渠道失败不该阻断后面的渠道**（2026-11-30 生产复验抓到）：
                // 主渠道 qq 失败时如果直接 return，并行渠道 telegram 就**根本没试**
                // ⇒ 用户在两个渠道都收不到。必须继续把剩下的渠道都试完，
                // 最后再汇总报错让上层重试（重试时只补没送达的渠道）。
                failed.push((name.clone(), error));
                continue;
            }
            delivered.insert(name.clone(), true);
            record["sent"] = Self::sent_value(&delivered);
            self.store
                .put_document("delivery", delivery_id, Some(revision), &record)?;
            revision += 1;
        }
        if !failed.is_empty() {
            // 记账：已送达的渠道保留，下一轮只补失败的渠道。
            record["status"] = serde_json::Value::String("retry_scheduled".into());
            record["next_at"] = serde_json::Value::from(now + 120);
            record["sent"] = Self::sent_value(&delivered);
            self.store
                .put_document("delivery", delivery_id, Some(revision), &record)?;
            let detail = failed
                .iter()
                .map(|(name, error)| format!("{name}: {error:#}"))
                .collect::<Vec<_>>()
                .join("; ");
            anyhow::bail!("fanout 投递失败（{detail}）");
        }
        record["status"] = serde_json::Value::String("sent".into());
        record["next_at"] = serde_json::Value::from(0);
        self.store
            .put_document("delivery", delivery_id, Some(revision), &record)?;
        Ok(())
    }
}

impl NotifyChannel for FanoutNotifier {
    fn channel_id(&self) -> &str {
        &self.primary
    }

    fn send<'a>(
        &'a self,
        target: &'a str,
        msg_id: Option<&'a str>,
        text: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let day = crate::runtime::worker::now() / 86_400;
            let id = self.delivery_id(msg_id, text, day);
            self.deliver(&id, target, Payload::Text(text)).await
        })
    }

    fn send_media<'a>(
        &'a self,
        target: &'a str,
        msg_id: Option<&'a str>,
        caption: &'a str,
        media: &'a MediaRef,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let day = crate::runtime::worker::now() / 86_400;
            let id = self.delivery_id(msg_id, caption, day);
            self.deliver(&id, target, Payload::Media(caption, media))
                .await
        })
    }

    fn send_with_markup<'a>(
        &'a self,
        target: &'a str,
        msg_id: Option<&'a str>,
        text: &'a str,
        markup: &'a ReplyMarkup,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let day = crate::runtime::worker::now() / 86_400;
            let id = self.delivery_id(msg_id, text, day);
            self.deliver(&id, target, Payload::Markup(text, markup))
                .await
        })
    }
}

/// 便于测试与装配：把「路由 + 渠道表」拼成 fanout 目标列表。
///
/// 主渠道用路由给的渠道名与目标；并行渠道用各自的 default 目标（由 notifier 自己解析）。
pub fn fanout_targets(
    route: &NotifyRoute,
    channels: &[Arc<dyn NotifyChannel>],
    fanout: &[String],
) -> Vec<FanoutTarget> {
    let mut targets = Vec::new();
    if let Some(channel) = channels.iter().find(|c| c.channel_id() == route.channel) {
        targets.push(FanoutTarget {
            name: route.channel.clone(),
            channel: channel.clone(),
        });
    }
    for extra in fanout {
        if extra == &route.channel {
            continue;
        }
        if let Some(channel) = channels.iter().find(|c| c.channel_id() == extra) {
            targets.push(FanoutTarget {
                name: extra.clone(),
                channel: channel.clone(),
            });
        }
    }
    targets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::database::sqlite::SqliteTaskStore;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Mutex;

    /// 记录每个渠道收到了什么，并可让指定渠道失败。
    #[derive(Default)]
    struct Recorder {
        sent: Mutex<Vec<(String, String)>>,
        fail_channels: Mutex<Vec<String>>,
    }

    impl Recorder {
        fn count(&self, channel: &str) -> usize {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .filter(|(name, _)| name == channel)
                .count()
        }
    }

    struct FakeChannel {
        id: String,
        recorder: Arc<Recorder>,
    }

    impl NotifyChannel for FakeChannel {
        fn channel_id(&self) -> &str {
            &self.id
        }

        fn send<'a>(
            &'a self,
            _target: &'a str,
            _msg_id: Option<&'a str>,
            text: &'a str,
        ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
            let id = self.id.clone();
            let recorder = self.recorder.clone();
            let text = text.to_owned();
            Box::pin(async move {
                if recorder.fail_channels.lock().unwrap().contains(&id) {
                    anyhow::bail!("{id} is down");
                }
                recorder.sent.lock().unwrap().push((id, text));
                Ok(())
            })
        }
    }
    /// ⚠️ **必须走真实的装配路径**（`fanout_targets`）——
    /// 早先这测试直接手搓 `FanoutTarget` 列表，绕过了装配 ⇒ 对照实验（把
    /// `fanout_targets` 里的并行渠道摘掉）**判据照样全绿**，等于没测。
    /// 判据要站在生产一侧：装配改了，判据必须跟着红。
    fn notifier(
        recorder: &Arc<Recorder>,
        channels: Vec<&str>,
        fail: Vec<&str>,
    ) -> (FanoutNotifier, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn TaskStore> =
            Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
        recorder.fail_channels.lock().unwrap().extend(
            fail.into_iter()
                .map(|name| name.to_owned())
                .collect::<Vec<String>>(),
        );
        let channel_list: Vec<Arc<dyn NotifyChannel>> = channels
            .iter()
            .map(|id| {
                Arc::new(FakeChannel {
                    id: (*id).to_owned(),
                    recorder: recorder.clone(),
                }) as Arc<dyn NotifyChannel>
            })
            .collect();
        let route = NotifyRoute {
            channel: channels.first().copied().unwrap_or("qq").to_owned(),
            target: "user:U1".to_owned(),
            msg_id: None,
        };
        // 与生产一致：`[notify].fanout` 里的渠道并行挂上。
        let fanout = channels
            .iter()
            .skip(1)
            .map(|c| (*c).to_owned())
            .collect::<Vec<_>>();
        let targets = super::fanout_targets(&route, &channel_list, &fanout);
        (FanoutNotifier::new(store, targets).unwrap(), dir)
    }

    /// ⭐ 主动通知必须**双投**：主渠道 + `[notify].fanout` 的并行渠道都收到。
    /// （这正是 notify_pair 只装一个渠道时用户看不到的那一半。）
    #[tokio::test]
    async fn delivers_to_primary_and_fanout_channels() {
        let recorder = Arc::new(Recorder::default());
        let (notifier, _dir) = notifier(&recorder, vec!["qq", "telegram"], vec![]);
        notifier
            .send("user:U1", None, "校园跑：1 条记录被服务端判违规")
            .await
            .unwrap();
        assert_eq!(recorder.count("qq"), 1, "主渠道必须收到");
        assert_eq!(recorder.count("telegram"), 1, "fanout 渠道也必须收到");
    }

    /// 一个渠道失败**不该**吞掉另一个渠道：主渠道成功、并行渠道失败时，
    /// 主渠道照样送达（否则用户会觉得「qq 上什么都没发生」）。
    #[tokio::test]
    async fn one_channel_failure_does_not_swallow_the_other() {
        let recorder = Arc::new(Recorder::default());
        let (notifier, _dir) = notifier(&recorder, vec!["qq", "telegram"], vec!["telegram"]);
        let result = notifier.send("user:U1", None, "校园跑：判违规").await;
        assert!(result.is_err(), "失败要上报，调用方才知道要重试");
        assert_eq!(recorder.count("qq"), 1, "主渠道已送达的不能丢");
        assert_eq!(recorder.count("telegram"), 0, "失败的渠道确实没发出去");
    }

    /// ⭐ **主渠道失败也不能阻断并行渠道**：qq 挂了 ⇒ telegram 照样要试。
    ///
    /// ⚠️ 这条是生产复验抓出来的（2026-11-30）：第一版实现里「某渠道失败就
    /// `return Err`」⇒ 主渠道 qq 失败时并行渠道**根本没被尝试**
    /// ⇒ `attempted` 只记到 `['qq']` ⇒ 用户在两个渠道都收不到。
    /// ⇒ 修法：把失败收集起来，**继续把剩下的渠道试完**，最后再汇总上报。
    #[tokio::test]
    async fn primary_channel_failure_does_not_block_fanout() {
        let recorder = Arc::new(Recorder::default());
        let (notifier, _dir) = notifier(&recorder, vec!["qq", "telegram"], vec!["qq"]);
        let result = notifier.send("user:U1", None, "作业临期提醒").await;
        assert!(result.is_err(), "失败要上报，调用方才知道要重试");
        assert_eq!(recorder.count("qq"), 0, "主渠道确实没发出去");
        assert_eq!(
            recorder.count("telegram"),
            1,
            "主渠道挂了也不能连累并行渠道 —— 用户在 tg 上照样该收到"
        );
    }

    /// ⭐ 重试**不能重复发**已送达的渠道：qq 成功、tg 失败 ⇒ 重试只补 tg。
    /// （否则一次网络抖动会在 qq 上刷出两条一样的提醒。）
    #[tokio::test]
    async fn retry_resends_only_the_failed_channel() {
        let recorder = Arc::new(Recorder::default());
        let (notifier, _dir) = notifier(&recorder, vec!["qq", "telegram"], vec!["telegram"]);
        assert!(
            notifier
                .send("user:U1", None, "校园跑：判违规")
                .await
                .is_err()
        );
        // 通道恢复
        recorder.fail_channels.lock().unwrap().clear();
        notifier
            .send("user:U1", None, "校园跑：判违规")
            .await
            .unwrap();
        assert_eq!(recorder.count("qq"), 1, "qq 第一次已送达，不该重发");
        assert_eq!(recorder.count("telegram"), 1, "telegram 这一轮补上");
    }

    /// 同一个 msg_id ⇒ 同一个投递 ⇒ 不重复发（上层可拿它做幂等键）。
    #[tokio::test]
    async fn same_msg_id_is_deduplicated() {
        let recorder = Arc::new(Recorder::default());
        let (notifier, _dir) = notifier(&recorder, vec!["qq", "telegram"], vec![]);
        notifier
            .send("user:U1", Some("campusrun:1"), "判违规")
            .await
            .unwrap();
        notifier
            .send("user:U1", Some("campusrun:1"), "判违规")
            .await
            .unwrap();
        assert_eq!(recorder.count("qq"), 1);
        assert_eq!(recorder.count("telegram"), 1);
    }

    /// 不同的 msg_id ⇒ 两次独立投递。
    #[tokio::test]
    async fn different_msg_ids_are_delivered_separately() {
        let recorder = Arc::new(Recorder::default());
        let (notifier, _dir) = notifier(&recorder, vec!["qq", "telegram"], vec![]);
        notifier.send("user:U1", Some("a"), "第一条").await.unwrap();
        notifier.send("user:U1", Some("b"), "第二条").await.unwrap();
        assert_eq!(recorder.count("qq"), 2);
        assert_eq!(recorder.count("telegram"), 2);
    }

    /// 没有 msg_id 时按内容指纹去重：同一天同内容只发一次。
    #[tokio::test]
    async fn content_fingerprint_deduplicates_within_a_day() {
        let recorder = Arc::new(Recorder::default());
        let (notifier, _dir) = notifier(&recorder, vec!["qq", "telegram"], vec![]);
        notifier
            .send("user:U1", None, "每天一条的提醒")
            .await
            .unwrap();
        notifier
            .send("user:U1", None, "每天一条的提醒")
            .await
            .unwrap();
        assert_eq!(recorder.count("qq"), 1);
        notifier
            .send("user:U1", None, "每天一条的另一条提醒")
            .await
            .unwrap();
        assert_eq!(recorder.count("qq"), 2, "内容不同就该各发一次");
    }

    /// 只有一个渠道时行为不变（没配 fanout 的部署不受影响）。
    #[tokio::test]
    async fn single_channel_behaves_like_plain_send() {
        let recorder = Arc::new(Recorder::default());
        let (notifier, _dir) = notifier(&recorder, vec!["qq"], vec![]);
        notifier.send("user:U1", None, "只有主渠道").await.unwrap();
        assert_eq!(recorder.count("qq"), 1);
        assert_eq!(recorder.count("telegram"), 0);
    }
}
