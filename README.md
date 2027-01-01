<div align="center">

![Ru41 — 把正方教务接进智能体。校园协议的 Rust 后端。](docs/assets/cover.png)

# Ru41

**把正方教务接进智能体。**

Rust 写的校园教务智能体后端：逆向正方教务与周边校园协议，用 **Goose** 当默认 Agent，把课表、办事、消息和提醒接到统一 API。

[![Rust checks](https://github.com/windy664/Ru41/actions/workflows/ci.yml/badge.svg)](https://github.com/windy664/Ru41/actions/workflows/ci.yml)
![Rust](https://img.shields.io/badge/Rust-2024-d99a6c?style=flat-square)
![Agent](https://img.shields.io/badge/Agent-Goose-62bda8?style=flat-square)
![Campus](https://img.shields.io/badge/Campus-正方_%2B_CAS-779fc5?style=flat-square)
![Storage](https://img.shields.io/badge/Storage-SQLite_%2F_PostgreSQL-779fc5?style=flat-square)

[能力](#现在能做什么) · [逆向面](#已经逆向了什么) · [快速开始](#快速开始) · [架构](#如何运转) · [部署](docs/usage.md) · [插件](docs/plugin-development.md)

</div>

## 为什么是 Ru41

教务、学习通、智慧树、办事大厅各自一套登录与接口。Ru41 把这些协议拆清楚，落成可调度的 Rust 宿主，再交给 Goose 做理解与行动。

**宿主管协议、任务与数据；Goose 管分析与工具调用。** 正方教务是主线，周边校园系统按同一套插件与 HTTP 面扩展。

> **开发中 · v0.2**
>
> 已落地：正方课表 / 考试、CAS 自动登录、办事大厅、统一消息（学习通 · 智慧树 · 邮件）、Goose 任务执行、客户端 FFI。长期运行请放在隔离环境。[实现边界 →](docs/core-status.md)

## 现在能做什么

| 场景 | Ru41 提供 | 入口 |
| :--- | :--- | :--- |
| **查课表 / 调停课** | 正方 jwglxt 整学期课表、考试安排、变更 diff、明日课表推送 | [教务课表](docs/sources-jwxt.md) · `/api/v1/timetable` |
| **办事大厅** | ehall 页签 / 卡片 / 表单 schema / 提交 / BPM 人员目录 | [办事卡片](docs/affairs.md) · `/api/v1/affairs` |
| **跟 Agent 说话** | Goose 跑任务：读课表、待办、日程；结果回 QQ / HTTP / 本机通知 | CLI `task` · `/api/v1/tasks` |
| **统一消息** | 学习通群、智慧树 TIM、校园邮件同一套会话 / 历史 / 发送 / 撤回 | [消息 API](docs/frontend-messages-api.md) |
| **签到与作业** | 学习通 / 智慧树 / 微助教监控与聚合提醒 | `plugins/` · [文档索引](docs/README.md) |
| **校园生活** | 水电余额、图书馆检索、校园跑进度、课堂录音转写 | ecard · library · campusrun · lecture |
| **日程与待办** | 本地缓存 + 学习通云端日程；QQ / HTTP / FFI 同口径 | `/api/v1/calendar` · `/api/v1/todos` |
| **客户端嵌入** | 桌面 / 移动 FFI：同进程 API + 引擎，Goose 可进白名单 | [FFI](docs/ffi-api.md) · [跨平台客户端](docs/cross-platform-client.md) |

业务能力以 `plugins/` 下的 cdylib 热插拔；登录态、反爬或真实浏览器场景走 sidecar，与宿主用 JSON / cookie 文件解耦。

## 已经逆向了什么

协议笔记都在 `docs/*-recon.md`，实现落在适配器与插件里——**只读优先，凭证不进仓库**。

| 系统 | 逆向成果 | 文档 |
| :--- | :--- | :--- |
| **正方教务 jwglxt** | CAS（联奕）账密 + 算术验证码本地求解、课表 / 考试接口、会话续期 | [jwxt-recon](docs/jwxt-recon.md) |
| **学习通** | 签到、作业、群聊、云笔记 / 云盘、日程写穿 | [chaoxing-recon](docs/chaoxing-recon.md) |
| **智慧树** | SSO、作业采集、TIM 群聊 / 同学 C2C、刷课协议路径 | [zhihuishu-recon](docs/zhihuishu-recon.md) · [SSO](docs/zhihuishu-sso.md) |
| **微助教** | openid 直连签到与作业 | [teachermate-recon](docs/teachermate-recon.md) |
| **图书馆 libsp** | 检索、馆藏定位、追书 | [library-recon](docs/library-recon.md) |
| **校园卡水电** | 小程序协议读数与低额提醒 | [ecard](docs/ecard-waterfee.md) |
| **ehall / BPM** | 办事表单、传阅人员目录、邮箱密码申请链 | [affairs](docs/affairs.md) · [mail-password](docs/mail-password.md) |

校园生态调研与「HTTP 优先、浏览器兜底」的路线见 [rust-campus-ecosystem](docs/rust-campus-ecosystem.md)。

## 快速开始

### 1. 准备环境

需要支持 **Rust 2024 edition** 的工具链。默认 Agent 是内置的 **Goose**（纯 Rust，无 Node 子进程）。首次运行用 SQLite；模型供应商在配置里填。

```bash
git clone https://github.com/windy664/Ru41.git
cd Ru41
cargo build --locked
cargo run --locked -- init --non-interactive
cargo run --locked -- doctor
cargo run --locked -- backends
```

`init` 幂等创建最小配置与数据库，不覆盖已有文件、不接收密钥。`doctor` 默认离线；`doctor --deep` 才会连库并真实调模型。`backends` 查看已注册底座（默认应看到 `goose`）。

### 不用 Docker：预编译 CLI

CI 的 `cli` job 产出 **Linux x86_64 / macOS 通用 / Windows x86_64** 包。解压后 `./ru41 init --non-interactive` 即可；迁移脚本已内嵌。插件 `.so` / `.dylib` / `.dll` 仍需按目标平台单独编译。

```bash
cargo run --locked -- config check
cargo run --locked -- status
cargo run --locked -- dump
cargo run --locked -- jwxt classes          # 今日课表（需已配置教务）
cargo run --locked -- jwxt classes week
```

### 2. 跑一个 Goose 任务

```bash
cargo run --locked -- task add \
  --key demo:1 \
  --backend goose \
  --prompt "根据今天的课表，列出三件该准备的事"

cargo run --locked -- worker --once
cargo run --locked -- task list
```

```bash
cargo run --locked -- task show <任务ID>
cargo run --locked -- task attempts <任务ID>
```

Worker 会真实调用模型。持续处理用 `cargo run --locked -- worker`。

### 3. 接到日常入口

| 下一步 | 从哪里开始 |
| :--- | :--- |
| 接正方教务 | [jwxt 配置与协议](docs/sources-jwxt.md) |
| QQ 发起任务 / 查课 | [QQ 网关](docs/channels-qq.md) |
| HTTP / OpenAPI | [使用手册 · HTTP API](docs/usage.md#http-api) |
| 宿舍服务器部署 | [Docker / Compose](deploy/README.md) |

[完整手册：常驻、取消、重试与部署 →](docs/usage.md)

## 如何运转

![任务从 CLI、HTTP、QQ 或校园来源进入 Rust 宿主，经排队、脱敏、Goose 分析、校验保存后发送通知。](docs/assets/task-flow.gif)

<sub>任务流程示意 · <a href="docs/assets/task-flow.png">静态版本</a></sub>

| 宿主能力 | 设计方式 |
| :--- | :--- |
| **Agent = Goose** | 默认内置；`AgentBackend` 统一边界，按任务路由 |
| **校园协议可插拔** | 正方 / CAS / 学习通 / 智慧树等适配器 + cdylib 插件 |
| **存储可替换** | SQLite / PostgreSQL，业务与库隔离 |
| **执行可追踪** | 任务 · 运行 · 尝试；租约、退避、取消 |
| **隐私边界** | 调模型前替换为同类假值，输出回填；映射只留内存 |
| **状态可订阅** | 持久化事件、SSE、可靠消费者 |

<details>
<summary><strong>展开核心架构图与职责边界</strong></summary>

![核心架构：应用服务将任务持久化，Worker 经过脱敏调用 Goose，校验回填并保存结果，通知与事件独立对外提供结果。](docs/assets/architecture.png)

**Task** 是工作目标，**AgentRun** 是一次 Goose 运行，**Interaction** 是需要用户补充的交互。运行成功不等于任务成功。

脱敏不等于完整隔离：回填结果与运行日志仍按私人数据管理。默认数据在 `.ru41/state.db` 与 `.ru41/runs/`。

[Agent 架构](docs/agent-architecture.md) · [底座契约](docs/agent-backends.md) · [核心状态](docs/core-status.md)

</details>

## 按自己的方式部署

从 [ru41.example.toml](ru41.example.toml) 复制核心配置；插件从 `plugins/<名>/config.example.toml` 落到 `plugins.d/<名>/config.toml`。优先级：**CLI → 环境变量 → 插件本地配置 → 插件配置 → 主配置 → 默认值**。

| 可选项 | 默认 | 扩展 |
| :--- | :--- | :--- |
| Agent | **Goose**（内置） | [底座契约](docs/agent-backends.md) |
| 模型服务 | 配置中的供应商端点 | [自定义模型 API](docs/usage.md#自定义模型-api) |
| 数据库 | SQLite | [PostgreSQL](docs/usage.md#存储选择) |
| 运行方式 | 本机 CLI / 单进程 engine | [Docker](deploy/README.md) · [进程模型](docs/process-model.md) |
| 外部集成 | CLI / QQ / HTTP | [OpenAPI](docs/usage.md#http-api) · [FFI](docs/ffi-api.md) |

凭证只走环境变量；`ru41.toml` 已被 Git 忽略。

## 参与开发

新增校园能力优先做 **动态插件**（`plugins/` 独立 crate → `.so` 热插拔）。渠道放 `channels/`；协议适配放 `adapters/`。

| 目录 | 职责 |
| :--- | :--- |
| [`crates/ru41-plugin-api/`](crates/ru41-plugin-api/) | 宿主 ↔ 插件稳定边界 |
| [`src/domain/`](src/domain/) · [`src/app/`](src/app/) | 领域规则与用例 |
| [`src/ports/`](src/ports/) · [`src/adapters/`](src/adapters/) | 接口与教务 / CAS / 消息 / Goose 适配 |
| [`src/runtime/`](src/runtime/) · [`src/privacy/`](src/privacy/) | 执行、通知、脱敏 |
| [`plugins/`](plugins/) | 业务附属（jwxt / chaoxing / zhihuishu / ecard / library …） |
| [`src/channels/`](src/channels/) | QQ / 飞书等渠道 |
| [`src/ingress/`](src/ingress/) | HTTP API 与装配入口 |

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

测试使用模拟 Agent 或本地假进程，不调用付费模型。上手请先读 [工程约定](docs/conventions.md) 与 [onboarding](docs/onboarding.md)。

## 继续阅读

| 了解方向 | 使用系统 | 扩展系统 |
| :--- | :--- | :--- |
| [产品设计](docs/product-design.md) | [使用与配置手册](docs/usage.md) | [插件开发](docs/plugin-development.md) |
| [教务协议](docs/jwxt-recon.md) | [部署指南](deploy/README.md) | [Agent 底座](docs/agent-backends.md) |
| [核心状态](docs/core-status.md) | [全部文档](docs/README.md) | [FFI / 客户端](docs/ffi-api.md) |

---

<div align="center">

**Ru41 · 把正方教务接进智能体。**

[返回顶部](#ru41) · [报告问题](https://github.com/windy664/Ru41/issues) · [开发路线](docs/roadmap.md)

</div>
