use ru41::{
    adapters::database::sqlite::SqliteTaskStore, ports::channel::NotifyChannel,
    ports::storage::TaskStore,
};
use ru41_plugin_ecard::{EcardClient, EcardTracker};

mod support;

use std::{
    future::Future,
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex},
};

const BALANCE_JSON: &str = r#"{"ret":true,"msg":"查询成功","obj":{
  "roomNum":"2158","powerBalance":"8.5","waterBalance":"2.8",
  "schoolAreaNo":"81","buildingNo":"1859","schoolArea":"测试校区",
  "building":"测试楼A栋","room":"A#101",
  "formatPowerBalanceStr":"8.50度","formatWaterBalanceStr":"2.80吨"}}"#;

const HEALTHY_JSON: &str = r#"{"ret":true,"msg":"查询成功","obj":{
  "roomNum":"2158","powerBalance":"33.5","waterBalance":"3.4",
  "schoolAreaNo":"81","buildingNo":"1859","schoolArea":"测试校区",
  "building":"测试楼A栋","room":"A#101",
  "formatPowerBalanceStr":"33.50度","formatWaterBalanceStr":"3.40吨"}}"#;

#[derive(Default)]
struct MockChannel {
    sent: Mutex<Vec<String>>,
}

impl NotifyChannel for MockChannel {
    fn channel_id(&self) -> &str {
        "mock"
    }
    fn send<'a>(
        &'a self,
        target: &'a str,
        _msg_id: Option<&'a str>,
        text: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            self.sent.lock().unwrap().push(format!("{target}|{text}"));
            Ok(())
        })
    }
}

fn make_tracker(
    store: &Arc<dyn TaskStore>,
    base_url: &str,
    session_path: &Path,
    notifier: Option<Arc<dyn NotifyChannel>>,
    power_threshold: f64,
) -> EcardTracker {
    let mut config = support::ecard_config(base_url, session_path);
    config.power_threshold = power_threshold;
    EcardTracker::new(
        store.clone(),
        EcardClient::with_base_url(format!("{base_url}/portal")),
        notifier,
        config,
    )
}

#[tokio::test]
async fn poll_records_reading_and_alerts_below_threshold() {
    let mock = support::mock_portal(BALANCE_JSON).await;
    let base = mock.base.clone();
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = Arc::new(MockChannel::default());
    let notifier: Arc<dyn NotifyChannel> = channel.clone();
    let tracker = make_tracker(
        &store,
        &base,
        &dir.path().join("cas-session.json"),
        Some(notifier),
        10.0,
    );

    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.power, Some(8.5));
    assert_eq!(report.water, Some(2.8));
    assert_eq!(report.room_label, "测试楼A栋 A#101");
    assert!(report.recorded, "当天首条必须落库");
    assert!(report.alert_sent);
    assert!(report.alert_reason.unwrap().contains("8.50度"));

    // 请求体带门户 token 与房间参数。
    let body = mock.hits.lock().unwrap().bodies[0].clone();
    assert!(body.contains("token=portal-token"));
    assert!(body.contains("roomNum=2158"));

    // 读数与提醒都已落库。
    let today = ru41::util::today_utc(ru41::util::now());
    let reading = store.document("ecard_reading", &today).unwrap().unwrap();
    assert_eq!(reading.value["power"], 8.5);
    let revision = reading.revision;
    assert!(store.document("ecard_alert", &today).unwrap().is_some());

    // 第二轮数值没变：不重复提醒，也不重写记录。
    let second = tracker.poll_once().await.unwrap();
    assert!(!second.recorded, "数值未变不应写库");
    assert_eq!(
        store
            .document("ecard_reading", &today)
            .unwrap()
            .unwrap()
            .revision,
        revision,
        "未变化时记录 revision 不应变"
    );
    assert!(!second.alert_sent);
    assert_eq!(channel.sent.lock().unwrap().len(), 1);
    let text = channel.sent.lock().unwrap()[0].clone();
    assert!(text.starts_with("default|## ⚡ 水电提醒"));
    assert!(text.contains("8.50度"));

    // 模拟上一次存的是旧值：数值变化时必须覆盖写。
    let revision = store
        .document("ecard_reading", &today)
        .unwrap()
        .unwrap()
        .revision;
    store
        .put_document(
            "ecard_reading",
            &today,
            Some(revision),
            &serde_json::json!({"power": 1.0, "water": 0.1, "room": "旧房间", "ts": 0}),
        )
        .unwrap();
    let third = tracker.poll_once().await.unwrap();
    assert!(third.recorded, "数值变化时必须写库");
    assert_eq!(
        store
            .document("ecard_reading", &today)
            .unwrap()
            .unwrap()
            .value["power"],
        8.5
    );
}

#[tokio::test]
async fn no_alert_above_threshold() {
    let mock = support::mock_portal(BALANCE_JSON).await;
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = Arc::new(MockChannel::default());
    let notifier: Arc<dyn NotifyChannel> = channel.clone();
    let tracker = make_tracker(
        &store,
        &mock.base,
        &dir.path().join("cas-session.json"),
        Some(notifier),
        5.0,
    );

    let report = tracker.poll_once().await.unwrap();
    assert!(!report.alert_sent);
    assert_eq!(report.alert_reason, None);
    assert!(channel.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn daily_report_sends_once_per_day_when_enabled() {
    let mock = support::mock_portal(HEALTHY_JSON).await;
    let base = mock.base.clone();
    let dir = tempfile::tempdir().unwrap();
    let session_path = dir.path().join("cas-session.json");
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let channel = Arc::new(MockChannel::default());
    let notifier: Arc<dyn NotifyChannel> = channel.clone();
    let mut config = support::ecard_config(&base, &session_path);
    config.notify_target = "default".into();
    config.daily_report = true;
    let tracker = EcardTracker::new(
        store.clone(),
        EcardClient::with_base_url(format!("{base}/portal")),
        Some(notifier),
        config,
    );

    // 首轮：健康读数也推日报。
    let report = tracker.poll_once().await.unwrap();
    assert!(!report.alert_sent);
    assert!(report.report_sent);
    let text = channel.sent.lock().unwrap()[0].clone();
    assert!(text.starts_with("default|## ⚡ 水电日报"));
    assert!(text.contains("33.50 度"));

    // 同日第二轮：读数照常更新，日报不重复。
    let again = tracker.poll_once().await.unwrap();
    assert!(!again.report_sent);
    assert_eq!(channel.sent.lock().unwrap().len(), 1);
    assert!(
        store
            .document("ecard_report", &ru41::util::today_utc(ru41::util::now()))
            .unwrap()
            .is_some()
    );

    // 未开启 daily_report 时不发送。
    let mut quiet_config = support::ecard_config(&base, &session_path);
    quiet_config.notify_target = "default".into();
    let quiet = EcardTracker::new(
        store,
        EcardClient::with_base_url(format!("{base}/portal")),
        Some(Arc::new(MockChannel::default())),
        quiet_config,
    );
    assert!(!quiet.poll_once().await.unwrap().report_sent);
}

#[tokio::test]
async fn rejected_response_is_an_error() {
    let mock = support::mock_portal(r#"{"ret":false,"msg":"token已失效","obj":null}"#).await;
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn TaskStore> =
        Arc::new(SqliteTaskStore::open(&dir.path().join("state.db")).unwrap());
    let tracker = make_tracker(
        &store,
        &mock.base,
        &dir.path().join("cas-session.json"),
        None,
        10.0,
    );
    let error = tracker.poll_once().await.unwrap_err();
    assert!(format!("{error:#}").contains("token已失效"));
}
