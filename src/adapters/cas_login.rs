//! 联奕 CAS 单点登录客户端（服务端 REST，非页面驱动）。
//!
//! 一套实现，多个附属共用：教务（jwxt）的 service 是 "{jwxt}/sso/lyiotlogin"，
//! 智慧树是 "{gateway}/v1/login/gologin" —— service 是参数，不是两套代码。
//!
//! 链路：
//! 1. GET {cas_base}/kaptcha?uid=<32hex> 取算术验证码（PNG base64）；
//! 2. 本地模板匹配求解（cas::solve），Ohdave RSA 加密密码（cas::ohdave_encrypt）；
//! 3. POST {cas_base}/v1/tickets → TGT；
//! 4. POST {cas_base}/v1/tickets/<TGT> 换 ST（免验证码）；
//! 5. GET <service>?ticket=<ST> 跟随 302 链，服务端在链上种各种会话 cookie。
//!
//! TGT 与会话 cookie 持久化到本地文件；该校 TGT 时效短，所以调用方一律走
//! 「会话有效就复用 → TGT 换 ST → 自动验证码登录」三级兜底。

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use reqwest::cookie::CookieStore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use super::cas::{ohdave_encrypt, solve};

/// CAS 票据端点。
pub const TICKETS_PATH: &str = "/v1/tickets";
/// CAS 图形验证码端点。
pub const KAPTCHA_PATH: &str = "/kaptcha";
/// 浏览器 UA（校园中间件对非浏览器 UA 敏感）。
pub const BROWSER_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36";

/// 最小 cookie 存储：按 (域, 名) 存值，可快照 / 回灌。
#[derive(Default)]
pub struct CasJar {
    cookies: Mutex<BTreeMap<(String, String), String>>,
}

impl CasJar {
    fn host_matches(domain: &str, host: &str) -> bool {
        host == domain || host.ends_with(&format!(".{domain}"))
    }

    /// 全部 cookie（域, 名, 值），按 (域, 名) 升序。
    pub fn snapshot(&self) -> Vec<(String, String, String)> {
        self.cookies
            .lock()
            .unwrap()
            .iter()
            .map(|((domain, name), value)| (domain.clone(), name.clone(), value.clone()))
            .collect()
    }

    /// 同名取第一个非空值（跨域同名以先种下的为准，与浏览器一致）。
    pub fn merged(&self) -> BTreeMap<String, String> {
        let mut out: BTreeMap<String, String> = BTreeMap::new();
        for (_, name, value) in self.snapshot() {
            if value.is_empty() {
                continue;
            }
            out.entry(name).or_insert(value);
        }
        out
    }

    /// 把快照回灌进 jar（会话文件恢复）。
    pub fn restore(&self, cookies: &[(String, String, String)]) {
        let mut jar = self.cookies.lock().unwrap();
        for (domain, name, value) in cookies {
            jar.insert((domain.clone(), name.clone()), value.clone());
        }
    }
}

impl CookieStore for CasJar {
    fn set_cookies(
        &self,
        cookie_headers: &mut dyn Iterator<Item = &reqwest::header::HeaderValue>,
        url: &url::Url,
    ) {
        let host = url.host_str().unwrap_or_default().to_owned();
        let mut jar = self.cookies.lock().unwrap();
        for raw in cookie_headers {
            let Ok(text) = raw.to_str() else { continue };
            let mut parts = text.split(';');
            let Some(kv) = parts.next() else { continue };
            let Some((name, value)) = kv.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if name.is_empty() {
                continue;
            }
            let domain = parts
                .filter_map(|attr| {
                    let attr = attr.trim();
                    attr.strip_prefix("domain=")
                        .or_else(|| attr.strip_prefix("Domain="))
                })
                .map(|d| d.trim_start_matches('.').to_owned())
                .next()
                .unwrap_or(host.clone());
            jar.insert((domain, name.to_owned()), value.trim().to_owned());
        }
    }

    fn cookies(&self, url: &url::Url) -> Option<reqwest::header::HeaderValue> {
        let host = url.host_str().unwrap_or_default();
        let jar = self.cookies.lock().unwrap();
        let pairs: Vec<String> = jar
            .iter()
            .filter(|((domain, _), value)| Self::host_matches(domain, host) && !value.is_empty())
            .map(|((_, name), value)| format!("{name}={value}"))
            .collect();
        if pairs.is_empty() {
            return None;
        }
        reqwest::header::HeaderValue::from_str(&pairs.join("; ")).ok()
    }
}

/// 持久化会话：CAS TGT + cookie 快照 + 待提交答案的验证码 uid。
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Session {
    #[serde(default)]
    pub cas_tgt: Option<String>,
    #[serde(default)]
    pub cookies: Vec<PersistedCookie>,
    /// 已下载但未提交答案的验证码 uid（人工兜底的两步式登录用）。
    #[serde(default)]
    pub captcha_uid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedCookie {
    pub domain: String,
    pub name: String,
    pub value: String,
}

/// CAS 客户端配置。
#[derive(Clone, Debug)]
pub struct CasConfig {
    /// CAS 基址，如 https://cas.gzus.edu.cn/lyuapServer
    pub cas_base: String,
    pub modulus: String,
    pub exponent: String,
    pub username: Option<String>,
    pub password: Option<String>,
    /// 本附属的 service（CAS 验票后回跳的入口）。
    pub service: String,
    /// TGT / 验证码 uid 的持久化路径。
    pub session_path: PathBuf,
    /// 除 CAS 外需要走 DoH 兜底的域（比如智慧树网关）。
    pub extra_hosts: Vec<String>,
}

/// 从 URL 取主机名（DoH 兜底按主机注入 resolve 表）。
pub fn host_of(base: &str) -> String {
    url::Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_owned()))
        .unwrap_or_default()
}

/// 生成验证码 uid（CAS 接受客户端任意字符串，用 32 位 hex）。
pub fn random_uid() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    (0..4)
        .map(|_| format!("{:08x}", rng.random::<u32>()))
        .collect()
}

/// CAS 客户端。cookie jar 可共享（jwxt 用它访问教务接口）。
#[derive(Clone)]
pub struct CasClient {
    jar: Arc<CasJar>,
    http: reqwest::Client,
    cfg: CasConfig,
}

impl CasClient {
    /// 自建 jar 与 HTTP 客户端（CAS 自身 + extra_hosts 都做 DoH 兜底）。
    pub fn new(cfg: CasConfig) -> Self {
        let jar = Arc::new(CasJar::default());
        let mut hosts: Vec<String> = vec![host_of(&cfg.cas_base)];
        hosts.extend(cfg.extra_hosts.iter().cloned());
        hosts.retain(|h| !h.is_empty());
        hosts.sort();
        hosts.dedup();
        let mut builder = crate::util::http_client_builder()
            .user_agent(BROWSER_UA)
            .cookie_provider(jar.clone())
            .redirect(reqwest::redirect::Policy::limited(12));
        let pairs: Vec<(&str, u16)> = hosts.iter().map(|h| (h.as_str(), 443u16)).collect();
        for over in crate::util::dns_fallback_overrides(&pairs) {
            builder = builder.resolve(&over.host, over.addr);
        }
        let http = builder.build().expect("reqwest client build");
        let client = Self { jar, http, cfg };
        client.restore_session();
        client
    }

    /// 复用外部 jar 与客户端（调用方还要用同一份 cookie 访问自己的接口）。
    pub fn with_parts(cfg: CasConfig, jar: Arc<CasJar>, http: reqwest::Client) -> Self {
        let client = Self { jar, http, cfg };
        client.restore_session();
        client
    }

    pub fn jar(&self) -> Arc<CasJar> {
        self.jar.clone()
    }

    pub fn config(&self) -> &CasConfig {
        &self.cfg
    }

    /// 预灌存量 cookie（浏览器里已有的会话要带着走：智慧树的机构登录回调
    /// 依赖账号侧 cookie，全新 jar 走不完全程）。
    pub fn seed(&self, entries: &[(String, String, String)]) {
        self.jar.restore(entries);
    }

    /// 读会话文件（**纯读**，不动 jar）。
    ///
    /// 曾经在这里顺手回灌 cookie，结果 persist_tgt 内部再调一次 load_session
    /// 就把「刚换到的会话」用「会话文件里的陈旧快照」覆盖掉 —— 教务验票成功、
    /// 课表接口却一直返回登录页（2026-12-12 生产实测 login_ok=false）。
    /// 回灌只允许在构造时做一次，见 restore_session。
    pub fn load_session(&self) -> Session {
        read_session(&self.cfg.session_path)
    }

    /// 用会话文件里的 cookie 快照初始化 jar（构造时调一次）。
    pub fn restore_session(&self) {
        let session = read_session(&self.cfg.session_path);
        let cookies: Vec<(String, String, String)> = session
            .cookies
            .iter()
            .map(|c| (c.domain.clone(), c.name.clone(), c.value.clone()))
            .collect();
        if !cookies.is_empty() {
            self.jar.restore(&cookies);
        }
    }

    fn save_session(&self, session: &Session) -> Result<()> {
        if let Some(parent) = self.cfg.session_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建目录失败: {}", parent.display()))?;
        }
        let tmp = self.cfg.session_path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(session)?)?;
        std::fs::rename(&tmp, &self.cfg.session_path)?;
        Ok(())
    }

    /// 持久化 TGT（连带当时的 cookie 快照）。
    pub fn persist_tgt(&self, tgt: &str) -> Result<()> {
        let mut session = self.load_session();
        session.cas_tgt = Some(tgt.to_owned());
        session.cookies = self
            .jar
            .snapshot()
            .into_iter()
            .map(|(domain, name, value)| PersistedCookie {
                domain,
                name,
                value,
            })
            .collect();
        self.save_session(&session)
    }

    /// 丢弃本地 TGT（验票失败时调用，避免每轮都拿死票去撞限流）。
    pub fn clear_tgt(&self) -> Result<()> {
        let mut session = self.load_session();
        if session.cas_tgt.is_none() {
            return Ok(());
        }
        session.cas_tgt = None;
        self.save_session(&session)
    }

    /// 上次下载但未提交答案的验证码 uid（人工两步式登录用）。
    pub fn pending_captcha_uid(&self) -> Option<String> {
        self.load_session().captcha_uid
    }

    /// 生成图形验证码并保存 PNG，返回 (uid, 图片路径)。
    /// 验证码与 uid 绑定：uid 持久化到会话文件，人工兜底时用同一 uid 提交答案。
    pub async fn download_captcha(&self) -> Result<(String, PathBuf)> {
        #[derive(Deserialize)]
        struct Kaptcha {
            #[serde(default)]
            uid: Option<String>,
            #[serde(default)]
            content: Option<String>,
        }
        let requested = random_uid();
        let kaptcha: Kaptcha = self
            .http
            .get(format!("{}{KAPTCHA_PATH}", self.cfg.cas_base))
            .query(&[("uid", requested.as_str())])
            .send()
            .await
            .context("获取 CAS 验证码失败")?
            .error_for_status()
            .context("CAS 验证码响应非 2xx")?
            .json()
            .await
            .context("CAS 验证码响应不是合法 JSON")?;
        let content = kaptcha.content.context("CAS 验证码响应缺少 content")?;
        let b64 = content
            .split_once(',')
            .map(|(_, tail)| tail)
            .unwrap_or(&content);
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .context("CAS 验证码 base64 解码失败")?;
        anyhow::ensure!(!bytes.is_empty(), "CAS 验证码图片为空");
        let path = self.cfg.session_path.with_extension("captcha.png");
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建目录失败: {}", parent.display()))?;
        }
        std::fs::write(&path, &bytes)
            .with_context(|| format!("写入验证码失败: {}", path.display()))?;
        let uid = kaptcha.uid.unwrap_or(requested);
        let mut session = self.load_session();
        session.captcha_uid = Some(uid.clone());
        self.save_session(&session)?;
        Ok((uid, path))
    }

    /// CAS 账密登录（需验证码答案），成功后持久化 TGT。
    pub async fn login(&self, captcha_uid: &str, captcha_code: &str) -> Result<String> {
        #[derive(Deserialize, Default)]
        struct TicketsResponse {
            #[serde(default)]
            tgt: Option<String>,
            #[serde(default)]
            data: Option<serde_json::Value>,
        }
        let username = self
            .cfg
            .username
            .as_deref()
            .context("缺统一身份认证账号（学号）")?;
        let password = self.cfg.password.as_deref().context("缺统一身份认证密码")?;
        let encrypted = ohdave_encrypt(password, &self.cfg.exponent, &self.cfg.modulus);
        let response: TicketsResponse = self
            .http
            .post(format!("{}{TICKETS_PATH}", self.cfg.cas_base))
            .form(&[
                ("username", username),
                ("password", encrypted.as_str()),
                ("service", self.cfg.service.as_str()),
                ("loginType", ""),
                ("id", captcha_uid),
                ("code", captcha_code),
            ])
            .send()
            .await
            .context("CAS 登录请求失败")?
            .json()
            .await
            .context("CAS 登录响应不是合法 JSON")?;
        if let Some(tgt) = response.tgt.filter(|t| t.starts_with("TGT-")) {
            self.persist_tgt(&tgt)?;
            return Ok(tgt);
        }
        let code = response
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(|v| v.as_str())
            .unwrap_or("UNKNOWN")
            .to_owned();
        bail!("CAS 登录被拒绝（{code}）")
    }

    /// 自动登录：取图 → 本地求解 → 提交；识别失败或被拒（CODEFALSE）换图重试。
    /// 密码错误 / 账号锁定等硬失败立即返回（不重试，防触发风控）。
    pub async fn auto_login(&self, attempts: usize) -> Result<String> {
        let mut last_error: Option<anyhow::Error> = None;
        for _ in 0..attempts {
            let (uid, path) = self.download_captcha().await?;
            let png = std::fs::read(&path).context("读取验证码图片失败")?;
            let Some(answer) = solve(&png) else {
                continue;
            };
            match self.login(&uid, &answer).await {
                Ok(tgt) => return Ok(tgt),
                Err(error) if error.to_string().contains("CODEFALSE") => {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("验证码识别连续失败，请检查模板库")))
    }

    /// TGT → ST（免验证码）。
    pub async fn service_ticket(&self, tgt: &str) -> Result<String> {
        let text = self
            .http
            .post(format!(
                "{}{TICKETS_PATH}/{}",
                self.cfg.cas_base,
                tgt.trim_start_matches('/')
            ))
            .form(&[
                ("service", self.cfg.service.as_str()),
                ("loginToken", "loginToken"),
            ])
            .send()
            .await
            .context("CAS 换 ST 请求失败")?
            .text()
            .await
            .context("CAS 换 ST 响应读取失败")?;
        let st = text.trim().to_owned();
        anyhow::ensure!(
            st.starts_with("ST-") || st.starts_with("http"),
            "CAS 换 ST 响应异常：{}",
            truncate(&st, 80)
        );
        Ok(st)
    }

    /// 拿 ST 去 service 受理：跟随 302 链，返回最终 URL。
    pub async fn apply_ticket(&self, st: &str) -> Result<String> {
        // service 可能自带 query（智慧树那条就带），所以用 Url 追加 ticket，
        // 不能硬拼 "?ticket="，否则会出现两个问号。
        let url = if st.starts_with("http") {
            st.to_owned()
        } else {
            let mut url = url::Url::parse(&self.cfg.service)
                .with_context(|| format!("service 不是合法 URL：{}", self.cfg.service))?;
            url.query_pairs_mut().append_pair("ticket", st);
            url.to_string()
        };
        let response = self
            .http
            .get(&url)
            .send()
            .await
            .context("service 受理票据请求失败")?;
        let status = response.status();
        let final_url = response.url().as_str().to_owned();
        eprintln!("[cas] 受理票据 {status} → {}", truncate(&final_url, 140));
        anyhow::ensure!(
            status.is_success(),
            "service 受理票据失败：{status} @ {}",
            truncate(&final_url, 100)
        );
        Ok(final_url)
    }

    /// 用 TGT 建立会话；reject_marker 命中的最终 URL 视为「仍停在登录页」。
    /// 验票端点有防抖/限流（连续验票会 404 甚至超时），失败要换新 ST 重试，
    /// 间隔 1s，最多 2 次。
    pub async fn establish(&self, tgt: &str, reject_marker: Option<&str>) -> Result<String> {
        let mut last_error = anyhow::anyhow!("未尝试");
        for attempt in 0..2 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            match self.establish_once(tgt, reject_marker).await {
                Ok(url) => return Ok(url),
                Err(error) => last_error = error,
            }
        }
        Err(last_error)
    }

    async fn establish_once(&self, tgt: &str, reject_marker: Option<&str>) -> Result<String> {
        let final_url = {
            let st = self.service_ticket(tgt).await?;
            self.apply_ticket(&st).await?
        };
        if let Some(marker) = reject_marker
            && final_url.contains(marker)
        {
            bail!(
                "验票后仍停留在登录页，会话未建立：{}",
                truncate(&final_url, 100)
            );
        }
        self.persist_tgt(tgt)?;
        Ok(final_url)
    }

    /// 用同一个 cookie jar 取 URL，返回 (最终 URL, 响应体)。
    pub async fn get_text(&self, url: &str) -> Result<(String, String)> {
        let response = self
            .http
            .get(url)
            .send()
            .await
            .with_context(|| format!("GET {} 失败", truncate(url, 120)))?;
        let status = response.status();
        let final_url = response.url().as_str().to_owned();
        let body = response.text().await.context("读取响应体失败")?;
        anyhow::ensure!(
            status.is_success(),
            "GET {} 返回 {status}（落点 {}）",
            truncate(url, 120),
            truncate(&final_url, 120)
        );
        Ok((final_url, body))
    }
}

/// 截断长串（日志/错误信息里只留可读部分）。
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    text.chars().take(max).collect::<String>() + "…"
}

fn read_session(path: &Path) -> Session {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Session::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// 读 Playwright storage_state 的完整条目（域, 名, 值），用于预灌 cookie jar。
pub fn storage_state_entries(path: &Path) -> Vec<(String, String, String)> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in list {
        let (Some(name), Some(value)) = (
            item.get("name").and_then(|v| v.as_str()),
            item.get("value").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        let domain = item
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .trim_start_matches('.')
            .to_owned();
        if domain.is_empty() || value.is_empty() {
            continue;
        }
        out.push((domain, name.to_owned(), value.to_owned()));
    }
    out
}

/// 读一份 Playwright storage_state 形式的 cookie 列表（name/value/domain/path）。
pub fn storage_state_map(path: &Path) -> BTreeMap<String, String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return BTreeMap::new();
    };
    let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(&raw) else {
        return BTreeMap::new();
    };
    let mut map: BTreeMap<String, String> = BTreeMap::new();
    for item in list {
        let (Some(name), Some(value)) = (
            item.get("name").and_then(|v| v.as_str()),
            item.get("value").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        map.entry(name.to_owned())
            .or_insert_with(|| value.to_owned());
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jar_snapshot_restore_roundtrip() {
        let jar = Arc::new(CasJar::default());
        let url = url::Url::parse("https://jwxt.gzus.edu.cn/jwglxt/").unwrap();
        let cookie = reqwest::header::HeaderValue::from_static(
            "JSESSIONID=abc; Domain=.gzus.edu.cn; Path=/",
        );
        let mut headers = std::iter::once(&cookie);
        jar.set_cookies(&mut headers, &url);
        assert_eq!(jar.snapshot()[0].0, "gzus.edu.cn");

        let restored = Arc::new(CasJar::default());
        restored.restore(&jar.snapshot());
        let value = restored
            .cookies(&url)
            .and_then(|v| v.to_str().ok().map(str::to_owned))
            .unwrap_or_default();
        assert_eq!(value, "JSESSIONID=abc");
    }

    #[test]
    fn persist_tgt_does_not_clobber_fresh_cookies_with_stale_file() {
        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("session.json");
        // 会话文件里是陈旧快照
        std::fs::write(
            &session_path,
            serde_json::to_vec(&serde_json::json!({
                "cas_tgt": "TGT-old",
                "cookies": [{"domain": "jwxt.gzus.edu.cn", "name": "JSESSIONID", "value": "stale"}]
            }))
            .unwrap(),
        )
        .unwrap();
        let cfg = CasConfig {
            cas_base: "https://cas.example/lyuapServer".into(),
            modulus: "010001".into(),
            exponent: "010001".into(),
            username: None,
            password: None,
            service: "https://jwxt.example/sso".into(),
            session_path: session_path.clone(),
            extra_hosts: vec![],
        };
        let jar = Arc::new(CasJar::default());
        let http = reqwest::Client::new();
        let cas = CasClient::with_parts(cfg, jar.clone(), http);
        // 构造时回灌：拿到 stale
        let url = url::Url::parse("https://jwxt.gzus.edu.cn/jwglxt/").unwrap();
        assert!(
            jar.cookies(&url)
                .and_then(|v| v.to_str().ok().map(str::to_owned))
                .unwrap_or_default()
                .contains("stale")
        );
        // 新会话覆盖 jar 后，persist_tgt 不能把它换回 stale
        // 同一域名键（host-only）：fresh 覆盖 stale，才能验证「不被换回去」
        let fresh =
            reqwest::header::HeaderValue::from_static("JSESSIONID=fresh; Path=/");
        let mut headers = std::iter::once(&fresh);
        jar.set_cookies(&mut headers, &url);
        cas.persist_tgt("TGT-new").unwrap();
        let value = jar
            .cookies(&url)
            .and_then(|v| v.to_str().ok().map(str::to_owned))
            .unwrap_or_default();
        assert!(
            value.contains("fresh") && !value.contains("stale"),
            "persist_tgt 把 jar 里刚换到的 cookie 覆盖成了会话文件里的旧值：{value}"
        );
    }

    #[test]
    fn host_matching_respects_domain_suffix() {
        assert!(CasJar::host_matches("gzus.edu.cn", "cas.gzus.edu.cn"));
        assert!(CasJar::host_matches("gzus.edu.cn", "gzus.edu.cn"));
        assert!(!CasJar::host_matches("gzus.edu.cn", "notgzus.edu.cn"));
    }

    #[test]
    fn truncate_keeps_chars_not_bytes() {
        assert_eq!(truncate("智慧树单点登录", 3), "智慧树…");
        assert_eq!(truncate("abc", 10), "abc");
    }
}
