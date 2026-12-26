//! HTTP 会话层 —— 对应 fuckZHS `Fucker` 的 session/headers 与查询封装。
//!
//! - [`ZhsSession::api_query`]: 普通表单/查询请求（登录、hike 课程列表等）
//! - [`ZhsSession::zhidao_query`]: 知到 API（secretStr 加密 + 时间戳，对应 `zhidaoQuery`）
//! - [`ZhsSession::hike_query`]: hike API（`_` 时间戳 + MD5 签名，对应 `hikeQuery`）

use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::{Client, Method, Url};
use serde_json::{Value, json};

use super::cookies::MemoryCookieStore;
use super::crypto::{self, EV_KEY};
use super::error::{Result, ZhsError};

const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/100.0.4896.127 Safari/537.36";

/// 当前毫秒时间戳。
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

pub struct ZhsSession {
    client: Client,
    store: Arc<MemoryCookieStore>,
    uuid: Mutex<Option<String>>,
}

impl Default for ZhsSession {
    fn default() -> Self {
        Self::new().expect("failed to create http client")
    }
}

impl ZhsSession {
    pub fn new() -> Result<Self> {
        let store = Arc::new(MemoryCookieStore::new());
        let mut headers = HeaderMap::new();
        headers.insert("Accept", HeaderValue::from_static("*/*"));
        headers.insert(
            "sec-ch-ua",
            HeaderValue::from_static(
                "\" Not A;Brand\";v=\"99\", \"Chromium\";v=\"101\", \"Google Chrome\";v=\"101\"",
            ),
        );
        headers.insert("sec-ch-ua-mobile", HeaderValue::from_static("?0"));
        headers.insert("sec-ch-ua-platform", HeaderValue::from_static("\"macOS\""));
        headers.insert(
            "Accept-Language",
            HeaderValue::from_static("en-GB,en;q=0.9"),
        );
        let client = Client::builder()
            .user_agent(UA)
            .default_headers(headers)
            .cookie_provider(store.clone())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()?;
        Ok(Self {
            client,
            store,
            uuid: Mutex::new(None),
        })
    }

    /// HTTP 客户端（供 gologin 等特殊请求直接使用）。
    pub fn http(&self) -> &Client {
        &self.client
    }

    /// 创建一个"会话快照"：独立 client + 独立 cookie store，cookies 为当前的副本。
    ///
    /// 【对齐原版】原版 `_sessionReady(ctx)` 在每个视频前把 session 的 cookies/headers
    /// 重置为课程加载时的快照——刷课过程中服务器新下发的 cookie 不会被采用，
    /// 会话状态在整个课程内保持恒定。我们此前是全局共享 jar 全程演变，行为不同。
    /// 每门课开始时调用一次本方法，课程内所有请求走这个快照会话。
    pub fn snapshot_session(&self) -> Result<Self> {
        let snap = Self::new()?;
        let cookies = self.store.export();
        snap.store.import(cookies);
        // uuid 是从 CASLOGC 解析的，快照里需要同样可用
        if let Some(u) = self.uuid() {
            *snap.uuid.lock().unwrap() = Some(u);
        }
        Ok(snap)
    }

    /// 当前登录 uuid（从 CASLOGC cookie 解析）。
    pub fn uuid(&self) -> Option<String> {
        self.uuid.lock().unwrap().clone()
    }

    /// 登录成功后调用：从 cookies 解析 uuid 并设置 `exitRecod_{uuid}` 标记。
    /// 对应 `Fucker.cookies` setter。
    pub fn finalize_login(&self) -> Result<()> {
        let cas_url: Url = "https://passport.zhihuishu.com/".parse().unwrap();
        let cas = self
            .store
            .get(&cas_url, "CASLOGC")
            .ok_or_else(|| ZhsError::msg("Cookies invalid: 缺少 CASLOGC"))?;
        // CASLOGC 是 URL 编码的 JSON，取其中 uuid 字段
        let decoded = percent_decode(&cas);
        let v: Value = serde_json::from_str(&decoded)
            .map_err(|e| ZhsError::msg(format!("CASLOGC 解析失败: {e}")))?;
        let uuid = v
            .get("uuid")
            .and_then(|u| u.as_str())
            .map(|s| s.to_string())
            .ok_or_else(|| ZhsError::msg("CASLOGC 中没有 uuid"))?;
        // 设置 exitRecod_{uuid} = 2
        self.store
            .set_raw(&format!("exitRecod_{uuid}"), "2", "zhihuishu.com");
        *self.uuid.lock().unwrap() = Some(uuid);
        Ok(())
    }

    /// 导出全部 cookie（持久化用）。
    pub fn export_cookies(&self) -> Value {
        json!(self.store.export())
    }

    /// 导入 cookie（恢复登录态）。
    pub fn import_cookies(&self, cookies: Value) -> Result<()> {
        let list: Vec<super::cookies::StoredCookie> = serde_json::from_value(cookies)
            .map_err(|e| ZhsError::msg(format!("cookies 格式错误: {e}")))?;
        self.store.import(list);
        // 尝试恢复 uuid，失败不报错（可能 cookie 已过期）
        let _ = self.finalize_login();
        Ok(())
    }

    /// 清空登录态。
    pub fn logout(&self) {
        self.store.clear();
        *self.uuid.lock().unwrap() = None;
    }

    pub fn is_logged_in(&self) -> bool {
        self.uuid.lock().unwrap().is_some() && !self.store.export().is_empty()
    }

    /// 发起请求并解析 JSON 响应（带重试，严格对齐 fuckZHS 的 requests Retry）。
    ///
    /// 【重要 - 风控】只对**幂等方法**（GET/HEAD/OPTIONS）重试，POST **绝不重试**！
    /// 原版 `urllib3.Retry` 的默认 allowed_methods 不含 POST——进度上报
    /// `saveDatabaseIntervalTimeV2` 是 POST，原版从不重试它。
    /// 一旦重试 POST，同一段进度会被重复上报，服务器判定异常 → 账号级 -12 验证码。
    /// 这也是"明明串行刷课却仍被限制"的最可能根因。连接失败同理：即使 TCP 没连上，
    /// 也不能赌服务器没处理（可能是响应丢失），POST 一律不重试。
    ///
    /// 幂等请求：连接失败 / 超时 / 5xx 各重试 3 次（对照原版 total=5）；
    /// 4xx / 业务错误码 / 验证码：不重试，原样返回。
    async fn request(
        &self,
        method: Method,
        url: &str,
        extra_headers: &[(&str, &str)],
        query: Option<&[(String, String)]>,
        form: Option<&[(String, String)]>,
    ) -> Result<Value> {
        let retryable = matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
        let mut attempt = 0u32;
        loop {
            let res = self
                .request_once(method.clone(), url, extra_headers, query, form)
                .await;
            match res {
                Ok(v) => return Ok(v),
                Err(e) => {
                    attempt += 1;
                    let max_retries = max_retries_for(retryable, &e);
                    if attempt > max_retries {
                        return Err(e);
                    }
                    let backoff = 300u64 << (attempt - 1).min(3);
                    tokio::time::sleep(Duration::from_millis(backoff)).await;
                }
            }
        }
    }

    /// 单次请求（不带重试）。
    async fn request_once(
        &self,
        method: Method,
        url: &str,
        extra_headers: &[(&str, &str)],
        query: Option<&[(String, String)]>,
        form: Option<&[(String, String)]>,
    ) -> Result<Value> {
        let mut req = self.client.request(method, url);
        for (k, v) in extra_headers {
            req = req.header(*k, *v);
        }
        if let Some(q) = query {
            req = req.query(q);
        }
        if let Some(f) = form {
            req = req.form(f);
        }
        let resp = req.send().await?;
        // 【登录失效识别】智慧树各接口在会话过期时返回 HTTP 401/403
        // （实测响应体：{"code":401,"message":"Forbidden"}）。
        // 必须单独识别——否则会被当成普通网络错误，用户看到"请求失败"却不知道
        // 该去重新登录。这是"隔几天打开软件课程列表全红"最常见的原因。
        ensure_session_status(resp.status())?;
        let resp = resp.error_for_status()?;
        // 服务器在登录失效时可能返回 HTML 跳转脚本而非 JSON
        let text = resp.text().await?;
        let trimmed = text.trim_start();
        if trimmed.starts_with('<') {
            return Err(ZhsError::NotLoggedIn);
        }
        Ok(serde_json::from_str::<Value>(&text).map_err(|e| {
            ZhsError::msg(format!("响应不是有效 JSON: {e}；内容开头: {}", {
                let head: String = text.chars().take(120).collect();
                head
            }))
        })?)
    }

    /// 直接提交表单对并解析 JSON 响应（用于 secretStr 等预构建字段）。
    pub async fn post_form(
        &self,
        url: &str,
        form: &[(String, String)],
        extra_headers: &[(&str, &str)],
    ) -> Result<Value> {
        self.request(Method::POST, url, extra_headers, None, Some(form))
            .await
    }

    /// 普通 API 请求（对应 `_apiQuery`）：GET 用 query 参数，POST 用表单。
    pub async fn api_query(
        &self,
        url: &str,
        data: Option<&Value>,
        method: Method,
        extra_headers: &[(&str, &str)],
    ) -> Result<Value> {
        match method {
            Method::POST => {
                let pairs = value_to_pairs(data.unwrap_or(&json!({})));
                self.request(method, url, extra_headers, None, Some(&pairs))
                    .await
            }
            _ => {
                let pairs = data.map(value_to_pairs);
                let q = pairs.as_deref();
                self.request(method, url, extra_headers, q, None).await
            }
        }
    }

    /// 知到 API（对应 `zhidaoQuery`）：
    /// 数据 JSON 化 -> AES-CBC 加密为 secretStr -> 表单提交，附带毫秒时间戳。
    /// `ok_code` 传 `None` 跳过状态码检查；code == -12 视为需要验证码。
    pub async fn zhidao_query(
        &self,
        url: &str,
        data: &Value,
        key: &[u8; 16],
        ok_code: Option<i64>,
        method: Method,
        extra_headers: &[(&str, &str)],
    ) -> Result<Value> {
        let mut payload = data.clone();
        let ts = now_ms() / 1000 * 1000; // 与 Python 一致：秒 * 1000，末尾恒为 000
        payload["dateFormate"] = json!(ts);
        let secret = crypto::aes_encrypt(key, &payload.to_string());
        let form = vec![
            ("secretStr".to_string(), secret),
            ("dateFormate".to_string(), ts.to_string()),
        ];
        // 【协议对齐】原版 _apiQuery：POST 用表单体，GET 用 URL 查询参数
        // （requests.get(url, params=data)）。此前 GET 也把参数放 body——
        // 服务器收不到参数（threeDimensionalCourseWare 曾因此失效）。
        let is_get = method == Method::GET;
        let (query, form): (Option<&[(String, String)]>, Option<&[(String, String)]>) = if is_get {
            (Some(&form), None)
        } else {
            (None, Some(&form))
        };
        let ret = self
            .request(method, url, extra_headers, query, form)
            .await?;
        if json_is_auth_error(&ret) {
            return Err(ZhsError::NotLoggedIn);
        }
        if let Some(ok) = ok_code {
            // code 字段可能是数字或字符串（与 hike 的 status 同类现象），两种都要兼容
            let code = ret.get("code").and_then(parse_status_i64).unwrap_or(-1);
            if code != ok {
                return match code {
                    -12 => Err(ZhsError::Captcha),
                    // -8：服务器记录的进度领先于本次上报（"学习总时长下降了"）。
                    // 单独分类，让 runner 能重新拉取服务器进度对齐，而不是傻傻重试。
                    -8 => Err(ZhsError::ProgressWentBackwards),
                    _ => Err(ZhsError::msg(format!(
                        "code: {code} msg: {}",
                        ret.get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("（无消息）")
                    ))),
                };
            }
        }
        Ok(ret)
    }

    /// hike API（对应 `hikeQuery`）：附 `_` 时间戳；`sig` 时对所有参数做 MD5 签名。
    pub async fn hike_query(
        &self,
        url: &str,
        params: &Value,
        sig: bool,
        ok_code: Option<i64>,
        extra_headers: &[(&str, &str)],
    ) -> Result<Value> {
        let mut obj = params.clone();
        obj["_"] = json!(now_ms());
        let mut pairs = value_to_pairs(&obj);
        if sig {
            // 签名字段顺序固定，与 sign.py 一致；所有值先转字符串
            let s = |k: &str| {
                pairs
                    .iter()
                    .find(|(k2, _)| k2 == k)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            };
            let signature = crypto::sign_study_record(
                &s("uuid"),
                &s("courseId"),
                &s("fileId"),
                &s("studyTotalTime"),
                &s("startDate"),
                &s("endDate"),
                &s("endWatchTime"),
                &s("startWatchTime"),
            );
            pairs.push(("signature".to_string(), signature));
        }
        let ret = self
            .request(Method::GET, url, extra_headers, Some(&pairs), None)
            .await?;
        if json_is_auth_error(&ret) {
            return Err(ZhsError::NotLoggedIn);
        }
        if let Some(ok) = ok_code {
            // hike 接口正常返回 {"status":200,...}，业务错误可能返回
            // {"code":500,"message":...}（无 status 字段）——两种都要展示真实原因
            // 注意 status 可能是字符串（实测 queryResourceMenuTree 返回 "status":"200"）
            let status_field = ret.get("status").and_then(parse_status_i64);
            let code_field = ret.get("code").and_then(parse_status_i64);
            let msg = ret
                .get("message")
                .or_else(|| ret.get("msg")) // 两种字段名都见过
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string();
            let failed = match (status_field, code_field) {
                (Some(s), _) => s != ok,
                (None, Some(c)) => c != 200, // 业务错误响应
                (None, None) => true,        // 响应里没有任何状态字段
            };
            if failed {
                let detail = if msg.is_empty() {
                    serde_json::to_string(&ret).unwrap_or_default()
                } else {
                    msg
                };
                let shown = status_field.or(code_field).unwrap_or(-1);
                return Err(ZhsError::msg(format!("{shown} {detail}")));
            }
        }
        Ok(ret)
    }

    /// AI 智慧课程接口（kg-ai-run 域）：AI_KEY 加密 secretStr + JSON body。
    /// 认证与主会话相同（zhihuishu 父域 cookie）。POST 不重试（含进度上报）。
    pub async fn ai_query(
        &self,
        url: &str,
        payload: &Value,
        ok_code: Option<i64>,
    ) -> Result<Value> {
        let ts = now_ms() / 1000 * 1000;
        let mut p = payload.clone();
        p["dateFormate"] = json!(ts);
        let secret = crypto::aes_encrypt(crypto::AI_KEY, &p.to_string());
        let body = json!({ "secretStr": secret, "dateFormate": ts });
        let resp = self.client.post(url).json(&body).send().await?;
        ensure_session_status(resp.status())?;
        let resp = resp.error_for_status()?;
        let text = resp.text().await?;
        let trimmed = text.trim_start();
        if trimmed.starts_with('<') {
            return Err(ZhsError::NotLoggedIn);
        }
        let ret: Value = serde_json::from_str(&text)
            .map_err(|e| ZhsError::msg(format!("AI 接口响应解析失败: {e}")))?;
        if json_is_auth_error(&ret) {
            return Err(ZhsError::NotLoggedIn);
        }
        if let Some(ok) = ok_code {
            let code = ret.get("code").and_then(parse_status_i64).unwrap_or(-1);
            if code != ok {
                return match code {
                    -12 => Err(ZhsError::Captcha),
                    -8 => Err(ZhsError::ProgressWentBackwards),
                    _ => Err(ZhsError::msg(format!(
                        "code: {code} msg: {}",
                        ret.get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("（无消息）")
                    ))),
                };
            }
        }
        Ok(ret)
    }

    /// AI 智慧课程课程列表（flipped/home-course-list）：
    /// GET + secretStr（AI_KEY 加密 {"curTime": ISO时间}）+ date 毫秒，主 cookie 认证。
    pub async fn ai_course_list(&self) -> Result<Value> {
        let payload = json!({
            "curTime": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        });
        let secret = crypto::aes_encrypt(crypto::AI_KEY, &payload.to_string());
        let url = format!(
            "https://kg-ai-run.zhihuishu.com/run/gateway/t/flipped/home-course-list?secretStr={}&date={}",
            encode_uri_component(&secret),
            now_ms()
        );
        let resp = self.client.get(&url).send().await?;
        ensure_session_status(resp.status())?;
        let resp = resp.error_for_status()?;
        let text = resp.text().await?;
        let trimmed = text.trim_start();
        if trimmed.starts_with('<') {
            return Err(ZhsError::NotLoggedIn);
        }
        let ret: Value = serde_json::from_str(&text)
            .map_err(|e| ZhsError::msg(format!("AI 课列表解析失败: {e}")))?;
        if json_is_auth_error(&ret) {
            return Err(ZhsError::NotLoggedIn);
        }
        Ok(ret)
    }

    /// 获取文本响应（用于 JSONP 等）。extra_headers 原样附加（对齐原版 watchVideo 带 session headers）。
    pub async fn get_text(
        &self,
        url: &str,
        query: &[(String, String)],
        extra_headers: &[(&str, &str)],
    ) -> Result<String> {
        let resp = self
            .client
            .get(url)
            .query(query)
            .headers(parse_extra_headers(extra_headers))
            .send()
            .await?
            .error_for_status()?;
        Ok(resp.text().await?)
    }

    /// 只读响应前 max_bytes 字节（伪装观看视频流用，避免完整下载几十 MB）。
    /// 不解析内容、不重试——纯粹模拟"浏览器开始加载视频"。
    pub async fn get_text_prefix(
        &self,
        url: &str,
        max_bytes: usize,
        extra_headers: &[(&str, &str)],
    ) -> Result<()> {
        let mut resp = self
            .client
            .get(url)
            .headers(parse_extra_headers(extra_headers))
            .send()
            .await?
            .error_for_status()?;
        let mut total = 0usize;
        while total < max_bytes {
            match resp.chunk().await? {
                Some(c) => total += c.len(),
                None => break,
            }
        }
        Ok(())
    }
}

/// 重试次数决策（纯函数，便于单测锁定风控行为）。
/// POST 等非幂等方法一律 0 次——重复上报进度 = 账号级 -12。
fn max_retries_for(retryable: bool, e: &ZhsError) -> u32 {
    if !retryable {
        return 0;
    }
    match e {
        ZhsError::Http(h)
            if h.is_connect()
                || h.is_timeout()
                || h.status().is_some_and(|s| s.as_u16() >= 500) =>
        {
            3
        }
        _ => 0,
    }
}

/// 把 (&str,&str) 头列表转为 HeaderMap（非法项忽略）。
fn parse_extra_headers(headers: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(k), Ok(v)) = (
            reqwest::header::HeaderName::from_bytes(k.as_bytes()),
            reqwest::header::HeaderValue::from_str(v),
        ) {
            map.insert(k, v);
        }
    }
    map
}

/// HTTP 401/403 表示"这个会话不再被认可"——登录过期 / 被踢下线 / cookie 失效。
/// 统一转成 NotLoggedIn，让上层能明确提示用户重新登录，而不是报成网络错误。
fn ensure_session_status(status: reqwest::StatusCode) -> Result<()> {
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(ZhsError::NotLoggedIn);
    }
    Ok(())
}

/// 业务码层面的未登录（HTTP 200 + code/status 401/403，部分网关这样返回）。
fn json_is_auth_error(v: &Value) -> bool {
    let code = v
        .get("code")
        .or_else(|| v.get("status"))
        .and_then(parse_status_i64);
    matches!(code, Some(401) | Some(403))
}

/// 兼容数字与字符串两种状态的 status 解码（服务器两种都返回过）。
fn parse_status_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// 将 JSON 对象压平为 (key, value) 字符串对（值按 Python str() 语义字符串化）。
pub fn value_to_pairs(v: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Value::Object(map) = v {
        for (k, val) in map {
            out.push((k.clone(), json_value_to_string(val)));
        }
    }
    out
}

fn json_value_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => {
            if *b {
                "True".into() // 与 Python str(True) 保持一致
            } else {
                "False".into()
            }
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// 学习进度 ev 编码（zhidao V2 上报用）。
pub fn ev_encode(items: &[String]) -> String {
    crypto::get_ev(items, EV_KEY)
}

/// Base64 编码（标准字母表，带 padding），对应 Python `b64encode`。
pub fn b64_encode(data: &str) -> String {
    B64.encode(data.as_bytes())
}

/// 对应网页版登录 Encrypt()：btoa(encodeURI(word))。
/// 先按 JS encode_uri_component 规则转义，再标准 Base64。
pub fn b64_encode_uri(data: &str) -> String {
    b64_encode(&encode_uri_component(data))
}

/// JS encode_uri_component 的 Rust 等价实现。
/// 不转义字符：A-Z a-z 0-9 - _ . ! ~ * ' ( )
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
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
            | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// 简易百分号解码（处理 %XX 与 '+'）。
pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = &s[i + 1..i + 3];
                if let Ok(b) = u8::from_str_radix(hex, 16) {
                    out.push(b);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 【风控回归锁】POST 等非幂等方法绝不重试：进度上报是 POST，
    /// 重试会重复上报同一段进度 → 账号级 -12 限制。
    #[test]
    fn test_post_never_retries() {
        let fake_http_err = ZhsError::msg("connection reset");
        assert_eq!(max_retries_for(false, &fake_http_err), 0);
        assert_eq!(max_retries_for(false, &ZhsError::Captcha), 0);
    }

    /// 【登录失效识别】401/403 必须映射为 NotLoggedIn（不是网络错误），
    /// 否则前端只能显示"请求失败"，用户不知道要去重新登录。
    #[test]
    fn test_auth_status_mapping() {
        assert!(matches!(
            ensure_session_status(reqwest::StatusCode::UNAUTHORIZED),
            Err(ZhsError::NotLoggedIn)
        ));
        assert!(matches!(
            ensure_session_status(reqwest::StatusCode::FORBIDDEN),
            Err(ZhsError::NotLoggedIn)
        ));
        assert!(ensure_session_status(reqwest::StatusCode::OK).is_ok());
    }

    /// 有的网关 HTTP 返 200，把未登录放在业务码里。
    #[test]
    fn test_json_auth_code() {
        assert!(json_is_auth_error(
            &json!({"code": 401, "message": "Forbidden"})
        ));
        assert!(json_is_auth_error(&json!({"status": "403"})));
        assert!(!json_is_auth_error(&json!({"code": 200})));
        assert!(!json_is_auth_error(&json!({"result": {}})));
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(
            percent_decode("%7B%22uuid%22%3A%22123%22%7D"),
            r#"{"uuid":"123"}"#
        );
        assert_eq!(percent_decode("a+b"), "a b");
        assert_eq!(percent_decode("plain"), "plain");
    }

    #[test]
    fn test_value_to_pairs() {
        let v = json!({"a": "x", "b": 1, "c": true});
        let pairs = value_to_pairs(&v);
        assert!(pairs.contains(&("a".into(), "x".into())));
        assert!(pairs.contains(&("b".into(), "1".into())));
        assert!(pairs.contains(&("c".into(), "True".into())));
    }

    /// 【实机校验】会话在服务器侧失效时必须被识别成 NotLoggedIn（而不是网络错误）。
    /// 用本机真实 cookies 复制一份、把登录凭证换成垃圾值，然后打真实接口：
    /// `cargo test --lib -- --ignored live_stale_session --nocapture`
    #[test]
    #[ignore]
    fn live_stale_session_detected() {
        let path = "C:/Users/Declan He/AppData/Roaming/com.declanhe.fuckzhihuishupro/cookies.json";
        let raw = std::fs::read_to_string(path).expect("本机没有 cookies.json");
        let list: Vec<super::super::cookies::StoredCookie> =
            serde_json::from_str(&raw).expect("cookies.json 解析失败");
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            // 1) 真实 cookies：应当能拿到列表（含空列表）
            let valid = ZhsSession::new().unwrap();
            valid
                .import_cookies(serde_json::to_value(&list).unwrap())
                .unwrap();
            println!(
                "valid session -> {:?}",
                crate::zhidao::get_zhidao_list(&valid)
                    .await
                    .map(|v| v.len())
            );

            // 2) 把 CASLOGC/jt-cas/CASTGC 换成垃圾值 = 服务器侧登录已失效
            let stale: Vec<_> = list
                .into_iter()
                .map(|mut c| {
                    match c.name.as_str() {
                        "CASLOGC" => c.value = "%7B%22uuid%22%3A%22deadbeef%22%7D".into(),
                        "jt-cas" | "CASTGC" => c.value = "garbage".into(),
                        _ => {}
                    }
                    c
                })
                .collect();
            let expired = ZhsSession::new().unwrap();
            expired
                .import_cookies(serde_json::to_value(&stale).unwrap())
                .unwrap();
            let r = crate::zhidao::get_zhidao_list(&expired).await;
            println!("stale session -> {r:?}");
            assert!(
                matches!(r, Err(ZhsError::NotLoggedIn)),
                "过期会话必须识别为 NotLoggedIn，实际: {r:?}"
            );
        });
    }
}
