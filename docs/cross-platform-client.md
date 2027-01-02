---
type: research-decision
status: draft
updated: 2026-12-26
tags: [Ru41, client, cross-platform, serverless, windows, ios, android, architecture]
---

# 去服务器化的跨平台校园助手：技术路线

> 目标：**运行时不需要任何自建服务器 / 容器**。用户装一个 App，数据、调度、
> 抓取、提醒都在本机完成；可选调用用户自己配置的 LLM / ASR API（BYOK）。
> 平台：Windows / macOS / Linux / iOS / Android。
>
> 本文只谈技术可行性、改造项与工作量；不含产品取舍判断。

## 1. 运行时形态

```
Flutter UI（五端同一套）
        │ 同进程 FFI（C ABI + JSON，现成 crates/ru41-ffi）
┌───────▼──────────────────────────────────────────────┐
│ ru41-client（Rust 静态库，编进 App）                   │
│  domain / ports / app / adapters / runtime             │
│  SQLite（bundled, WAL） + 调度器 + 抓取 + 通知          │
│  静态编入的插件（rlib，不 dlopen）                       │
└───────┬───────────────┬───────────────┬───────────────┘
        │               │               │
   OS 凭据库        平台能力（FFI/通道）   可选出网
   Keychain/DPAPI   通知/后台/WebView     学校接口 / LLM / ASR
```

- **没有 daemon、没有本地 HTTP 常驻、没有 Docker、没有 Node**。
- 需要后台时用平台机制（见 §5.5），桌面端可托盘常驻。
- 唯一「服务端」是学校自己的系统与用户自选的 LLM/ASR API；我们不运行任何后端。

## 2. 服务器职责 → 设备职责映射

| 现在（服务器） | 单机客户端替代 | 技术手段 |
|---|---|---|
| `serve`（HTTP API） | 不需要；Flutter 走 FFI | 桌面保留可选 debug HTTP |
| `worker`（任务执行） | App 内任务执行器 | 同进程 tokio runtime + SQLite 队列 |
| `schedule run <job>`（每容器一个循环） | App 内调度器 | `next_due()` + 平台后台唤醒（引擎已落地，见 `docs/process-model.md`） |
| pi / codex（Node CLI agent） | **原生 Rust agent** 或单轮 AI 总结 | `AgentBackend` 新实现，LLM HTTP + 工具循环 |
| ru41-browser（browserless Node） | 平台 WebView（移动）/ 可选内嵌 chromium（桌面） | `BrowserPort` 抽象 |
| sidecar 刷课（Python+Playwright） | App 内 WebView 自动化引擎 | 需重写（见 §4-D） |
| pace-forge 控制台（校园跑） | App 内直连学校接口 | 需重写外部服务逻辑（见 §4-D） |
| 外部 CLI：git/ffmpeg/pandoc/soffice/python/yt-dlp | Rust 替代或平台 API | 见 §5.4 |
| 环境变量凭据 | OS 凭据库 | keyring 五平台 |
| 主动推送（QQ/TG 机器人） | 本地通知 + 打开时刷新 | 不需要消息网关 |
| Postgres | SQLite | 客户端只留 SQLite |
| 插件 `.so` 热更 | 编译期静态插件包 | rlib + `register_static` |
| polymas 网关 / 笔记同步 | 删除或改成可选纯 HTTP 实现 | 不依赖子进程 |

## 3. 现有插件的可移植性分级（按实现依赖，不按业务）

| 级别 | 判定 | 插件 |
|---|---|---|
| **A. 纯 HTTP，可直接编进 App** | 只用 reqwest/HTTP + SQLite | jwxt、ecard、library、events、programs、projects、research、planner、jobs、papers、rss、competitions（除讯飞）、compshare、teachermate、notices、chaoxing、zhihuishu、homework、tingwu |
| **B. 需要页面 JS** | 要真浏览器渲染 | competitions/xfyun、zhihuishu 冷启动、可能的部分签到/作业页 |
| **C. 依赖外部二进制** | 当前 `Command::new` | obsidian（git）、lecture（ffmpeg + 本地 ASR 兜底）、youtube（yt-dlp）、zhihuishu 附件（pandoc/soffice/python） |
| **D. 依赖外部服务** | 现有实现就是另一个服务 | course-brush（`ru41-sidecar`）、campusrun（`pace-forge` 控制台） |
| **E. 服务端专属** | 与单机无关 | QQ/Telegram 网关、polymas 网关、notes 同步通道 |

A 类可以直接进客户端；B/C/D 是本节要解决的技术改造；E 不在客户端构建里。

## 4. 关键技术改造

### 4.1 核心库化：`ru41` 作为静态库使用（P0）

- 现状：根 crate 同时是服务端（features `http`/`postgres`）与库；
  `crates/ru41-ffi` 已经用 `ru41 = { default-features = false }` 证明可裁剪。
- 做法：
  - 客户端构建用 `default-features = false`；`axum`/`postgres` 不参与。
  - ✅ 已落地（2026-12-28）：`crates/ru41-client` 单进程静态客户端。
    依赖 `ru41(default-features = false)` + 3 个插件 rlib（obsidian/jobs/events），
    用 `plugins::register_static` 注册、`runtime::engine::run` 起调度；
    `crates/ru41-client/smoke.sh` 在无 Docker / 无 `.so` / 无端口的临时目录里
    跑通两个真实插件 job（写 vault + git 提交 + SQLite 账本）。
    各静态化插件的 `ru41` 依赖已改 `default-features = false`。
  - 插件静态注册：新增 `plugins::register_static(&[&'static ModuleDef])`，
    各插件 crate 已是 `cdylib + rlib`，`DEF` 是普通静态。
    ✅ 已落地（2026-12-28）：`register_static` + `external_defs()` 合并静态/动态，
    回归在 `tests/plugins_static.rs`（不 dlopen 也能进调度注册表、重复注册幂等）。
    ✅ 已验证：`plugins/jobs` 把依赖改成 `default-features = false` 后
    `cargo check --offline` 通过（22s，无业务改动）。
  - 调度循环：引擎已落地（`ru41 engine run` + `JobLedger`，见 `docs/process-model.md`），
    `ru41-client` 直接复用 `runtime::engine::run` 即可。
  - 插件依赖统一改为 `default-features = false`（grep 确认插件不引用
    `ru41::ingress::http` / `ru41::api`，只用到 `ingress::schedule`）。
- 估：3–5 天（含把一个插件静态编进示例客户端）。

### 4.2 Agent：原生 Rust 运行时（P1，替代 pi/codex）

现状：agent 是外部 Node CLI（`src/adapters/agent/pi/rpc.rs`、`codex/exec.rs`），
单机分发不可行（体积/后台/权限）。`AgentBackend` 契约已存在
（`docs/agent-backends.md`），新增实现即可：

1. **Provider 层**：OpenAI 兼容 / Anthropic Messages，BYOK；流式可选。
2. **工具循环**：模型 → tool_calls → 宿主执行 → 回填 → 继续。
   工具只暴露「App 能负责的」：
   - 读 App 数据（待办/日程/课表/作业/历史记录）；
   - HTTP GET（白名单/超时/大小限制）；
   - WebView 打开/取文本/截图/点击/填表（见 4.3）；
   - 写提醒/待办/日程（走同一应用服务，带审批开关）；
   - 不开放 shell / 任意文件系统。
3. **会话**：SQLite 表存 messages 与 tool 结果；上下文裁剪；
4. **回退**：无 API key 时功能降级为规则/本地摘要，不阻塞主流程。

分两档落地：
- **A（1 周）**：单轮「AI 总结/分类」——把页面/作业文本直接发给 LLM，无工具；
- **B（4–8 周）**：完整工具循环 + 会话 + 审批 + 预算。

### 4.3 浏览器与页面自动化：`BrowserPort`（P1）

- 抽象：`open(url) / wait / eval(js) / click / type / html / screenshot / cookies`。
- 实现：
  - **iOS**：`WKWebView` + `evaluateJavaScript`（必须主线程，配消息桥）；
  - **Android**：`WebView` + `addJavascriptInterface` / `evaluateJavascript`；
  - **桌面**：可选内嵌 chromium（复用 `crates/ru41-browserd` 的 CDP 逻辑，
    作为子进程或同进程 hub），或同样用系统 WebView（WebView2 / WebKitGTK / WKWebView）。
- 现有 B 类功能（讯飞赛事页、智慧树冷启动登录）通过它落地；
  登录页 JS/CAS 算术验证码沿用 `plugins/zhihuishu/src/sso.rs` 的 Rust 逻辑，
  只在「必须让页面 JS 跑」的步骤用 WebView。
- Cookie 同步：WebView cookie ↔ Rust jar（平台 API 导入导出）。
- 估：3–6 周（平台差异主要在 iOS 线程模型与 Android 回调桥）。

### 4.4 外部二进制替换（P1，按插件拆）

| 现状 | 替换 | 难度 |
|---|---|---|
| `git`×6（`src/adapters/vault.rs`） | `gitoxide`/`git2` 纯 Rust；或桌面保留 git、移动端禁用同步 | 中 |
| `ffmpeg`（lecture 切片/转码） | ✅ `crates/audio-slice`（symphonia 解码 + 重采样 → 16k 单声道 WAV）已实现并回退；AMR/SILK 仍需 ffmpeg | 中 |
| 本地 ASR 兜底 | 已有云端路径：OpenAI 兼容 `/audio/transcriptions`（`plugins/lecture/src/config.rs`），BYOK 直接用 | 低 |
| `yt-dlp`（youtube 列表/字幕） | ✅ `plugins/youtube/src/http.rs`（频道 RSS + player response + timedtext）已实现并回退；数据中心 IP 的字幕风控仍可能回退 yt-dlp | 中 |
| `pandoc`/`soffice`/`python-openpyxl`（zhihuishu 附件转 md） | ✅ `crates/ooxml-text`（`zip` + `quick-xml`）已实现并可回退；渲染交 UI | 中 |
| `tingwu` 子进程（插件间通道） | 插件改为同进程 trait 调用（静态链接后不再有 cdylib 隔离） | 低 |

### 4.5 调度与后台（P0/P1）

- 已落地（2026-12-28，分支 `exp/dedocker-engine`）：单进程引擎
  `ru41 engine run` 与落库相位 `JobClock::due` / `JobLedger`，
  详见 `docs/process-model.md`。下面是要接着做的平台侧部分。
- 把 `run_periodic`（`src/ingress/schedule.rs`）抽象为：
  - `JobSchedule { next_due(last_run, now) }`
  - 引擎循环：桌面常驻；移动端导出 `next_due` 给平台调度器。
- 平台实现：
  - **Windows/macOS/Linux**：进程内循环 + 托盘 + 开机自启；窗口关闭不退出。
  - **Android**：`WorkManager`（≥15min）+ `AlarmManager` 精确闹钟（用户授权）+
    可选前台服务；`BOOT_COMPLETED` 后重排。
  - **iOS**：`BGAppRefreshTask`/`BGProcessingTask` 做机会式刷新；
    **已知截止时间的提醒提前排成 `UNNotificationRequest`**，不依赖后台执行。
- 兜底：App 每次前台恢复先补跑过期 job（`last_run` 存在 SQLite）。
- 估：2–3 周（含两端平台代码）。

### 4.6 通知与凭据（P0）

- 通知：本地通知（五端）；无自建推送（APNs/FCM 需要后端，技术上可选择
  「不使用」或后续接入用户自己的推送渠道）。
- 凭据：`keyring-core` + 平台 store（Credential Manager / Keychain /
  Secret Service / Linux 内核 keyutils 兜底）；环境变量保留为覆盖。
  ✅ 已在 `crates/ru41-client` 落地：`credentials set/check/delete/status`，
  `--credential NAME` 启动时注入环境（插件不改代码）；值只从 stdin 写入。
- 剩余：移动端 Keystore 适配与「首次登录 UI 输入」。
- 估：桌面部分已完成；移动端 2–3 天。

### 4.7 存储与数据（P0）

- SQLite bundled + WAL（`rusqlite` 已 bundled，五端可编）；单写者串行；
  启动迁移；备份=导出加密文件（用户自选目录/iCloud/OneDrive）。
- ✅ 客户端路径已走 `dirs`（XDG / Application Support / AppData），
  `$RU41_HOME` 仍可用于裸机部署；`--print-paths` 可核对。
- 可选 SQLCipher 加密（移动端沙箱 + 系统加密已足够时可后置）。
- 估：3 天（迁移与备份）。

### 4.8 打包与构建（P2）

- Rust：`aarch64-apple-ios`、`aarch64-linux-android`（NDK）、
  `x86_64-pc-windows-msvc`、`aarch64/x86_64-apple-darwin`、`x86_64-unknown-linux-gnu`。
  产物用 `staticlib`（`crates/ru41-ffi` 已声明 `staticlib`）。
- 插件：静态编入，按功能包分组（`client-basic` / `client-campus` / 全量），
  避免 27 插件 × 5 平台的编译矩阵爆炸。
- iOS/Android 技术限制：不能 dlopen 外部库；Android 15+ 需要 16KB 页对齐
  （链接加 `-Wl,-z,max-page-size=16384`）。
- UI：Flutter 五端；桌面安装器 MSI/dmg/AppImage；移动商店或企业分发。
- 体积目标：安装包 60–120MB（无 Node/Chromium/模型）。
- 估：3–4 周（CI 矩阵 + 签名 + 更新）。

## 5. 平台能力矩阵（全部本地，无远程兜底）

| 能力 | Win | macOS | Linux | iOS | Android |
|---|---|---|---|---|---|
| 常驻引擎 | ✅ 托盘 | ✅ 菜单栏 | ✅ user systemd/托盘 | ❌ | ⚠️ 前台服务 |
| 定时刷新 | ✅ | ✅ | ✅ | ⚠️ BGTask 机会式 | ✅ WorkManager/Alarm |
| 已知截止提醒 | ✅ | ✅ | ✅ | ✅ 预排本地通知 | ✅ 预排本地通知 |
| WebView 自动化 | ✅（WebView2 或内嵌 chromium） | ✅（WKWebView/chromium） | ✅（WebKitGTK/chromium） | ✅ WKWebView | ✅ WebView |
| 内嵌 chromium | ✅ 可选 | ✅ 可选 | ✅ 可选 | ❌ | ❌ |
| 外部 CLI | ✅ | ✅ | ✅ | ❌ | ❌ |
| 凭据库 | Credential Manager | Keychain | Secret Service | Keychain | Keystore |
| 自更新 | ✅ | ✅ | ✅ | ❌（商店） | ⚠️（商店/自更新） |

## 6. 分阶段技术路线

| 阶段 | 技术内容 | 验收（可自动/可复现） | 估 |
|---|---|---|---|
| **S0 静态客户端骨架** | ✅ `crates/ru41-client`（3 个插件 rlib + `register_static` + 单进程引擎 + 本地 SQLite）已跑通；剩 Windows 交叉编译与体积/内存门槛 | `cargo build --target x86_64-pc-windows-msvc`；空载 RSS < 80MB；job 执行写库 | 1 周 |
| **S1 单机核心闭环** | ✅ 桌面侧已具备（静态客户端 + 平台路径 + OS 凭据库）；剩 FFI 扩展（engine start/stop、todo/calendar）、Flutter 最小页、本地通知 | 飞行模式：待办/课表可见；到点本地通知弹出 | 2–3 周 |
| **S2 校园适配器落地** | 1 所学校端到端（CAS→课表→作业→提醒）；纯 HTTP 适配器编入 | 断网重连后自动补跑；错峰刷新 | 3–4 周 |
| **S3 平台后台** | Win 托盘自启；Android WorkManager/Alarm；iOS BGTask + 预排通知 | 关 App 后截止提醒仍准点；Android 重启后任务仍在 | 2–3 周 |
| **S4 浏览器/自动化** | `BrowserPort`（三端 WebView + 桌面 chromium 可选）；B/D 类功能改造 | 讯飞页渲染成功；智慧树冷启动登录；WebView 自动化脚本可回归 | 4–6 周 |
| **S5 原生 Agent** | Provider + 工具循环 + 会话 + 审批 | 断网/无 key 降级；工具白名单测试；token 预算 | 4–8 周 |
| **S6 外部工具替换** | gitoxide / 音频 / OOXML / youtube HTTP | 逐项功能测试 + 大文件/异常输入 | 3–5 周 |
| **S7 五端打包** | CI 矩阵、签名、更新、体积/内存门槛 | 五端安装包冒烟清单 | 3–4 周 |

## 7. 技术风险（只列工程风险）

1. **多学校适配碎片化**：每所学校 CAS service / 接口不同，A 类插件仍需逐校实现；
   可把可变部分收敛为数据（`SchoolProfile`），代码仍要逐校验收。
2. **WebView 自动化稳定性**：页面改版、iframe、异步渲染、Cookie 同步；需要
   录制回放式回归（存页面快照 + 脚本断言），否则线上不可维护。
3. **iOS 后台**：BGTask 不保证次数；所有「时效性」必须转化为预排本地通知。
4. **OOXML 转换保真度**：pandoc/soffice 替换成 Rust 解析会丢公式/排版；
   先做文本/表格，富文本交 UI 渲染原件。
5. **静态插件矩阵**：27 插件 × 5 平台编译爆炸 ⇒ 必须功能分组 + CI 缓存。
6. **SQLite 并发/损坏**：UI 线程与引擎线程要串行写；启动检查 + 备份。
7. **Agent 成本与安全**：BYOK key 存 OS 凭据库；工具白名单；无 shell。
8. **体积**：Flutter + Rust + SQLite 可控；若内嵌 chromium/模型会显著变大，按需下载。
9. **更新与签名**：Windows 未签名易被 SmartScreen 拦；macOS 需公证；iOS 只能商店。

## 8. 立即可做的技术 spike（1 周）

1. `crates/ru41-client`：依赖 `ru41`（`default-features = false`）+ `ru41-plugin-jobs`
   + `ru41-plugin-events` 的 rlib；新增 `plugins::register_static`。
2. 在 Windows 上执行：打开 SQLite → 列出 `scheduled_jobs()` → 跑 `events` 一次 →
   写入 records；打印耗时与 RSS。
3. 用 Flutter 最小工程通过 `crates/ru41-ffi` 读 `todos.list`，验证同进程 FFI。
4. 在 iOS 模拟器/Android 真机上空跑同一 FFI（不加载插件），确认静态库可编可调。
5. 记录：二进制/包大小、冷启动、空闲内存、`cargo check --target` 结果。

这四步只验证「静态核心 + FFI + 单进程」这条地基；过了再按 S2–S7 推。

---

## 8.5 运行时验收记录（2027-01-01）

| 平台 | 运行时判据 | 状态 |
|---|---|---|
| Linux 桌面 | `ru41-client --serve`：401/200、写入读回、Ctrl-C 退出（`desktop-runtime`） | ✅ |
| macOS 桌面 | 同上（`desktop-runtime` run `53148844024`） | ✅ |
| Windows 桌面 | 首轮因 pwsh 吞掉 `$RUST_VERSION` 失败；第二轮 HTTP 检查全过、卡在 Ctrl-C（Windows 无 POSIX SIGINT），已改 `taskkill`，run `53236220495` 验证中 | ⏳ |
| Android | 模拟器：`local.start`、WorkManager→`engine.run_once`、账本 `todo-remind runs=1` | ✅ |
| iOS | 模拟器安装启动成功，App 沙箱生成 80K `ru41/state.db`（`ru41_open` + `local.start` 真跑过；run `53235939918`）。当初卡在通知权限弹窗：`main` 不能 await `requestPermission` | ✅ |
| HarmonyOS | 构建/签名已完成；运行时按约定暂缓（无 system image/设备） | ⏸ |

> 运行时冒烟脚本：`crates/ru41-client/serve-smoke.sh`（桌面）、`.github/workflows/ios-runtime.yml`（iOS 模拟器）。

## 9. 进度（2027-01-01，C1/C2/C3/C4/C7 第一刀）

### 已完成

| 项 | 落地内容 | 判据 |
|---|---|---|
| **C1 传输闭环** | `runtime::local::start`：存储 + 消息/日程/办事服务 + `DirectChat` + 可选引擎 + axum 回环 HTTP，同进程；FFI 新增 `local.start/status/stop`、`engine.status` | `crates/ru41-ffi/tests/local_stack.rs`（真实 HTTP 200/401、共享 SQLite、幂等、停机后端口关闭） |
| **C2 校园插件静态化** | jwxt / chaoxing / zhihuishu / homework / ecard / library / competitions / notices 全部改 `default-features = false`，加进 FFI `static-plugins` 与 `ru41-client` 的 `PLUGINS` | 13 个插件在 `aarch64-linux-android`（NDK r28）`cargo check` 通过；`competitions` 补 `rlib` |
| **C3 本机通知** | `channel = "local"` 的 `LocalNotifier` → `records(kind=notification)`；`todo-remind` 进本地引擎；`GET /api/v1/notifications`、`POST /{id}/read`；FFI `notifications.list/read` | FFI 测试：到点待办 → HTTP 通知正文含标题，FFI 与 HTTP 条数一致 |
| **C4 App 数据工具** | goose `app_todos` / `app_calendar`（只读，同 SQLite/同视图语义）；`AgentOverrides.app_store` 注入 worker/serve/local/client | `cargo test --lib app_todos_and_calendar` 通过（含白名单收窄） |
| **C4 工具策略 + 探针进 CI** | goose `with_tool_policy_from_env`（`RU41_GOOSE_TOOLS`）；`tool_allowlist_hides_everything_else`；`goose-mobile.yml` 在 main 也跑 | 单元测试 + workflow 触发 |
| **C3 后台新鲜度** | `skip_if_finished_within_secs`（仅 force_due 生效，run_once 用 60s）；`force_due_skips_jobs_that_just_finished` | `cargo test --test engine` 13 passed |
| **C8 OHOS 构建 job** | CI `ohos / aarch64`：CLT 缓存 + native clang 作 CC/AR/linker，编无 agent 的 cdylib，验 `ru41_open`/`ru41_engine_run_once` 并上传 | workflow 变更（下一次 main push 产出 artifact） |
| **C3 跨进程租约** | `runtime::engine::EngineLease`（`engine_lock` + revision CAS，TTL 覆盖单轮超时）；常驻引擎与 `run_once` 共用；`tests/engine.rs` 两进程判据 | `cargo test --test engine` 12 passed |
| **C7 单实例/托盘** | GZSpace `SingleInstance`（回环 TCP，第二次启动唤醒后退出）+ `AppTray`（关窗口收托盘，菜单显示/退出）；Linux 构建通过、桌面双开实测只留一个进程 | `flutter test test/single_instance_test.dart` 3 passed；`flutter build linux --debug` 成功 |
| **C3 后台执行（headless）** | Rust `ru41_engine_run_once`（once + `force_due`，无 10s 看门狗）；Android JNI 壳 + WorkManager Worker；iOS BGTask 直接调 C ABI；Dart 把 `db_path` 交给原生存 prefs | Rust `local_stack` 测试 + Android 模拟器实测（WorkManager SUCCESS、账本 `todo-remind` runs=1、下一次闹钟已排） |
| **C7 桌面 FFI 产物** | CI 新增 `ffi-desktop`（linux/macOS 通用/Windows）与 `client`（三平台编译 + Linux smoke）；bundle 把桌面临库放进前端目录；`ru41-client --serve` 单进程后端 + `serve-smoke.sh` | `serve-smoke.sh` 实测：401/200、写入读回、Ctrl-C 退出 |

### 仍未做

- 平台后台（Android WorkManager / iOS BGTask + 预排通知）：FFI 已能导出 `engine.status.due_in_secs`，但平台侧代码未写。
- WebView/`BrowserPort`（C6，按约定暂缓）。
- zhihuishu 作业数据仍依赖 Python sidecar 报告；campusrun 依赖 pace-forge（C5 范围，暂缓）。
- HarmonyOS 运行时（模拟器/真机安装）**暂时不做**：本机无 HarmonyOS system image，
  `hdc` 无设备；按约定「构建/签名通过即视为本阶段完成」，运行时验收日后再补。
  HAP 证据：**全量 HAP（含 agent）已由 CI 产出并签名验证**：
  - GZSpace run `53095571292`：`ohos-hap` unsigned 77MB / signed 78MB，
    `libs/arm64-v8a/libru41_ffi.so` 36MB（hvigor strip 后），含
    `ru41_open`/`ru41_engine_run_once`；`hap-sign-tool verify-app` → success。
  - **agent 在 OHOS 可用**：用 OHOS clang 15 编 `--features agent` 成功
    （Ru41 `ohos-agent` workflow success，artifact `ru41-ffi-ohos-agent`），
    之前「aws-lc 不支持鸿蒙」是宿主 cc 造成的误判。HAP 的 FFI 已切到
    `static-plugins,agent`。
- HarmonyOS：**已产出真库**（本地 CLT 5.1.0 + native clang 15）：无插件 27MB、
  static-plugins 45MB，均 ELF aarch64 且含 `ru41_open`/`ru41_engine_run_once`；
  产物与 sha256 在 `~/.local/share/ru41-build-artifacts/ohos/`。CI 已加 `ohos / aarch64` job（下载 CLT → native clang → 数据面 cdylib →
  符号校验/上传），本地无 SDK 只验到链接。**依赖阻塞已解除**——`ru41-ffi` 默认不带 agent，`cargo check
  --target aarch64-unknown-linux-ohos --no-default-features` 通过，
  `aws-lc-sys` 已不在依赖图里；`cargo build` 能编到**链接**阶段，只剩
  OHOS SDK（clang/sysroot）未安装（宿主 `cc` 不认 EM:183）。需要 OHOS
  Command Line Tools 的 native clang 设 `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_OHOS_LINKER`。
- 桌面 launcher/托盘/单实例/自动更新未做。
