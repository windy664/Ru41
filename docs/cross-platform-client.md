---
type: research-decision
status: draft
updated: 2026-12-26
tags: [Ru41, client, cross-platform, windows, ios, android, architecture]
---

# Ru41 跨平台客户端：可行性研究与架构建议

> 目标：把目前「一台服务器 + 34 个容器」的 Ru41，做成能发给普通用户安装的
> Windows / macOS / Linux / iOS / Android 客户端，且不再依赖 Docker。
>
> 本文只做研究与方案，不代表已实施；所有「现状」都有仓库或生产实测依据。

## 1. 结论（先看这里）

1. **容器数量不是架构需要，只是部署形态。** 34 个容器跑的是同一个 `ru41`
   二进制的不同子命令（`serve` / `worker` / `schedule run <job>` / `<模块> run`）。
   客户端要做的第一件事是把这些子命令**合并进一个进程**（`ru41 app`）。
2. **一个代码库、两种构建档位**：
   - `ru41-server`：现有形态（容器、热更插件、渠道网关、抓取、agent），继续留在服务器；
   - `ru41-client`：单进程本地引擎 + 按需功能子集（静态编插件），桌面全功能，移动端瘦客户端。
3. **桌面（Win/mac/Linux）可以做到「本地全功能」**：单进程引擎 + UI，
   agent 底座、浏览器、抓取全部本地或按需；不需要 Docker。
4. **移动端（iOS/Android）做不了「全天候本地引擎」**，这是 OS 限制而不是 Rust 限制：
   后台执行被系统掐断、禁止 dlopen 外部代码、没有 Node/Chromium/外部 CLI。
   移动端定位为**远程客户端 + 可选离线薄核心**（`ru41-ffi` 已经在做这件事）。
5. **UI 建议 Flutter 一套五端**：仓库里的 FFI 契约（C ABI + JSON）本来就是按
   Flutter 前端团队的需求写的（`docs/ffi-api.md`），复用面最大。Tauri 2 可作为
   备选（复用 Web 前端），但移动端 WebView/后台行为差异更大。
6. **最大工程风险不是 UI，而是 agent 与附属工具**：pi/codex 是 Node CLI，
   ffmpeg/yt-dlp/pandoc/git 是外部二进制，chromium 是桌面重依赖。客户端要么
   自建 Rust agent 底座，要么把这些能力留在服务器/云端。

## 2. 现状盘点（可复用资产与真实阻塞点）

### 2.1 已经对客户端友好的部分

| 资产 | 位置 | 为什么重要 |
|---|---|---|
| 插件是 Rust cdylib，但 crate 同时声明 `rlib` | `plugins/*/Cargo.toml`（`crate-type = ["cdylib", "rlib"]`） | 静态编进客户端可行，不必 dlopen |
| 插件入口只有一行 `DEF` 静态 | `plugins/jobs/src/lib.rs:30` | 静态注册只需要加一份 DEF 列表 |
| 模块注册表数据驱动 | `src/modules/mod.rs`（`linkme` + `external_defs`） | 新增静态注册入口很小 |
| 瘦核心 FFI 已存在 | `crates/ru41-ffi`（C ABI + JSON，ABI v2） | Flutter 同进程读写 SQLite 已设计 |
| 配置根可移植 | `RU41_HOME`（`crates/ru41-plugin-api/src/config.rs`） | 不再依赖 `/etc/ru41`、`/data` |
| SQLite bundled + WAL | `rusqlite` bundled | Win/mac/iOS/Android 都能编 |
| 浏览器已去 Node | `crates/ru41-browserd`（2026-12-26） | 桌面可选用；移动端直接不装 |
| HTTP 面完整 | `src/ingress/http` | 移动端远程客户端可直接复用 |

### 2.2 阻塞点（需要改造，按影响排序）

| # | 阻塞点 | 证据 | 影响平台 |
|---|---|---|---|
| 1 | 服务按子命令拆进程，没有单进程 runner | `src/ingress/cli.rs`：`serve` / `worker` / `schedule` / `<模块>` 各自独立 | 全部 |
| 2 | 服务端总镜像内置 Node 22 + Codex + Pi + python3 + ffmpeg + pandoc | `Dockerfile:62-107` | 全部（体积/依赖） |
| 3 | Agent 是外部 CLI（pi/codex），走 `tokio::process::Command` | `src/adapters/agent/pi/rpc.rs:279`、`src/adapters/agent/codex/exec.rs` | 移动端不可行，桌面需打包 Node |
| 4 | 插件靠 `libloading` dlopen `.so` | `src/plugins.rs:1-40` | iOS 禁止；Android 只能从 APK lib 目录加载 |
| 5 | 运行时 shell 外部二进制：`git`×7、`ffmpeg`、`ffprobe`、`pandoc`、`soffice`、`yt-dlp`、`python3` | `grep Command::new` 统计 | iOS/Android 全不可用；桌面要随包或要求安装 |
| 6 | 浏览器用 chromium（sidecar 镜像） | `ru41-browser` 容器、`crates/ru41-browserd` | 移动端只能用系统 WebView |
| 7 | 凭据走环境变量 / 明文文件 | `AGENTS.md` 凭据托管、`plugins.d` 纪律 | 客户端必须换 OS 凭据库 |
| 8 | 渠道网关（QQ/Telegram 长连接）是独立进程 | `ru41 qq run`、`ru41 telegram run` | 移动端无意义；桌面可选 |
| 9 | 内嵌课程网关以子进程方式启动 | `src/gateway_process.rs` | 移动端不可用；桌面应改 in-process 或关闭 |
| 10 | 默认配置搜索含 `/etc/ru41/ru41.toml` | `crates/ru41-plugin-api/src/config.rs:544` | 客户端要只认 App 数据目录 |
| 11 | 27 个插件全部可选加载，但都依赖 `ru41` 默认 features（含 http/postgres） | `plugins/*/Cargo.toml`：`ru41 = { path = "../.." }` | 客户端体积/编译面过大，需要 `default-features = false` |
| 12 | 调度靠常驻循环（`run_periodic`） | `src/ingress/schedule.rs` | 移动端需要 WorkManager/前台服务改写 |

## 3. 平台硬约束（决定产品形态，不是实现细节）

| 能力 | Windows | macOS | Linux | iOS | Android |
|---|---|---|---|---|---|
| 单进程常驻引擎 | ✅ 托盘/服务 | ✅ 菜单栏/launchd | ✅ 用户 systemd | ❌ 不允许常驻 | ⚠️ 前台服务+通知 |
| 后台定时（分钟级） | ✅ | ✅ | ✅ | ❌ 只有 BGTask 机会式（不保证） | ⚠️ WorkManager ≥15min，不精确 |
| 动态加载外部代码 | ✅ `.dll` | ✅（需签名/公证） | ✅ `.so` | ❌ 禁止 | ⚠️ 仅 APK 自带 `lib/` |
| 外部 CLI（git/ffmpeg/yt-dlp） | ✅ 随包或要求安装 | ✅ 随包 | ✅ | ❌ | ❌ |
| 打包 Node（pi/codex） | ⚠️ 可行但 +100MB | ⚠️ | ⚠️ | ❌ | ❌ |
| Chromium | ✅ 可选按需 | ✅ | ✅ | ❌ 只有 WKWebView | ❌ 只有 WebView |
| 本地 SQLite | ✅ | ✅ | ✅ | ✅ | ✅ |
| 系统凭据库 | Credential Manager | Keychain | Secret Service | Keychain | Keystore |
| 商店审核 | 无（可选签名） | 公证/沙箱（MAS） | 无 | App Store 审核严格 | Play 审核 + 16KB 对齐 |
| 自动更新 | 自签/安装器 | Sparkle 式/自签 | AppImage/仓库 | ❌ 只能商店 | ⚠️ Play/自更新 |

**推论**：iOS 上「本地常驻自动助手」在系统层面就不成立；Android 也只能靠前台服务
（用户可见通知）。所以跨平台客户端必须支持「**引擎在别处（服务器/桌面）+ 手机只做终端**」
这一模式，否则 iOS 无法交付。

## 4. 目标架构

```
┌────────────────────────────── UI 层（Flutter，一套五端） ──────────────────────────────┐
│  待办 / 日程 / 课表 / 聊天 / 任务流 / 设置 / 凭据 / 通知                                │
└───────────────┬───────────────────────────────┬────────────────────────────────────────┘
                │ 同进程 FFI（C ABI + JSON）      │ HTTPS /api/v1 + SSE（远程引擎）
┌───────────────▼──────────────────┐   ┌────────▼─────────────────────────────────────┐
│ ru41-core（静态库）               │   │ 远程 ru41-server（现有部署，可选）            │
│ - domain/ports/app/runtime        │   │ - worker + agent + 插件全集 + 渠道网关        │
│ - SQLite + 调度 + 通知             │   │ - 抓取 / 浏览器 / 外部工具                    │
│ - 启用的功能（静态编译）            │   │                                              │
└───────────────┬──────────────────┘   └──────────────────────────────────────────────┘
                │ 可选子进程（桌面）
      ┌─────────▼──────────┐   ┌──────────────────┐
      │ ru41-browserd      │   │ agent 运行时       │
      │ （按需 chromium）   │   │ 原生 Rust / 打包 pi │
      └────────────────────┘   └──────────────────┘
```

三种运行档位（同一 codebase，不同 feature/packaging）：

| 档位 | 引擎位置 | 功能 | 目标 |
|---|---|---|---|
| **Desktop Engine** | 本机单进程 | 调度全部启用 job + worker + 本地 API + 启用插件 | Win/mac/Linux 全功能 |
| **Mobile Remote** | 家/服务器 | 手机只做 UI + 推送 + 少量本地待办 | iOS/Android 推荐形态 |
| **Mobile Offline** | 本机瘦核心 | 待办/日程/课表缓存/任务记录（`ru41-ffi`） | 无网可用，重活交远程 |

## 5. 需要改造的 8 件事（按依赖顺序）

### 5.1 `ru41 app`：单进程 runner（P0，所有平台的前提）

- 新 CLI 子命令：一个 tokio runtime 内同时跑
  - `run_periodic` 的各 job（把「一个进程一个 job」改成「一个循环跑全部启用 job」）
  - `Worker`（同进程，不再独立容器）
  - 本地 `axum`（只绑 `127.0.0.1`）或直接不走 HTTP、只给 FFI 用
  - 需要时包一层托盘/自启
- 复用现成组件：`runtime::worker::Worker`、`ingress::schedule::run_periodic`、
  `bootstrap::assembly::scheduled_jobs`。
- 并发模型：job 之间 `JoinSet` 隔离 panic；共享一个 `TaskStore`。
- 估：1–2 周（含 Windows 冒烟）。

### 5.2 插件静态注册（P0，客户端不 dlopen）

- 现状：插件 `DEF` 是普通 `static`，入口函数只在 `plugin-entry` feature 下导出。
- 做法：新增客户端 crate（如 `crates/ru41-client`）依赖 `ru41` + 选中的插件 rlib，
  在启动时把 `&'static ModuleDef` 注册进注册表（`plugins::register_static`）。
- 前置：把插件对 `ru41` 的依赖改成 `default-features = false`（它们只用
  `util/modules/ports/adapters/domain/bootstrap/app/ingress(schedule)`，不需要
  `http/postgres`），否则客户端会拖进 axum/postgres。
  ✅ 2026-12-26 已验证：`plugins/jobs` 在把 `ru41` 依赖改为 `default-features = false`
  后 `cargo check --offline` 通过（22s，无需改业务代码）。
- 服务端继续用 cdylib 热更；同一插件 crate 两种用法。
- 估：3–5 天（含各插件编译验证）。

### 5.3 配置 / 数据 / 凭据客户端化（P0）

- `RU41_HOME` 指向 App 目录（Win `%APPDATA%\Ru41`、mac `~/Library/Application Support/Ru41`、
  Linux XDG、iOS/Android `filesDir`），移除 `/etc/ru41` 回退。
- 凭据：新增 `keyring` 适配（Credential Manager / Keychain / Keystore / Secret Service），
  配置里仍保存变量名，运行时从凭据库取值；保留 env 覆盖用于服务器。
- 首次启动向导：模型供应商、渠道（可选）、功能包选择（学生/开发者/极简）。
- 估：1 周。

### 5.4 Agent 底座（P1，决定「大众可用」上限）

三条路线，按投入排序：

| 路线 | 做法 | 体积/成本 | 适合 |
|---|---|---|---|
| A. 远程 agent | 客户端把任务 POST 给远程 `ru41 serve` | 0 | 移动端、低配机器、首发 |
| B. 打包 pi | 各平台随包 Node + pi（SEA/单文件） | +80–140MB/平台 | 桌面快速上线 |
| C. 原生 Rust agent | 实现 `AgentBackend`：HTTP 供应商 + 工具循环 + 会话 | 开发 4–8 周 | 长期正解（去 Node） |

建议：首发用 A（移动）+ B（桌面，可选安装），中期做 C；C 完成后服务端也能去 Node。
`AgentBackend` 契约（`docs/agent-backends.md`）已经就绪，新增底座不需要改调度。

### 5.5 外部二进制能力分层（P1）

- **桌面**：git / ffmpeg / yt-dlp / pandoc 随包或首次下载；找不到时对应功能禁用并提示。
- **移动**：这些功能直接标为「需要远程引擎」，由服务器执行。
- 可选改造：`git` → `gitoxide`/`git2`（纯 Rust）消除桌面依赖；ffmpeg 可保留子进程。
- 估：桌面 1 周；移动端只做能力开关 2–3 天。

### 5.6 调度与后台（P1，移动端关键）

- 桌面：进程内循环 + 开机自启（Win 计划任务/注册表、mac launchd、Linux systemd user）。
- Android：`WorkManager`（15min 粒度）+ 可选 `ForegroundService(dataSync)`；
  Doze 白名单引导；「打开 App 时补跑」作为兜底。
- iOS：`BGAppRefreshTask`/`BGProcessingTask` 只做机会式同步；真正自动化靠远程引擎 + 推送。
- 需要把 job 的「睡眠循环」抽象成「下次到期时间」，由平台调度器唤醒（新 trait，
  例如 `SchedulerHook`）。
- 估：2 周（主要时间在移动端平台代码）。

### 5.7 UI 与本地传输（P1）

- **Flutter + `ru41-ffi`**：扩展 FFI 面（`engine.start/stop`、任务触发、SSE 替代物、
  通知回调），移动端薄核心直接复用；桌面同进程全引擎也走 FFI，不需要本地 token。
- 若坚持 Web UI：Tauri 2（Rust 后端 + WebView）可复用现有 `/api/v1` 前端，但
  五端 WebView 差异与移动端后台限制仍需同样处理；Linux 还依赖 WebKitGTK。
- 建议：Flutter（与现有 FFI 契约和前端团队一致），HTTP 保留给远程引擎模式。
- 估：UI 本身 4–8 周（看现有前端进度），FFI 扩展 1–2 周。

### 5.8 打包、签名、更新（P2）

| 平台 | 包 | 签名 | 更新 |
|---|---|---|---|
| Windows | MSI/NSIS + 便携 zip | Authenticode（EV 证书减少 SmartScreen） | 自更新（签名清单）+ 可选商店 |
| macOS | dmg（公证） / MAS | Developer ID + notarization；MAS 需沙箱（Vault 访问受限） | Sparkle 式自更新 |
| Linux | AppImage / deb / rpm / Flatpak | 无强制 | AppImage zsync / 仓库 |
| iOS | ipa / TestFlight / App Store | Apple 证书 | 只能商店 |
| Android | AAB / APK | 上传密钥 / Play App Signing | Play 或自带（需用户允许） |

CI：沿用现有 GitHub Actions 矩阵，新增 `client` job（`cargo build --target` × 平台 +
Flutter build）。**iOS/Android 原生库注意**：Android 15+ 需要 16KB page 对齐
（`-Wl,-z,max-page-size=16384`）；iOS 不允许外部 dylib，插件必须静态。

## 6. 单进程 runner 需要合并的 CLI（附录）

来自 `src/ingress/cli.rs`：

- `serve`（HTTP）
- `worker`（任务执行）
- `schedule run <job>`（各数据源轮询）
- `<模块> run`（插件 tracker 循环）
- `qq run` / `telegram run` / `notify`（渠道，桌面可选、移动不做）
- `notes`（笔记同步，桌面可选）
- `gateway`（课程网关，桌面可选/改 in-process）

客户端 runner = `serve` + `worker` + 全部启用 `schedule` job + 选定渠道，其余按配置关闭。

## 7. 分阶段路线（建议）

| 阶段 | 内容 | 产出验收 | 估时 |
|---|---|---|---|
| **P0 移动远程客户端** | Flutter 壳连远程 `/api/v1` + SSE，推送；不改服务端 | iOS/Android 能看板/待办/聊天/触发任务 | 2–3 周 |
| **P1 桌面单进程引擎** | `ru41 app` + 静态插件子集 + 本地 SQLite；Windows 优先 | Windows 不装 Docker 跑通待办/课表/RSS 一个 job | 3–4 周 |
| **P2 桌面 UI + 打包** | Flutter/Tauri 桌面 UI、凭据库、安装器、自动更新 | Win/mac/Linux 安装包 | 4–6 周 |
| **P3 桌面 agent** | pi 随包（B）或原生 Rust agent（C） | 桌面本地跑任务 | 3–8 周 |
| **P4 移动离线薄核心** | 扩 FFI 面（待办/日程/任务记录） | 飞行模式可用 | 1–2 周 |
| **P5 功能分层** | 插件 feature 预设、首次向导、能力开关（外部工具/浏览器） | 非技术用户可装可用 | 2–3 周 |

## 8. 验收指标（给「大众可用」量化）

- **安装**：无需 Docker/WSL/终端；Windows 双击安装 ≤ 5 分钟出界面。
- **体积**：桌面安装包 ≤ 120MB（不含可选浏览器/ASR 模型）；移动端 ≤ 60MB。
- **内存**：桌面空闲 ≤ 80MB RSS；移动薄核 ≤ 40MB；不常驻 chromium。
- **启动**：冷启动 ≤ 2s（UI 可见），引擎就绪 ≤ 3s。
- **后台**：桌面开机自启后 24h 无人工干预完成定时任务；Android 前台服务方案 ≥ 95% 准时率；
  iOS 明确文案「自动化在服务器执行」。
- **离线**：移动端飞行模式可读写待办/日程缓存。
- **安全**：密钥只进 OS 凭据库；`ru41 config dump` 脱敏；日志无明文。
- **升级**：桌面自动更新失败可回滚；数据迁移自动备份。

## 9. 风险清单

1. **iOS 后台限制**无法绕过；若产品承诺「手机本地全自动」，会直接翻车。
2. **插件静态化**会放大编译矩阵（27 个插件 × 5 平台），需要 feature 分组（学生包/开发者包）。
3. **pi Node 体积与许可**；长期应该走原生 Rust agent。
4. **Windows 杀软误报**：未签名自更新二进制易被拦；需要代码签名与增量更新。
5. **macOS 沙箱**（MAS）与 Vault 文件访问冲突：MAS 版功能必须缩水，或只走公证直发。
6. **凭据迁移**：服务器现有 env 形态要平滑迁到客户端凭据库，需要一次性导入向导。
7. **双形态一致性**：桌面本地引擎与服务器引擎行为会漂移，必须共用同一套契约测试。
8. **插件爆炸半径**：客户端没有容器隔离，插件 panic 会带崩 App；静态注册时按功能
   包分组，并用 `catch_unwind`/独立 job 任务隔离（进程内能做到的上限）。

## 10. 建议的最小验证（spike，1 周内可做）

1. 新建 `crates/ru41-client`：依赖 `ru41`（`default-features = false`）+ `ru41-plugin-jobs` 等 2 个插件 rlib；
2. 实现 `plugins::register_static`，在 Windows 上跑 `ru41 app --once`：初始化 SQLite、
   执行一个定时 job、打印结果；
3. 量：二进制大小、空闲 RSS、冷启动时间；
4. 用 Flutter 最小页面通过 FFI 读同一个库的待办。

这四步过了，再投入 UI 与打包；过不了就先解决 5.2/5.3 的结构问题。
