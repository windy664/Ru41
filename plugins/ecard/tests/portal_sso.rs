//! 虚拟校园卡门户 SSO：CAS 自动验证码 → ST → sso 跳板 → 门户 token →
//! powerfee/getBalance；验证会话复用（第二次轮询不再触发 SSO）。

mod support;

use ru41::{adapters::database::sqlite::SqliteTaskStore, ports::storage::TaskStore};
use ru41_plugin_ecard::{EcardClient, EcardTracker};
use std::sync::Arc;

const BALANCE_JSON: &str = r#"{"ret":true,"msg":"查询成功","obj":{
  "powerBalance":"21.05","waterBalance":"0.2",
  "schoolAreaNo":"81","buildingNo":"1859","schoolArea":"广州校区",
  "building":"书院楼V栋","room":"V#541",
  "formatPowerBalanceStr":"21.05度","formatWaterBalanceStr":"0.20吨"}}"#;

fn tracker(base: &str, dir: &std::path::Path) -> EcardTracker {
    let store: Arc<dyn TaskStore> = Arc::new(SqliteTaskStore::open(&dir.join("state.db")).unwrap());
    EcardTracker::new(
        store,
        EcardClient::with_base_url(format!("{base}/portal")),
        None,
        support::ecard_config(base, &dir.join("cas-session.json")),
    )
}

#[tokio::test]
async fn portal_sso_fetches_balance_and_reuses_session() {
    let mock = support::mock_portal(BALANCE_JSON).await;
    let dir = tempfile::tempdir().unwrap();
    let tracker = tracker(&mock.base, dir.path());

    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.power, Some(21.05));
    assert_eq!(report.water, Some(0.2));
    assert!(report.room_label.contains("V#541"));

    {
        let hits = mock.hits.lock().unwrap();
        assert_eq!(hits.balance, 1);
        assert!(hits.bodies[0].contains("token=portal-token"));
        assert!(hits.kaptcha >= 1, "首次应走 CAS 自动登录");
    }

    // 第二次轮询：门户 cookie 已落盘，不再触发 CAS/验证码。
    let kaptcha_before = mock.hits.lock().unwrap().kaptcha;
    let report = tracker.poll_once().await.unwrap();
    assert_eq!(report.power, Some(21.05));
    let hits = mock.hits.lock().unwrap();
    assert_eq!(hits.balance, 2);
    assert_eq!(hits.kaptcha, kaptcha_before, "会话复用后不该再取验证码");
}
