# Ru41 FFI 契约（C ABI + JSON，v1 草案）

> 状态：**评审稿，未实现**。
> 目标读者：Ru41 后端实现者、Flutter 前端团队。
> 评审通过后再落 `crates/ru41-ffi`；本文件是验收依据。

## 0. 一句话

FFI 是「另一种传输」，不是「另一套接口」：**成功响应的 JSON 与 HTTP `/api/v1`
逐字段相同**，前端 `TaskItem.fromJson` / `TodoItem.fromJson` 不用分传输。

```
            ┌─ HTTP + JSON ──┐
前端 models ◄────────────────┤                    ├── 同一份 DTO
            └─ C ABI + JSON ─┘
```

## 1. 范围边界（先看这一节）

### 1.1 v1 暴露的能力

FFI v1 只做**瘦核心**：SQLite 上的个人数据读写，不跑 Agent、不加载插件、不起 HTTP。

| 能力 | FFI v1 | HTTP `/api/v1` |
|---|---|---|
| 待办 `todos.*` | ✅ | ✅ |
| 日程 `calendar.*` | ✅ | ✅ |
| 任务存储 `tasks.*`（入队/查询/取消/重试，不执行） | ✅ | ✅ |
| 交互存储 `interactions.*`（查询/答复） | ✅ | ✅ |
| 本地变更通知 `ru41_subscribe` | ✅（仅同 handle） | ✅（SSE，持久化） |
| 元信息 `meta.status` | ✅ | 部分 |
| Agent 执行 / Worker | ✅ 经 `local.start`（§10.5） | ✅ |
| 插件 / `schedule` / 通知渠道 | ✅ 经 `local.start`（静态插件 + 本地通知） | ✅ |
| 知识库 `knowledge.search` | ❌（需要嵌入模型） | ✅ |
| 凭据 `secret` | ❌（只走 CLI） | ❌ |
| Obsidian / Vault / Git | ❌ | ✅ |
| `ru41 serve` / OpenAPI | ❌ | ✅ |

> **2027-01-01 更新**：客户端化 C1 之后，FFI 除了瘦核心读写的 21 个方法，
> 还能用 `local.start` 在进程内起完整的 `ru41 serve`（回环 HTTP + Agent +
> 可选调度），前端走现有 40 个 HTTP 方法。下面的「v1 为什么这么切」保留为历史
> 决策记录；能力对照以上表与 §10.5 为准。

### 1.2 为什么这么切

- **iOS 只允许静态链接**：Rust 代码会被编进 App 包，没有 `dlopen`，27 个 cdylib 插件的
  运行时模型在 iOS 上不成立。
- **体积**：tokio + SQLite + 插件 + embedding 模型不适合塞进移动端。
- **安全**：凭据、通知渠道、Agent 执行留在服务端/CLI 边界。
- **一致性**：v1 暴露的 `todos/calendar/tasks/interactions` 都是 SQLite 读写，
  和 HTTP 共用同一套 `app::*` 服务与 DTO。

> 前端如果只需要「本机待办/日程」，FFI 就够了；聊天/Agent/知识库走 HTTP。
> 两套传输可以并存，由前端 `Transport` 抽象切换。

### 1.3 FFI v1 不做的

- 不跑 `worker`、不启动 Agent、不加载 `.so` 插件；
- 不提供 HTTP 服务、不监听端口；
- 不支持 PostgreSQL（`ru41_open` 遇到 postgres 配置返回 `unavailable`）；
- 不监听其他进程的数据库变更（见 5.3）；
- 不暴露凭据明文、不暴露 `secret exec`。

## 2. ABI 版本与符号

```c
#ifndef RU41_FFI_H
#define RU41_FFI_H

#include <stdint.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct Ru41Handle Ru41Handle;

// 回调只做唤醒；具体变化用 ru41_take_changes 取位掩码。
typedef void (*ru41_event_cb)(void *user_data);

// change 位掩码
#define RU41_CHANGE_TODOS         (1u << 0)
#define RU41_CHANGE_CALENDAR      (1u << 1)
#define RU41_CHANGE_TASKS         (1u << 2)
#define RU41_CHANGE_INTERACTIONS  (1u << 3)

// 启动时先对版本；不匹配就拒绝加载。
uint32_t ru41_abi_version(void);

// 打开一个瘦核心句柄。config_json 可为 NULL/空串（使用默认配置）。
int32_t ru41_open(const char *config_json, Ru41Handle **out_handle);

// 同步调用。必须在后台 isolate/线程调用，禁止 UI 线程。
// 成功：out_resp = 与 HTTP 相同的 JSON body；失败：错误 JSON。
int32_t ru41_call(Ru41Handle *handle, const char *request_json, char **out_resp);

int32_t ru41_close(Ru41Handle *handle);

// 释放 ru41_call / ru41_open 错误路径分配的字符串。NULL 安全。
void ru41_free_string(char *s);

// 订阅本地变更事件；回调可从任意后台线程到达。
int32_t ru41_subscribe(
    Ru41Handle *handle,
    ru41_event_cb cb,
    void *user_data,
    uint64_t *out_sub_id);

int32_t ru41_unsubscribe(Ru41Handle *handle, uint64_t sub_id);

// 取出并清零变更位掩码；回调内也可以安全调用。
uint32_t ru41_take_changes(Ru41Handle *handle);

#ifdef __cplusplus
}
#endif

#endif /* RU41_FFI_H */
```

### 2.1 版本号

- `ru41_abi_version()` 返回 `2`。
- **任何**破坏性变更都要 `+1`：符号签名、JSON 字段/类型/语义、错误码、事件类型。
- 前端启动时比较 `== 2`；不匹配直接拒绝，不尝试兼容。
- v1 → v2：事件回调从 `void (*)(const char*, void*)` 改为无载荷
  `void (*)(void*)`，新增 `ru41_take_changes`（修复 NativeCallable 异步投递的
  use-after-free）。
- 非破坏性新增（新方法、新可选字段）不升版本，但要在本文档记录。

## 3. 内存与所有权

### 3.1 规则

| 对象 | 谁分配 | 谁释放 | 说明 |
|---|---|---|---|
| `Ru41Handle *` | Rust | `ru41_close` | 一个进程一个句柄（v1） |
| `char *out_resp` | Rust | `ru41_free_string` | **禁止**用 libc `free()`/Dart 自己的 allocator 释放 |
| 事件回调里的 `event_json` | Rust（借用） | Rust | 只在回调期间有效，需复制 |
| `config_json` / `request_json` | 前端 | 前端 | Rust 只读，不接管 |

### 3.2 为什么不让前端给缓冲

Windows 上跨 CRT 释放是真实会炸的点。v1 采用「Rust 分配 + Rust 释放」：

```c
char *resp = NULL;
int32_t rc = ru41_call(handle, req, &resp);
// 使用 resp ...
ru41_free_string(resp);
resp = NULL;
```

- `ru41_free_string(NULL)` 是 no-op。
- 同一指针只能释放一次。
- 失败路径也会尽量写错误 JSON；只有分配失败时 `out_resp` 为 `NULL`，此时 `rc = 7`。
- 回调里的字符串**不要**传给 `ru41_free_string`。

## 4. 阻塞与线程模型

### 4.1 阻塞语义与超时上界

- v1 **不提供** `ru41_call_async` / 完成回调。
- `ru41_call` 是同步调用；允许阻塞（SQLite 锁、迁移、大列表）。
- **禁止在 Flutter UI isolate / 主线程调用**。前端应在后台 isolate 调用，
  或至少放进 `Isolate.run`。
- `ru41_open` 也可能阻塞（打开数据库、执行迁移），启动阶段放后台。

| 入口 | 超时上界 | 超时返回 | 可重试 |
|---|---:|---|---|
| `ru41_open` | 60s | `busy`（10） | 是 |
| `ru41_call`（单次） | 10s | `busy`（10） | 是 |
| `ru41_close` | 5s | `busy`（10） | 是 |
| `ru41_subscribe` / `ru41_unsubscribe` | 5s | `busy`（10） | 是 |

- SQLite `busy_timeout = 5000ms`（与现有 `SqliteTaskStore` 一致）。
- `ru41_call` 的超时由 FFI 层看门狗强制：超过 10s 返回 `busy`，并将该 handle
  标记为 `poisoned`；后台调用返回前，后续调用一律 `busy`，避免并发写同一连接。
- 超时**不代表操作一定没生效**：前端收到 `busy` 后应重新拉取列表确认，
  不要盲目重放写操作（除非请求带幂等键，如 `tasks.enqueue.key`）。
- 文件系统/磁盘挂起属于不可控故障；10s 看门狗只保证前端不被无限阻塞。

### 4.2 线程安全

- **句柄只能在创建它的 isolate 内使用；`Pointer` 不可跨 isolate 传递。**
  Dart 的 `Pointer` 跨 isolate 后生命周期与 GC 语义都不可靠，v1 直接禁止。
- **单 handle 单 isolate**：`Ru41Handle *` 不得跨 isolate 共享，不得并发调用
  `ru41_call`。前端用队列/互斥串行化。
- 一个进程只允许一个 handle（v1）。重复 `ru41_open` 返回 `busy`（`10`）。
- 事件回调从 Rust 管理线程到达，**不一定**是调用 `ru41_call` 的线程。
  Flutter 侧用 `NativeCallable.listener` 接收，回调里只做入队，禁止阻塞。
- **禁止在事件回调里同步调用 `ru41_call` / `ru41_close` / `ru41_unsubscribe`**（会死锁）。
- 回调里可以安全调用 `ru41_take_changes`（只读写原子位掩码）。
- `ru41_close` 要求：没有进行中的 `ru41_call`、没有未取消的订阅；否则返回 `busy`。

## 5. `ru41_open` 配置

`config_json` 是单个 JSON 对象；`NULL` 或空串等价于 `{}`。

```json
{
  "config_path": "/abs/path/ru41.toml",
  "db_path": "/abs/path/state.db",
  "todo_offset_minutes": 480,
  "default_backend": "pi"
}
```

| 字段 | 必填 | 说明 |
|---|---|---|
| `config_path` | 否 | 读取 Ru41 配置（`[store]`/`[todo]`/`[agent]`）；**不加载插件** |
| `db_path` | 否 | 覆盖 SQLite 路径；必须是绝对路径 |
| `todo_offset_minutes` | 否 | 覆盖时区偏移，默认 `+480`（+08:00） |
| `default_backend` | 否 | `tasks.enqueue` 未带 backend 时使用，默认 `pi` |

规则：

- `config_path` 与 `db_path` 都为空时，使用 Ru41 默认查找顺序（桌面可用；移动端不建议）。
- 移动端必须传绝对 `db_path`，不要依赖 cwd。
- 只支持 SQLite；配置为 postgres 时返回 `unavailable`。
- 未知字段直接拒绝（`invalid_argument`），避免拼写错误静默生效。
- 打开时执行数据库迁移；前端应在 UI 启动前完成一次 `ru41_open`。
- **失败契约**：`ru41_open` 返回非 0 时，必须把 `*out_handle` 置为 `NULL`；
  前端只有在返回 0 且 `*out_handle != NULL` 时才可使用句柄。
- **关闭契约**：`ru41_close` 成功后句柄立即失效，内存由 Rust 释放；前端必须把
  自己的 `Pointer` 置空，之后再调用任何符号都是未定义行为。

## 6. `ru41_call` 请求与响应

### 6.1 请求

```json
{
  "method": "todos.list",
  "params": { "view": "all", "limit": 100 }
}
```

- `method` 必填，稳定字符串。
- `params` 可省略，等价于 `{}`。
- 未知 `method` → `unknown_method`（`3`）。
- 未知参数 → `invalid_argument`（`1`）；v1 严格拒绝未知字段。

### 6.2 成功响应

`ru41_call` 返回 `0`，`out_resp` 是**与 HTTP 相同的 JSON body**：

| 方法 | 对应 HTTP | 响应 body |
|---|---|---|
| `todos.list` | `GET /api/v1/todos?view=&limit=` | `TodoItem[]` |
| `todos.overview` | `GET /api/v1/todos/overview` | `TodoOverview` |
| `todos.create` | `POST /api/v1/todos` | `TodoItem` |
| `todos.complete` | `POST /api/v1/todos/{id}/complete` | `TodoItem` |
| `todos.cancel` | `POST /api/v1/todos/{id}/cancel` | `TodoItem` |
| `todos.restore` | `POST /api/v1/todos/{id}/restore` | `TodoItem` |
| `todos.postpone` | `POST /api/v1/todos/{id}/postpone` | `TodoItem` |
| `todos.rename` | `POST /api/v1/todos/{id}/rename` | `TodoItem` |
| `calendar.list` | `GET /api/v1/calendar?days=&limit=` | `EventOccurrence[]` |
| `calendar.today` | `GET /api/v1/calendar/today` | `EventOccurrence[]` |
| `calendar.conflicts` | `GET /api/v1/calendar/conflicts?start=&end=` | `EventOccurrence[]` |
| `calendar.create` | `POST /api/v1/calendar` | `EventItem` |
| `calendar.cancel` | `POST /api/v1/calendar/{id}/cancel` | `EventItem` |
| `tasks.list` | `GET /api/v1/tasks?limit=` | `TaskDto[]` |
| `tasks.get` | `GET /api/v1/tasks/{id}` | `TaskDto` |
| `tasks.enqueue` | `POST /api/v1/tasks` | `TaskDto` |
| `tasks.cancel` | `POST /api/v1/tasks/{id}/cancel` | `TaskDto` |
| `tasks.retry` | `POST /api/v1/tasks/{id}/retry` | `TaskDto` |
| `interactions.list` | `GET /api/v1/interactions` | `Document[]` |
| `interactions.reply` | `POST /api/v1/interactions/{id}/reply` | `{}`（HTTP 实现时统一返回空对象，避免空体） |
| `meta.status` | 无 | `{ "abi_version": 2, "db_path": "...", "todo_offset_minutes": 480, "default_backend": "pi", "worker_active": false, "task_running": false }` |

> `tasks.*` 只读写数据库，不执行任务；执行仍由 `ru41 worker` 或远端服务负责。
> 没有 worker 时任务会停在 `queued`，这是预期行为。
>
> `meta.status.task_running`（兼容字段 `worker_active`）的判定：存在
> `status='running'` 且 `lease_until > now` 的任务（即当前有任务在跑）。
> 它**不**代表执行器进程是否存活；空闲时为 false。FFI 不启动 worker，只如实反映共享库的状态；
> 同一进程内没有 worker 时它表示「另一个进程的 worker 正在跑」。

字段命名、类型、枚举值与 HTTP 完全一致；两者都走同一套 `serde` DTO。

### 6.3 参数明细

```json
{ "method": "todos.list", "params": { "view": "today", "limit": 100 } }
{ "method": "todos.create", "params": {
    "title": "写周报", "priority": "normal", "labels": ["工作"],
    "due_at": 1730000000, "remind_at": 1729990000 } }
{ "method": "todos.complete", "params": { "id": "td_xxx" } }
{ "method": "todos.postpone", "params": { "id": "td_xxx", "due": "明天" } }
{ "method": "todos.rename", "params": { "id": "td_xxx", "title": "新标题" } }

{ "method": "calendar.list", "params": { "days": 7, "limit": 100 } }
{ "method": "calendar.create", "params": {
    "title": "组会", "starts_at": 1730003600, "ends_at": 1730007200,
    "location": "线上", "recurrence": "none" } }
{ "method": "calendar.conflicts", "params": { "start": 1730000000, "end": 1730007200 } }

{ "method": "tasks.enqueue", "params": { "key": "ui:1", "prompt": "你好", "backend": "pi" } }
{ "method": "tasks.get", "params": { "id": 123 } }

{ "method": "interactions.list", "params": {} }
{ "method": "interactions.reply", "params": { "id": "int_xxx", "response": { "decision": "accept" } } }
```

- `todos.list.view`：`today|recent|long_term|overdue|inbox|completed|all`，默认 `all`。
  `completed` 只返回已完成（不含取消/未完成），按完成时间倒序——「最近完成的 N 条」用它配 `limit`；
  不设时间窗口（QQ `#` 清单的「近 7 天已完成、最多 5 条」是插件侧展示规则，与这里不同）。
- `limit` 默认 `100`，范围 `1..500`（tasks 为 `1..1000`）。
- `todos.postpone.due` 与 CLI 同一套文本解析（`今天/明天/N天后/YYYY-MM-DD…`）。
- **时区偏移单位统一为「分钟」**：`ru41_open.todo_offset_minutes`、`meta.status.todo_offset_minutes`
  都是分钟；Rust 内部 `TodoOptions.offset_seconds` 由 FFI 层换算。HTTP 配置 `[todo].utc_offset_minutes`
  本来就是分钟，不再出现 seconds/minutes 混用。
- `calendar.create.recurrence`：`"none"` 或 `{"weekly":{"weekday_mask":N}}`。
- 写入的 `source.channel` 统一为 `"api"`（HTTP/FFI 共用同一 DTO）；前端不要依赖它区分传输。
- `tasks.enqueue` 只校验 key/prompt 与 backend 非空，不校验 backend 是否在宿主注册
  （FFI 瘦核心没有 `BackendRegistry`）；HTTP 会返回 `unknown_backend`，这是刻意的差异。

## 7. 错误模型

### 7.1 返回码

| rc | code | 含义 |
|---:|---|---|
| 0 | — | 成功 |
| 1 | `invalid_argument` | 参数缺失/类型错/未知字段 |
| 2 | `invalid_json` | 请求或配置不是合法 JSON |
| 3 | `unknown_method` | method 不认识 |
| 4 | `not_found` | 目标不存在 |
| 5 | `conflict` | 状态冲突（已取消、已答复、重复打开） |
| 6 | `unavailable` | 能力不可用（postgres、知识库未配置等） |
| 7 | `internal` | 内部错误（IO/DB/分配失败） |
| 8 | `panic` | Rust panic 被 `catch_unwind` 拦住 |
| 9 | `abi_mismatch` | 版本不匹配 |
| 10 | `busy` | 已有 handle、并发调用、订阅未清、SQLite 锁超时 |
| 11 | `response_too_large` | 响应超过 8 MiB |
| 12 | `request_too_large` | 请求超过 1 MiB |
| 13 | `unauthorized` | HTTP 401；FFI v1 不返回 |
| 14 | `forbidden` | HTTP 403；FFI v1 不返回 |
| 15 | `rate_limited` | HTTP 429；FFI v1 不返回 |
| 16 | `timeout` | HTTP 504；FFI 超时统一用 `busy` |

### 7.2 错误 JSON

`rc != 0` 时，`out_resp` 统一为：

```json
{
  "error": {
    "code": "not_found",
    "message": "todo td_xxx not found",
    "retryable": false
  }
}
```

- 前端**只按 `code` 分支**；`message` 仅用于日志/提示，可能变化。
- `retryable`：`true` 仅表示「同一请求稍后重试可能成功」（如 `busy`/临时 DB 锁）。
- **panic 不穿过 FFI 边界**：每个符号入口包 `catch_unwind`，返回 `8` + `panic` 错误 JSON。
- HTTP 错误体将在同一版本对齐为：

```json
{ "error": { "code": "not_found", "message": "...", "retryable": false } }
```

### 7.3 HTTP 状态码 → code 映射

实现时 HTTP 与 FFI 共用同一份 `code` 字符串；前端只解析 `code`。

| HTTP status | code | retryable |
|---:|---|---|
| 400 | `invalid_argument` / `invalid_json` | 否 |
| 401 | `unauthorized` | 否 |
| 403 | `forbidden` | 否 |
| 404 | `not_found` | 否 |
| 409 | `conflict` | 否 |
| 413 | `request_too_large` | 否 |
| 422 | `invalid_argument` | 否 |
| 429 | `rate_limited` | 是 |
| 500 | `internal` | 否 |
| 503 | `unavailable` | 否 |
| 504 | `timeout` | 是 |

- HTTP 侧在错误响应体里也带 `code`；`message` 可与 FFI 不同，但同一错误类必须同 `code`。
- 现有测试只检查 message 子串，不受 body 结构调整影响；前端需要同步改成读 `.error.code`。

## 8. 编码与体积上限

- 所有 C 字符串：UTF-8，NUL 结尾；NUL 不计入内容。
- JSON 内部不得包含裸 NUL。
- 前端传的 `config_json` / `request_json` 由 Rust 只读解析，不修改。
- 返回字符串由 Rust 分配，长度以 NUL 为准；v1 不提供长度版本。
- 如果前端语言默认 UTF-16（Dart `String`），`dart:ffi` 侧需显式转 UTF-8。

| 项 | 上限 | 超限 |
|---|---:|---|
| `config_json` | 1 MiB | `request_too_large`（12） |
| `request_json` | 1 MiB | `request_too_large`（12） |
| 单次响应 JSON | 8 MiB | `response_too_large`（11） |
| 事件回调 | 无载荷 | 只有唤醒，不传字符串 |

- 8 MiB 按 UTF-8 字节数算，不是字符数。
- 超限时 `out_resp` 仍是合法错误 JSON，前端可正常解析。
- `todos.list` / `calendar.list` 的 `limit` 上限 500，正常情况下不会接近 8 MiB；
  上限是防御性的，不是分页替代。

## 9. 事件订阅（无载荷唤醒 + 位掩码）

### 9.1 符号

```c
typedef void (*ru41_event_cb)(void *user_data);

int32_t ru41_subscribe(
    Ru41Handle *handle,
    ru41_event_cb cb,
    void *user_data,
    uint64_t *out_sub_id);

int32_t ru41_unsubscribe(Ru41Handle *handle, uint64_t sub_id);

uint32_t ru41_take_changes(Ru41Handle *handle);
```

### 9.2 为什么回调不带载荷

Dart 的 `NativeCallable.listener` 是**异步投递**：回调返回后，Dart isolate 才真正
执行；任何借用指针（包括回调参数里的 `const char*`）此时都已释放。v1 的
`event_json` 因此存在 use-after-free，实测 `FormatException` 并杀死 isolate。

v2 改为：

- 回调只做唤醒，签名为 `void (*)(void *user_data)`，**没有任何字符串/指针载荷**；
- 后端用一个原子位掩码记录变化；
- 前端在回调里只入队，然后在自己的 isolate 里调用 `ru41_take_changes` 取具体变化。

### 9.3 位掩码

| bit | 常量 | 含义 |
|---:|---|---|
| 0 | `RU41_CHANGE_TODOS` | 待办有写入 |
| 1 | `RU41_CHANGE_CALENDAR` | 日程有写入 |
| 2 | `RU41_CHANGE_TASKS` | 任务有写入 |
| 3 | `RU41_CHANGE_INTERACTIONS` | 交互有写入 |

- `ru41_take_changes` **原子地**返回当前掩码并清零；`0` 表示没有新变化。
- 多个写入会合并成一个掩码；前端应按位重新拉取对应列表。
- 回调可能重复、可能合并；不要把它当计数。
- 推荐循环：`while ((mask = take_changes(h)) != 0) { refresh(mask); }`，
  避免「取完掩码后又有新写入」丢失。
- 仅在**通过同一 handle** 成功执行对应写操作后置位；不监听其他进程写入。
- 回调线程由 Rust 管理；`NativeCallable.listener` 异步执行也安全。
- 回调内**可以**调用 `ru41_take_changes`（原子操作，无锁）；但禁止同步调用
  `ru41_call` / `ru41_close` / `ru41_unsubscribe`。
- `ru41_unsubscribe` 会等待正在执行的回调返回；不要在回调内调用。

## 9.x 移动端静态插件（`static-plugins`）

iOS 不允许 `dlopen`，Android 也不该依赖 `.so` 分发。`crates/ru41-ffi` 提供
`--features static-plugins`：把 obsidian / jobs / events / papers / rss 五个插件以
rlib 编进来，`ru41_open` 时通过 `ru41::plugins::register_static` 注册
（与 `crates/ru41-client` 同一机制）。默认关闭；CI 的 `mobile / *` 两个 leg 都用
这个 feature 编，保证「移动端插件也能跨平台过编译」。

## 10. 平台形态

| 平台 | 产物 | 链接方式 | 注意 |
|---|---|---|---|
| Linux x86_64/aarch64 | `libru41_ffi.so` | 动态 | 用 `LD_LIBRARY_PATH` 或 rpath |
| Windows x86_64 | `ru41_ffi.dll` | 动态 | 必须用 `ru41_free_string` 释放 |
| macOS arm64/x86_64 | `libru41_ffi.dylib` | 动态 | 签名/公证 |
| Android arm64-v8a/x86_64 | `libru41_ffi.so` | 动态 | 放 `jniLibs/<abi>/`；16KB page |
| iOS device arm64 | `libru41_ffi.a` | **静态** | 编进 App，不能 `dlopen` |
| iOS simulator arm64/x86_64 | `libru41_ffi.a` | **静态** | 打包成 XCFramework 双 slice |

### 10.1 Android 16KB page

Android 15 起部分设备使用 16KB 内存页；只按 4KB 对齐的 `.so` 会加载失败。

- 用 NDK r28+（默认 16KB 对齐）或显式链接参数：
  `-Wl,-z,max-page-size=16384 -Wl,-z,common-page-size=16384`；
- 构建后用 `llvm-readelf -l libru41_ffi.so | grep LOAD` 检查 `Align` 为 `0x4000`；
- 同时交付 `arm64-v8a` 与 `x86_64`（模拟器）；
- 不要用 `strip` 改坏对齐；strip 后重新检查。

### 10.2 macOS Frameworks / rpath

Flutter macOS 会把动态库放进 `Contents/Frameworks`：

- 产物 `libru41_ffi.dylib` 的 install name 设为
  `@rpath/libru41_ffi.dylib`；
- App 的 `LC_RPATH` 包含 `@executable_path/../Frameworks`；
- 把 dylib 放进 `Contents/Frameworks/`，不要放 `Contents/MacOS/`；
- 签名顺序：先签 dylib，再签 App；公证前用 `codesign --verify --deep --strict` 检查；
- 如果前端用 Xcode 的 Embed Frameworks，确保 `Code Sign On Copy` 打开。

### 10.3 iOS XCFramework 双 slice

- device：`aarch64-apple-ios`
- simulator：`aarch64-apple-ios-sim` + `x86_64-apple-ios`
- 用 `xcodebuild -create-xcframework` 合并成 `ru41_ffi.xcframework`；
- 只交付静态 `.a`，不交付 `.dylib`；iOS 不允许 App 动态加载；
- 静态链接意味着**没有插件运行时、没有 worker 子进程**，FFI 只做瘦核心（见第 1 节）。

### 10.4 构建

- 统一 `--no-default-features`（SQLite、无 HTTP/Postgres），避免把 axum/postgres 带进 App。
- Android：`cargo ndk -t arm64-v8a -t x86_64 build --release`（cdylib `.so`）；
  必须钉 16KB 页（见 §10.1）。
- iOS：`cargo build --target aarch64-apple-ios --release` 等，再 `xcodebuild -create-xcframework`。
- 交付物附 `include/ru41_ffi.h` 与本文档。

CI 已经替你做这两件事（`.github/workflows/ci.yml` 的 `mobile / android-*` 与
`mobile / ios`，push 到 main / 打 tag 时跑，PR 不跑）：

```bash
# Android arm64（x86_64 同形，换 target 即可）—— NDK r28c 的 clang 当整条工具链
triple=aarch64-linux-android
upper=$(printf '%s' "$triple" | tr 'a-z-' 'A-Z_')
cc="$(command -v "${triple}24-clang")"
export "CC_${upper}=$cc" "AR_${upper}=$(command -v llvm-ar)"
export "CARGO_TARGET_${upper}_LINKER=$cc"
export RUSTFLAGS="-C link-arg=-Wl,-z,max-page-size=16384 -C link-arg=-Wl,-z,common-page-size=16384"
cargo rustc --locked --release --manifest-path crates/ru41-ffi/Cargo.toml \
  --lib --crate-type cdylib --target "$triple" --features static-plugins,agent
# 验收：llvm-readelf -l .../libru41_ffi.so | grep LOAD  ⇒ 每段 Align 都是 0x4000

# iOS：device + simulator 静态库 → XCFramework
for t in aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios; do
  cargo rustc --locked --release --manifest-path crates/ru41-ffi/Cargo.toml \
    --lib --crate-type staticlib --target "$t" --features static-plugins,agent
done
lipo -create .../aarch64-apple-ios-sim/release/libru41_ffi.a \
             .../x86_64-apple-ios/release/libru41_ffi.a \
  -output .../ios-sim/release/libru41_ffi.a
xcodebuild -create-xcframework \
  -library .../aarch64-apple-ios/release/libru41_ffi.a -headers crates/ru41-ffi/include \
  -library .../ios-sim/release/libru41_ffi.a          -headers crates/ru41-ffi/include \
  -output .../Ru41.xcframework
```

CI 产物（Actions artifact，留 30 天）：`ru41-ffi-android-arm64`、
`ru41-ffi-android-x86_64`（各一个 `libru41_ffi.so`）、
`ru41-ffi-ios-xcframework`（`ru41-ffi-ios.xcframework.zip`）。


## 10.5 进程内本地栈（C1，2027-01-01 落地）

> 前文 §1 的「FFI 只做瘦核心、不跑 Agent、不起 HTTP」是 **v1 的历史口径**。
> 现在 Agent 是 **feature `agent`**（默认关）：完整客户端构建用
> `--features static-plugins,agent`；OHOS 等先只做数据面时可以不带 agent，
> 依赖图里也就没有 `aws-lc-sys`（goose 的 rustls 是它的唯一来源）。
> 客户端化（C1）之后，FFI 仍然是瘦核心的**写入口**，但多了一个可选能力：
> **在 App 进程内起一整台 `ru41 serve`**，监听 `127.0.0.1`，前端改走 HTTP。

### 10.5.1 为什么要它

前端实际使用 40 个方法，FFI v1 只实现了 21 个（缺 affairs / messages /
zhihuishu 登录 / backends / 课表，以及 SSE 与附件）。与其把接口实现两遍，
不如复用已经稳定的 HTTP 面：`runtime::local::start` 把存储、消息/日程/办事服务、
Agent 执行器（`DirectChat`）、可选调度引擎装配在**同一进程**里，只绑回环地址。

### 10.5.2 方法

| 方法 | 参数 | 返回 |
|---|---|---|
| `local.start` | `{ port?, token?, engine?, jobs?, once?, interval_secs?, concurrency?, timeout_secs? }` | `{ running, base_url, token, port, jobs }` |
| `local.status` | `{}` | 同上；未启动时 `{ running: false }` |
| `local.stop` | `{}` | `{ stopped, running: false }` |
| `engine.status` | `{}` | 调度账本数组（`next_due` / `due_in_secs`，平台后台据此唤醒）；HTTP 同口径 `GET /api/v1/engine/status` |
| `notifications.list` | `{ limit?, since? }` | 本机通知数组（最新在前） |
| `notifications.read` | `{ id }` | `{ id, read: true, updated }` |
| `ru41_engine_run_once`（C 函数，不是 `ru41_call` 方法） | `{ jobs?, timeout_secs?, concurrency?, interval_secs?, min_gap_secs? }` | `{ jobs, all_ok, elapsed_ms, next_due_in_secs }` |

约束与语义：

- **幂等**：已在跑时 `local.start` 返回同一个端口/令牌，不重复监听。
- **端口**：默认 `0`（内核分配）；令牌默认随机 48 hex，只回写给前端，不落盘。
- **`engine`**：默认 `false`。为 `true` 时按注册表调度插件 job，并**总是**带上
  内建 `todo-remind`（客户端没有 QQ/TG 网关，提醒写本机通知表）。
- **`jobs`**：空 = 全部 enabled；`["todo-remind"]` 只跑内建提醒。
- **阻塞客户端**：消息/日程/云日程服务内部是 `reqwest::blocking`，必须在
  tokio runtime 之外装配（`runtime::local` 已处理）。
- **生命周期**：`local.stop` 或句柄关闭时优雅停机并关闭 runtime；重新打开句柄
  需要重新 `local.start`（端口会变）。
- **后台一次运行**：`ru41_engine_run_once` 同步跑一轮（`once=true` + `force_due`），
  不受账本相位影响，也不占 `ru41_call` 的 10 秒看门狗。Android WorkManager /
  iOS BGAppRefreshTask 用它，跑完读 `next_due_in_secs` 排下一次。
- **新鲜度守卫**：`min_gap_secs`（默认 60，0 关闭）——上次结束不到这么久就记
  `idle` 跳过，避免前台刚跑完、后台闹钟紧接着又跑一遍。

### 10.5.3 本机通知（C3）

`channel = "local"` 的 `NotifyChannel` 把提醒写进
`records(kind = "notification")`，前端拉 `GET /api/v1/notifications`（或 FFI
`notifications.list`）后交给 `flutter_local_notifications` 弹出；已读走
`POST /api/v1/notifications/{id}/read`（revision CAS）。

## 11. 多进程共用 SQLite

FFI 瘦核心不是数据库的唯一写者：同一台机器上可能同时有 `ru41 worker`、
`ru41-<插件>` 容器或其他 CLI 进程。约束如下。

### 11.1 连接参数

每个连接（包括 FFI）打开时统一设置：

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA wal_autocheckpoint = 1000;
```

- WAL 已由现有 `SqliteTaskStore` 启用；FFI 复用同一实现，不另开连接池。
- `busy_timeout=5000ms` 与第 4.1 节一致。
- 不要把数据库放在 NFS/SMB/网络盘上：WAL 的共享内存语义不成立。

### 11.2 迁移互斥

- 迁移只能在 `ru41_open` 时执行，且必须与其他进程串行化。
- 现有实现用 `BEGIN IMMEDIATE` + `PRAGMA user_version` 做互斥；FFI 直接复用
  `SqliteTaskStore::open`，不自己写迁移。
- 拿不到迁移锁：等待 `busy_timeout`，仍失败则 `ru41_open` 返回
  `busy`（10，retryable=true），`out_handle = NULL`。前端退避 500ms~5s 重试。
- 迁移完成后版本必须等于当前二进制支持的版本；高于支持版本返回
  `unavailable`，不做降级。

### 11.3 锁冲突语义

| SQLite 情况 | FFI 返回 | retryable |
|---|---|---|
| `SQLITE_BUSY` / `SQLITE_LOCKED`，在 busy_timeout 内恢复 | 成功 | — |
| `SQLITE_BUSY` / `SQLITE_LOCKED`，超时 | `busy`（10） | 是 |
| 迁移锁超时 | `busy`（10），`ru41_open` 失败 | 是 |
| 数据库损坏 / IO 错误 | `internal`（7） | 否 |

- 所有写操作在 `BEGIN IMMEDIATE` 事务内完成；读操作允许 WAL 快照读。
- 前端收到 `busy` 后：先重新拉取列表确认写操作是否已生效，再决定是否重试；
  只有幂等请求（`tasks.enqueue.key`、`todos.create` 由前端生成幂等键时）才可自动重放。
- 长事务必须避免：FFI 的单次调用应在 10s 内结束，否则看门狗返回 `busy`。
- WAL 文件（`-wal`/`-shm`）必须与主库同目录、同权限；备份时一起处理。

### 11.4 观察其他进程

- FFI 不监听其他进程写入；`ru41_subscribe` 只覆盖同 handle 的写操作。
- 要观察 worker/其他进程的任务变化，用 HTTP `/api/v1/events` SSE，或轮询
  `tasks.list` / `meta.status.worker_active`。
- `meta.status.worker_active` = 存在 `status='running' AND lease_until > now`
  的任务，可用来判断「是否有 worker 在跑」。

## 12. 验收

### 12.1 C 冒烟程序（不依赖 Dart）

实现后提供 `crates/ru41-ffi/tests/smoke.c`：

1. `ru41_abi_version() == 2`；
2. `ru41_open("{\"db_path\":\"...\"}")` 成功；
3. `todos.create` → `todos.list` 能看到；
4. `todos.complete` → 状态为 `completed`；
5. 错误请求返回 `not_found`/`invalid_argument`；
6. `ru41_subscribe` 收到唤醒，`ru41_take_changes` 返回 `RU41_CHANGE_TODOS`；
7. `ru41_close` 后句柄失效；
8. 每个返回字符串都用 `ru41_free_string` 释放（ASan/valgrind 下跑）。

### 12.2 跨传输一致性（排序与 JSON 规范化）

同一条数据、同一个固定时钟下：

```
HTTP: GET /api/v1/todos?view=all   → body A
FFI:  todos.list {"view":"all"}    → body B
断言 A == B（逐字段）
```

- 实现时给 HTTP `ApiState` 注入与 FFI 相同的 `Clock`，避免 `now` 漂移。
- 覆盖：`todos.list/create/complete/postpone`、`calendar.list/create/cancel`、
  `tasks.list/enqueue`、`interactions.list/reply`。
- 错误也做一组：同一非法输入，HTTP 与 FFI 的 `code` 必须一致。

**排序前提**（两种传输必须同序；比较前不再二次排序）：

| 响应 | 排序键 |
|---|---|
| `todos.list` | `TodoService` 现状：未完成优先，组内按 `sort_active`（到期时间/优先级），最后 `id` 稳定序 |
| `todos.overview` | 各视图内同上 |
| `calendar.list/today/conflicts` | `starts_at` 升序；相同则 `event_id` 升序 |
| `tasks.list` | `id` 降序（与 HTTP 一致） |
| `interactions.list` | 存储返回顺序（v1 不额外排序） |

**JSON 规范化前提**：

1. 两侧都先把响应解析成 `serde_json::Value`，再比较；**不要比较原始字符串**。
2. 对象 key 顺序不参与比较（`serde_json::Map` 默认按插入序，测试用值相等）。
3. 数组顺序参与比较，按上表排序后逐项比。
4. 数字统一按整数处理：`i64` 不转浮点；布尔/字符串/null 精确比较。
5. 时间统一 Unix 秒；时区偏移单位统一分钟（见 §6.3）。
6. 错误比较只比 `error.code` 与 `error.retryable`，不比 `message`（文案可改）。
7. 动态字段（自增 id、`created_at`、`updated_at`）用固定时钟/固定 fixture 对齐；
   无法固定时，测试只比 schema 与业务字段，不比时间戳。

### 12.3 线程/生命周期

- 回调线程 != 调用线程；
- 在回调里入队、在 isolate 里 `ru41_call` 不死锁；
- 并发 `ru41_call` 被前端串行化后无 panic；
- `ru41_close` 在无订阅/无在途调用时成功，否则 `busy`。

## 13. 落地顺序

1. 本文件评审通过（重点：第 1 节范围、第 4 节线程、第 7 节错误）。
2. `crates/ru41-ffi`：C ABI + 方法分发 + `catch_unwind`。
3. 复用 `ru41::api::Ru41` 与现有 DTO，不复制业务逻辑。
4. `tests/smoke.c` + 跨传输一致性测试。
5. 生成 Linux/Windows/macOS/Android/iOS 产物与头文件。
6. 前端用 `dart:ffi` 写 `FfiTransport`，与 `HttpTransport` 并存。

## 14. 决策记录（已评审）

- **保留** `tasks.*` / `interactions.*`：只读写数据库，不执行任务；新增
  `meta.status.worker_active` 反映是否有 worker 持有租约。
- 事件订阅**只做同 handle 变更**；跨进程变更使用 HTTP `/api/v1/events` SSE
  或轮询，不在 FFI 内监听其他进程。
- HTTP 错误体**同意**同步改为 `{"error":{"code","message","retryable"}}`；
  status → code 映射见 §7.3。
- iOS **同意**只交付静态 `.a`/XCFramework；明确没有插件运行时与 worker 能力，
  FFI 仅瘦核心。
