# Rust SDK（`ru41::api`）

给**其他 Rust 程序**直接调用的稳定入口。CLI、HTTP、QQ/Telegram 与插件共用同一套应用服务；
本模块只负责把「配置 → 存储 → 服务」的装配收口，不复制业务逻辑。

> 插件 ABI 的稳定面是 `crates/ru41-plugin-api`，与本 SDK 独立演进。
> `src/app`、`src/adapters`、`src/bootstrap` 里的其余 `pub` 项仍视为内部面。

## 快速开始

```toml
# Cargo.toml
[dependencies]
ru41 = { path = "../Ru41", default-features = false }
# 需要 HTTP API / PostgreSQL 时再加：
# ru41 = { path = "../Ru41", features = ["http", "postgres"] }
```

```rust
use ru41::{
    api::Ru41,
    domain::todo::{TodoInput, TodoPriority, TodoView},
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ru41 = Ru41::open()?; // 与 CLI 相同的配置查找顺序
    let item = ru41.add_todo(TodoInput {
        title: "写周报".into(),
        priority: TodoPriority::Normal,
        labels: vec![],
        due_at: None,
        remind_at: None,
        source: None,
    })?;
    println!("{}", item.id);
    Ok(())
}
```

完整示例：`examples/embed.rs`；验收测试：`tests/sdk.rs`。

## 显式装配（测试 / 多环境）

```rust
use std::sync::Arc;
use ru41::{
    adapters::database::sqlite::SqliteTaskStore,
    api::{FixedClock, Ru41},
    bootstrap::config::Config,
    ports::storage::TaskStore,
};

let store: Arc<dyn TaskStore> =
    Arc::new(SqliteTaskStore::open(&path.join("state.db"))?);

let ru41 = Ru41::builder()
    .config(Config::default())     // 或自己的 Config
    .store(store)                  // 不设则按 config.store 打开
    .clock(Arc::new(FixedClock(1_700_000_000)))
    .load_plugins(false)           // 默认关闭；需要动态插件再打开
    .build()?;
```

`config_path`、`todo_options`、`warn_unknown_source_keys` 也可显式注入。

## 提供的服务

| 方法 | 返回 | 说明 |
|---|---|---|
| `tasks()` | `TaskService` | 入队、查询、取消、重试、attempts |
| `todos()` | `TodoService` | 待办增删查改、提醒 |
| `events()` | `ScheduleService` | 本地日程缓存增删、周期展开、冲突、提醒 |
| `calendar_cloud()` | `Option<CalendarCloudService>` | 学习通云端日程读写（未配置凭证/Cookie 返回 `None`） |
| `chaoxing_groups()` | `Option<ChaoxingGroupService>` | 学习通群列表/成员/建群/改名（未配置返回 `None`） |
| `secrets()` | `SecretService` | 凭据增删查、解封、`exec` / `exec_blocking`、审计 |
| `interactions()` | `InteractionService` | 交互请求与答复 |
| `knowledge()` | `Option<Arc<KnowledgeService>>` | 知识库索引与检索（未配置返回 `None`） |
| `obsidian()` | `Option<ObsidianService>` | Vault 同步/整理（未配置返回 `None`） |

便利方法（自动带上注入的时钟）：

- `add_todo` / `list_todos`
- `add_event` / `upcoming_events`（先落本地缓存，再写穿/合并学习通云端）
- `upcoming_cloud_events`（学习通云端；未配置返回空）
- `enqueue_task` / `list_tasks`

需要更细的参数（如 `TodoOptions`、`NotifyRoute`）时直接用服务本身的公开方法；
服务方法仍然是 `anyhow::Result`，SDK 便利方法会映射成 [`ApiError`]。

### 学习通云端日程

```rust
let Some(cloud) = ru41.calendar_cloud()? else {
    return Ok(()); // 未配置 [sources.chaoxing] 凭证/Cookie
};
let now = ru41.now();
let events = cloud.list_range(now, now + 7 * 86400)?;   // 未来 7 天
let item = cloud.create("例会", now + 3600, now + 7200)?;
cloud.delete(&item.id)?;
```

- 方法内部是阻塞 HTTP（与 SDK 同步风格一致），适合 CLI/后台工具；
- HTTP 入口是 `/api/v1/calendar/cloud`（内部 `spawn_blocking`）；
- 学习通没有 update，改时间 = delete + create；
- 返回 `CloudEvent`：`id/title/start_time/end_time/starts_at/ends_at`。

### 统一消息接口

```rust
let messages = ru41.messages()?;                 // 按配置注册平台（当前 chaoxing）
let platforms = messages.platforms();            // id + 能力声明
let conversations = messages.list_conversations("chaoxing")?;
let members = messages.list_members("chaoxing", &conversations[0].id)?;
let page = messages.history("chaoxing", &conversations[0].id, 90, 50, None)?;
// page.messages / page.has_more / page.next_before_id
// 上翻：messages.history(..., Some(page.next_before_id.as_deref().unwrap()))
let sent = messages.send_text("chaoxing", &conversations[0].id, "你好")?;
messages.recall("chaoxing", &conversations[0].id, &sent.id)?;
```

- 类型在 `ru41::ports::messaging`（`Conversation` / `ConversationMessage` / …）；
- 会话 `id` 是统一主 id，学习通是 Easemob 数字 id；`native_id` 是 32 位群 id；
- 能力（建群/改名/解散/召回）用 `MessagingCapabilities` 声明，扩展智慧树只加后端。

### 学习通群聊

```rust
let Some(groups) = ru41.chaoxing_groups()? else { return Ok(()); };
let list = groups.list_groups()?;                 // 课程群 + 自建群
let members = groups.list_members(&list[0].id)?;  // 32 位 Chaoxing 群 id
let created = groups.create_group("我的小组")?;   // em_group_id 用于改名/历史/解散
groups.rename_group(&created.em_group_id, "新群名")?;
let msgs = groups.history(&created.em_group_id, 7, 100)?;
let sent = groups.send_text(&created.em_group_id, "大家好")?;
groups.recall_message(&created.em_group_id, &sent.id)?;
groups.dissolve_group(&created.em_group_id)?;
```

- 群列表/成员/建群/改名/历史/解散/发消息/撤回已提供；发消息与撤回由 SDK 内部走环信 WebSocket 代发。
- 邀请/移除成员有代码但**未做生产测试**（等另一测试账号验证）。
- 两套 id：`ChatGroup.id`（32 位）给成员接口；`em_group_id`（数字）给历史/改名/解散/成员管理。

## 凭据安全

`SecretService` 有两条路径：

- `plaintext(selector)`：返回真值。**只给网关出站解封、`secret get --allow-plain`、
  人工排查用**；不要把它接到模型上下文。
- `exec(selectors, command)` / `exec_blocking(...)`：真值注入子进程环境变量
  `RU41_SECRET` / `RU41_SECRET_2`…，stdout/stderr 自动掩码，并写使用审计。
  模型/agent 侧应只拿标识并用这条路径。

`unseal(text)` 与网关出站是同一份实现（`domain::credential::unseal_text`）。

## Flutter / 桌面 UI 接入

Flutter 与 Rust **可以同进程集成**，不需要绕 HTTP。本项目选择的形态是：

- **Flutter UI + Rust 原生库**：Rust 编成 `cdylib`/`staticlib`，通过
  **C ABI + JSON** 暴露（`ru41_open` / `ru41_call` / `ru41_close`）。
  Dart 用 `dart:ffi` 直接绑，返回 JSON 与 HTTP 逐字段一致。
- **Rust 主进程 + Flutter Engine**：用 Flutter embedder 把引擎嵌进 Rust 进程，
  Dart 侧仍通过 FFI 调 Rust（工程量更大，非当前路线）。

两种都以本 SDK 为业务层：FFI 层只做扁平 DTO 转换，不复制业务逻辑。
`ru41 serve` 的 HTTP API 保留给远程客户端、多进程部署与调试，不是 Flutter
同进程方案的前置条件。FFI 的具体契约见 [FFI 契约](ffi-api.md)。

## Feature 开关

| feature | 默认 | 作用 |
|---|---|---|
| `http` | ✅ | `ru41 serve` 的 axum 路由与 OpenAPI |
| `postgres` | ✅ | PostgreSQL 存储适配器 |
| `local-embed` | ❌ | 本地 fastembed/ONNX（知识库） |
| `gateway` | ❌ | `ru41-gateway` 薄壳（polymas） |

`default-features = false` 得到 SQLite + 无 HTTP 的精简库；此时构建 `ru41` 二进制会
在 `serve` 上给出明确错误，而不是编译失败。

## 稳定性与限制

- **API 面**：`ru41::api` 的公开项按 semver 演进；破坏性变更会升 `Cargo.toml` 版本。
  其余 `pub` 模块不承诺稳定。
- **错误**：`ApiError` 在边界区分 `Config` / `Store` / `InvalidInput` / `NotFound` / `Other`；
  内部服务错误保留在 `Other` 的 `anyhow` 链里，不丢上下文。
- **插件**：动态插件是进程级全局注册表（`plugins::LOADED`），`load_all` 幂等；
  同一进程只生效第一次加载结果。SDK 默认不加载插件，显式 `load_plugins(true)` 才加载。
- **异步**：核心服务是同步的；`exec` 是异步，另提供 `exec_blocking`。
- **时钟**：服务方法仍要求显式传 `now`；SDK 便利方法使用注入的 `Clock`。
- **发布**：主 crate 当前 `publish = false`；外部程序用 path/git 依赖。
