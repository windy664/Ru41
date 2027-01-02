use anyhow::Result;
use ru41::{ports::channel::NotifyChannel, ports::storage::TaskStore};
use serde::Serialize;
use std::sync::Arc;

use crate::portal::{PortalConfig, PortalSession};
use crate::source::{EcardBalance, EcardClient, EcardRoom};

/// 水电监控配置（对应配置文件的 [sources.ecard]）。
#[derive(Debug, Clone)]
pub struct EcardConfig {
    /// 显式房间；None = 登录后从 `/powerfee/index` 自动发现本人默认宿舍。
    pub room: Option<EcardRoom>,
    /// 虚拟校园卡门户 SSO；None = 本容器不查余额（只读快照）。
    pub portal: Option<PortalConfig>,
    /// 电量低余额阈值（度）。
    pub power_threshold: f64,
    /// 水量低余额阈值（吨）。
    pub water_threshold: f64,
    pub interval_secs: u64,
    /// 提醒投递目标（装配层按 [notify] 渠道解析，如 feishu 的 default 或 qq 的 user:{openid}）。
    pub notify_target: String,
    /// 每日推送余额日报（健康读数也发一条；低余额仍走提醒）。
    pub daily_report: bool,
}

impl Default for EcardConfig {
    /// 语义默认值与 EcardSection::resolved 对齐；测试构造只需写关心的字段。
    fn default() -> Self {
        Self {
            room: None,
            portal: None,
            power_threshold: 10.0,
            water_threshold: 1.0,
            interval_secs: 86_400,
            notify_target: String::new(),
            daily_report: false,
        }
    }
}

/// 一次轮询的报告。
#[derive(Debug, Serialize)]
pub struct EcardReport {
    pub power: Option<f64>,
    pub water: Option<f64>,
    pub power_label: Option<String>,
    pub water_label: Option<String>,
    pub room_label: String,
    /// 本次是否写入了读数（当天首条或数值变化才写）。
    pub recorded: bool,
    pub alert_sent: bool,
    pub alert_reason: Option<String>,
    pub report_sent: bool,
}

/// 水电监控：查询余额 → 读数落 records 形成历史 → 阈值判断（纯 Rust，不经 Agent）
/// → 低余额经注入的通知渠道提醒（同一天最多一条）。
#[derive(Clone)]
pub struct EcardTracker {
    store: Arc<dyn TaskStore>,
    client: EcardClient,
    notifier: Option<Arc<dyn NotifyChannel>>,
    config: EcardConfig,
    portal: Option<PortalSession>,
}

impl EcardTracker {
    pub fn new(
        store: Arc<dyn TaskStore>,
        client: EcardClient,
        notifier: Option<Arc<dyn NotifyChannel>>,
        config: EcardConfig,
    ) -> Self {
        let portal = config.portal.as_ref().map(PortalSession::new);
        Self {
            store,
            client,
            notifier,
            config,
            portal,
        }
    }

    /// 房间：显式配置优先；否则从门户水电页解析本人默认宿舍。
    async fn room_for(&self, token: &str) -> Result<EcardRoom> {
        if let Some(room) = &self.config.room {
            return Ok(room.clone());
        }
        let Some(portal) = &self.portal else {
            anyhow::bail!(
                "ecard portal required: 需 [sources.ecard] sso_base/portal_base + CAS 账密"
            );
        };
        let found = portal.default_room(token).await?;
        Ok(EcardRoom {
            impl_type: found.impl_type,
            school_area_no: found.school_area_no,
            building_no: found.building_no,
            room_num: found.room_num,
        })
    }

    /// 取余额：门户会话优先，失效时刷新一次。
    async fn fetch_balance(&self) -> Result<EcardBalance> {
        let Some(portal) = &self.portal else {
            anyhow::bail!(
                "ecard portal required: 需 [sources.ecard] sso_base/portal_base + CAS 账密"
            );
        };
        // 先用已有会话 token；失败再走一次 SSO 刷新。
        if let Ok(token) = portal.token().await
            && let Ok(room) = self.room_for(&token).await
            && let Ok(balance) = self.client.get_balance(&room, &token).await
        {
            return Ok(balance);
        }
        let token = portal.refresh().await?;
        let room = self.room_for(&token).await?;
        self.client.get_balance(&room, &token).await
    }

    pub async fn poll_once(&self) -> Result<EcardReport> {
        let balance = self.fetch_balance().await?;
        let now = ru41::util::now();
        let today = ru41::util::today_utc(now);
        let power = balance.power_value();
        let water = balance.water_value();
        let room_label = format!(
            "{} {}",
            balance.building.as_deref().unwrap_or(""),
            balance.room.as_deref().unwrap_or("")
        )
        .trim()
        .to_owned();
        // 读数落库：同日覆盖（保留最新），跨日形成历史；余额回升即为充值。
        // 只有「当天第一条」或「数值真的变了」才写 —— 高频轮询时没变化就跳过，
        // 否则 30 秒一轮会白白写 2880 次同一条记录。
        // 注意 put_document(None) 是 insert-or-ignore，覆盖必须带现有 revision。
        let existing = self.store.document("ecard_reading", &today)?;
        let unchanged = existing.as_ref().is_some_and(|doc| {
            doc.value["power"].as_f64() == power
                && doc.value["water"].as_f64() == water
                && doc.value["room"].as_str() == Some(room_label.as_str())
        });
        let recorded = if unchanged {
            false
        } else {
            let written = self.store.put_document(
                "ecard_reading",
                &today,
                existing.as_ref().map(|d| d.revision),
                &serde_json::json!({
                    "power": power,
                    "water": water,
                    "room": room_label,
                    "ts": now,
                }),
            )?;
            anyhow::ensure!(written, "ecard_reading 被并发修改，读数未保存");
            true
        };

        let mut low = Vec::new();
        if let Some(p) = power
            && p <= self.config.power_threshold
        {
            low.push(format!(
                "电 {:.2}度（阈值 {:.0}）",
                p, self.config.power_threshold
            ));
        }
        if let Some(w) = water
            && w <= self.config.water_threshold
        {
            low.push(format!(
                "水 {:.2}吨（阈值 {:.0}）",
                w, self.config.water_threshold
            ));
        }
        let mut alert_sent = false;
        let mut alert_reason = None;
        if !low.is_empty() {
            alert_reason = Some(low.join("，"));
            // 同日已提醒过就不重复打扰。
            let alerted = self.store.document("ecard_alert", &today)?.is_some();
            if !alerted && let Some(notifier) = &self.notifier {
                let items = low
                    .iter()
                    .map(|item| format!("- {item}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let trend = self.balance_trend(&today);
                notifier
                    .send(
                        &self.config.notify_target,
                        None,
                        &format!(
                            "## ⚡ 水电提醒\n\n- 房间：{room_label}\n{items}\n- 查询时间：{today}\n\n{}",
                            trend.estimate
                        ),
                    )
                    .await?;
                self.store.put_document(
                    "ecard_alert",
                    &today,
                    None,
                    &serde_json::json!({ "ts": now, "power": power, "water": water }),
                )?;
                alert_sent = true;
            }
        }
        // 每日日报：daily_report 开启时，每天第一条健康读数也推送余额快照；
        // ecard_report 同日去重，低余额仍单独走 ecard_alert，不重复打扰。
        let mut report_sent = false;
        if low.is_empty()
            && self.config.daily_report
            && let Some(notifier) = &self.notifier
            && self.store.document("ecard_report", &today)?.is_none()
        {
            let trend = self.balance_trend(&today);
            notifier
                .send(
                    &self.config.notify_target,
                    None,
                    &format!(
                        "## ⚡ 水电日报\n\n- 房间：{room_label}\n{}\n- 日期：{today}\n\n{}\n> 低于阈值（电 {:.0} 度 / 水 {:.0} 吨）会单独提醒",
                        trend.lines.join("\n"),
                        trend.estimate,
                        self.config.power_threshold,
                        self.config.water_threshold,
                    ),
                )
                .await?;
            self.store.put_document(
                "ecard_report",
                &today,
                None,
                &serde_json::json!({ "ts": now, "power": power, "water": water }),
            )?;
            report_sent = true;
        }
        Ok(EcardReport {
            power,
            water,
            power_label: balance.power_label,
            water_label: balance.water_label,
            room_label,
            recorded,
            alert_sent,
            alert_reason,
            report_sent,
        })
    }

    /// 读数趋势：近 7 天历史 → 较前次变化（↓消耗 / ↑充值）、日均消耗、可用天数。
    /// 只报日报数字太空洞（2026-11-01 用户反馈）：要有前后变化。
    fn balance_trend(&self, today: &str) -> BalanceTrend {
        let mut history: Vec<(String, f64, f64)> = self
            .store
            .documents("ecard_reading", 10)
            .map(|docs| {
                let mut rows: Vec<(String, f64, f64)> = docs
                    .into_iter()
                    .filter_map(|doc| {
                        let power = doc.value["power"].as_f64()?;
                        let water = doc.value["water"].as_f64()?;
                        Some((doc.id, power, water))
                    })
                    .collect();
                rows.sort_by(|a, b| a.0.cmp(&b.0));
                rows
            })
            .unwrap_or_default();
        history.retain(|(date, _, _)| date.as_str() <= today);

        let fmt_delta = |prev: f64, cur: f64| -> String {
            let delta = cur - prev;
            if delta.abs() < 0.005 {
                "持平".to_owned()
            } else if delta < 0.0 {
                format!("↓消耗 {:.2}", -delta)
            } else {
                format!("↑充值 {:.2}", delta)
            }
        };

        let mut lines = Vec::new();
        let (cur_power, cur_water) = history
            .last()
            .map(|(_, p, w)| (*p, *w))
            .unwrap_or((0.0, 0.0));
        match history.len() {
            0 => {
                lines.push("- 数据不足，暂无趋势".to_owned());
            }
            1 => {
                lines.push(format!("- 电：{cur_power:.2} 度（首次记录）"));
                lines.push(format!("- 水：{cur_water:.2} 吨（首次记录）"));
            }
            _ => {
                let (_, prev_power, prev_water) = history[history.len() - 2];
                lines.push(format!(
                    "- 电：{cur_power:.2} 度（较昨日 {}）",
                    fmt_delta(prev_power, cur_power)
                ));
                lines.push(format!(
                    "- 水：{cur_water:.2} 吨（较昨日 {}）",
                    fmt_delta(prev_water, cur_water)
                ));
            }
        }

        // 日均消耗：相邻读数只计下降段（回升是充值，不是负消耗）。
        let mut power_used = 0.0;
        let mut water_used = 0.0;
        let mut spans = 0;
        for window in history.windows(2) {
            let ((d0, p0, w0), (d1, p1, w1)) = (&window[0], &window[1]);
            if d0 != d1 {
                power_used += (p0 - p1).max(0.0);
                water_used += (w0 - w1).max(0.0);
                spans += 1;
            }
        }
        let estimate = if spans > 0 && power_used > 0.005 {
            let daily_power = power_used / spans as f64;
            let daily_water = water_used / spans as f64;
            let days_left = if daily_power > 0.005 {
                Some((cur_power / daily_power).round() as i64)
            } else {
                None
            };
            let water_part = if daily_water > 0.0005 {
                format!("，水日均 {daily_water:.2} 吨")
            } else {
                String::new()
            };
            match days_left {
                Some(days) => format!(
                    "> 📉 近 {spans} 天：电日均消耗 {daily_power:.2} 度{water_part}，**约还能用 {days} 天**"
                ),
                None => format!("> 📉 近 {spans} 天：电日均消耗 {daily_power:.2} 度{water_part}"),
            }
        } else {
            "> 📉 累计天数不足，再观察两天出趋势".to_owned()
        };

        BalanceTrend { lines, estimate }
    }
}

/// 读数趋势排版结果。
struct BalanceTrend {
    lines: Vec<String>,
    estimate: String,
}

impl ru41::ingress::schedule::SimplePollJob for EcardTracker {
    type Report = EcardReport;

    fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.config.interval_secs)
    }

    async fn poll(&self) -> anyhow::Result<Self::Report> {
        self.poll_once().await
    }
}
