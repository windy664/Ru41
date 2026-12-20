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
| Agent 执行 / Worker | ❌ | ✅ |
| 插件 / `schedule` / 通知渠道 | ❌ | ✅ |
| 知识库 `knowledge.search` | ❌（需要嵌入模型） | ✅ |
| 凭据 `secret` | ❌（只走 CLI） | ❌ |
| Obsidian / Vault / Git | ❌ | ✅ |
| `ru41 serve` / OpenAPI | ❌ | ✅ |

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

// 事件回调；event_json 只在回调期间有效，前端必须复制。
typedef void (*ru41_event_cb)(const char *event_json, void *user_data);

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

#ifdef __cplusplus
}
#endif

#endif /* RU41_FFI_H */
```

### 2.1 版本号

- `ru41_abi_version()` 返回 `1`。
- **任何**破坏性变更都要 `+1`：符号签名、JSON 字段/类型/语义、错误码、事件类型。
- 前端启动时比较 `== 1`；不匹配直接拒绝，不尝试兼容。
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

### 4.1 阻塞语义

- v1 **不提供** `ru41_call_async` / 完成回调。
- `ru41_call` 是同步调用；允许阻塞（SQLite 锁、迁移、大列表）。
- **禁止在 Flutter UI isolate / 主线程调用**。前端应在后台 isolate 调用，
  或至少放进 `Isolate.run`。
- `ru41_open` 也可能阻塞（打开数据库、执行迁移），启动阶段放后台。

### 4.2 线程安全

- **单 handle 单 isolate**：`Ru41Handle *` 不得跨 isolate 共享，不得并发调用
  `ru41_call`。前端用队列/互斥串行化。
- 一个进程只允许一个 handle（v1）。重复 `ru41_open` 返回 `busy`（`10`）。
- 事件回调从 Rust 管理线程到达，**不一定**是调用 `ru41_call` 的线程。
  Flutter 侧用 `NativeCallable.listener` 接收，回调里只做入队，禁止阻塞。
- **禁止在事件回调里同步调用 `ru41_call` / `ru41_close` / `ru41_unsubscribe`**（会死锁）。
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
| `meta.status` | 无 | `{ "abi_version": 1, "db_path": "...", "todo_offset_seconds": 28800, "default_backend": "pi" }` |

> `tasks.*` 只读写数据库，不执行任务；执行仍由 `ru41 worker` 或远端服务负责。
> 没有 worker 时任务会停在 `queued`，这是预期行为。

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

- `todos.list.view`：`today|recent|long_term|overdue|inbox|all`，默认 `all`。
- `limit` 默认 `100`，范围 `1..500`（tasks 为 `1..1000`）。
- `todos.postpone.due` 与 CLI 同一套文本解析（`今天/明天/N天后/YYYY-MM-DD…`）。
- `calendar.create.recurrence`：`"none"` 或 `{"weekly":{"weekday_mask":N}}`。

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
| 10 | `busy` | 已有 handle、并发调用、订阅未清 |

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
- HTTP 错误体将在同一版本对齐为 `{"error":{"code","message"}}`；现有前端解析需同步调整。

## 8. 编码

- 所有 C 字符串：UTF-8，NUL 结尾；NUL 不计入内容。
- JSON 内部不得包含裸 NUL。
- 前端传的 `config_json` / `request_json` 由 Rust 只读解析，不修改。
- 返回字符串由 Rust 分配，长度以 NUL 为准；v1 不提供长度版本。
- 如果前端语言默认 UTF-16（Dart `String`），`dart:ffi` 侧需显式转 UTF-8。

## 9. 事件订阅

### 9.1 符号

```c
typedef void (*ru41_event_cb)(const char *event_json, void *user_data);

int32_t ru41_subscribe(
    Ru41Handle *handle,
    ru41_event_cb cb,
    void *user_data,
    uint64_t *out_sub_id);

int32_t ru41_unsubscribe(Ru41Handle *handle, uint64_t sub_id);
```

### 9.2 事件 JSON

```json
{ "type": "todos.changed", "at": 1730000000 }
{ "type": "calendar.changed", "at": 1730000000 }
{ "type": "tasks.changed", "at": 1730000000 }
{ "type": "interactions.changed", "at": 1730000000 }
```

- 仅在**通过同一 handle** 成功执行对应写操作后发出。
- 允许合并（同一类型短时间多次写只发一条）；不保证跨类型顺序。
- `at` 是 Unix 秒，仅供排序/日志；前端收到后重新拉列表即可。
- **不监听其他进程写入**；远端 HTTP 服务的变更请用 `/api/v1/events` SSE。
- 回调线程由 Rust 管理；前端用 `NativeCallable.listener` 接收，回调内只入队。
- 回调字符串只在回调期间有效；需要保留就复制。
- `ru41_unsubscribe` 会等待正在执行的回调返回；禁止在回调内调用。

## 10. 平台形态

| 平台 | 产物 | 链接方式 | 注意 |
|---|---|---|---|
| Linux x86_64/aarch64 | `libru41_ffi.so` | 动态 | 用 `LD_LIBRARY_PATH` 或 rpath |
| Windows x86_64 | `ru41_ffi.dll` | 动态 | 必须用 `ru41_free_string` 释放 |
| macOS arm64/x86_64 | `libru41_ffi.dylib` | 动态 | 签名/公证 |
| Android arm64-v8a/x86_64 | `libru41_ffi.so` | 动态 | 放 `jniLibs/<abi>/` |
| iOS device arm64 | `libru41_ffi.a` | **静态** | 编进 App，不能 `dlopen` |
| iOS simulator arm64/x86_64 | `libru41_ffi.a` | **静态** | 建议打 XCFramework |

- iOS 静态链接意味着：**没有插件运行时、没有 worker 子进程**，所以 FFI 只做瘦核心（见第 1 节）。
- 构建统一用 `--no-default-features`（SQLite、无 HTTP/Postgres），避免把 axum/postgres 带进 App。
- Android 建议 `cargo ndk -t arm64-v8a -t x86_64 build --release`。
- iOS 建议 `cargo lipo` / `xcodebuild -create-xcframework`。

## 11. 验收

### 11.1 C 冒烟程序（不依赖 Dart）

实现后提供 `crates/ru41-ffi/tests/smoke.c`：

1. `ru41_abi_version() == 1`；
2. `ru41_open("{\"db_path\":\"...\"}")` 成功；
3. `todos.create` → `todos.list` 能看到；
4. `todos.complete` → 状态为 `completed`；
5. 错误请求返回 `not_found`/`invalid_argument`；
6. `ru41_subscribe` 收到 `todos.changed`；
7. `ru41_close` 后句柄失效；
8. 每个返回字符串都用 `ru41_free_string` 释放（ASan/valgrind 下跑）。

### 11.2 跨传输一致性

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

### 11.3 线程/生命周期

- 回调线程 != 调用线程；
- 在回调里入队、在 isolate 里 `ru41_call` 不死锁；
- 并发 `ru41_call` 被前端串行化后无 panic；
- `ru41_close` 在无订阅/无在途调用时成功，否则 `busy`。

## 12. 落地顺序

1. 本文件评审通过（重点：第 1 节范围、第 4 节线程、第 7 节错误）。
2. `crates/ru41-ffi`：C ABI + 方法分发 + `catch_unwind`。
3. 复用 `ru41::api::Ru41` 与现有 DTO，不复制业务逻辑。
4. `tests/smoke.c` + 跨传输一致性测试。
5. 生成 Linux/Windows/macOS/Android/iOS 产物与头文件。
6. 前端用 `dart:ffi` 写 `FfiTransport`，与 `HttpTransport` 并存。

## 13. 待评审确认

- v1 是否要包含 `tasks.*` / `interactions.*`（本文默认包含，仅存储不执行）。
- 事件订阅是否只做「同 handle 变更」；跨进程变更是否接受用 HTTP SSE。
- HTTP 错误体是否同意同步改成 `{"error":{"code","message"}}`。
- iOS 是否只交付静态 `.a`/XCFramework，不承诺插件能力。
