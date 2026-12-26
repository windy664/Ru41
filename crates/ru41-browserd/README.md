# ru41-browserd

Ru41 共享无头浏览器守护进程（**纯 Rust + CDP**）。2026-12-26 起替代
`browserless/chromium`（Node）容器 —— 空载常驻从 ~225MB（Node 213MB + Xvfb）
降到 ~10MB，chromium 只在有用时拉起、空闲自动回收；浏览器只剩一份（复用
sidecar 镜像里 playwright 的 `chromium-1248`）。

## 接口（与 browserless 兼容）

| 端点 | 说明 |
|---|---|
| `POST /content` `{"url","gotoOptions":{"waitUntil","timeout"}}` | 渲染后整页 HTML |
| `GET /content?url=&waitUntil=&timeout=` | 同上（query 版） |
| `POST /screenshot` `{"url","options":{"type":"jpeg\|png","quality":80,"fullPage":true}}` | 截图，返回 `image/*` |
| `GET /screenshot?url=&type=&quality=&fullPage=true` | 同上（query 版） |
| `GET /chromium`（WebSocket） | 浏览器级 CDP 代理；`?headed=1` 用 headed 实例 |
| `GET /json/version` / `GET /json/list` | DevTools HTTP 透传（`?headed=1` 选实例），给 Playwright/CDP 客户端做 target 发现 |
| `GET /health` / `GET /pressure` | `{"ok":true,"headless":bool,"headed":bool,"active":n}` |

### 两套实例（2026-12-26 起）

- **headless**：`/content`、`/screenshot` 用；`--headless=new`。
- **headed**：CDP 自动化用（`/chromium?headed=1`、`/json/*?headed=1`），
  容器内自起 `Xvfb`，Chromium 不加 `--headless` —— sidecar 的 Playwright
  刷课/采集保持原来的 headed 行为，但浏览器进程由这里（Rust）统一管理。
- sidecar 不再自带 chromium/Xvfb：`RU41_BROWSER_CDP_URL=ws://ru41-browser:3000/chromium?headed=1`
  时，`scripts/ru41_run.py` 把 Autovisor 的 `create_browser_session` 替换成
  `connect_over_cdp`（每次独立 context，关会话只关 context）。

- `waitUntil`：`load`（默认）/ `domcontentloaded` / `networkidle0` / `networkidle2`
  （`networkidle` 按 `networkidle0` 处理；超时不报错，返回当前页面并打日志）
- 每个 HTTP 渲染请求用独立 incognito browser context（cookie 互不污染），结束即
  `disposeBrowserContext`；并发上限用信号量。
- 代理：读 `HTTP_PROXY`/`HTTPS_PROXY`/`NO_PROXY`（大小写都认），转成 Chromium 的
  `--proxy-server` / `--proxy-bypass-list`。

## 环境变量

| 变量 | 默认 | 说明 |
|---|---|---|
| `RU41_BROWSER_LISTEN` | `0.0.0.0:3000` | 监听地址 |
| `CHROME` | `/usr/local/bin/zhihuishu-chromium` → `chromium` | chromium 可执行文件 |
| `RU41_BROWSER_CDP_PORT` | `9222` | chromium `--remote-debugging-port`（只听 127.0.0.1） |
| `RU41_BROWSER_IDLE_SECS` | `120` | 无活动这么久后回收 chromium（`0` = 不回收） |
| `RU41_BROWSER_MAX_CONCURRENT` | `4` | HTTP 渲染并发上限 |
| `RU41_BROWSER_WIDTH` / `HEIGHT` | `1280` / `800` | 视口 |
| `RU41_BROWSER_PROFILE_ROOT` | `/tmp` | 临时 profile 根目录（退出/启动时清理 `ru41-browserd-profile-*`） |
| `RU41_BROWSER_XVFB` / `RU41_BROWSER_DISPLAY` | `Xvfb` / `:99` | headed 实例的虚拟显示 |
| `RU41_BROWSER_HOST_RESOLVER` | 空 | 透传 `--host-resolver-rules`（学校域名等） |

## 构建（musl 静态，容器是 jammy/glibc 2.35）

```bash
docker run --rm -v "$PWD/../..:/repo" -w /repo/crates/ru41-browserd rust:1.98-trixie bash -c '
  apt-get update -qq && apt-get install -y -qq musl-tools &&
  rustup target add x86_64-unknown-linux-musl &&
  cargo test && cargo build --release --target x86_64-unknown-linux-musl'
```

产物 `target/x86_64-unknown-linux-musl/release/ru41-browserd`，放宿主
`~/ru41-mimo-smoke/browserd/ru41-browserd`（容器挂 `/browser:ro`）。

## 部署 / 回滚

容器用 `zhihuishu-sidecar:local` 镜像（自带 chromium）、
`--entrypoint /browser/ru41-browserd --user 1000:1000`、网络 `ru41-net`（别名
`ru41-browser`，这就是为何各容器仍访问 `http://ru41-browser:3000`）。

- 2026-12-26 上线后确认稳定，旧 `browserless/chromium` 容器/镜像已删（磁盘回收 ~4GB）。
- 回退需要重新拉 `browserless/chromium:latest`，旧 compose 配置见
  `git show 7fe12de^:deploy/compose.yaml`（`browser` 服务，网络别名、代理环境变量照抄即可）。

## 坑（实测）

- Chromium `/json/*` 里的 `webSocketDebuggerUrl` 是拿请求的 `Host` 头拼的 ⇒ 本地 HTTP
  客户端必须发 `Host: 127.0.0.1:<port>`，否则拿到没端口的 `ws://127.0.0.1/devtools/...`。
- Chromium DevTools HTTP 即使带 `Connection: close` 也不一定主动断连 ⇒ 按
  `Content-Length` 判读完，别 `read_to_end`（否则卡到外层超时）。
- 浏览器级命令是每条命令一个短 WebSocket ⇒ `Target.createBrowserContext` 千万别带
  `disposeOnDetach: true`，否则连接一断上下文就被销毁，`createTarget` 报找不到上下文。
- 退出/回收必须**杀整个进程组**（拉起时 `process_group(0)`）+ `wait` + 删 profile；
  `SIGTERM` 优雅清理，启动时兜底清掉上次强杀遗留的 profile。
