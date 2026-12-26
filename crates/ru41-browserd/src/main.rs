//! Ru41 共享无头浏览器守护进程（纯 Rust + CDP）。
//!
//! 替代 `browserless/chromium`（Node 服务）容器：对外接口保持兼容 ——
//!   - `POST /content`（或 `GET /content?url=`）：渲染后的整页 HTML
//!   - `POST /screenshot`（或 `GET /screenshot?url=`）：截图（PNG/JPEG，可整页）
//!   - `GET /chromium`（WebSocket）：浏览器级 CDP 代理（pi-chrome-use 的 `BU_CDP_WS`）
//!   - `GET /health`、`GET /pressure`：状态
//!
//! Chromium 按需拉起（首个请求时），空闲 `RU41_BROWSER_IDLE_SECS` 秒后整组回收；
//! 每个 HTTP 渲染请求用一个独立 incognito browser context（cookie 互不污染）。
//!
//! ⚠️ 拉起 chromium 用 `process_group(0)`，清理杀整个进程组再 `wait`、最后删 profile ——
//!    2026-12-26 智慧树 sso-browser 漏过孤儿 chromium（主进程 kill 不干净 / 失败被吞），
//!    这里从第一天就按「整组杀 + Drop 兜底 + 不静默失败」写。

use anyhow::{bail, Context, Result};
use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::{Mutex, Semaphore};
use tokio_tungstenite::tungstenite::Message as TMessage;
use tokio_tungstenite::MaybeTlsStream;

const NET_IDLE_WINDOW: Duration = Duration::from_millis(500);

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ─────────────────────────── 配置 ───────────────────────────

#[derive(Clone)]
struct Config {
    listen: String,
    chrome: String,
    cdp_port: u16,
    max_concurrent: usize,
    idle: Duration,
    viewport_w: u32,
    viewport_h: u32,
    profile_root: String,
    proxy: Option<String>,
    no_proxy: Option<String>,
    /// headed 实例用：Xvfb 可执行、显示号、额外 host-resolver 规则
    xvfb_bin: String,
    display: String,
    host_resolver: Option<String>,
}

impl Config {
    fn from_env() -> Self {
        let chrome = std::env::var("CHROME").unwrap_or_else(|_| {
            for cand in [
                "/usr/local/bin/zhihuishu-chromium",
                "/usr/bin/chromium",
                "/usr/bin/chromium-browser",
            ] {
                if std::path::Path::new(cand).exists() {
                    return cand.to_owned();
                }
            }
            "chromium".to_owned()
        });
        let env_u64 = |key: &str, default: u64| -> u64 {
            std::env::var(key)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        Self {
            listen: std::env::var("RU41_BROWSER_LISTEN").unwrap_or_else(|_| "0.0.0.0:3000".into()),
            chrome,
            cdp_port: env_u64("RU41_BROWSER_CDP_PORT", 9222) as u16,
            max_concurrent: env_u64("RU41_BROWSER_MAX_CONCURRENT", 4) as usize,
            idle: Duration::from_secs(env_u64("RU41_BROWSER_IDLE_SECS", 120)),
            viewport_w: env_u64("RU41_BROWSER_WIDTH", 1280) as u32,
            viewport_h: env_u64("RU41_BROWSER_HEIGHT", 800) as u32,
            profile_root: std::env::var("RU41_BROWSER_PROFILE_ROOT")
                .unwrap_or_else(|_| "/tmp".into()),
            // 容器出网代理：拿环境变量拼成 Chromium 的 --proxy-server/--proxy-bypass-list，
            // 不赌 Chromium 认不认大写 HTTP_PROXY（实测各发行版行为不一致）。
            proxy: env_proxy(),
            no_proxy: env_no_proxy(),
            xvfb_bin: std::env::var("RU41_BROWSER_XVFB").unwrap_or_else(|_| "Xvfb".into()),
            display: std::env::var("RU41_BROWSER_DISPLAY").unwrap_or_else(|_| ":99".into()),
            host_resolver: env_any(&["RU41_BROWSER_HOST_RESOLVER"]),
        }
    }
}

fn env_any(keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim().to_owned();
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    None
}

fn env_proxy() -> Option<String> {
    env_any(&[
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ])
}

fn env_no_proxy() -> Option<String> {
    env_any(&["NO_PROXY", "no_proxy"])
}

// ─────────────────────────── Chromium 进程 ───────────────────────────

/// 两套实例：HTTP 渲染用 headless；CDP 自动化（sidecar Playwright）用 headed
/// （Xvfb + 无 --headless），保证刷课/采集的页面行为与原来一致。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Headless,
    Headed,
}

impl Mode {
    fn port(self, cfg: &Config) -> u16 {
        match self {
            Mode::Headless => cfg.cdp_port,
            Mode::Headed => cfg.cdp_port.saturating_add(1),
        }
    }
    fn label(self) -> &'static str {
        match self {
            Mode::Headless => "headless",
            Mode::Headed => "headed",
        }
    }
    fn is_headed(self) -> bool {
        self == Mode::Headed
    }
}

struct Chromium {
    child: std::process::Child,
    xvfb: Option<std::process::Child>,
    profile: String,
    port: u16,
    browser_ws: String,
}

impl Chromium {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Chromium {
    fn drop(&mut self) {
        let pid = self.child.id() as i32;
        // 负 pid = 整个进程组（拉起时 setpgid 到子进程自己），zygote/renderer 一起走
        if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::ESRCH) {
                eprintln!("[browserd] 杀进程组 -{pid} 失败: {err}");
            }
        }
        if let Err(err) = self.child.kill() {
            if err.raw_os_error() != Some(libc::ESRCH) {
                eprintln!("[browserd] 杀 chromium {pid} 失败: {err}");
            }
        }
        if let Err(err) = self.child.wait() {
            eprintln!("[browserd] wait chromium {pid} 失败: {err}");
        }
        if let Some(xvfb) = self.xvfb.as_mut() {
            let xpid = xvfb.id() as i32;
            unsafe { libc::kill(-xpid, libc::SIGKILL) };
            let _ = xvfb.kill();
            let _ = xvfb.wait();
        }
        reap_zombies();
        for attempt in 1..=5 {
            match std::fs::remove_dir_all(&self.profile) {
                Ok(()) => break,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(err) if attempt == 5 => {
                    eprintln!("[browserd] 删除 profile {} 失败: {err}", self.profile)
                }
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }
}

async fn launch_chrome(cfg: &Config, mode: Mode) -> Result<Chromium> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let profile = format!("{}/ru41-browserd-profile-{stamp}", cfg.profile_root);
    let port = mode.port(cfg);
    let mut xvfb = None;
    if mode.is_headed() {
        // headed 模式需要 X 显示（容器里没有图形会话）：起一个 Xvfb。
        // 已有同显示号的 Xvfb（宿主/别的容器共享）时忽略启动失败。
        let display = cfg.display.clone();
        match Command::new(&cfg.xvfb_bin)
            .process_group(0)
            .args([
                display.clone(),
                "-screen".into(),
                "0".into(),
                format!(
                    "{}x{}x24",
                    cfg.viewport_w.max(1600),
                    cfg.viewport_h.max(900)
                ),
                "-nolisten".into(),
                "tcp".into(),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => xvfb = Some(child),
            Err(err) => eprintln!("[browserd] 启动 Xvfb 失败（若已有显示可忽略）: {err}"),
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }

    let mut args: Vec<String> = vec![
        "--no-sandbox".into(),
        "--disable-dev-shm-usage".into(),
        "--disable-gpu".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--hide-scrollbars".into(),
        "--disable-background-networking".into(),
        "--disable-component-update".into(),
        "--disable-sync".into(),
        "--metrics-recording-only".into(),
        format!("--remote-debugging-port={port}"),
        "--remote-debugging-address=127.0.0.1".into(),
        format!("--user-data-dir={profile}"),
    ];
    if mode.is_headed() {
        args.push(format!(
            "--window-size={},{}",
            cfg.viewport_w.max(1600),
            cfg.viewport_h.max(900)
        ));
        args.push("--window-position=100,100".into());
    } else {
        args.push("--headless=new".into());
        args.push(format!(
            "--window-size={},{}",
            cfg.viewport_w, cfg.viewport_h
        ));
    }
    if let Some(proxy) = &cfg.proxy {
        args.push(format!("--proxy-server={proxy}"));
        if let Some(no_proxy) = &cfg.no_proxy {
            let bypass = no_proxy
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(";");
            if !bypass.is_empty() {
                args.push(format!("--proxy-bypass-list={bypass}"));
            }
        }
    }
    if let Some(rules) = &cfg.host_resolver {
        args.push(format!("--host-resolver-rules={rules}"));
    }
    args.push("about:blank".into());

    let mut command = Command::new(&cfg.chrome);
    command
        .process_group(0)
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if mode.is_headed() {
        command.env("DISPLAY", &cfg.display);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("拉起 Chromium 失败: {}", cfg.chrome))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            if let Some(x) = xvfb.as_mut() {
                let _ = x.kill();
                let _ = x.wait();
            }
            let _ = std::fs::remove_dir_all(&profile);
            bail!("Chromium({}) 启动即退出: {status:?}", mode.label());
        }
        if let Ok(v) = http_json(port, "/json/version").await {
            if let Some(ws) = v.get("webSocketDebuggerUrl").and_then(|x| x.as_str()) {
                if !ws.is_empty() {
                    eprintln!(
                        "[browserd] Chromium({}) 就绪 pid={} cdp_port={}",
                        mode.label(),
                        child.id(),
                        port
                    );
                    return Ok(Chromium {
                        child,
                        xvfb,
                        profile,
                        port,
                        browser_ws: ws.to_owned(),
                    });
                }
            }
        }
        if Instant::now() >= deadline {
            let pid = child.id() as i32;
            unsafe { libc::kill(-pid, libc::SIGKILL) };
            let _ = child.kill();
            let _ = child.wait();
            if let Some(x) = xvfb.as_mut() {
                let xpid = x.id() as i32;
                unsafe { libc::kill(-xpid, libc::SIGKILL) };
                let _ = x.kill();
                let _ = x.wait();
            }
            let _ = std::fs::remove_dir_all(&profile);
            bail!("Chromium({}) CDP 端口 {} 20s 内未就绪", mode.label(), port);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// ─────────────────────────── 状态 ───────────────────────────

struct AppState {
    cfg: Config,
    sem: Arc<Semaphore>,
    active: AtomicUsize,
    last_activity: AtomicU64,
    /// 每套 Mode 一个 Chromium 实例（headless / headed）
    chrome: Mutex<Option<Chromium>>,
    headed: Mutex<Option<Chromium>>,
}

impl AppState {
    fn new(cfg: Config) -> Self {
        let max = cfg.max_concurrent.max(1);
        Self {
            cfg,
            sem: Arc::new(Semaphore::new(max)),
            active: AtomicUsize::new(0),
            last_activity: AtomicU64::new(epoch_secs()),
            chrome: Mutex::new(None),
            headed: Mutex::new(None),
        }
    }

    fn touch(&self) {
        self.last_activity.store(epoch_secs(), Ordering::Relaxed);
    }

    fn slot(&self, mode: Mode) -> &Mutex<Option<Chromium>> {
        match mode {
            Mode::Headless => &self.chrome,
            Mode::Headed => &self.headed,
        }
    }

    async fn ensure_chrome(&self, mode: Mode) -> Result<(u16, String)> {
        let mut guard = self.slot(mode).lock().await;
        if let Some(c) = guard.as_mut() {
            if c.alive() {
                self.touch();
                return Ok((c.port, c.browser_ws.clone()));
            }
        }
        *guard = None;
        let c = launch_chrome(&self.cfg, mode).await?;
        let out = (c.port, c.browser_ws.clone());
        *guard = Some(c);
        self.touch();
        Ok(out)
    }
}

struct ActivityGuard {
    state: Arc<AppState>,
}

impl ActivityGuard {
    fn new(state: &Arc<AppState>) -> Self {
        state.active.fetch_add(1, Ordering::SeqCst);
        state.touch();
        Self {
            state: state.clone(),
        }
    }
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.state.active.fetch_sub(1, Ordering::SeqCst);
        self.state.touch();
    }
}

async fn reaper(state: Arc<AppState>) {
    let idle_secs = state.cfg.idle.as_secs();
    if idle_secs == 0 {
        return;
    }
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        reap_zombies();
        if state.active.load(Ordering::SeqCst) > 0 {
            continue;
        }
        let last = state.last_activity.load(Ordering::Relaxed);
        if epoch_secs().saturating_sub(last) < idle_secs {
            continue;
        }
        for mode in [Mode::Headless, Mode::Headed] {
            let mut guard = state.slot(mode).lock().await;
            if state.active.load(Ordering::SeqCst) > 0 {
                break;
            }
            if let Some(c) = guard.take() {
                eprintln!(
                    "[browserd] 空闲 {idle_secs}s，回收 Chromium({})",
                    mode.label()
                );
                drop(c);
            }
        }
    }
}

// ─────────────────────────── CDP 基础 ───────────────────────────

/// 读 Chromium DevTools HTTP 接口（/json/version、/json/list）。
/// ⚠️ 不能无脑 `read_to_end`：Chromium 的 HTTP 服务即使请求带 `Connection: close`
///    也可能不主动关连接（实测会卡死到外层超时）——按 `Content-Length` 判读完。
async fn http_json(port: u16, path: &str) -> Result<Value> {
    let fut = async {
        // ⚠️ Host 必须带端口：Chromium 用 Host 拼 /json/* 里的 webSocketDebuggerUrl，
        //    只写 Host: 127.0.0.1 会得到没有端口的 ws://127.0.0.1/devtools/...（连不上）。
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let req =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(req.as_bytes()).await?;
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 4096];
        loop {
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
                let clen = head
                    .split("\r\n")
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok());
                if let Some(len) = clen {
                    if buf.len() - (pos + 4) >= len {
                        break;
                    }
                }
            }
        }
        let pos = find_subslice(&buf, b"\r\n\r\n").context("CDP HTTP 响应缺 header/body 分隔")?;
        let head = String::from_utf8_lossy(&buf[..pos]).to_ascii_lowercase();
        if !(head.starts_with("http/1.1 200") || head.starts_with("http/1.0 200")) {
            bail!("CDP HTTP 非 200: {}", head.lines().next().unwrap_or(""));
        }
        let clen = head
            .split("\r\n")
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok());
        let body = &buf[pos + 4..];
        let body = match clen {
            Some(len) if body.len() >= len => &body[..len],
            _ => body,
        };
        Ok(serde_json::from_str::<Value>(
            String::from_utf8_lossy(body).trim(),
        )?)
    };
    tokio::time::timeout(Duration::from_secs(5), fut)
        .await
        .context("CDP HTTP 超时")?
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn one_shot_cdp(ws_url: &str, method: &str, params: Value) -> Result<Value> {
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url)
        .await
        .with_context(|| format!("CDP 连接失败 {ws_url}"))?;
    let id = 1u64;
    ws.send(TMessage::Text(
        json!({"id": id, "method": method, "params": params})
            .to_string()
            .into(),
    ))
    .await?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_default();
        if left.is_zero() {
            bail!("CDP {method} 超时");
        }
        match tokio::time::timeout(left, ws.next()).await {
            Err(_) => bail!("CDP {method} 超时"),
            Ok(None) => bail!("CDP {method} 连接关闭"),
            Ok(Some(Err(e))) => bail!("CDP {method} 读取失败: {e}"),
            Ok(Some(Ok(TMessage::Text(t)))) => {
                let v: Value = serde_json::from_str(t.as_str())?;
                if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                    if let Some(err) = v.get("error") {
                        bail!("CDP {method} 错误: {err}");
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
            }
            Ok(Some(Ok(TMessage::Close(_)))) => bail!("CDP {method} 连接关闭"),
            _ => {}
        }
    }
}

type WsStream = tokio_tungstenite::WebSocketStream<MaybeTlsStream<TcpStream>>;

struct CdpConn {
    ws: WsStream,
    next_id: u64,
    events: VecDeque<Value>,
}

impl CdpConn {
    async fn connect(url: &str) -> Result<Self> {
        let (ws, _) = tokio_tungstenite::connect_async(url)
            .await
            .with_context(|| format!("连接页面 CDP 失败: {url}"))?;
        Ok(Self {
            ws,
            next_id: 0,
            events: VecDeque::new(),
        })
    }

    async fn next_message(&mut self, wait: Duration) -> Result<Option<Value>> {
        loop {
            match tokio::time::timeout(wait, self.ws.next()).await {
                Err(_) => return Ok(None),
                Ok(None) => return Ok(None),
                Ok(Some(Err(e))) => bail!("CDP 读取失败: {e}"),
                Ok(Some(Ok(TMessage::Text(t)))) => {
                    return Ok(Some(serde_json::from_str(t.as_str())?));
                }
                Ok(Some(Ok(TMessage::Ping(p)))) => {
                    let _ = self.ws.send(TMessage::Pong(p)).await;
                }
                Ok(Some(Ok(TMessage::Close(_)))) => return Ok(None),
                Ok(Some(Ok(_))) => {}
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"id": id, "method": method, "params": params}).to_string();
        self.ws.send(TMessage::Text(msg.into())).await?;
        loop {
            let v = self
                .next_message(Duration::from_secs(30))
                .await?
                .context("CDP 连接提前关闭")?;
            if v.get("id").and_then(|x| x.as_u64()) == Some(id) {
                if let Some(err) = v.get("error") {
                    bail!("CDP {method} 错误: {err}");
                }
                return Ok(v.get("result").cloned().unwrap_or(Value::Null));
            }
            if v.get("method").is_some() {
                self.events.push_back(v);
            }
        }
    }

    async fn next_event(&mut self, wait: Duration) -> Result<Option<Value>> {
        if let Some(e) = self.events.pop_front() {
            return Ok(Some(e));
        }
        loop {
            match self.next_message(wait).await? {
                Some(v) => {
                    if v.get("method").is_some() {
                        return Ok(Some(v));
                    }
                }
                None => return Ok(None),
            }
        }
    }

    async fn eval_string(&mut self, expr: &str) -> Result<String> {
        let r = self
            .call(
                "Runtime.evaluate",
                json!({"expression": expr, "returnByValue": true}),
            )
            .await?;
        if let Some(ex) = r
            .pointer("/exceptionDetails/exception/description")
            .and_then(|x| x.as_str())
        {
            bail!("页面 JS 异常: {ex}");
        }
        Ok(r.pointer("/result/value")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_owned())
    }
}

async fn find_page_ws(port: u16, target_id: &str) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(v) = http_json(port, "/json/list").await {
            if let Some(arr) = v.as_array() {
                for t in arr {
                    if t.get("id").and_then(|x| x.as_str()) == Some(target_id) {
                        if let Some(ws) = t.get("webSocketDebuggerUrl").and_then(|x| x.as_str()) {
                            return Ok(ws.to_owned());
                        }
                    }
                }
            }
        }
        if Instant::now() >= deadline {
            bail!("找不到页面 target {target_id} 的 CDP ws");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn navigate_and_wait(
    conn: &mut CdpConn,
    url: &str,
    wait_until: &str,
    timeout: Duration,
) -> Result<()> {
    let nav = conn.call("Page.navigate", json!({"url": url})).await?;
    if let Some(err) = nav.get("errorText").and_then(|v| v.as_str()) {
        if !err.is_empty() {
            bail!("导航 {url} 失败: {err}");
        }
    }
    let frame_id = nav
        .get("frameId")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let want = wait_until.trim().to_ascii_lowercase();
    let want = if want.is_empty() {
        "load".to_owned()
    } else {
        want
    };
    let deadline = Instant::now() + timeout;
    let mut inflight: HashSet<String> = HashSet::new();
    let mut last_net_change = Instant::now();
    let mut committed = false;
    let mut dom_fired = false;
    let mut load_fired = false;
    loop {
        let done = match want.as_str() {
            "domcontentloaded" => committed && dom_fired,
            "networkidle0" => {
                committed && inflight.is_empty() && last_net_change.elapsed() >= NET_IDLE_WINDOW
            }
            "networkidle2" => {
                committed && inflight.len() <= 2 && last_net_change.elapsed() >= NET_IDLE_WINDOW
            }
            _ => committed && load_fired,
        };
        if done {
            return Ok(());
        }
        let now = Instant::now();
        if now >= deadline {
            eprintln!("[browserd] 等待 {want} 超时（{url}），返回当前页面");
            return Ok(());
        }
        let step = (deadline - now).min(Duration::from_millis(100));
        let Some(ev) = conn.next_event(step).await? else {
            continue;
        };
        let method = ev.get("method").and_then(|v| v.as_str()).unwrap_or("");
        match method {
            "Page.frameNavigated" => {
                let frame = ev.pointer("/params/frame");
                let id = frame
                    .and_then(|f| f.get("id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let is_main = frame.and_then(|f| f.get("parentId")).is_none();
                let matched = match &frame_id {
                    Some(fid) => id == fid,
                    None => is_main,
                };
                if matched {
                    committed = true;
                    dom_fired = false;
                    load_fired = false;
                    inflight.clear();
                    last_net_change = Instant::now();
                }
            }
            "Page.domContentEventFired" => {
                if committed {
                    dom_fired = true;
                }
            }
            "Page.loadEventFired" => {
                if committed {
                    load_fired = true;
                }
            }
            "Network.requestWillBeSent" => {
                if committed {
                    if let Some(id) = ev.pointer("/params/requestId").and_then(|v| v.as_str()) {
                        inflight.insert(id.to_owned());
                        last_net_change = Instant::now();
                    }
                }
            }
            "Network.loadingFinished" | "Network.loadingFailed" if committed => {
                if let Some(id) = ev.pointer("/params/requestId").and_then(|v| v.as_str()) {
                    if inflight.remove(id) {
                        last_net_change = Instant::now();
                    }
                }
            }
            _ => {}
        }
    }
}

// ─────────────────────────── 请求模型 ───────────────────────────

struct Goto {
    wait_until: String,
    timeout: Duration,
}

fn wait_until_from_value(v: &Value) -> Option<String> {
    let norm = |s: &str| -> Option<String> {
        let s = s.trim().to_ascii_lowercase();
        if s.is_empty() {
            return None;
        }
        Some(match s.as_str() {
            "networkidle" => "networkidle0".to_owned(),
            _ => s,
        })
    };
    match v {
        Value::String(s) => norm(s),
        Value::Array(a) => {
            let list: Vec<String> = a
                .iter()
                .filter_map(|x| x.as_str())
                .filter_map(norm)
                .collect();
            // 多个条件时取最保守的 networkidle2（xfyun 传的是单个字符串，不走这里）
            if let Some(x) = list.iter().find(|s| s.as_str() == "networkidle2") {
                return Some(x.clone());
            }
            list.into_iter().next()
        }
        _ => None,
    }
}

impl Goto {
    fn from(
        goto_options: Option<&Value>,
        top_wait: Option<&Value>,
        top_timeout: Option<&Value>,
    ) -> Self {
        let mut wait_until = "load".to_owned();
        let mut timeout_ms = 30000u64;
        if let Some(Value::Object(o)) = goto_options {
            if let Some(w) = o.get("waitUntil").and_then(wait_until_from_value) {
                wait_until = w;
            }
            if let Some(t) = o.get("timeout").and_then(|x| x.as_u64()) {
                timeout_ms = t;
            }
        }
        if let Some(w) = top_wait.and_then(wait_until_from_value) {
            wait_until = w;
        }
        if let Some(t) = top_timeout.and_then(|x| x.as_u64()) {
            timeout_ms = t;
        }
        Self {
            wait_until,
            timeout: Duration::from_millis(timeout_ms.max(1)),
        }
    }
}

struct Shot {
    format: String,
    quality: Option<u8>,
    full_page: bool,
}

impl Shot {
    fn normalize_format(raw: &str) -> String {
        match raw.trim().to_ascii_lowercase().as_str() {
            "jpeg" | "jpg" => "jpeg".to_owned(),
            _ => "png".to_owned(),
        }
    }

    fn content_type(&self) -> &'static str {
        if self.format == "jpeg" {
            "image/jpeg"
        } else {
            "image/png"
        }
    }
}

fn parse_shot(
    options: Option<&Value>,
    top_type: Option<&str>,
    top_quality: Option<u8>,
    top_full_page: Option<bool>,
) -> Shot {
    let mut shot = Shot {
        format: top_type
            .map(Shot::normalize_format)
            .unwrap_or_else(|| "png".to_owned()),
        quality: top_quality,
        full_page: top_full_page.unwrap_or(false),
    };
    if let Some(Value::Object(o)) = options {
        if let Some(t) = o.get("type").and_then(|x| x.as_str()) {
            shot.format = Shot::normalize_format(t);
        }
        if let Some(q) = o.get("quality").and_then(|x| x.as_u64()) {
            shot.quality = Some(q.min(100) as u8);
        }
        if let Some(f) = o
            .get("fullPage")
            .or_else(|| o.get("full_page"))
            .and_then(|x| x.as_bool())
        {
            shot.full_page = f;
        }
    }
    shot
}

#[derive(Debug, Deserialize, Default)]
struct ContentBody {
    url: Option<String>,
    #[serde(rename = "gotoOptions")]
    goto_options: Option<Value>,
    #[serde(rename = "waitUntil")]
    wait_until: Option<Value>,
    timeout: Option<Value>,
}

#[derive(Debug, Deserialize, Default)]
struct ScreenshotBody {
    url: Option<String>,
    #[serde(rename = "gotoOptions")]
    goto_options: Option<Value>,
    #[serde(rename = "waitUntil")]
    wait_until: Option<Value>,
    timeout: Option<Value>,
    #[serde(rename = "type")]
    shot_type: Option<String>,
    quality: Option<u64>,
    #[serde(rename = "fullPage")]
    full_page: Option<bool>,
    options: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ContentQuery {
    url: String,
    #[serde(rename = "waitUntil")]
    wait_until: Option<String>,
    timeout: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ShotQuery {
    url: String,
    #[serde(rename = "waitUntil")]
    wait_until: Option<String>,
    timeout: Option<u64>,
    #[serde(rename = "type")]
    shot_type: Option<String>,
    quality: Option<u64>,
    #[serde(rename = "fullPage")]
    full_page: Option<bool>,
}

// ─────────────────────────── 渲染核心 ───────────────────────────

enum RenderOutput {
    Html(String),
    Image {
        content_type: &'static str,
        bytes: Vec<u8>,
    },
}

async fn render(
    state: &Arc<AppState>,
    url: &str,
    goto: Goto,
    shot: Option<Shot>,
) -> Result<RenderOutput> {
    let _permit: OwnedSemaphorePermit = state
        .sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| anyhow::anyhow!("并发信号量已关闭"))?;
    let _act = ActivityGuard::new(state);

    let (port, browser_ws) = state.ensure_chrome(Mode::Headless).await?;

    // 隔离上下文（默认 cookie 互不污染）；失败则退回默认上下文
    // ⚠️ 不要 disposeOnDetach：browser 级命令是「每条命令一个短连接」，
    //    带这个参数会在第一次连接断开时就把上下文销毁，紧接着 createTarget 找不到上下文。
    let ctx_id = match one_shot_cdp(&browser_ws, "Target.createBrowserContext", json!({})).await {
        Ok(v) => v
            .get("browserContextId")
            .and_then(|x| x.as_str())
            .map(str::to_owned),
        Err(e) => {
            eprintln!("[browserd] 建隔离上下文失败（退回默认上下文）: {e:#}");
            None
        }
    };
    let mut target_params = json!({"url": "about:blank"});
    if let Some(c) = &ctx_id {
        target_params["browserContextId"] = json!(c);
    }
    let target = one_shot_cdp(&browser_ws, "Target.createTarget", target_params).await?;
    let target_id = target
        .get("targetId")
        .and_then(|x| x.as_str())
        .context("createTarget 没返回 targetId")?
        .to_owned();

    let result: Result<RenderOutput> = async {
        let page_ws = find_page_ws(port, &target_id).await?;
        let mut conn = CdpConn::connect(&page_ws).await?;
        conn.call("Page.enable", json!({})).await?;
        conn.call("Network.enable", json!({})).await.ok();
        conn.call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": state.cfg.viewport_w,
                "height": state.cfg.viewport_h,
                "deviceScaleFactor": 1,
                "mobile": false,
            }),
        )
        .await
        .ok();
        navigate_and_wait(&mut conn, url, &goto.wait_until, goto.timeout).await?;
        match shot {
            None => {
                let html = conn
                    .eval_string(
                        "(document.doctype ? '<!DOCTYPE ' + document.doctype.name + '>' : '') + \
                         (document.documentElement ? document.documentElement.outerHTML : '')",
                    )
                    .await?;
                Ok(RenderOutput::Html(html))
            }
            Some(s) => {
                let bytes = capture_screenshot(&mut conn, &s).await?;
                Ok(RenderOutput::Image {
                    content_type: s.content_type(),
                    bytes,
                })
            }
        }
    }
    .await;

    // 收尾：无论成功失败都清掉上下文/页面
    if let Some(c) = &ctx_id {
        let _ = one_shot_cdp(
            &browser_ws,
            "Target.disposeBrowserContext",
            json!({"browserContextId": c}),
        )
        .await;
    } else {
        let _ = one_shot_cdp(
            &browser_ws,
            "Target.closeTarget",
            json!({"targetId": target_id}),
        )
        .await;
    }
    result
}

async fn capture_screenshot(conn: &mut CdpConn, shot: &Shot) -> Result<Vec<u8>> {
    let mut params = json!({"format": shot.format});
    if shot.format == "jpeg" {
        params["quality"] = json!(shot.quality.unwrap_or(80));
    }
    if shot.full_page {
        let m = conn
            .call("Page.getLayoutMetrics", json!({}))
            .await
            .unwrap_or(Value::Null);
        let size = m
            .get("cssContentSize")
            .or_else(|| m.get("contentSize"))
            .cloned()
            .unwrap_or(Value::Null);
        let w = size
            .get("width")
            .and_then(|x| x.as_f64())
            .unwrap_or(1280.0)
            .clamp(1.0, 12000.0);
        let h = size
            .get("height")
            .and_then(|x| x.as_f64())
            .unwrap_or(800.0)
            .clamp(1.0, 20000.0);
        params["clip"] = json!({"x": 0.0, "y": 0.0, "width": w, "height": h, "scale": 1.0});
        params["captureBeyondViewport"] = json!(true);
    }
    let r = conn.call("Page.captureScreenshot", params).await?;
    let data = r
        .get("data")
        .and_then(|x| x.as_str())
        .context("captureScreenshot 没返回 data")?;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .context("screenshot base64 解码失败")
}

// ─────────────────────────── HTTP 错误 ───────────────────────────

struct ApiError {
    status: StatusCode,
    msg: String,
}

impl ApiError {
    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            msg: msg.into(),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self {
            status: StatusCode::BAD_GATEWAY,
            msg: format!("{e:#}"),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"error": self.msg}))).into_response()
    }
}

// ─────────────────────────── 路由处理 ───────────────────────────

async fn render_html(state: &Arc<AppState>, url: String, goto: Goto) -> Result<String, ApiError> {
    match render(state, &url, goto, None).await? {
        RenderOutput::Html(html) => Ok(html),
        _ => unreachable!(),
    }
}

async fn post_content(
    State(st): State<Arc<AppState>>,
    Json(body): Json<ContentBody>,
) -> Result<Response, ApiError> {
    let url = body.url.ok_or_else(|| ApiError::bad_request("缺少 url"))?;
    let goto = Goto::from(
        body.goto_options.as_ref(),
        body.wait_until.as_ref(),
        body.timeout.as_ref(),
    );
    let html = render_html(&st, url, goto).await?;
    Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response())
}

async fn get_content(
    State(st): State<Arc<AppState>>,
    Query(q): Query<ContentQuery>,
) -> Result<Response, ApiError> {
    let wait_val = q.wait_until.map(Value::String);
    let timeout_val = q.timeout.map(|t| json!(t));
    let goto = Goto::from(None, wait_val.as_ref(), timeout_val.as_ref());
    let html = render_html(&st, q.url, goto).await?;
    Ok(([(header::CONTENT_TYPE, "text/html; charset=utf-8")], html).into_response())
}

async fn render_shot(
    state: &Arc<AppState>,
    url: String,
    goto: Goto,
    shot: Shot,
) -> Result<Response, ApiError> {
    match render(state, &url, goto, Some(shot)).await? {
        RenderOutput::Image {
            content_type,
            bytes,
        } => Ok(([(header::CONTENT_TYPE, content_type)], bytes).into_response()),
        _ => unreachable!(),
    }
}

async fn post_screenshot(
    State(st): State<Arc<AppState>>,
    Json(body): Json<ScreenshotBody>,
) -> Result<Response, ApiError> {
    let url = body.url.ok_or_else(|| ApiError::bad_request("缺少 url"))?;
    let goto = Goto::from(
        body.goto_options.as_ref(),
        body.wait_until.as_ref(),
        body.timeout.as_ref(),
    );
    let shot = parse_shot(
        body.options.as_ref(),
        body.shot_type.as_deref(),
        body.quality.map(|q| q.min(100) as u8),
        body.full_page,
    );
    render_shot(&st, url, goto, shot).await
}

async fn get_screenshot(
    State(st): State<Arc<AppState>>,
    Query(q): Query<ShotQuery>,
) -> Result<Response, ApiError> {
    let wait_val = q.wait_until.map(Value::String);
    let timeout_val = q.timeout.map(|t| json!(t));
    let goto = Goto::from(None, wait_val.as_ref(), timeout_val.as_ref());
    let shot = parse_shot(
        None,
        q.shot_type.as_deref(),
        q.quality.map(|x| x.min(100) as u8),
        q.full_page,
    );
    render_shot(&st, q.url, goto, shot).await
}

async fn health(State(st): State<Arc<AppState>>) -> Json<Value> {
    let mut headless = false;
    let mut headed = false;
    {
        let mut guard = st.chrome.lock().await;
        if let Some(c) = guard.as_mut() {
            headless = c.alive();
        }
    }
    {
        let mut guard = st.headed.lock().await;
        if let Some(c) = guard.as_mut() {
            headed = c.alive();
        }
    }
    Json(json!({
        "ok": true,
        "chrome": headless || headed,
        "headless": headless,
        "headed": headed,
        "active": st.active.load(Ordering::SeqCst),
    }))
}

fn mode_from_query(q: &HashMap<String, String>) -> Mode {
    match q.get("headed").map(String::as_str) {
        Some("1") | Some("true") | Some("yes") => Mode::Headed,
        _ => Mode::Headless,
    }
}

/// Playwright/CDP 客户端做 target 发现用的 DevTools HTTP 接口透传。
async fn json_version(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let mode = mode_from_query(&q);
    let (port, _) = st.ensure_chrome(mode).await?;
    let v = http_json(port, "/json/version").await?;
    Ok(Json(v).into_response())
}

async fn json_list(
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let mode = mode_from_query(&q);
    let (port, _) = st.ensure_chrome(mode).await?;
    let v = http_json(port, "/json/list").await?;
    Ok(Json(v).into_response())
}

// ─────────────────────────── CDP WebSocket 代理 ───────────────────────────

fn axum_to_tungstenite(m: Message) -> Result<TMessage> {
    Ok(match m {
        Message::Text(t) => TMessage::Text(t.to_string().into()),
        Message::Binary(b) => TMessage::Binary(b.to_vec().into()),
        Message::Ping(p) => TMessage::Ping(p.to_vec().into()),
        Message::Pong(p) => TMessage::Pong(p.to_vec().into()),
        Message::Close(c) => {
            TMessage::Close(
                c.map(|f| tokio_tungstenite::tungstenite::protocol::CloseFrame {
                    code: tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::from(
                        f.code,
                    ),
                    reason: f.reason.to_string().into(),
                }),
            )
        }
    })
}

fn tungstenite_to_axum(m: TMessage) -> Result<Message> {
    Ok(match m {
        TMessage::Text(t) => Message::Text(t.to_string().into()),
        TMessage::Binary(b) => Message::Binary(b.to_vec().into()),
        TMessage::Ping(p) => Message::Ping(p.to_vec().into()),
        TMessage::Pong(p) => Message::Pong(p.to_vec().into()),
        TMessage::Close(c) => Message::Close(c.map(|f| CloseFrame {
            code: u16::from(f.code),
            reason: f.reason.to_string().into(),
        })),
        TMessage::Frame(_) => bail!("收到非预期裸帧"),
    })
}

async fn chromium_ws(
    ws: WebSocketUpgrade,
    State(st): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let mode = mode_from_query(&q);
    ws.on_upgrade(move |socket| async move {
        let _act = ActivityGuard::new(&st);
        if let Err(e) = proxy_cdp(st.clone(), socket, mode).await {
            eprintln!("[browserd] CDP 代理结束({}): {e:#}", mode.label());
        }
    })
}

async fn proxy_cdp(st: Arc<AppState>, client: WebSocket, mode: Mode) -> Result<()> {
    let (_, browser_ws) = st.ensure_chrome(mode).await?;
    let (upstream, _) = tokio_tungstenite::connect_async(&browser_ws)
        .await
        .with_context(|| format!("连接浏览器级 CDP 失败: {browser_ws}"))?;
    let (mut up_sink, mut up_stream) = upstream.split();
    let (mut cl_sink, mut cl_stream) = client.split();
    let c2u = async {
        while let Some(m) = cl_stream.next().await {
            let m = m.context("客户端 WS 读取失败")?;
            let t = axum_to_tungstenite(m)?;
            if matches!(t, TMessage::Close(_)) {
                break;
            }
            up_sink.send(t).await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    let u2c = async {
        while let Some(m) = up_stream.next().await {
            let m = m.context("上游 CDP 读取失败")?;
            let a = tungstenite_to_axum(m)?;
            if matches!(a, Message::Close(_)) {
                break;
            }
            cl_sink.send(a).await?;
        }
        Ok::<(), anyhow::Error>(())
    };
    tokio::pin!(c2u);
    tokio::pin!(u2c);
    tokio::select! {
        r = &mut c2u => r,
        r = &mut u2c => r,
    }
}

// ─────────────────────────── main ───────────────────────────

/// 容器里本进程是 PID 1：chromium 被整组 SIGKILL 后，zygote/renderer/crashpad
/// 会过继给 PID 1（我们）变成僵尸。不回收会一直攒 PID。用 waitpid(-1, WNOHANG)
/// 把过继来的死子进程全部收掉（非阻塞；没死完的下个 tick 再收）。
fn reap_zombies() {
    loop {
        let pid = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        if pid <= 0 {
            break;
        }
    }
}

fn sweep_stale_profiles(root: &str) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("ru41-browserd-profile-") {
            match std::fs::remove_dir_all(entry.path()) {
                Ok(()) => eprintln!("[browserd] 清理遗留 profile {name}"),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => eprintln!("[browserd] 清理遗留 profile {name} 失败: {e}"),
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cfg = Config::from_env();
    let state = Arc::new(AppState::new(cfg.clone()));
    let app = Router::new()
        .route("/content", get(get_content).post(post_content))
        .route("/screenshot", get(get_screenshot).post(post_screenshot))
        .route("/chromium", get(chromium_ws))
        .route("/json/version", get(json_version))
        .route("/json/list", get(json_list))
        .route("/health", get(health))
        .route("/pressure", get(health))
        .with_state(state.clone());
    // 启动时清掉上次被强杀（kill -9 / 断电）遗留的 profile 目录；此时本容器里
    // 还没有本进程的 chromium，安全。
    sweep_stale_profiles(&cfg.profile_root);
    let listener = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .with_context(|| format!("监听 {} 失败", cfg.listen))?;
    eprintln!(
        "[browserd] 监听 {} (chrome={}, idle={}s, max_concurrent={})",
        cfg.listen,
        cfg.chrome,
        cfg.idle.as_secs(),
        cfg.max_concurrent
    );
    tokio::spawn(reaper(state.clone()));

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown_state = state.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = sigterm.recv() => {},
            }
            eprintln!("[browserd] 收到退出信号，清理 Chromium");
            {
                let mut guard = shutdown_state.chrome.lock().await;
                if let Some(c) = guard.take() {
                    drop(c);
                }
            }
            {
                let mut guard = shutdown_state.headed.lock().await;
                if let Some(c) = guard.take() {
                    drop(c);
                }
            }
        })
        .await?;
    Ok(())
}

// ─────────────────────────── 单测 ───────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_until_parsing() {
        let g = Goto::from(
            Some(&json!({"waitUntil": "networkidle2", "timeout": 5000})),
            None,
            None,
        );
        assert_eq!(g.wait_until, "networkidle2");
        assert_eq!(g.timeout, Duration::from_millis(5000));

        // 别名 networkidle == networkidle0
        let g = Goto::from(Some(&json!({"waitUntil": "networkidle"})), None, None);
        assert_eq!(g.wait_until, "networkidle0");

        // 默认 load + 30s
        let g = Goto::from(None, None, None);
        assert_eq!(g.wait_until, "load");
        assert_eq!(g.timeout, Duration::from_millis(30000));

        // 数组里优先取 networkidle2
        let g = Goto::from(
            Some(&json!({"waitUntil": ["load", "networkidle2"]})),
            None,
            None,
        );
        assert_eq!(g.wait_until, "networkidle2");

        // 顶层字段覆盖 gotoOptions
        let g = Goto::from(
            Some(&json!({"waitUntil": "load", "timeout": 1000})),
            Some(&json!("domcontentloaded")),
            Some(&json!(2000)),
        );
        assert_eq!(g.wait_until, "domcontentloaded");
        assert_eq!(g.timeout, Duration::from_millis(2000));
    }

    #[test]
    fn shot_parsing() {
        let s = parse_shot(
            Some(&json!({"type": "jpeg", "quality": 80, "fullPage": true})),
            None,
            None,
            None,
        );
        assert_eq!(s.format, "jpeg");
        assert_eq!(s.quality, Some(80));
        assert!(s.full_page);
        assert_eq!(s.content_type(), "image/jpeg");

        // jpg 别名 + 默认 png
        let s = parse_shot(Some(&json!({"type": "jpg"})), None, None, None);
        assert_eq!(s.format, "jpeg");
        assert!(!s.full_page);
        let s = parse_shot(None, None, None, None);
        assert_eq!(s.format, "png");
        assert_eq!(s.content_type(), "image/png");

        // options 覆盖顶层
        let s = parse_shot(
            Some(&json!({"type": "png", "q": 1, "fullPage": false})),
            Some("jpeg"),
            Some(50),
            Some(true),
        );
        assert_eq!(s.format, "png");
        assert!(!s.full_page);
    }
}
