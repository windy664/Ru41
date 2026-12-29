---
type: experiment
status: draft
updated: 2026-12-28
tags: [Ru41, docker, engine, scheduling, migration]
---

# 对照实验：一 job 一容器 vs 一个进程跑多 job

> **结论（2026-12-29）**：生产已按这个方向完成去容器化——223 上 0 个 ru41 容器，
> 单引擎进程 + systemd user unit；宿主与插件都来自 CI artifact。本文保留实验数据，
> 部署步骤见 `deploy/units/README.md`，`deploy/compose.yaml` 仅作回滚参考。

> 目的：给「生产灰度替换」一条**可复现的等价路径**——先把 compose 里纯 HTTP 的
> 一批 job 合并成一个进程，量清楚进程数 / 内存 / 耗时，再决定替换。
>
> 全程不碰 Docker：三种形态都是本机进程，配置、数据库、vault 都在临时目录。
>
> 复现：`deploy/compare-engine-vs-containers.sh`

## 1. 实验设置

| 项 | 值 |
|---|---|
| 合并的 job | `jobs`、`papers`、`events`、`rss`（纯 HTTP；`rss` 打本地 feed 服务，不依赖外网） |
| 宿主二进制 | 本分支 `target/debug/ru41`（含 `engine` 子命令） |
| 插件 | 本分支现编的 `.so`：jobs/papers/events/rss（另有 ecard/jwxt/chaoxing 也编了，见 §4） |
| 静态客户端 | `crates/ru41-client`（同一批 job，rlib 编入，无 `.so`） |
| 数据库 | 每个形态独立 `state-*.db`（避免账本互相污染） |
| 采样 | 运行 5 秒后读 `/proc/<pid>/status` 的 `VmRSS`；engine/client 记录整个过程峰值 |
| 环境 | 2026-12-28，Arch Linux x86_64，本机非容器 |

三种形态：

1. **逐容器（现状等价）**：每个 job 一个 `ru41 <job> run` 常驻进程（= 4 个 compose 服务）；
2. **engine**：`ru41 engine run --jobs jobs,papers,events,rss --once`（1 个进程，插件 `.so`）；
3. **静态客户端**：`ru41-client --jobs jobs,papers,events,rss --once`（1 个进程，rlib）。

## 2. 结果（实测）

| 形态 | 进程数 | 采样/峰值 RSS | 一轮耗时 | 调度账本 |
|---|---|---|---|---|
| 逐容器（现状） | **4** | **171 MiB**（4 个进程合计） | —（常驻，无「一轮」概念） | 无 |
| engine（`.so`） | **1** | **61 MiB** | **7.0 s** | 有 |
| 静态客户端（rlib） | **1** | **44 MiB** | **15.1 s** | 有 |

同一轮里 4 个 job 全部 `status=ok`：

```
events   747 ms
jobs    6700 ms   （真实抓取 + JD 补全，最慢的一个）
papers   733 ms
rss        2 ms
```

（客户端一轮更慢是单进程内 4 个 job 共享一个 tokio 与信号量，加上 `jobs`
首轮 JD 补全的网络抖动；`--concurrency 4` 下总时长约等于最慢的那个 job。）

## 3. 能直接替换的证据

- **同一个调度账本**：engine / 客户端跑完 `ru41 engine status` 能读出每个 job 的
  `last_started / last_finished / next_due / last_status / runs`；逐容器模式没有
  跨 job 的相位，只能靠容器重启从零开始。
- **同样的产出**：`jobs` 在两种合并形态下都写了 `岗位总览.md` 并推到本地 bare 远端；
  `papers` / `events` 走真实上游；`rss` 读本地 feed。
- **失败隔离仍然成立**：`tests/engine.rs` 覆盖 panic / 超时 / 单 job 失败不影响其他 job，
  这是「一个容器一个进程」原本由容器 crash 提供的能力，现在是引擎的 task 边界。

## 4. 凭证门控的 job（ecard / jwxt / chaoxing）

本机没有学校账密，这四个 job 在注册表里是 `enabled=false`，原因是配置（不是代码）：

```
chaoxing         enabled=False  note=需 sources.chaoxing 手机号与密码（或 RU41_XXT_PHONE/RU41_XXT_PASSWORD）
chaoxing-work    enabled=False  note=随 sources.chaoxing 凭证启用；作业轮询独立低频（默认 30 分钟）
chaoxing-schedule enabled=False note=需 sources.chaoxing 手机号与密码（或 RU41_XXT_PHONE/RU41_XXT_PASSWORD）
ecard            enabled=False  note=需 sources.ecard 房间信息，以及门户 SSO（sso_base/portal_base + CAS 账密）
jwxt             enabled=False  note=需 sources.jwxt 用户名与密码（或 RU41_JWXT_USERNAME/RU41_JWXT_PASSWORD）
jwxt-courses     enabled=True
events/jobs/papers/rss enabled=True
```

补齐凭证后它们走的是**同一条路径**（`tracker_job` → 引擎 task），不需要改代码或加进程；
替换后容器里对应环境变量改由客户端 `--credential` 从 OS 凭据库注入（见 `crates/ru41-client`）。

## 5. 生产灰度步骤（可回滚）

**`deploy/compose.yaml` 已是 engine 版默认部署**（2026-12-28）：
删掉了 25 个单 job 服务（rss/papers/jobs/events、ecard/compshare/jwxt/
jwxt-courses、chaoxing-work/chaoxing-schedule、class-remind、todo-remind、
programs/research/competitions/projects/homework/pagewatch、youtube/
youtube-review/lecture、obsidian、blog、chaoxing、zhihuishu），并把 `worker` /
`notify` / `qq` 并入 `serve`，换成一个 `engine` 服务（服务数 32 → 5，不含网络）。
本地已用 `docker compose` 跑过（`deploy/verify-engine-compose.sh`）：

- engine 容器一次跑 25 个 job：17 个 `ok`，7 个因缺凭证/配置 `error`
  （ecard/compshare/chaoxing-schedule/class-remind/homework/pagewatch 等）；
- 与「每个 job 一个容器」逐项对比：**25 个 job 的 ok/error 完全一致**
  （`jobs` 有一次上游 408 抖动，重跑后一致），vault 里 8 个 markdown 文件
  内容哈希完全一致；
- 任务数一致；差异只有插件内部游标（不是产出）。

回滚脚本：`deploy/rollback-engine.sh`（按 compose 标签停 engine，再按原挂载/命令
拉起 4 个 per-job 容器；共用 `state.db` 安全）。

1. `docker compose -f deploy/compose.yaml up -d`（默认就是 engine 版）；
2. 先并行跑：engine 与逐容器共用同一个 `state.db`（账本是新增 records kind，不冲突），
   比对各 job 的产出与 `engine status`；
3. 确认后从 compose 里删掉对应的 `schedule run <job>` 容器（一次一批，不要一次删完）；
4. 回滚：停 engine、把删掉的容器加回来即可——**没有数据迁移**。

## 6. 结论与边界

- 合并进程在本机是**确定可行**的，收益是进程数 4→1、内存 ~3.9×→~2.8×（相对逐容器合计）。
- 但「去 Docker」不等于「去依赖」：这 4 个 job 不需要 Node/Python/ffmpeg；
  `lecture`（ffmpeg）、`youtube`（yt-dlp）、`course-brush`（Python sidecar）
  合并进同一进程前要先做 M3 依赖替换，否则只是把外部二进制带进新进程。
- `worker`（agent）暂不合并：单轮可达 30 分钟、要 spawn 子进程、按任务隔离 run_dir。
- 静态客户端比 engine 少 17 MiB（无 libloading/dlopen 与 `.so` 映射），且没有 ABI 握手。
