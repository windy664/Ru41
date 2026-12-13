//! 智慧树单点登录：复用核心 cas_login::CasClient（与教务同一套 CAS 登录），
//! 只把 service 换成智慧树的机构登录受理入口，然后做两件智慧树专属的事：
//! 验活（polymas current-user）与写回 sidecar 的 cookies.json。
//!
//! 链路：CAS 登录/换票（核心）→ GET gologin?ticket=<ST> 跟随 302 链种 ai-poly →
//! POST cloudapi.polymas.com/.../get-current-user-detail，code==200 才算登录成功。
//!
//! 原先这条链路是 Python + Playwright 点页面，2026-12-12 改纯 HTTP：
//! CAS 本身就是服务端 REST，智慧树受理票据也是网关 API，浏览器是多余的。

use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use ru41::adapters::cas_login::{
    CasClient, CasConfig, storage_state_entries, storage_state_map, truncate,
};

/// 智慧树注册到学校 CAS 的 service（2026-12-12 用浏览器实测抓到的真实值）：
/// CAS 验票 → zhsoc 回调 → polymas oauth ssoLogin → gologin，链上把 ai-poly 种下来。
/// ⚠️ 不能拿 gologin 直接当 service（CAS 会回 NOREGISTER：该应用未给此用户开通）。
pub const ZHS_SERVICE: &str = "https://zhsoc.zhihuishu.com/api/callback?source=gzus&platformType=1&targetUrl=https%3A%2F%2Fcloudapi.polymas.com%2Foauth%2Flogin%2FssoLogin%3Fredirect%3Dhttps%253A%252F%252Fonlineservice-api.zhihuishu.com%252Fgateway%252Ff%252Fv1%252Flogin%252Fgologin";
/// 机构登录的真正起点（2026-12-12 抓包确认）：浏览器点「机构登录」先打这个接口，
/// 由它种下本次授权所需的会话/状态，再 302 到 CAS。
/// 直接拿 callback 当 service 时票据能被受理、但网页会话建立不起来（passport 停在登录页）。
const AUTHORIZE: &str = "https://zhsoc.zhihuishu.com/api/authorize?source=gzus&targetUrl=";

/// 验活接口：polymas 当前用户详情，code == 200 才算登录态有效。
const POLYMAS_API: &str = "https://cloudapi.polymas.com/user/user/v2/get-current-user-detail";
/// 写回 cookies.json 时保证存在的会话 cookie（沿用 sidecar 的清单）。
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
/// 除 CAS 外需要 DoH 兜底的域（容器 DNS 只认校内域名的那台机器上尤其重要）。
const EXTRA_HOSTS: [&str; 6] = [
    "zhsoc.zhihuishu.com",
    "onlineservice-api.zhihuishu.com",
    "cloudapi.polymas.com",
    "hike-teaching-center.polymas.com",
    "www.zhihuishu.com",
    "passport.zhihuishu.com",
];
/// 验票落点还停在这些前缀上，说明没真登进去。
const REJECT_MARKER: &str = "cas.gzus.edu.cn";
/// 自动登录最多试几张验证码。
const CAPTCHA_TRIES: usize = 3;

/// SSO 配置（由 [sources.zhihuishu] 解析）。
#[derive(Clone, Debug)]
pub struct SsoConfig {
    pub cas_base: String,
    pub cas_modulus: String,
    pub cas_exponent: String,
    /// 学校统一身份认证账号（学号）。
    pub username: Option<String>,
    pub password: Option<String>,
    /// CAS 的 service 覆盖；默认智慧树机构登录受理入口（见 ZHS_SERVICE）。
    pub service: Option<String>,
    /// sidecar 的 cookies.json（Playwright storage_state 列表），写回目标。
    pub cookie_path: PathBuf,
    /// TGT 持久化路径。
    pub session_path: PathBuf,
}

impl SsoConfig {
    /// 构造 CAS 客户端（冒烟/排障入口也用它，保证与生产同一条链路）。
    pub fn cas_client(&self) -> CasClient {
        CasClient::new(self.cas_config())
    }

    fn cas_config(&self) -> CasConfig {
        CasConfig {
            cas_base: self.cas_base.clone(),
            modulus: self.cas_modulus.clone(),
            exponent: self.cas_exponent.clone(),
            username: self.username.clone(),
            password: self.password.clone(),
            service: self
                .service
                .clone()
                .unwrap_or_else(|| ZHS_SERVICE.to_owned()),
            session_path: self.session_path.clone(),
            extra_hosts: EXTRA_HOSTS.iter().map(|h| (*h).to_owned()).collect(),
        }
    }
}

/// 一轮续期的结果。
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    /// valid（原本就有效）/ refreshed（SSO 换新）/ failed（没成）。
    pub status: &'static str,
    /// 验活 code（None = 没拿到响应）。
    pub code: Option<u64>,
    /// 写回 cookies.json 时变化的 cookie 名。
    pub changed: Vec<String>,
    /// 人看的一句话（走了哪条路、失败在哪一步）。
    pub detail: String,
}

impl Outcome {
    fn new(status: &'static str) -> Self {
        Self {
            status,
            code: None,
            changed: Vec::new(),
            detail: String::new(),
        }
    }

    pub fn ok(&self) -> bool {
        matches!(self.status, "valid" | "refreshed")
    }

    fn failed(detail: String) -> Self {
        let mut outcome = Self::new("failed");
        outcome.detail = detail;
        outcome
    }
}

/// 百分号解码（cookie 里 AI-POLY-UINFO 是 URL 编码的 JSON；与 Python unquote 同义，
/// 不把加号当空格）。
pub fn percent_decode(raw: &str) -> String {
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

fn user_nid(cookies: &BTreeMap<String, String>) -> String {
    let Some(raw) = cookies.get("AI-POLY-UINFO") else {
        return String::new();
    };
    serde_json::from_str::<serde_json::Value>(&percent_decode(raw))
        .ok()
        .and_then(|v| v.get("userNid").and_then(|n| n.as_str()).map(str::to_owned))
        .unwrap_or_default()
}

fn has_session_cookie(cookies: &BTreeMap<String, String>) -> bool {
    cookies
        .get("ai-poly")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
}

/// 验活：POST polymas 用户详情，返回 code（None = 请求本身失败，判不出有效性）。
pub async fn verify(cookies: &BTreeMap<String, String>) -> Result<Option<u64>> {
    let Some(auth) = cookies.get("ai-poly").filter(|v| !v.is_empty()) else {
        return Ok(Some(0));
    };
    let pairs: Vec<String> = cookies
        .iter()
        .filter(|(name, _)| name.as_str() != "AI-POLY-UINFO")
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let http = ru41::util::http_client_builder()
        .user_agent(ru41::adapters::cas_login::BROWSER_UA)
        .build()
        .context("构建验活客户端失败")?;
    let response = http
        .post(POLYMAS_API)
        .header(reqwest::header::COOKIE, pairs.join("; "))
        .header("Authorization", auth.as_str())
        .header("Zhsuid", user_nid(cookies))
        .header("Content-Type", "application/json;charset=UTF-8")
        .header("Origin", "https://hike-teaching-center.polymas.com")
        .body("{}")
        .send()
        .await
        .context("验活请求失败")?;
    let value: serde_json::Value = response.json().await.context("验活响应不是合法 JSON")?;
    Ok(value.get("code").and_then(|c| c.as_u64()))
}

/// wxTransit 中转页的跳转规则：照抄 login.zhihuishu.com/js/pre-login.js 的
/// buildSsoRedirectUrl —— 纯字符串变换，不需要执行 JS。
fn transit_next_url(url: &str) -> Option<String> {
    if !url.contains("/wxTransit/") {
        return None;
    }
    let service = query_param(url, "redirect").or_else(|| query_param(url, "service"))?;
    let decoded = percent_decode(&service);
    let direct = decoded.contains("oauth/login/ssoLogin")
        || decoded.starts_with("http://oauth.zhihuishu.com/authorize")
        || decoded.starts_with("https://oauth.zhihuishu.com/authorize");
    let custom = query_param(url, "source").as_deref() == Some("custom");
    let redirect = if direct || custom {
        service
    } else {
        let inner = format!(
            "https://cloudapi.polymas.com/oauth/login/ssoLogin?redirect={}",
            percent_encode(&decoded)
        );
        percent_encode(&inner)
    };
    Some(format!(
        "https://passport.zhihuishu.com/login?service={redirect}"
    ))
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?')?.1.split('#').next().unwrap_or_default();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == key
        {
            return Some(v.to_owned());
        }
    }
    None
}

/// encodeURIComponent 的同义实现（中转页里只有这一种编码口径）。
fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let keep = matches!(
            byte,
            b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'.'
                | b'!'
                | b'~'
                | b'*'
                | b'\''
                | b'('
                | b')'
        );
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// 跟着 wxTransit 走完中转（最多 3 跳），返回真正落地页。
async fn follow_zhs_transit(
    cas: &CasClient,
    mut url: String,
    notes: &mut Vec<String>,
) -> Result<String> {
    for _ in 0..3 {
        let Some(next) = transit_next_url(&url) else {
            return Ok(url);
        };
        notes.push(format!("wxTransit 中转 → {}", truncate(&next, 90)));
        let (landed, _body) = cas.get_text(&next).await?;
        url = landed;
    }
    Ok(url)
}

fn domain_for(name: &str) -> &'static str {
    if name.contains("poly") {
        ".polymas.com"
    } else {
        ".zhihuishu.com"
    }
}

/// 把新 cookie 合并进 sidecar 的 cookies.json：同名改值、缺的补条目，
/// 其余条目（含额外的域/过期字段）原样保留；0600 + 原子替换。
pub fn write_back(path: &Path, cookies: &BTreeMap<String, String>) -> Result<Vec<String>> {
    let mut list: Vec<serde_json::Value> = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let mut changed: Vec<String> = Vec::new();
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
                    item["value"] = serde_json::Value::String(value.clone());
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

/// 确保 sidecar 的 cookies.json 是有效登录态：有效即刻返回；失效才走 SSO 并写回。
///
/// 判定口径（2026-12-12）：
/// - code == 200 ⇒ valid，不动文件；
/// - code 明确非 200（或根本没有 ai-poly）⇒ 走 SSO；
/// - 验活请求本身失败（网络抖动）⇒ 不动文件、报 failed 并说明原因，
///   不能让一次网络抖动把好 cookie 换掉。
pub async fn ensure(cfg: &SsoConfig, force: bool) -> Result<Outcome> {
    let current = storage_state_map(&cfg.cookie_path);
    if !force {
        match verify(&current).await {
            Ok(Some(200)) if has_session_cookie(&current) => {
                let mut outcome = Outcome::new("valid");
                outcome.code = Some(200);
                outcome.detail = "存量 cookies.json 仍有效，跳过登录".into();
                return Ok(outcome);
            }
            Ok(code) => eprintln!("[zhihuishu-sso] 验活 code={code:?} ⇒ 需要续期"),
            Err(error) => {
                return Ok(Outcome::failed(format!(
                    "验活请求失败，保留现有 cookies 不动：{error:#}"
                )));
            }
        }
    }

    let cas = CasClient::new(cfg.cas_config());
    // 存量 cookie 必须先灌进 jar：智慧树的机构登录回调要用账号侧已有的会话
    // （全新 jar 只能走到 wxTransit，后面的登录态校验过不去）。
    cas.seed(&storage_state_entries(&cfg.cookie_path));
    let mut notes: Vec<String> = Vec::new();

    // 0) 走机构登录的起点接口：授权状态与会话 cookie 由它种下
    let target = format!(
        "https://cloudapi.polymas.com/oauth/login/ssoLogin?redirect={}",
        percent_encode(&format!(
            "https://onlineservice-api.zhihuishu.com/gateway/f/v1/login/gologin"
        ))
    );
    let authorize = format!("{AUTHORIZE}{}", percent_encode(&target));
    match cas.get_text(&authorize).await {
        Ok((landed, _)) => notes.push(format!("机构登录起点 → {}", truncate(&landed, 80))),
        Err(error) => notes.push(format!("机构登录起点失败（继续）：{error:#}")),
    }

    // 1) 复用 TGT（CAS 免验证码那条路）
    if let Some(tgt) = cas.load_session().cas_tgt {
        match cas.establish(&tgt, Some(REJECT_MARKER)).await {
            Ok(landed) => {
                notes.push("TGT 复用成功".to_owned());
                let landed = follow_zhs_transit(&cas, landed, &mut notes).await?;
                notes.push(format!("落点 {}", truncate(&landed, 90)));
                return finish(cfg, &cas, &current, notes).await;
            }
            Err(error) => notes.push(format!("TGT 已失效：{error:#}")),
        }
    }

    // 2) 自动验证码登录（识别错就换图，每题只提交一次）
    match cas.auto_login(CAPTCHA_TRIES).await {
        Ok(_tgt) => {
            notes.push("自动登录成功，TGT 已落盘".to_owned());
        }
        Err(error) => {
            let text = error.to_string();
            if text.contains("PASSERROR") || text.contains("USERLOCK") {
                return Ok(Outcome::failed(format!(
                    "{}；CAS 拒绝（{text}），不再重试以免触发风控",
                    notes.join("；")
                )));
            }
            return Ok(Outcome::failed(format!("{}；{error:#}", notes.join("；"))));
        }
    }
    let Some(tgt) = cas.load_session().cas_tgt else {
        return Ok(Outcome::failed("登录成功但 TGT 未落盘".into()));
    };
    let landed = match cas.establish(&tgt, Some(REJECT_MARKER)).await {
        Ok(landed) => landed,
        Err(error) => {
            return Ok(Outcome::failed(format!(
                "{}；换票失败：{error:#}",
                notes.join("；")
            )));
        }
    };
    notes.push("受理票据完成".to_owned());
    let landed = follow_zhs_transit(&cas, landed, &mut notes).await?;
    notes.push(format!("落点 {}", truncate(&landed, 90)));
    finish(cfg, &cas, &current, notes).await
}

/// 把 jar 里的会话 cookie 合进存量 map，验活，通过才写回文件。
async fn finish(
    cfg: &SsoConfig,
    cas: &CasClient,
    current: &BTreeMap<String, String>,
    notes: Vec<String>,
) -> Result<Outcome> {
    let mut merged = current.clone();
    merged.extend(
        cas.jar()
            .merged()
            .into_iter()
            .filter(|(name, value)| !name.is_empty() && !value.is_empty()),
    );
    if !has_session_cookie(&merged) {
        let names: Vec<String> = cas
            .jar()
            .snapshot()
            .into_iter()
            .map(|(domain, name, _)| format!("{name}@{domain}"))
            .collect();
        return Ok(Outcome::failed(format!(
            "{}；但没拿到 ai-poly（login_ok 判失败）；jar 里只有 [{}]",
            notes.join("；"),
            names.join(", ")
        )));
    }
    if notes
        .iter()
        .any(|note| note.contains("passport.zhihuishu.com/login"))
    {
        return Ok(Outcome::failed(format!(
            "{}；落地停在 passport 登录页：网页会话没建立（采集器要的是 onlineweb 门户）",
            notes.join("；")
        )));
    }
    let code = verify(&merged).await.unwrap_or(None);
    let mut outcome = Outcome::new("refreshed");
    outcome.code = code;
    if code != Some(200) {
        outcome.status = "failed";
        outcome.detail = format!(
            "{}；但验活 code={code:?}，未写回 cookies.json",
            notes.join("；")
        );
        return Ok(outcome);
    }
    outcome.changed = write_back(&cfg.cookie_path, &merged)?;
    outcome.detail = if outcome.changed.is_empty() {
        format!("{}；cookies.json 无需变更", notes.join("；"))
    } else {
        format!("{}；写回 {}", notes.join("；"), outcome.changed.join(","))
    };
    Ok(outcome)
}

/// 登录态自检 job：每 interval_secs 验一次活，失效才走 SSO 并写回 cookies.json。
#[derive(Clone)]
pub struct SsoJob {
    pub config: SsoConfig,
    pub interval_secs: u64,
}

impl ru41::ingress::schedule::SimplePollJob for SsoJob {
    type Report = Outcome;

    fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.interval_secs)
    }

    fn poll(&self) -> impl std::future::Future<Output = Result<Self::Report>> + Send + '_ {
        ensure(&self.config, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_decode_matches_python_unquote() {
        assert_eq!(
            percent_decode("%7B%22userNid%22%3A%22123%22%7D"),
            "{\"userNid\":\"123\"}"
        );
        // 不把加号当空格（与 urllib.parse.unquote 一致）
        assert_eq!(percent_decode("a+b%20c"), "a+b c");
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn transit_next_url_follows_pre_login_js_rule() {
        // 直连 service（实测 wxTransit 的 service 就是 cloudapi ssoLogin）：原样透传
        let service = "https%3A%2F%2Fcloudapi.polymas.com%2Foauth%2Flogin%2FssoLogin%3Fredirect%3Dhttps%253A%252F%252Fonlineservice-api.zhihuishu.com%252Fgateway%252Ff%252Fv1%252Flogin%252Fgologin";
        let url = format!(
            "https://login.zhihuishu.com/wxTransit/3?cacheId=abc&isLock=0&service={service}"
        );
        let next = transit_next_url(&url).expect("中转页应当给出下一跳");
        assert_eq!(
            next,
            format!("https://passport.zhihuishu.com/login?service={service}")
        );

        // 非中转页没有下一跳
        assert_eq!(
            transit_next_url("https://passport.zhihuishu.com/login"),
            None
        );

        // 普通 service（不含 ssoLogin）：包一层 cloudapi ssoLogin 再编码
        let next = transit_next_url(
            "https://login.zhihuishu.com/wxTransit/3?service=https%3A%2F%2Fwww.zhihuishu.com",
        )
        .expect("普通 service 也要能拼下一跳");
        assert!(next.starts_with(
            "https://passport.zhihuishu.com/login?service=https%3A%2F%2Fcloudapi.polymas.com%2Foauth%2Flogin%2FssoLogin%3Fredirect%3D"
        ));
    }

    #[test]
    fn write_back_updates_values_and_appends_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.json");
        std::fs::write(
            &path,
            serde_json::to_vec_pretty(&serde_json::json!([
                {"name": "ai-poly", "value": "old", "domain": ".polymas.com", "path": "/"},
                {"name": "unrelated", "value": "keep", "domain": ".zhihuishu.com", "path": "/"}
            ]))
            .unwrap(),
        )
        .unwrap();

        let mut cookies = BTreeMap::new();
        cookies.insert("ai-poly".to_owned(), "new".to_owned());
        cookies.insert("jt-cas".to_owned(), "cas-value".to_owned());
        cookies.insert("not-wanted".to_owned(), "skip".to_owned());
        let changed = write_back(&path, &cookies).unwrap();
        assert_eq!(
            changed,
            vec!["ai-poly".to_owned(), "jt-cas(new)".to_owned()]
        );

        let raw = std::fs::read(&path).unwrap();
        let list: Vec<serde_json::Value> = serde_json::from_slice(&raw).unwrap();
        let find = |name: &str| {
            list.iter()
                .find(|item| item["name"] == name)
                .map(|item| item["value"].as_str().unwrap_or_default().to_owned())
        };
        assert_eq!(find("ai-poly").as_deref(), Some("new"));
        assert_eq!(find("jt-cas").as_deref(), Some("cas-value"));
        assert_eq!(find("unrelated").as_deref(), Some("keep"));
        assert_eq!(find("not-wanted"), None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "cookies.json 必须 0600");
        }
    }
}
