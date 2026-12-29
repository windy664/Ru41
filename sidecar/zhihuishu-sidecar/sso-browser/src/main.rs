//! 智慧树机构单点登录的浏览器兜底（纯 Rust，CDP 驱动容器里现成的 Chromium）。
//!
//! 为什么需要它：联奕 CAS 的票据能被纯 HTTP 换到，但智慧树网页会话（onlineweb）
//! 整体过期后，只有让登录中心的 JS 真正跑起来才能重建会话。宿主侧的 ru41 用
//! HTTP 做常规续期，这里只在冷启动时被叫起来一次。
//!
//! 流程（照抄 2026-12-11 Python 版踩过的坑）：
//!   入口 → 通过机构登录 → 搜学校 → 去登录（CAS）→ 填学号密码 → 取算术验证码求解
//!   → 提交 → 等 ai-poly / 落到 onlineweb → 导出全部 cookie 写回 cookies.json。
//!
//! ⚠️ 顺序：先把账号密码填好，最后再取验证码并立刻提交；先取图会让页面刷新验证码。
//! ⚠️ 容器 DNS 不认 cas.gzus.edu.cn ⇒ DoH 取 IP + --host-resolver-rules 钉住。

use anyhow::{Context, Result};
use cas_captcha::zhihuishu::{AUTHORIZE_PREFIX, GOLOGIN as ENTRY_SERVICE, SSO_LOGIN};
use cas_captcha::GZUS_CAS_HOST as CAS_HOST;
use chromiumoxide::browser::Browser;
use chromiumoxide::cdp::browser_protocol::network::CookieParam;
use chromiumoxide::Page;
use futures::StreamExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SCHOOL_DEFAULT: &str = "广州软件学院";
const CAPTCHA_TRIES: usize = 6;

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

/// 拉起的 Chromium 与临时 profile 的看护者：无论从哪条路径退出都收干净。
///
/// 2026-12-26 事故：`zhs-sso-browser` 打完结果正常退出，sidecar 里却留下一个
/// 孤儿 chromium（190MB、跑了 11 小时，`/tmp/zhs-sso-profile-*` 也没删）。
/// 旧清理是「`browser.close()` → `child.kill()` → `remove_dir_all`」三次 `let _ =`，
/// 失败全被吞掉，`?` 提前返回时更是完全不执行。现在改成：
///   - 拉起时放进独立进程组（`process_group(0)`），清理时杀整组（zygote/renderer 一起走）；
///   - kill 后 `wait` 确认主进程退出，再删 profile（重试几次，失败打日志，不静默）；
///   - 显式 `cleanup()` + `Drop` 兜底，任何错误路径都不会漏。
struct ChromeGuard {
    child: Child,
    profile: String,
    done: bool,
}

impl ChromeGuard {
    fn new(child: Child, profile: String) -> Self {
        Self {
            child,
            profile,
            done: false,
        }
    }

    fn kill_all(&mut self) {
        let pid = self.child.id() as i32;
        // 负 pid = 整个进程组（拉起时 setpgid 到子进程自己）
        if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                eprintln!("[sso-browser] 杀进程组 -{pid} 失败: {err}");
            }
        }
        // 兜底直接杀主进程（万一 setpgid 没生效）
        if let Err(err) = self.child.kill() {
            if err.raw_os_error() != Some(libc::ESRCH) {
                eprintln!("[sso-browser] 杀 chromium {pid} 失败: {err}");
            }
        }
        if let Err(err) = self.child.wait() {
            eprintln!("[sso-browser] wait chromium {pid} 失败: {err}");
        }
    }

    fn remove_profile(&mut self) {
        for attempt in 1..=5 {
            match std::fs::remove_dir_all(&self.profile) {
                Ok(()) => return,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
                Err(err) if attempt == 5 => {
                    eprintln!("[sso-browser] 删除 profile {} 失败: {err}", self.profile)
                }
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }

    fn cleanup(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        self.kill_all();
        self.remove_profile();
    }
}

impl Drop for ChromeGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// encodeURIComponent 同义实现（拼 authorize 入口用）。
fn percent_encode(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let keep = matches!(
            byte,
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
        );
        if keep {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// DoH 取 A 记录（容器 DNS 不认校级域名）。
async fn doh_ip(host: &str) -> Result<String> {
    let providers = [
        format!("https://dns.alidns.com/resolve?name={host}&type=A"),
        format!("https://doh.pub/dns-query?name={host}&type=A"),
        format!("https://cloudflare-dns.com/dns-query?name={host}&type=A"),
    ];
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()?;
    for url in providers {
        for _ in 0..2 {
            let Ok(resp) = client.get(&url).send().await else {
                continue;
            };
            let Ok(body) = resp.json::<serde_json::Value>().await else {
                continue;
            };
            if let Some(answer) = body.get("Answer").and_then(|a| a.as_array()) {
                for item in answer {
                    if item.get("type").and_then(|t| t.as_u64()) == Some(1) {
                        if let Some(ip) = item.get("data").and_then(|d| d.as_str()) {
                            return Ok(ip.to_owned());
                        }
                    }
                }
            }
        }
    }
    anyhow::bail!("DoH 拿不到 {host} 的 IP")
}

#[derive(serde::Deserialize)]
struct Creds {
    username: String,
    password: String,
}

fn load_creds(path: &PathBuf) -> Result<Creds> {
    let raw =
        std::fs::read_to_string(path).with_context(|| format!("读不到凭据 {}", path.display()))?;
    let creds: Creds =
        serde_json::from_str(&raw).context("cas_creds.json 格式应为 {username,password}")?;
    anyhow::ensure!(
        !creds.username.trim().is_empty() && !creds.password.trim().is_empty(),
        "凭据里 username/password 为空"
    );
    Ok(creds)
}

/// 把 storage_state 里的 cookie 转成 CDP 的 CookieParam（过期的直接丢掉）。
fn storage_state_to_params(raw: &str) -> Vec<CookieParam> {
    let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(raw) else {
        return Vec::new();
    };
    let now = now_secs();
    let mut out = Vec::new();
    for item in list {
        let (Some(name), Some(value)) = (
            item.get("name").and_then(|v| v.as_str()),
            item.get("value").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        let expires = item.get("expires").and_then(|v| v.as_f64()).unwrap_or(-1.0);
        if expires > 0.0 && expires < now {
            continue;
        }
        let mut param = CookieParam::new(name.to_owned(), value.to_owned());
        if let Some(domain) = item.get("domain").and_then(|v| v.as_str()) {
            param.domain = Some(domain.to_owned());
        }
        if let Some(path) = item.get("path").and_then(|v| v.as_str()) {
            param.path = Some(path.to_owned());
        }
        param.http_only = item.get("httpOnly").and_then(|v| v.as_bool());
        param.secure = item.get("secure").and_then(|v| v.as_bool());
        if expires > 0.0 {
            param.expires =
                Some(chromiumoxide::cdp::browser_protocol::network::TimeSinceEpoch::new(expires));
        }
        out.push(param);
    }
    out
}

async fn wait_url(page: &Page, needle: &str, tries: usize, gap: Duration) -> bool {
    for _ in 0..tries {
        if let Ok(url) = page.url().await {
            if url.as_deref().unwrap_or_default().contains(needle) {
                return true;
            }
        }
        tokio::time::sleep(gap).await;
    }
    false
}

/// 跑一段 JS，取返回值（页面交互一律走 JS：XPath 查询在 CDP 上不稳，
/// 而且 Vue/React 页面需要真实的 input/change 事件才会更新内部状态）。
async fn eval(page: &Page, js: &str) -> Result<serde_json::Value> {
    let result = page.evaluate(js).await.context("执行 JS 失败")?;
    Ok(result.value().cloned().unwrap_or(serde_json::Value::Null))
}

async fn click_by_text(page: &Page, text: &str) -> Result<bool> {
    let literal = serde_json::to_string(text)?;
    let js = format!(
        "(() => {{
            const want = {literal};
            const all = [...document.querySelectorAll('*')];
            // 先找文字完全相等的叶子节点，再退一步找包含它的最深层节点
            let node = all.find((e) => e.children.length === 0 && e.textContent.trim() === want)
                || all.find((e) => e.children.length === 0 && e.textContent.includes(want))
                || all.reverse().find((e) => e.textContent.trim() === want || e.textContent.includes(want));
            if (!node) return false;
            node.click();
            return true;
        }})()"
    );
    Ok(eval(page, &js).await?.as_bool().unwrap_or(false))
}

/// 等某个选择器出现（CAS 登录页是 JS 单页，骨架到了表单还没渲染）。
async fn wait_selector(page: &Page, selector: &str, tries: usize) -> bool {
    let selector = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
    let js = format!("!!document.querySelector({selector})");
    for _ in 0..tries {
        if eval(page, &js).await.ok().and_then(|v| v.as_bool()) == Some(true) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(1000)).await;
    }
    false
}

async fn body_text(page: &Page) -> String {
    eval(
        page,
        "document.body ? document.body.innerText.slice(0, 400) : ''",
    )
    .await
    .ok()
    .and_then(|v| v.as_str().map(str::to_owned))
    .unwrap_or_default()
}

/// 轮询等待某段文字出现并点击（SPA 渲染慢时比固定 sleep 稳）。
async fn click_text_when_ready(page: &Page, text: &str, tries: usize) -> Result<bool> {
    for _ in 0..tries {
        if click_by_text(page, text).await? {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(1200)).await;
    }
    Ok(false)
}

/// 真正敲键盘输入：先 JS 清空（触发 input），再用 CDP 逐字符输入。
/// 只用 JS 设 value 时，React/Vue 的受控输入常常收不到状态更新，提交的是空值。
async fn type_into(page: &Page, selector: &str, value: &str) -> Result<bool> {
    let sel = serde_json::to_string(selector)?;
    let cleared = eval(
        page,
        &format!(
            "(() => {{
                const el = document.querySelector({sel});
                if (!el) return false;
                el.focus();
                el.value = '';
                el.dispatchEvent(new Event('input', {{bubbles: true}}));
                return true;
            }})()"
        ),
    )
    .await?
    .as_bool()
    .unwrap_or(false);
    if !cleared {
        return Ok(false);
    }
    let element = page.find_element(selector).await?;
    element.click().await.ok();
    element.type_str(value).await.ok();
    Ok(true)
}

/// 学校列表里点「去登录」：先 hover 出按钮，再点按钮（没有按钮就点条目）。
async fn click_school(page: &Page, school: &str) -> Result<bool> {
    let school = serde_json::to_string(school)?;
    let js = format!(
        "(() => {{
            const want = {school};
            const items = [...document.querySelectorAll('.group-item')];
            const hit = items.find((e) => e.textContent.includes(want));
            if (!hit) return false;
            hit.dispatchEvent(new MouseEvent('mouseover', {{bubbles: true}}));
            hit.dispatchEvent(new MouseEvent('mouseenter', {{bubbles: true}}));
            const btn = hit.querySelector('.go-login');
            (btn || hit).click();
            return true;
        }})()"
    );
    Ok(eval(page, &js).await?.as_bool().unwrap_or(false))
}

/// 提交登录：按钮优先，其次回车，最后 form.requestSubmit。
async fn submit(page: &Page) -> Result<()> {
    let js = r#"(() => {
        const btn = document.querySelector("button[type='submit'], input[type='submit']");
        if (btn) { btn.click(); return true; }
        const texts = ['登 录', '登录', '立即登录'];
        const nodes = [...document.querySelectorAll('button, a, div, span')].filter(
            (e) => e.children.length === 0 && texts.includes(e.textContent.trim())
        );
        if (nodes.length) { nodes[0].click(); return true; }
        const captcha = document.querySelector('#captcha');
        if (captcha) {
            captcha.dispatchEvent(new KeyboardEvent('keydown', {key: 'Enter', bubbles: true}));
            captcha.dispatchEvent(new KeyboardEvent('keyup', {key: 'Enter', bubbles: true}));
            const form = captcha.closest('form');
            if (form && form.requestSubmit) { form.requestSubmit(); return true; }
            return 'enter';
        }
        return false;
    })()"#;
    eval(page, js).await?;
    Ok(())
}

/// 提交后的结局。
enum SubmitOutcome {
    /// 已离开 CAS（后续还有中转），成功。
    Left,
    /// 页面明确报错（验证码错、密码错…），可以换图重试。
    Rejected(String),
    /// 一直停在 CAS（可能是「验证中」卡住或超时）。
    Stuck(String),
}

/// 等提交结果：CAS 校验期间页面显示「验证中，请稍等...」，
/// 这时候既没跳走也没有验证码图，**不能**当失败去换图（会取不到图）。
async fn wait_submit_outcome(page: &Page, tries: usize) -> SubmitOutcome {
    const ERROR_HINTS: [&str; 6] = [
        "验证码错误",
        "验证码不正确",
        "验证码有误",
        "密码错误",
        "用户名或密码",
        "用户不存在",
    ];
    for _ in 0..tries {
        let url = page.url().await.ok().flatten().unwrap_or_default();
        if !url.contains(CAS_HOST) {
            return SubmitOutcome::Left;
        }
        let text = body_text(page).await;
        if let Some(hint) = ERROR_HINTS.iter().find(|h| text.contains(**h)) {
            return SubmitOutcome::Rejected(format!("{hint}｜{}", text.replace('\n', " ")));
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    let text = body_text(page).await;
    SubmitOutcome::Stuck(text.replace('\n', " "))
}

async fn captcha_png(page: &Page) -> Option<Vec<u8>> {
    let src = eval(
        page,
        r#"document.querySelector("img[src^='data:image']")?.src || ''"#,
    )
    .await
    .ok()?
    .as_str()?
    .to_owned();
    let b64 = src.split_once(',').map(|(_, b)| b)?;
    base64_lite::decode(b64)
}

/// 换一张验证码（点图或改 cache-buster）。
async fn refresh_captcha(page: &Page) {
    eval(
        page,
        r#"(() => { const img = document.querySelector("img[src^='data:image']"); if (img) img.click(); return true })()"#,
    )
    .await
    .ok();
}

/// 极简 base64（避免为一张验证码再拉 base64 crate；标准字母表 + padding）。
mod base64_lite {
    pub fn decode(input: &str) -> Option<Vec<u8>> {
        let table = |c: u8| -> Option<u8> {
            match c {
                b'A'..=b'Z' => Some(c - b'A'),
                b'a'..=b'z' => Some(c - b'a' + 26),
                b'0'..=b'9' => Some(c - b'0' + 52),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        };
        let mut out = Vec::new();
        let mut buf = 0u32;
        let mut bits = 0u8;
        for byte in input.bytes() {
            if byte == b'=' {
                break;
            }
            let Some(value) = table(byte) else { continue };
            buf = (buf << 6) | value as u32;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
            }
        }
        Some(out)
    }
}

/// 离线验活：读 cookies.json，POST polymas 当前用户详情，code==200 才算有效。
/// 定时器先跑它（秒级、不起浏览器），失效才走完整登录。
async fn verify_only(cookies_path: &PathBuf) -> Result<bool> {
    let raw = std::fs::read_to_string(cookies_path)
        .with_context(|| format!("读不到 {}", cookies_path.display()))?;
    let list: Vec<serde_json::Value> = serde_json::from_str(&raw).unwrap_or_default();
    let mut jar: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for item in list {
        if let (Some(name), Some(value)) = (
            item.get("name").and_then(|v| v.as_str()),
            item.get("value").and_then(|v| v.as_str()),
        ) {
            if !value.is_empty() {
                jar.entry(name.to_owned())
                    .or_insert_with(|| value.to_owned());
            }
        }
    }
    let Some(auth) = jar.get("ai-poly") else {
        return Ok(false);
    };
    let pairs: Vec<String> = jar
        .iter()
        .filter(|(name, _)| name.as_str() != "AI-POLY-UINFO")
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    // AI-POLY-UINFO 是 URL 编码的 JSON，取 userNid 当 Zhsuid
    let uid = jar
        .get("AI-POLY-UINFO")
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&url_decode(raw)).ok())
        .and_then(|v| v.get("userNid").and_then(|n| n.as_str()).map(str::to_owned))
        .unwrap_or_default();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .build()?;
    let resp = client
        .post("https://cloudapi.polymas.com/user/user/v2/get-current-user-detail")
        .header("Cookie", pairs.join("; "))
        .header("Authorization", auth.clone())
        .header("Zhsuid", uid)
        .header("Content-Type", "application/json;charset=UTF-8")
        .header("Origin", "https://hike-teaching-center.polymas.com")
        .body("{}")
        .send()
        .await;
    match resp {
        Ok(r) => {
            let body: serde_json::Value = r.json().await.unwrap_or_default();
            let code = body.get("code").and_then(|c| c.as_u64());
            eprintln!("[sso-browser] 验活 code={code:?}");
            Ok(code == Some(200))
        }
        Err(error) => {
            eprintln!("[sso-browser] 验活请求失败：{error}");
            // 网络失败不等于会话失效：不触发重新登录，避免抖动时白登录
            Ok(true)
        }
    }
}

/// 百分号解码（AI-POLY-UINFO 是 URL 编码 JSON）。
fn url_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[tokio::main]
async fn main() -> Result<()> {
    let creds_path = PathBuf::from(env_or("RU41_ZHS_CAS_CREDS", "/app/data/cas_creds.json"));
    let cookies_path = PathBuf::from(env_or("RU41_ZHS_COOKIES", "/app/data/cookies.json"));
    let school = env_or("RU41_ZHS_SCHOOL", SCHOOL_DEFAULT);
    let port = env_or("RU41_ZHS_PORT", "9222");
    let chrome = env_or("CHROME", "/usr/local/bin/zhihuishu-chromium");
    // 2026-12-26 浏览器合并：设置后不再自己拉起 Chromium，而是连 ru41-browserd
    // 的 headed 实例（ws://ru41-browser:3000/chromium?headed=1）。
    let cdp_url = std::env::var("RU41_ZHS_CDP_URL")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());

    if std::env::args().any(|a| a == "--connect-test") {
        let url = cdp_url
            .as_deref()
            .context("--connect-test 需要 RU41_ZHS_CDP_URL")?;
        let (browser, handler) = Browser::connect(url).await?;
        tokio::spawn(async move {
            let mut h = handler;
            while let Some(event) = h.next().await {
                if event.is_err() {
                    break;
                }
            }
        });
        let page = browser.new_page("about:blank").await?;
        let _ = page.clone().close().await;
        println!("{}", serde_json::json!({"cdp": "ok", "url": url}));
        return Ok(());
    }

    if std::env::args().any(|a| a == "--verify-only") {
        let ok = verify_only(&cookies_path).await?;
        println!("{}", serde_json::json!({ "valid": ok }));
        std::process::exit(if ok { 0 } else { 1 });
    }

    let creds = load_creds(&creds_path)?;

    let mut guard: Option<ChromeGuard> = None;
    let mut browser = if let Some(url) = cdp_url.as_deref() {
        eprintln!("[sso-browser] 连接共享浏览器 {url}");
        let mut connected = None;
        for _ in 0..40 {
            match Browser::connect(url).await {
                Ok((b, h)) => {
                    tokio::spawn(async move {
                        let mut h = h;
                        while let Some(event) = h.next().await {
                            if event.is_err() {
                                break;
                            }
                        }
                    });
                    connected = Some(b);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
        connected.context("共享浏览器 CDP 连接失败")?
    } else {
        let cas_ip = doh_ip(CAS_HOST).await?;
        eprintln!("[sso-browser] CAS {CAS_HOST} → {cas_ip}");

        // ⚠️ profile 目录必须每次全新：用 PID 命名时容器里 PID 会重复，
        // 上一轮留下的登录态会被复用，冷启动测试变成假成功（2026-12-13 踩过）。
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let profile = format!("/tmp/zhs-sso-profile-{stamp}");
        let child = Command::new(&chrome)
            .process_group(0)
            .args([
                "--headless=new",
                "--no-sandbox",
                "--disable-dev-shm-usage",
                "--disable-gpu",
                "--no-first-run",
                "--no-default-browser-check",
                &format!("--remote-debugging-port={port}"),
                "--remote-debugging-address=127.0.0.1",
                &format!("--user-data-dir={profile}"),
                &format!("--host-resolver-rules=MAP {CAS_HOST} {cas_ip}"),
                "about:blank",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("拉起 Chromium 失败")?;
        // 从这里开始，任何路径（包括 `?` 提前返回）退出都会清理浏览器与 profile。
        guard = Some(ChromeGuard::new(child, profile.clone()));

        let mut connected = None;
        for _ in 0..40 {
            match Browser::connect(format!("http://127.0.0.1:{port}")).await {
                Ok((b, h)) => {
                    tokio::spawn(async move {
                        let mut h = h;
                        while let Some(event) = h.next().await {
                            if event.is_err() {
                                break;
                            }
                        }
                    });
                    connected = Some(b);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
            }
        }
        connected.context("CDP 端口没起来")?
    };
    let page = browser.new_page("about:blank").await?;
    let mut seen: std::collections::BTreeMap<(String, String), serde_json::Value> =
        std::collections::BTreeMap::new();

    // 预灌存量 cookie（网页会话还活着时，登录中心会直接放行）
    if let Ok(raw) = std::fs::read_to_string(&cookies_path) {
        let params = storage_state_to_params(&raw);
        eprintln!("[sso-browser] 预灌 {} 条 cookie", params.len());
        if !params.is_empty() {
            page.set_cookies(params).await.ok();
        }
    }

    // 入口直连「机构登录」的真正起点：点 UI 时命中的元素不稳（2026-12-13 实测
    // 点文字会走到另一条 service，落成 polymas chooseOrgan 半登录态），
    // 这里直接用浏览器那次点击产生的 authorize URL，链条才与它一致。
    let target = format!("{SSO_LOGIN}?redirect={}", percent_encode(ENTRY_SERVICE));
    let authorize = format!("{AUTHORIZE_PREFIX}{}", percent_encode(&target));
    page.goto(&authorize).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;

    // 存量会话还有效时，登录中心会直接跳进课程中心 —— 那就没什么要做的，
    // 直接把（可能已刷新的）cookie 导出即可。
    let landed_url = page.url().await?.unwrap_or_default();
    // 只有真的落在应用页才算「已登录」；CAS / 登录中心都不算
    // （用「不含 login.」判会误判 CAS 页，2026-12-13 撞过）。
    let in_app = landed_url.contains("hike-teaching-center.polymas.com")
        || landed_url.contains("onlineweb.zhihuishu.com")
        || landed_url.contains("www.zhihuishu.com");
    if in_app {
        eprintln!("[sso-browser] 已在登录态内（{landed_url}），直接导出 cookie");
        absorb(&mut seen, &page.get_cookies().await?);
        return export_and_exit(
            &page,
            &cookies_path,
            guard.as_mut(),
            &mut browser,
            &mut seen,
        )
        .await;
    }

    // 直连 authorize 时通常已经落在 CAS 登录页，那就跳过机构登录 UI；
    // 只有没到 CAS（例如页面改版）才走 UI 兜底。
    if !page.url().await?.unwrap_or_default().contains(CAS_HOST) {
        anyhow::ensure!(
            click_text_when_ready(&page, "通过机构登录", 12).await?,
            "找不到「通过机构登录」（页面：{}，正文：{}）",
            page.url().await?.unwrap_or_default(),
            eval(
                &page,
                "document.body ? document.body.innerText.slice(0, 300) : ''"
            )
            .await
            .unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(2500)).await;
        anyhow::ensure!(
            type_into(&page, "input[placeholder*='搜索']", &school).await?,
            "找不到学校搜索框"
        );
        tokio::time::sleep(Duration::from_millis(2200)).await;
        anyhow::ensure!(
            click_school(&page, &school).await?,
            "学校列表里没找到 {school}"
        );
    }

    if !wait_url(&page, CAS_HOST, 14, Duration::from_millis(1500)).await {
        anyhow::bail!(
            "没到 CAS 页，当前 {}",
            page.url().await.unwrap_or_default().unwrap_or_default()
        );
    }
    eprintln!("[sso-browser] 已到 CAS 页");

    // 等 CAS 的 JS 把表单渲染出来，再填学号密码（最后取验证码立刻提交）
    anyhow::ensure!(
        wait_selector(&page, "#userName", 20).await,
        "CAS 页没渲染出 #userName（正文：{}）",
        body_text(&page).await
    );
    anyhow::ensure!(
        type_into(&page, "#userName", &creds.username).await?,
        "填学号失败"
    );
    anyhow::ensure!(
        type_into(&page, "#password", &creds.password).await?,
        "填密码失败"
    );

    let mut landed = false;
    for attempt in 1..=CAPTCHA_TRIES {
        let Some(png) = captcha_png(&page).await else {
            anyhow::bail!("取不到验证码图片");
        };
        let Some(answer) = cas_captcha::solve(&png) else {
            eprintln!("[sso-browser] 第 {attempt} 张验证码认不出，换图");
            refresh_captcha(&page).await;
            tokio::time::sleep(Duration::from_millis(700)).await;
            continue;
        };
        eprintln!("[sso-browser] 第 {attempt} 次验证码答案: {answer}");
        anyhow::ensure!(
            type_into(&page, "#captcha", &answer).await?,
            "CAS 页没有 #captcha"
        );
        submit(&page).await?;
        // CAS 校验可能要十几秒（页面显示「验证中」），要等够
        match wait_submit_outcome(&page, 40).await {
            SubmitOutcome::Left => {
                landed = true;
                break;
            }
            SubmitOutcome::Rejected(hint) => {
                eprintln!("[sso-browser] 第 {attempt} 次被拒（{hint}），换图重试");
            }
            SubmitOutcome::Stuck(text) => {
                eprintln!("[sso-browser] 第 {attempt} 次超时仍在 CAS 页（{text}），换图重试");
            }
        }
        // 换图前确认页面还停在登录表单（「验证中」态会持续一会儿）
        if !wait_selector(&page, "#captcha", 10).await {
            eprintln!("[sso-browser] 表单没回来，按失败退出");
            break;
        }
        refresh_captcha(&page).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
    }
    anyhow::ensure!(landed, "连续 {CAPTCHA_TRIES} 次验证码都没过");

    // 等网页会话落地（ai-poly 出现 / 落到 onlineweb）
    let mut ok = false;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        if let Ok(cookies) = page.get_cookies().await {
            if cookies
                .iter()
                .any(|c| c.name == "ai-poly" && !c.value.is_empty())
            {
                ok = true;
                break;
            }
        }
    }
    let url = page.url().await?.unwrap_or_default();
    eprintln!("[sso-browser] 落点 {url}");
    if !ok {
        let text = body_text(&page).await;
        let cookies = page.get_cookies().await.unwrap_or_default();
        let names: Vec<String> = cookies.iter().map(|c| c.name.clone()).collect();
        eprintln!(
            "[sso-browser] 回调诊断 url={url} body={} cookies={names:?}",
            text.replace('\n', " ").chars().take(600).collect::<String>()
        );
    }
    anyhow::ensure!(ok, "已离开 CAS 但没等到 ai-poly");

    // CAS 登录完成后浏览器里已有 CASTGC。回到登录中心，它的 JS 会拿 CASTGC
    // 自动换票并跳转 —— 这一步才是种下智慧树网页会话（onlineweb）的地方。
    // 不做这步会停在 polymas 的 chooseOrgan 半登录态（2026-12-13 实测）。
    let login_center = format!(
        "https://login.zhihuishu.com/?origin=zhs&service={}",
        percent_encode(ENTRY_SERVICE)
    );
    if page.goto(&login_center).await.is_ok() {
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(1500)).await;
            let now_url = page.url().await?.unwrap_or_default();
            if now_url.contains("onlineweb.zhihuishu.com") {
                eprintln!("[sso-browser] 登录中心 SSO 完成 → {now_url}");
                absorb(&mut seen, &page.get_cookies().await?);
                break;
            }
        }
        eprintln!(
            "[sso-browser] SSO 后落点 {}",
            page.url().await?.unwrap_or_default()
        );
    }

    // 落到「选择机构」时要先选学校，否则一直是半登录态。
    if url.contains("chooseOrgan") {
        let dumped = eval(
            &page,
            "(() => {
                const txt = document.body ? document.body.innerText.slice(0, 400) : '';
                const items = [...document.querySelectorAll('.organ-item, .item, li, .school-item')]
                    .map((e) => e.className + '|' + e.textContent.trim().slice(0, 30))
                    .slice(0, 12);
                return JSON.stringify({txt, items});
            })()",
        )
        .await
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
        eprintln!("[sso-browser] chooseOrgan 页面：{dumped}");
        let clicked = eval(
            &page,
            "(() => {
                const want = '广州软件学院';
                const nodes = [...document.querySelectorAll('*')].filter(
                    (e) => e.children.length === 0 && e.textContent.includes(want)
                );
                if (!nodes.length) return false;
                (nodes[nodes.length - 1]).click();
                return true;
            })()",
        )
        .await
        .ok()
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
        eprintln!("[sso-browser] chooseOrgan 选择学校：{clicked}");
        tokio::time::sleep(Duration::from_secs(4)).await;
        eprintln!(
            "[sso-browser] 选后落点 {}",
            page.url().await?.unwrap_or_default()
        );
    }

    // 光有 polymas 会话不够：采集器真正用的是 onlineweb 门户。
    // 依次把课程中心和门户都走一遍，让网页会话在这些域上都落下来。
    for target in [
        "https://hike-teaching-center.polymas.com/stu-hike/agent-course-hike/ai-course-center",
        "https://onlineweb.zhihuishu.com",
        // 采集器的登录判定就是打开 passport 看会不会被踢回登录页，
        // 所以这里也要走一遍，让 passport 域的 cookie 被种下。
        "https://passport.zhihuishu.com/login",
    ] {
        if page.goto(target).await.is_ok() {
            tokio::time::sleep(Duration::from_secs(5)).await;
            absorb(&mut seen, &page.get_cookies().await?);
            eprintln!(
                "[sso-browser] 走访 {target} → {}",
                page.url().await?.unwrap_or_default()
            );
        }
    }

    export_and_exit(
        &page,
        &cookies_path,
        guard.as_mut(),
        &mut browser,
        &mut seen,
    )
    .await
}

/// 导出全部 cookie，按 Playwright storage_state 写回（0600 + 原子替换），打印结果并收尾。
/// 全程累积 cookie 快照（同名以最新非空值为准，绝不用空值覆盖）。
/// 只在某一刻取一次会把中途种下的会话丢掉（2026-12-13：最后走访 www 后 ai-poly 没了）。
fn absorb(
    map: &mut std::collections::BTreeMap<(String, String), serde_json::Value>,
    cookies: &[chromiumoxide::cdp::browser_protocol::network::Cookie],
) {
    for c in cookies {
        if c.value.is_empty() {
            continue;
        }
        map.insert(
            (c.domain.clone(), c.name.clone()),
            serde_json::json!({
                "name": c.name,
                "value": c.value,
                "domain": c.domain,
                "path": c.path,
                "expires": if c.expires > 0.0 { c.expires } else { -1.0 },
                "httpOnly": c.http_only,
                "secure": c.secure,
                "sameSite": c.same_site.as_ref().map(|s| format!("{:?}", s)).unwrap_or_else(|| "Lax".into()),
            }),
        );
    }
}

async fn export_and_exit(
    page: &Page,
    cookies_path: &PathBuf,
    guard: Option<&mut ChromeGuard>,
    browser: &mut Browser,
    seen: &mut std::collections::BTreeMap<(String, String), serde_json::Value>,
) -> Result<()> {
    let url = page.url().await?.unwrap_or_default();
    absorb(seen, &page.get_cookies().await?);
    let list: Vec<serde_json::Value> = seen.values().cloned().collect();
    let tmp = cookies_path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&list)?)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, cookies_path)?;

    println!(
        "{}",
        serde_json::json!({
            "status": "ok",
            "cookies": list.len(),
            "url": url,
            "cookie_path": cookies_path.display().to_string(),
        })
    );

    if let Some(guard) = guard {
        // 自己拉起的 Chromium：优雅关闭 + 整组强杀 + 删 profile。
        let _ = tokio::time::timeout(Duration::from_secs(3), browser.close()).await;
        guard.cleanup();
    } else {
        // 共享浏览器：只关自己的页面，绝不关浏览器（关掉会带走 sidecar 的刷课/采集连接）。
        let _ = page.clone().close().await;
    }
    Ok(())
}
