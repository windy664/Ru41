//! 智慧树扫码登录（知到 App 扫一扫），供 HTTP API 与插件 CLI 共用。
//!
//! 协议（2026-12-29 实测）：
//! 1. `GET passport.zhihuishu.com/qrCodeLogin/getLoginQrImg` → `{img, qrToken}`；
//! 2. PNG 解出 `https://t.g2s.cn/...?token=<qrToken>`；
//! 3. 轮询 `getLoginQrInfo?qrToken=`：-1 等待 / 0 已扫 / 1 确认 / 2,3 失效；
//! 4. 确认后用 `oncePassword` 回跳 passport，写回 cookies.json 并做 polymas 验活。
//!
//! ⚠️ `t.g2s.cn` 的短链是给知到 App 扫码的，不是浏览器一键登录链接。
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use reqwest::redirect::Policy;
use serde::Serialize;
use serde_json::Value;

use crate::adapters::cas_login::{BROWSER_UA, storage_state_map};
use crate::adapters::cookie_jar::SimpleJar;

const PASSPORT: &str = "https://passport.zhihuishu.com";
const QR_IMG: &str = "/qrCodeLogin/getLoginQrImg";
const QR_INFO: &str = "/qrCodeLogin/getLoginQrInfo";
const ABNORMAL_LOGIN: &str = "/user/abnormalLogin";
const LOGIN: &str = "/login";
const POLYMAS_API: &str = "https://cloudapi.polymas.com/user/user/v2/get-current-user-detail";
/// 扫码确认后建立智慧树网页会话的服务；与登录页扫码脚本一致。
pub const DEFAULT_QR_SERVICE: &str = "https://onlineservice-api.zhihuishu.com/login/gologin";
const WANT: [&str; 9] = [
    "ai-poly",
    "polymas-token",
    "zhs-jt-cas",
    "jt-cas",
    "AI-POLY-UINFO",
    "CASLOGC",
    "aic-zhs-u",
    "polymas_locale",
    "hike-polymas-identity",
];

#[derive(Clone, Debug)]
pub struct QrConfig {
    /// sidecar / 插件共用的 cookies.json（Playwright storage_state 数组）。
    pub cookie_path: PathBuf,
    pub service: String,
    pub timeout_secs: u64,
    pub interval_secs: u64,
}

impl QrConfig {
    pub fn new(cookie_path: PathBuf) -> Self {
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
    /// 二维码图片里的短链；给用户/知到 App 扫，不要当浏览器登录链接。
    pub qr_link: String,
    /// 原始 PNG base64，前端直接 `Image.memory` 渲染。
    pub image_png_base64: String,
    #[serde(skip)]
    pub(crate) client: reqwest::Client,
    #[serde(skip)]
    pub(crate) jar: Arc<SimpleJar>,
    #[serde(skip)]
    pub(crate) config: QrConfig,
}

#[derive(Clone, Debug, Serialize)]
pub struct QrPoll {
    pub status: i64,
    pub message: Option<String>,
    pub scanned: bool,
    pub completed: bool,
    #[serde(skip)]
    pub(crate) once_password: Option<String>,
    #[serde(skip)]
    pub(crate) uuid: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct QrOutcome {
    /// valid / refreshed / failed
    pub status: String,
    pub code: Option<u64>,
    pub changed: Vec<String>,
    pub detail: String,
}

impl QrOutcome {
    pub fn failed(detail: String) -> Self {
        Self {
            status: "failed".into(),
            code: None,
            changed: Vec::new(),
            detail,
        }
    }
}

fn http_client(jar: Arc<SimpleJar>) -> Result<reqwest::Client> {
    let hosts = [
        ("passport.zhihuishu.com", 443),
        ("www.zhihuishu.com", 443),
        ("onlineweb.zhihuishu.com", 443),
        ("cloudapi.polymas.com", 443),
        ("hike-teaching-center.polymas.com", 443),
        ("zhsoc.zhihuishu.com", 443),
        ("onlineservice-api.zhihuishu.com", 443),
    ];
    let builder = crate::util::with_dns_fallback(
        crate::util::http_client_builder()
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
    let jar = Arc::new(SimpleJar::default());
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
        crate::adapters::qr::decode_png_texts(&png).context("二维码图片里没有可解码的 QR 内容")?;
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
    pub async fn complete(&self, poll: QrPoll) -> Result<QrOutcome> {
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
                return Ok(QrOutcome::failed(format!(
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
        let mut merged = storage_state_map(&self.config.cookie_path);
        merged.extend(self.jar.merged());
        let code = verify(&merged).await?;
        if code != Some(200) {
            return Ok(QrOutcome::failed(format!(
                "扫码回跳落点 {landed}，但 polymas 验活 code={code:?}；未写回 cookies.json"
            )));
        }
        let changed = write_back(&self.config.cookie_path, &merged)?;
        Ok(QrOutcome {
            status: "refreshed".into(),
            code,
            detail: format!(
                "扫码登录成功，落点 {landed}；写回 {}",
                if changed.is_empty() {
                    "（无变更）".to_owned()
                } else {
                    changed.join(",")
                }
            ),
            changed,
        })
    }

    pub async fn wait(&self) -> Result<QrPoll> {
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.timeout_secs.max(1));
        loop {
            let poll = self.poll().await?;
            if poll.completed || matches!(poll.status, 2 | 3) {
                return Ok(poll);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!("扫码超时（{} 秒）", self.config.timeout_secs);
            }
            tokio::time::sleep(Duration::from_secs(self.config.interval_secs.max(1))).await;
        }
    }
}

/// 验活：POST polymas 用户详情，code==200 才算有效。
pub async fn verify(cookies: &BTreeMap<String, String>) -> Result<Option<u64>> {
    let Some(auth) = cookies.get("ai-poly").filter(|v| !v.is_empty()) else {
        return Ok(Some(0));
    };
    let pairs: Vec<String> = cookies
        .iter()
        .filter(|(name, _)| name.as_str() != "AI-POLY-UINFO")
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let uid = cookies
        .get("AI-POLY-UINFO")
        .map(|raw| percent_decode(raw))
        .and_then(|decoded| serde_json::from_str::<Value>(&decoded).ok())
        .and_then(|v| v.get("userNid").and_then(|n| n.as_str()).map(str::to_owned))
        .unwrap_or_default();
    let response = crate::util::http_client_builder()
        .user_agent(BROWSER_UA)
        .build()
        .context("构建验活客户端失败")?
        .post(POLYMAS_API)
        .header(reqwest::header::COOKIE, pairs.join("; "))
        .header("Authorization", auth.as_str())
        .header("Zhsuid", uid)
        .header("Content-Type", "application/json;charset=UTF-8")
        .header("Origin", "https://hike-teaching-center.polymas.com")
        .body("{}")
        .send()
        .await
        .context("验活请求失败")?;
    let value: Value = response.json().await.context("验活响应不是合法 JSON")?;
    Ok(value.get("code").and_then(|c| c.as_u64()))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                out.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn domain_for(name: &str) -> &'static str {
    if name.contains("poly") {
        ".polymas.com"
    } else {
        ".zhihuishu.com"
    }
}

/// 把 cookie 合并进 Playwright storage_state 文件；0600 + 原子替换。
pub fn write_back(path: &Path, cookies: &BTreeMap<String, String>) -> Result<Vec<String>> {
    let mut list: Vec<Value> = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let mut changed = Vec::new();
    for (name, value) in cookies {
        if value.is_empty() {
            continue;
        }
        let existing = list
            .iter_mut()
            .find(|item| item.get("name").and_then(|v| v.as_str()) == Some(name.as_str()));
        match existing {
            Some(item) => {
                let old = item
                    .get("value")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if old != value.as_str() {
                    item["value"] = Value::String(value.clone());
                    changed.push(name.clone());
                }
            }
            None => {
                if WANT.contains(&name.as_str()) {
                    list.push(serde_json::json!({
                        "name": name,
                        "value": value,
                        "domain": domain_for(name),
                        "path": "/",
                    }));
                    changed.push(format!("{name}(new)"));
                }
            }
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建目录失败: {}", parent.display()))?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&list)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(changed)
}
