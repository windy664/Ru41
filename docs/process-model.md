---
type: design
status: draft
updated: 2026-12-28
tags: [Ru41, process-model, docker, scheduling, cross-platform, engine]
---

# 进程模型：从「一功能一容器」到一个引擎 + 一层极薄监督

> 目标：**去 Docker 化**，但不是把 30 个容器改成 30 个 systemd service——
> 那只是把同一套失败模式换个守护方式，还让跨平台从「零」变成「四套 × 30 份」。
>
> 正确切法是两层：**一个引擎进程承载 N 个 job**，**一层极薄的平台监督**负责
> 自启/单实例/崩溃重启。本文只描述已经落地的部分与边界，不含产品取舍。

## 1. Docker 现在承担的三件事

| Docker 在干 | 真实替代 | 何时撤 |
|---|---|---|
| 进程守护、崩了重启 | 平台监督层（systemd user / launchd / 服务 / 托盘） | 有「引擎进程」之后立刻可撤 |
| 依赖打包（Node/Python/ffmpeg） | 随包附带 / 进程内替换 / 按平台裁功能 | 最后一公里（M3） |
| 挂载与配置布局（`/data`、`/vault`、`plugins.d`） | 平台配置目录 + keyring | 随引擎一起改 |

所以去 Docker 化的第一个动作**不是**换守护，而是把「一个功能一个进程」
改成「一个引擎进程里多个 job」。依赖归零与 Docker 退役是后面的事。

## 2. 目标形态

```
            ┌──────────────────────────────────────────┐
 监督层      │ Linux: user systemd / 托盘                │  每设备 1 个，平台相关，极薄
（不碰业务） │ macOS: launchd / 菜单栏                   │  只管：开机启动、单实例、
            │ Windows: 服务或托盘                       │  崩溃重启、退出、更新替换
            │ Android: 前台服务 + WorkManager           │
            │ iOS: 无（BGTask + 预排本地通知）           │
            └──────────────────┬───────────────────────┘
                               │
            ┌──────────────────▼───────────────────────┐
 引擎进程    │ ru41 engine                                │  1 个进程，跨平台同一份 Rust
            │  调度器（last_run/next_due 落库）          │
            │  N 个 job 作为 tokio task（并发上限+超时）  │
            │  任务队列 / DirectChat / 可选 HTTP          │
            │  SQLite 单写者                              │
            └──────────────────┬───────────────────────┘
                     ┌─────────┴─────────┐
              永久留在进程外：
              · chromium（浏览器自动化：崩溃/沙箱/内存隔离）
              · 外部 CLI（git/ffmpeg/yt-dlp —— 工具，不是服务）
              · 可选网络网关（QQ/TG，天生是服务端）
```

**「功能」合并进进程，「依赖」留在进程外。** 去 Docker ≠ 去依赖：
桌面端第一个可用版本可以是「一个引擎进程 + 偶尔 spawn 一个 pi/git」，
那时已经不需要 Docker 了。

## 3. 已经落地的部分（2026-12-28，分支 `exp/dedocker-engine`）

### 3.1 `ru41 engine` 与 `crates/ru41-client`

```bash
# 常驻：一个进程跑多个定时任务（缺省 = 注册表里全部 enabled 的 job）
ru41 engine run
ru41 engine run --jobs papers,rss,ecard,todo-remind
ru41 engine run --jobs lecture --timeout-secs 3600 --concurrency 2

# 每个任务只跑一轮就退出（cron / CI / 自检；退出码反映这一轮是否全绿）
ru41 engine run --once --jobs todo-remind

# 账本：上次跑没跑、成功没有、下次什么时候跑
ru41 engine status
ru41 engine list
```

`crates/ru41-client` 是**没有 dlopen 的那一半**：同一个引擎，但插件是编译期
rlib（`plugins::register_static`），不是 `.so`：

```bash
cargo build --manifest-path crates/ru41-client/Cargo.toml --release
crates/ru41-client/target/release/ru41-client --jobs obsidian,jobs,papers --once
crates/ru41-client/smoke.sh     # 端到端：空 HOME + 凭据库 + 真实插件 job + 账本 + 产出断言
```

加插件 = `Cargo.toml` 加一条 rlib 依赖 + `PLUGINS` 加一行；没有插件目录、
没有 ABI 握手、没有热更。已静态编入：`obsidian`、`jobs`、`events`、`papers`
（各插件 `ru41` 依赖均为 `default-features = false`，客户端不带 HTTP/Postgres）。

**M1（平台可移植）也在客户端落地**（2026-12-28）：

- **路径**：配置/数据默认走 `dirs` 平台目录（XDG / Application Support /
  AppData），不再是 `/etc/ru41`、`/data`；`--config` / `$RU41_CONFIG` /
  `$RU41_HOME` 仍可覆盖。`--print-paths` 打印解析结果。
- **凭据**：`keyring-core`（Keychain / Credential Manager / Secret Service，
  Linux 无桌面回退内核 keyutils），**环境变量优先**保留为覆盖与容器兼容。
  名字就是环境变量名，`--credential NAME` 在启动时注入环境，插件不改代码。
  值只从 stdin 写入，`credentials check` 只报来源不打印明文。

与旧部署一一对应：

| 旧 | 新 |
|---|---|
| `ru41 schedule run papers`（一个容器） | 同一个 `ru41 engine run` 进程里的一个 job |
| `ru41 todo remind`（planner 容器） | 同一个引擎里的 `todo-remind` job（内建，不需要插件） |
| `docker restart ru41-obsidian` | 静态客户端里的 `obsidian` job；进程崩了由监督层重启 |
| 插件 `.so` 热更 | 客户端按功能包重新编译（rlib 编入） |
| `/etc/ru41` + `/data` + 环境变量凭据 | `dirs` 平台目录 + OS 凭据库（env 仍可覆盖） |

`engine run` 是**普通前台进程**：没有 daemon 化、没有端口、没有 PID 文件、
没有特权。监督层用 `ru41 service install` 安装（Linux systemd user / macOS
LaunchAgent / Windows 计划任务），`status` / `uninstall` 配套；`--dry-run`
只打印计划。

```bash
ru41 service install --config ~/.config/ru41/ru41.toml --db ~/.local/share/ru41/state.db
ru41 service status
ru41 service uninstall
```

### 3.1.1 M3 起步：Office 附件纯 Rust 提取

`crates/ooxml-text`（独立包）把 docx / pptx / xlsx 直接解析成 markdown，
替代 `pandoc`（docx）、`soffice`（pptx）、`python3 + openpyxl`（xlsx）在
「可读副本」这条路径上的必要性：

- `plugins/zhihuishu` 的附件转换在三者不可用时**自动回退**到它；
- 6 条单元测试（标题/段落/列表/表格、幻灯片顺序、sharedStrings、列号换算、
  非 zip 输入、缺失部件）；
- 已知取舍：不还原公式/版式/嵌图，也不支持旧 `.doc`/`.xls` —— 可读性优先，
  格式权威仍是原件。

- `crates/audio-slice`（symphonia 解码 + 线性重采样）：课堂录音 → 单声道
  16 kHz WAV 切片，`plugins/lecture` 在 ffmpeg 不可用时自动回退；ASR 侧 MIME
  改为跟随扩展名（wav/mp3/m4a/flac/ogg）。3 条单测（切段/重采样/坏输入）。
- ffmpeg 只在「AMR/SILK 等 symphonia 不认识的输入」上仍是必需；常见格式
  不再需要外部二进制。
- `plugins/youtube` 增加**纯 HTTP 采集**（`src/http.rs`）：频道列表走
  `feeds/videos.xml`，元数据/字幕走 `watch` 页的 `ytInitialPlayerResponse`
  + `timedtext`；默认 PATH 上的 `yt-dlp` 且无 cookies 时 **HTTP 优先、yt-dlp 兜底**，
  显式指定其它二进制或配 cookies 时保持 yt-dlp 优先。`ffprobe` 也不再必需
  （`audio_slice::probe_duration_secs`）。
  本地固定页面快照回归：`plugins/youtube/tests/http_sources.rs`（列表/元数据/字幕
  + HTTP 失败回退 yt-dlp）。实测本机 `list=5 meta=5`；数据中心 IP 上 timedtext
  被风控返回空，按设计回退——字幕解析/流程由快照用例兜住。

- **git→gix 迁移第一步（2026-12-28）**：`src/adapters/vault_gix.rs` 用 gix
  直接读对象库，接管 Vault 的只读/历史子集（`head_sha` / `head_subject` /
  `changed_files` / `changed_entries` / `list_files` / `read_file_at` /
  `is_ancestor`）、**`commit_all`**（.gitignore 感知的工作区遍历 → blob/tree
  → 提交 → 用新 tree 重建 index）与 **`fetch`**（gix blocking network client，
  本地/SSH 传输）；`push`/rebase/merge 仍委托 `GitVault` —— **gix 0.91 尚无 push
  实现**（只有 `push.default` 枚举），这是上游限制，不是本轮取舍。
  实验开关 `RU41_VAULT_BACKEND=gix`（默认不变）。对照测试
  `tests/vault_gix.rs` 在同一仓库逐项比较两个实现（新增/修改/删除/重命名/
  中文路径、空 prefix、祖先判断、委托写+提交）。

- **原生 agent 第一刀（2026-12-28）**：`src/adapters/agent/native.rs` 实现
  **单轮 BYOK**（OpenAI `/chat/completions` 与 Anthropic `/v1/messages`），
  无工具、无会话；环境变量齐备时注册成后端 `native`
  （`RU41_NATIVE_BASE_URL` / `RU41_NATIVE_MODEL` / `RU41_NATIVE_API` /
  `RU41_NATIVE_API_KEY_ENV`）。5 条 mock 上游测试（协议/鉴权/用量/错误/空文本）。
  工具循环、会话与沙箱是后续；这是把「agent 必须是 Node CLI」拆开的第一步。

这是 M3「外部依赖归零」的五项：OOXML、ffmpeg 切片、yt-dlp（常见路径）、
git（只读 + 提交 + fetch）、原生 agent（单轮）。剩下的 git push/rebase/merge
与 agent 工具循环仍是下一步。

### 3.2 调度语义（`runtime::engine::schedule`）

- **相位按「上轮结束」推进**：上轮跑久了，下一轮从结束时刻算，不会背靠背补跑。
- **停机期间错过的轮次只记录、不补跑**：`missed` 进账本与日志；任务本身
  幂等/全量拉取是既有约定（插件向来这么写）。
- **首次运行加确定性抖动**（按名字哈希，0..=interval/10，最多 5 分钟）：
  30 个任务同时重启不会同时打上游。
- **间隔下限 30 秒**（与 `run_periodic` 一致）；`--max-runs` / `--once`
  自检模式放宽到 1 秒。

### 3.3 账本（`runtime::engine::ledger`）

落在通用 `records` 表：`kind = job_schedule`，`id = job 名`。**没有新增表、
没有新增迁移**——账本是派生状态，损坏或丢失最多相位重置一次，不阻断任务执行。

字段：`last_started / last_finished / next_due / last_status / last_error /
last_duration_ms / runs / failures / missed`。

**单 job 装配失败不拖垮引擎**：`--jobs` 里某个 job 的 tracker 构造失败（缺凭证、
缺配置、插件没加载）会被记成「每轮失败」的 runner，账本标 `error`，其余 job 照常
调度——合并部署后一个坏配置不能让整台机器停摆。`todo-remind` 保持旧 `todo`
容器的约定：读 `RU41_TODO_NOTIFY_TARGET`（显式 `--target` 优先）。

状态取值：`idle`（本次进程还没轮到）、`running`（被中断时会停在这里，
`engine status` 标 `interrupted`）、`ok`、`error`、`timeout`、`panic`。

写入用 revision CAS（`put_document(Some(rev))`）：`put_document(None)` 是
insert-or-ignore，用它写账本会让时间永远停在第一次（既有踩坑）。

### 3.4 失败隔离（合并进程后的新契约）

| 场景 | 行为 | 判据 |
|---|---|---|
| 任务返回 Err | 记 `error`，其他任务照跑 | `one_failing_job_does_not_stop_the_others` |
| 任务 panic | `catch_unwind` 转成 `panic` 账，task 边界隔离 | 同上 |
| 单轮卡死 | `timeout`（默认 1800s）中断本轮，记 `timeout` | `hung_job_times_out_without_blocking_others` |
| 并发过大 | 信号量限制同时执行数（默认 4） | `concurrency_cap_is_enforced` |
| 停机错过 | 记录 `missed`，本轮立即执行，不排队 | `downtime_is_reported_as_missed_but_not_bursted` |
| SIGTERM | 中断在跑的一轮（账本保留 `running`），退出 | `shutdown_stops_the_engine_promptly` |

## 4. 哪些合并、哪些不合并

| 类别 | 判断 | 例子 |
|---|---|---|
| **必合并** | 只读写 state.db + 走 HTTP 的 tracker | papers/rss/ecard/jwxt/chaoxing/homework/events/todo-remind/class-remind… |
| **可合并，但要单独超时** | 单轮可能很久 | lecture（转写）、youtube、notes |
| **不合并** | 需要独立失败域或独立依赖 | `ru41-browserd`（chromium）、QQ/TG 网关（要暴露网络）、`worker`（agent 长任务，见下） |

`worker` 暂时仍是独立进程：agent 单轮可达 30 分钟、会 spawn 子进程、
需要按任务隔离 run_dir。桌面客户端形态里它会变成「引擎内的任务执行器」，
但那要等原生 agent（M3/S5），现在合并没有收益。

## 5. 平台监督层

仓库只提供**示例**，不自动安装（生产部署链未改动）：

- Linux：`deploy/units/ru41-engine.service`（user unit，`systemctl --user enable --now`）
- macOS：`deploy/units/com.ru41.engine.plist`（launchd，`launchctl bootstrap`）
- Windows：计划任务 / 服务，命令见 `deploy/units/README.md`
- Android/iOS：不常驻，用 WorkManager / BGTask + 预排本地通知（见
  `docs/cross-platform-client.md` §4.5）

监督层只做四件事：开机启动、单实例、崩溃重启、退出。它**不**知道有哪些 job，
也不知道调度间隔——这些全在引擎和账本里，所以同一份引擎代码在五个平台是同构的。

## 6. 迁移顺序（与 Docker 的关系）

0. **已完成（2026-12-29，生产）**：223 上 **0 个 ru41 容器**，全部进程换成
   systemd user unit（13 个：serve/engine/telegram/chaoxing-notes/course-brush/
   library/zhihuishu-login/browser/sidecar/asr/power-*）。宿主与插件都取同一次 CI 的
   Actions artifact（`cli / linux-x86_64` + `plugins / linux-x86_64`），
   `compose.yaml` / `roll.sh` 退为回滚参考。部署与单元清单见
   `deploy/units/README.md`。

1. **（本分支）引擎可用，但不动部署**：`compose.yaml` / `roll.sh` 原样保留，
   30 个容器照跑。引擎与旧容器共用同一个 `state.db` 也不冲突（账本是新增 kind）。
2. **已成默认**（2026-12-28）：`deploy/compose.yaml` 里 25 个单 job 容器
   （rss/papers/jobs/events、ecard/compshare/jwxt/jwxt-courses、chaoxing-work/
   chaoxing-schedule、class-remind、todo-remind、programs/research/competitions/
   projects/homework/pagewatch、youtube/youtube-review/lecture、obsidian、blog）
   已由 1 个 `engine` 服务承载；**worker / notify / qq 都已并入 `serve`**
   （同一进程跑 API + 后台任务执行器 + 终态通知派发 + QQ 网关；
   `--no-worker` / `--no-notify` / `--qq` 控制）。其余服务（5 个）：
   serve/chaoxing-notes/browser。学习通的签到/作业轮询
   （chaoxing / chaoxing-work / chaoxing-schedule / zhihuishu）也在 engine；
   `chaoxing-notes` 只保留需要独立 HOME 与 vault 的笔记同步。
   回滚用 `deploy/rollback-engine.sh`（停 engine + 按 `schedule run <job>` 逐个拉起
   per-job 容器，无数据迁移）。
3. **换守护**：最后几个容器换成宿主进程 + 监督层；
   `deploy/compose.yaml` 退役。

每一步都能单独回滚：把 `engine run` 换回 `schedule run <job>` 即可。

## 7. 跨平台注意点（这些不改就是空话）

1. **`.so` + dlopen** 在 iOS 不允许、Android 要 16KB 页对齐。引擎本身
   与插件加载解耦（插件没加载时内建 job 仍可跑），但「移动端跑插件」
   必须走 `register_static` + rlib —— ✅ `crates/ru41-client` 已证明可行。
2. **后台唤醒**：iOS `BGTask` 不保证次数 ⇒ 所有时效性必须转成预排本地通知；
   Android 是 WorkManager（≥15min）+ AlarmManager。`JobClock::due` 是纯函数，
   可以直接导给平台调度器，这是它的存在理由。
3. **休眠**：笔记本合盖/手机 doze 期间进程不跑，`last_finished` 落库才能补上
   相位（本分支已做）。
4. **路径与凭据**：✅ 客户端已改用 `dirs` 平台目录 + `keyring` OS 凭据库
   （环境变量仍可覆盖）；宿主二进制的容器默认值不动（生产部署未改）。

## 8. 已验证的「完全不用 Docker」运行路径

```bash
cargo build --manifest-path crates/ru41-client/Cargo.toml --release   # 18MB，只依赖 libc/libm/libgcc
crates/ru41-client/smoke.sh
```

冒烟在**空 HOME + 空 XDG** 的临时目录（无 `.so`、无插件目录、无端口、无 Docker）
里验证 M1 与真实 job：

- 配置只写在 `<config_dir>/ru41/ru41.toml`，不传 `--config`；
- 凭据只写进 OS 凭据库，环境变量全程 unset，`credentials check` 断言
  `source = keyring`（本机桌面走 Secret Service；剥掉 D-Bus 时回退 keyutils）；
- 三个真实插件 job：
  - `obsidian`（本地 bare git 仓库 + vault）：同步、写库、记账本；
  - `jobs`（真实网络抓取）：渲染 `岗位总览.md`，自提交 `[ru41] 岗位总览` 并推远端；
  - `papers`（真实 arXiv 抓取）：按 `plugins.d/papers/config.toml` 的 `[arxiv]` 分类拉取；
- 账本三条都是 `ok`，数据库落在 `<data_dir>/ru41/state.db`。

判据：`crates/ru41-client` 的 10 条单测/集成测试（路径解析纯函数、env 优先、
无凭据库不 panic、静态注册进调度表、tracker 可不经 dlopen 构造）
+ `tests/engine.rs` + `tests/plugins_static.rs`。

## 9. 未做（明确边界）

- 只编入 5 个「纯 HTTP / 本地 git」插件；依赖 Node/Python/ffmpeg 的
  （lecture / youtube / course-brush 等）还没静态化，属于 M3。
  M3 已起步：Office 附件改纯 Rust 提取（`crates/ooxml-text`）、lecture 音频切片
  改纯 Rust（`crates/audio-slice`，ffmpeg 仅作未知格式兜底）、youtube 列表/元数据/
  字幕改纯 HTTP（yt-dlp 降级为兜底），见 §3.1.1；`git` 仍未替换。
- 原生 agent 替换 pi/codex（M3）。
- 移动端目标：已证明「单进程 + 无 dlopen + 平台目录 + 凭据库」可行，差
  `cargo check --target` 与平台打包、后台调度器对接（S0 剩余 / S3）。
- 宿主二进制（`ru41 serve/worker`）仍用容器默认路径与 `/data`：容器部署没动，
  只有静态客户端切换到了平台目录。
- `ru41 service install` 现在覆盖 Linux/macOS/Windows 的用户级常驻；系统级服务
  与开机前启动（未登录）仍依赖桌面会话/linger。
