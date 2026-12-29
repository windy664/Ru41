//! 智慧树扫码登录（知到 App 扫一扫）。
//!
//! 链路（2026-12-29 抓包确认）：
//! 1. `GET passport.zhihuishu.com/qrCodeLogin/getLoginQrImg` → `{img(base64 PNG), qrToken}`；
//! 2. PNG 里是一条 `https://t.g2s.cn/...?token=<qrToken>` 短链，给知到 App 扫；
//! 3. 轮询 `getLoginQrInfo?qrToken=`：-1 等待 / 0 已扫 / 1 确认 / 2,3 失效；
//! 4. 状态 1 带回 `oncePassword`（和可选 uuid）；`POST /user/abnormalLogin` 过异地检查后
//!    `GET /login?pwd=<oncePassword>&service=...`，跟随后写回 cookies.json。
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use reqwest::redirect::Policy;
use serde::Serialize;
use serde_json::Value;

use crate::sso::{self, Outcome};

const PASSPORT: &str = "https://passport.zhihuishu.com";
const QR_IMG: &str = "/qrCodeLogin/getLoginQrImg";
const QR_INFO: &str = "/qrCodeLogin/getLoginQrInfo";
const ABNORMAL_LOGIN: &str = "/user/abnormalLogin";
const LOGIN: &str = "/login";
const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";
/// 扫码确认后建立智慧树网页会话的服务；与登录页扫码脚本一致。
pub const DEFAULT_QR_SERVICE: &str = "https://onlineservice-api.zhihuishu.com/login/gologin";

#[derive(Clone, Debug)]
pub struct QrConfig {
    /// sidecar / 插件共用的 cookies.json（Playwright storage_state 数组）。
    pub cookie_path: std::path::PathBuf,
    /// 扫码确认后的回跳服务；默认 `DEFAULT_QR_SERVICE`。
    pub service: String,
    pub timeout_secs: u64,
    pub interval_secs: u64,
}

impl QrConfig {
    pub fn new(cookie_path: std::path::PathBuf) -> Self {
        Self {
            cookie_path,
            service: DEFAULT_QR_SERVICE.to_owned(),
            timeout_secs: 180,
            interval_secs: 1,
        }
    }
}

#[derive(Clone, Serialize)]
pub struct QrChallenge {
    pub qr_token: String,
    /// 二维码图片里解出的短链，可直接发给用户/在手机打开。
    pub qr_link: String,
    /// 原始 PNG（base64），客户端可自己渲染二维码。
    pub image_png_base64: String,
    #[serde(skip)]
    pub(crate) client: reqwest::Client,
    #[serde(skip)]
    pub(crate) jar: Arc<ru41::adapters::cookie_jar::SimpleJar>,
    #[serde(skip)]
    pub(crate) config: QrConfig,
}

#[derive(Clone, Debug, Serialize)]
pub struct QrPoll {
    pub status: i64,
    pub message: Option<String>,
    /// 已扫码（还没确认）或已确认。
    pub scanned: bool,
    /// 已确认，可以 complete。
    pub completed: bool,
    #[serde(skip)]
    pub(crate) once_password: Option<String>,
    #[serde(skip)]
    pub(crate) uuid: Option<String>,
}

fn http_client(jar: Arc<ru41::adapters::cookie_jar::SimpleJar>) -> Result<reqwest::Client> {
    let hosts = [
        ("passport.zhihuishu.com", 443),
        ("www.zhihuishu.com", 443),
        ("onlineweb.zhihuishu.com", 443),
        ("cloudapi.polymas.com", 443),
        ("hike-teaching-center.polymas.com", 443),
        ("zhsoc.zhihuishu.com", 443),
        ("onlineservice-api.zhihuishu.com", 443),
    ];
    let builder = ru41::util::with_dns_fallback(
        ru41::util::http_client_builder()
            .user_agent(BROWSER_UA)
            .cookie_provider(jar)
            .redirect(Policy::limited(12)),
        &hosts,
    );
    builder.build().context("构建扫码登录 HTTP 客户端失败")
}

fn set_referer(req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    req.header(reqwest::header::REFERER, format!("{PASSPORT}/login"))
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/javascript, */*; q=0.01",
        )
}

/// 生成一张登录二维码并解出其中的短链。
pub async fn begin(config: QrConfig) -> Result<QrChallenge> {
    let jar = Arc::new(ru41::adapters::cookie_jar::SimpleJar::default());
    let client = http_client(jar.clone())?;
    let value: Value = set_referer(client.get(format!("{PASSPORT}{QR_IMG}")))
        .send()
        .await
        .context("获取智慧树登录二维码失败")?
        .error_for_status()
        .context("二维码接口返回非 2xx")?
        .json()
        .await
        .context("二维码接口返回非 JSON")?;
    let img = value
        .get("img")
        .and_then(|v| v.as_str())
        .context("二维码响应缺少 img")?;
    let qr_token = value
        .get("qrToken")
        .and_then(|v| v.as_str())
        .context("二维码响应缺少 qrToken")?
        .to_owned();
    let png = base64::engine::general_purpose::STANDARD
        .decode(img)
        .context("二维码 img base64 解码失败")?;
    let texts =
        ru41::adapters::qr::decode_png_texts(&png).context("二维码图片里没有可解码的 QR 内容")?;
    let qr_link = texts
        .into_iter()
        .find(|t| t.starts_with("http"))
        .context("二维码内容不是 HTTP 链接")?;
    Ok(QrChallenge {
        qr_token,
        qr_link,
        image_png_base64: img.to_owned(),
        client,
        jar,
        config,
    })
}

impl QrChallenge {
    pub async fn poll(&self) -> Result<QrPoll> {
        let value: Value = set_referer(
            self.client
                .get(format!("{PASSPORT}{QR_INFO}"))
                .query(&[("qrToken", self.qr_token.as_str())]),
        )
        .send()
        .await
        .context("轮询二维码状态失败")?
        .error_for_status()
        .context("二维码状态接口返回非 2xx")?
        .json()
        .await
        .context("二维码状态不是 JSON")?;
        let status = value.get("status").and_then(|v| v.as_i64()).unwrap_or(-1);
        let message = value.get("msg").and_then(|v| v.as_str()).map(str::to_owned);
        let once_password = value
            .get("oncePassword")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let uuid = value
            .get("uuid")
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        Ok(QrPoll {
            status,
            message,
            scanned: matches!(status, 0 | 1),
            completed: status == 1,
            once_password,
            uuid,
        })
    }

    /// 扫码确认后建立网页会话，验活并写回 cookies.json。
    pub async fn complete(&self, poll: QrPoll) -> Result<Outcome> {
        if !poll.completed {
            bail!("二维码尚未确认（status={}）", poll.status);
        }
        let once_password = poll
            .once_password
            .as_deref()
            .context("扫码确认响应缺少 oncePassword")?;
        if let Some(uuid) = poll.uuid.as_deref() {
            let value: Value = set_referer(
                self.client
                    .post(format!("{PASSPORT}{ABNORMAL_LOGIN}"))
                    .form(&[("uuid", uuid)]),
            )
            .send()
            .await
            .context("扫码登录异地检查请求失败")?
            .error_for_status()
            .context("扫码登录异地检查返回非 2xx")?
            .json()
            .await
            .context("扫码登录异地检查不是 JSON")?;
            let status = value.get("status").and_then(|v| v.as_i64()).unwrap_or(-1);
            if status != 0 {
                return Ok(Outcome::failed(format!(
                    "扫码登录被异地登录检查拦截（status={status}）"
                )));
            }
        }
        let response = set_referer(self.client.get(format!("{PASSPORT}{LOGIN}")).query(&[
            ("pwd", once_password),
            ("service", self.config.service.as_str()),
        ]))
        .send()
        .await
        .context("扫码登录回跳 passport 失败")?
        .error_for_status()
        .context("扫码登录回跳返回非 2xx")?;
        let landed = response.url().as_str().to_owned();
        let mut merged = ru41::adapters::cas_login::storage_state_map(&self.config.cookie_path);
        merged.extend(self.jar.merged());
        let code = sso::verify(&merged).await?;
        if code != Some(200) {
            return Ok(Outcome::failed(format!(
                "扫码回跳落点 {landed}，但 polymas 验活 code={code:?}；未写回 cookies.json"
            )));
        }
        let changed = sso::write_back(&self.config.cookie_path, &merged)?;
        let mut outcome = Outcome::new("refreshed");
        outcome.code = code;
        outcome.changed = changed.clone();
        outcome.detail = format!(
            "扫码登录成功，落点 {landed}；写回 {}",
            if changed.is_empty() {
                "（无变更）".to_owned()
            } else {
                changed.join(",")
            }
        );
        Ok(outcome)
    }

    /// 轮询到确认/失效；返回确认状态（调用方再 complete）。
    pub async fn wait(&self) -> Result<QrPoll> {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.timeout_secs.max(1));
        loop {
            let poll = self.poll().await?;
            if poll.completed {
                return Ok(poll);
            }
            if matches!(poll.status, 2 | 3) {
                return Ok(poll);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("扫码超时（{} 秒）", self.config.timeout_secs);
            }
            tokio::time::sleep(Duration::from_secs(self.config.interval_secs.max(1))).await;
        }
    }
}
