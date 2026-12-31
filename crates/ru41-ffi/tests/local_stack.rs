//! C1 验收：进程内本地栈 = 前端「不连服务器」也能拿到完整 API。
//!
//! 只走公开 C ABI（与 Dart 侧同一入口），证明三件事：
//! 1. `local.start` 在随机端口起 HTTP，令牌可鉴权、无令牌 401；
//! 2. 它和 FFI 句柄共享同一份 SQLite —— FFI 写入的待办 HTTP 立刻读得到；
//! 3. `local.stop` 真的把端口收掉（连接失败），重复 start 幂等。

use std::ffi::{CStr, CString};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use ru41_ffi::{ru41_call, ru41_close, ru41_engine_run_once, ru41_free_string, ru41_open};
use serde_json::{Value, json};

struct Handle(*mut ru41_ffi::Ru41Handle);

impl Handle {
    fn open(config: Value) -> Self {
        let text = CString::new(config.to_string()).unwrap();
        let mut handle = std::ptr::null_mut();
        let rc = unsafe { ru41_open(text.as_ptr(), &mut handle) };
        assert_eq!(rc, 0, "ru41_open failed");
        assert!(!handle.is_null());
        Self(handle)
    }

    /// 平台后台入口：同步跑一轮引擎（不走 10 秒看门狗）。
    fn run_engine_once(&self, request: Value) -> Value {
        let request = CString::new(request.to_string()).unwrap();
        let mut out: *mut std::ffi::c_char = std::ptr::null_mut();
        let rc = unsafe { ru41_engine_run_once(self.0, request.as_ptr(), &mut out) };
        assert!(!out.is_null(), "run_once returned no body");
        let text = unsafe { CStr::from_ptr(out) }.to_str().unwrap().to_owned();
        unsafe { ru41_free_string(out) };
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(rc, 0, "run_once failed: {value}");
        value
    }

    fn call(&self, method: &str, params: Value) -> Value {
        let request =
            CString::new(json!({ "method": method, "params": params }).to_string()).unwrap();
        let mut out: *mut std::ffi::c_char = std::ptr::null_mut();
        let rc = unsafe { ru41_call(self.0, request.as_ptr(), &mut out) };
        assert!(!out.is_null(), "{method} returned no body");
        let text = unsafe { CStr::from_ptr(out) }.to_str().unwrap().to_owned();
        unsafe { ru41_free_string(out) };
        let value: Value = serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("{method} returned non-JSON ({error}): {text}"));
        assert_eq!(rc, 0, "{method} failed: {value}");
        value
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { ru41_close(self.0) };
    }
}

/// 手动发一个最小 HTTP 请求（测试不引入额外 HTTP 客户端依赖）。
fn http_get(addr: SocketAddr, path: &str, token: Option<&str>) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let auth = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("HTTP status line");
    (status, text)
}

#[test]
fn local_stack_serves_the_full_api_on_loopback() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("state.db");
    let handle = Handle::open(json!({ "db_path": db, "default_backend": "goose" }));

    // 1) FFI 写一条待办（与本地栈同一份 SQLite），并把提醒时间设成「已到点」。
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let created = handle.call(
        "todos.create",
        json!({
            "title": "本地栈验证",
            "due_at": now + 3600,
            "remind_at": now - 60,
        }),
    );
    assert!(created["id"].is_string(), "todos.create: {created}");

    // 2) 起本地栈：只跑内建 todo-remind，跑一轮就退出（once）。
    let stack = handle.call(
        "local.start",
        json!({ "engine": true, "jobs": ["todo-remind"], "once": true }),
    );
    assert_eq!(stack["running"], true, "local.start: {stack}");
    let port = stack["port"].as_u64().unwrap() as u16;
    let token = stack["token"].as_str().unwrap().to_owned();
    let base_url = stack["base_url"].as_str().unwrap().to_owned();
    assert!(port > 0, "内核应分配端口: {stack}");
    assert!(!token.is_empty(), "令牌必须回写: {stack}");
    assert!(base_url.ends_with(&port.to_string()), "{base_url}");
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

    // 3) 无令牌 401，带令牌 200 且能看到 FFI 刚写的待办。
    let (status, _) = http_get(addr, "/api/v1/todos?view=all&limit=10", None);
    assert_eq!(status, 401, "未认证必须拒绝");
    let (status, body) = http_get(addr, "/api/v1/todos?view=all&limit=10", Some(&token));
    assert_eq!(status, 200, "GET /todos: {body}");
    assert!(
        body.contains("本地栈验证"),
        "HTTP 应读到 FFI 写入的待办: {body}"
    );

    // 4) 聊天/消息/办事的装配面：/api/v1/status 必须可用（前端 primeStatus）。
    let (status, body) = http_get(addr, "/api/v1/status", Some(&token));
    assert_eq!(status, 200, "GET /status: {body}");
    assert!(body.contains("default_backend"), "{body}");

    // 4.5) C3：到点提醒必须落到本机通知（客户端没有 QQ/TG 网关）。
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut notifications: Vec<Value> = Vec::new();
    while std::time::Instant::now() < deadline {
        let (status, body) = http_get(addr, "/api/v1/notifications?limit=20", Some(&token));
        assert_eq!(status, 200, "GET /notifications: {body}");
        notifications = serde_json::from_str(body.split("\r\n\r\n").nth(1).unwrap_or("[]").trim())
            .unwrap_or_default();
        if !notifications.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        !notifications.is_empty(),
        "todo-remind 应该写一条本机通知（HTTP 面）"
    );
    let text = notifications[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("本地栈验证"), "通知正文: {text}");
    let via_ffi = handle.call("notifications.list", json!({}));
    assert_eq!(via_ffi.as_array().unwrap().len(), notifications.len());

    // 4.6) 平台后台的输入：HTTP 也要能看到调度账本（不只有 FFI 有 engine.status）。
    let (status, body) = http_get(addr, "/api/v1/engine/status", Some(&token));
    assert_eq!(status, 200, "GET /engine/status: {body}");
    assert!(body.contains("due_in_secs"), "{body}");
    assert!(body.contains("todo-remind"), "{body}");

    // 4.7) 平台后台入口：同步跑一轮引擎（不依赖 HTTP 端口，后台可用）。
    // min_gap_secs=0：这一段专门验证 run_once 能执行；守卫行为由 engine 单测覆盖。
    let report = handle.run_engine_once(json!({
        "jobs": ["todo-remind"],
        "timeout_secs": 30,
        "min_gap_secs": 0,
    }));
    let job = &report["jobs"][0];
    assert_eq!(job["name"], "todo-remind", "{report}");
    assert!(job["runs"].as_u64().unwrap_or(0) >= 1, "{report}");
    assert!(report["next_due_in_secs"].is_number(), "{report}");

    // 5) 幂等：重复 start 返回同一个端口，不重复监听。
    let again = handle.call("local.start", json!({}));
    assert_eq!(again["port"].as_u64().unwrap() as u16, port);
    assert_eq!(again["token"].as_str().unwrap(), token);

    // 6) 引擎账本视图（平台后台调度器按 due_in_secs 唤醒）。
    let rows = handle.call("engine.status", json!({}));
    assert!(rows.is_array(), "engine.status 应返回数组: {rows}");
    assert!(
        rows.as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "todo-remind"),
        "内建 todo-remind 必须出现在账本里: {rows}"
    );

    // 7) 停掉后端口必须不再接受连接。
    let stopped = handle.call("local.stop", json!({}));
    assert_eq!(stopped["stopped"], true, "local.stop: {stopped}");
    assert_eq!(
        handle.call("local.status", json!({})),
        json!({ "running": false })
    );
    let refused = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_err();
    assert!(refused, "stop 之后仍然能连上 {addr}");
}
