# 日程系统整合评估：Ru41 ↔ 学习通（2026-12-23）

目标：学习通「日程」是一个独立的日程系统（`office.chaoxing.com`）。评估怎么把它接进
Ru41，并让 **Ru41 的行程、课表自动进到学习通日程**，最后给出对外的日程接口。

> 本文只做架构评估与接口设计；具体协议见 `docs/chaoxing-mobile-recon.md` 的 5.6 节。

---

## 1. 现状

### Ru41 侧

- 日程模型：`domain::schedule::EventItem`（kind=`event`），支持一次性 / 每周重复；
  读取时展开成 `EventOccurrence`，不把实例写进存储。
- 服务：`app::schedule::ScheduleService`（增、取消、窗口查询、冲突、到点提醒、
  课表 20 分钟提前量、启动补发）。
- 对外接口：
  - HTTP：`GET/POST /api/v1/calendar`、`/calendar/today`、`/calendar/conflicts`、
    `/calendar/{id}/cancel`。
  - SDK：`Ru41::events()`、`add_event`、`upcoming_events`。
  - FFI：`calendar.list/today/conflicts/create/cancel`（薄核心，只读 SQLite）。
- 课表：`plugins/jwxt` 的 `sync_schedule` 已把 **本周+下周** 的行课展开成
  `kind=event` 的一次性事件（`source.channel="jwxt"`，`source_id` 稳定），
  所以课表已经是日程的一部分。

### 学习通侧

- 独立系统：`https://office.chaoxing.com/front/apps/schedule/index`（「我的日程」）。
- 数据模型：`schedule { id, title, quickTimeType, startTime, endTime }` +
  参与人/部门；**没有地点字段**，也没有「每周重复」模型。
- 接口（实测）：
  - `GET /data/apps/schedule/load?year=&month=&load=`
  - `GET /data/apps/schedule/details?scheduleId=`
  - `POST /data/apps/schedule/save`（JSON）
  - `POST /data/apps/schedule/details/delete`（form `scheduleId`）
  - `POST /data/apps/schedule/add`（把别人分享的日程加入自己）
- 鉴权：学习通登录 Cookie + 访问一次 office 首页后种下的 `oa_uid/oa_enc`；
  没有待办那套 `todo_acount/todo_enc/todo_time` 签名。
- 特点：`save` 只返回 `success` **不返回新日程 id**；要拿 id 得再 `load` 一次；
  没有 update 接口，改时间只能 delete + save。

---

## 2. 目标与边界

必须做到：

1. Ru41 的**个人行程**和**课表事件**自动镜像到学习通日程；
2. 重复同步不产生重复条目；取消/改时间能收敛；
3. 凭证仍只在学习通插件/环境变量里，不进核心配置、不进仓库；
4. 不改变现有 `/api/v1/calendar`、FFI `calendar.*`、QQ 的读取行为。

可以晚点做：

- 学习通 → Ru41 的反向镜像（让 Ru41 也能看到别人在学习通上建的日程）；
- 多来源统一视图（本地 / jwxt / 学习通 / 未来 iCloud/CalDAV）。

明确不做：

- 不用学习通替代 Ru41 的本地日程作为唯一真相；
- 不把待办（`todo`）混进日程同步；
- 不在同步里做节假日/调课推断（课表原样，假期人工调整）。

---

## 3. 三种接法

### 方案 A：核心 adapter + 同步服务

在 `src/adapters/chaoxing/schedule.rs` 实现一个 `CalendarSink`，核心
`app::calendar_sync` 负责读本地事件、推外部。

- 优点：SDK 原生、未来可接多供应商。
- 缺点：核心要新增配置段、登录/Cookie 逻辑（与 chaoxing 插件重复）、
  异步 HTTP 与当前同步 SDK 风格不搭；核心改动面大。

### 方案 B：chaoxing 插件里加一个同步 job（推荐）

在 `plugins/chaoxing` 增加 `chaoxing-schedule` 任务：

- 复用插件已有的登录、Cookie、`[sources.chaoxing]` 凭证与 `PollJob` 框架；
- 读本地 `event`（含 jwxt 生成的事件）→ 调 office schedule API；
- 热更新即可上线，核心/SDK/HTTP/FFI 一行不用改。

- 优点：改动最小、凭证隔离、符合「附属功能进插件」的边界；
  本地 `event` 仍是读模型，所以 `/api/v1/calendar`、FFI、QQ 自动看到数据。
- 缺点：同步状态若要通过 HTTP 暴露，需要插件写一个状态文档，核心只做通用读取。

### 方案 C：读时代理（每次查询都打学习通）

- 拒绝：延迟高、依赖 Cookie 有效性、离线不可用、每读一次都撞平台限流。

**推荐：B 先落地单向同步（Ru41 → 学习通）；A 留到真的需要多供应商统一源时再做。**

---

## 4. 数据映射与幂等

### 4.1 映射表

新增一个文档（插件写、核心不需要认识细节）：

```
kind = "chaoxing_schedule_state"
id   = "links"
value = {
  "links": {
    "evt_xxx@1730000000": {
      "external_id": "210297",
      "title": "高等数学I(理) @U102",
      "start": "2026-12-22 10:40:00",
      "end": "2026-12-22 12:00:00",
      "synced_at": 1797830000
    }
  }
}
```

- key 用 `event_id@occurrence_starts_at`：同一周期事件的不同发生各自一条。
- 用整份状态 + revision CAS 写，避免逐条 `put_document` 的 insert-or-ignore 坑。

### 4.2 本地 → 学习通

- 周期事件先展开成 occurrence，再逐条推（学习通没有 weekly recurrence）。
- 标题：`title`，有地点时拼 `" @{location}"`（学习通无地点字段）。
- 时间：本地墙钟 `YYYY-MM-DD HH:mm:ss`；`quickTimeType=0`。
- 课表事件：`source.channel="jwxt"`，标题=课程，地点=教室。
- 个人行程：默认全同步；`source.channel="chaoxing"` 的跳过（防止反向回流成环）。

### 4.3 幂等规则

1. 本地 desired 集：`now - 1d .. now + horizon`（默认 14 天）。
2. 拉学习通对应月份的 `load`，得到 `(title,startTime) -> id` 的外部集。
3. 对每个 desired：
   - 有 link 且外部 id 还在：标题/时间没变 → 跳过；变了 → delete 旧 + save 新；
   - 无 link 但外部已有同 `(title,startTime)`：**adopt**（记 link，不重复建）；
   - 都没有：save → 再 `load` 找到新 id → 记 link。
4. link 不在 desired：
   - 开始时间在未来的 → delete 外部；开始时间已过去的 → **只删 link，不删外部**
     （避免把历史日程抹掉）。
5. 失败不写 link；下一轮自然重试。

### 4.4 反向镜像（已落地）

- 拉学习通事件，跳过已有 outbound link 的，其余在本地建 `kind=event`：
  `id="evt_cx_<external id>"`，`source.channel="chaoxing"`，`source_id=<external id>`。
- 稳定 id + CAS 更新；云端删除后，本地镜像置 `cancelled`。
- **课表类去重**：用 `jwxt_timetable` + `jwxt_meta` 算出窗口内的课表键
  `(课程 @教室, 开始秒)`；云端课表条目不抄本地副本，已存在的课表镜像直接取消。
- outbound 跳过 `source.channel="chaoxing"`，不会回流成环。
- 不取消本地非 chaoxing 来源的事件（避免误删用户手动建的）。

---

## 5. 同步策略

- 任务名：`chaoxing-schedule`，默认间隔 **600s**（10 分钟）。
- 触发：`ru41 schedule run chaoxing-schedule`，或插件 CLI `ru41 chaoxing schedule` 手动一轮。
- 窗口：默认 14 天；可在 `[sources.chaoxing]` 配 `schedule_horizon_days`。
- 频率：低；office 接口不是高并发场景。压测显示 20 并发无 429，但同步没必要。
- 开关：`schedule_sync` 默认 **true**（学习通已是规范日程库）；介意个人行程外发可设 false。
  注意：即使关掉后台镜像，手动写穿入口（CLI/HTTP/SDK/QQ）仍会推学习通。
- 登录：复用 `ChaoxingClient::ensure_session`，再 GET 一次 office 首页拿 `oa_*` Cookie。
- 失败：登录失效 → 走现有 `chaoxing_alert/login:{date}` 告警；
  office 接口失败 → 本轮报错，下一轮重试；不写半截 link。
- **本地提醒默认开启**：学习通只是云端日程数据库，通知仍由 Ru41 发。
  反向镜像会把云端手建的日程写成本地 `event`，所以它们也会被本地提醒扫到。
  临时关闭：`RU41_LOCAL_SCHEDULE_REMINDERS=0`。
  ⚠️ 学习通 App 自己的提醒是另一条通道；Ru41 不读它的通知，也不需要读。

---

## 6. 对外日程接口

### 6.1 已有接口（保持稳定）

| 面 | 接口 | 说明 |
|---|---|---|
| HTTP | `GET /api/v1/calendar?days=&limit=` | 未来发生，按开始时间升序 |
| HTTP | `GET /api/v1/calendar/today` | 今天 |
| HTTP | `GET /api/v1/calendar/conflicts?start=&end=` | 冲突 |
| HTTP | `POST /api/v1/calendar` | 创建（`EventInput`） |
| HTTP | `POST /api/v1/calendar/{id}/cancel` | 取消 |
| SDK | `Ru41::events()` / `add_event` / `upcoming_events` | 同服务 |
| FFI | `calendar.list/today/conflicts/create/cancel` | 薄核心 SQLite |

**这些是本地日程接口**；迁移期继续可用。

### 6.2 已实现：学习通云端日程读写

| 面 | 接口 | 说明 |
|---|---|---|
| HTTP | `GET /api/v1/calendar/cloud?days=7&limit=200` | 未来 N 天云端日程 |
| HTTP | `GET /api/v1/calendar/cloud?year=2026&month=12` | 某月（office load 窗口，按时间过滤） |
| HTTP | `POST /api/v1/calendar/cloud` | 新建云端日程：`{title, starts_at, ends_at}` |
| HTTP | `POST /api/v1/calendar/cloud/{id}/cancel` | 删除云端日程 |
| SDK | `Ru41::calendar_cloud()` | → `Option<CalendarCloudService>` |
| SDK | `Ru41::upcoming_cloud_events(days, limit)` | → `Vec<CloudEvent>` |
| SDK | `CalendarCloudService::{list_month,list_range,create,delete}` | 阻塞 HTTP（SDK 同步风格） |
| CLI | `cargo run --example calendar_cloud_smoke` | 冒烟读取未来 7 天 |

- 响应 `CloudEvent`：`id/title/start_time/end_time/starts_at/ends_at`
  （原始墙钟 + Unix 秒都给）。
- 鉴权复用 `[sources.chaoxing]` 的 `phone/password/cookie_path`
  （`RU41_XXT_PHONE` / `RU41_XXT_PASSWORD` 优先）；没有凭证且没有 Cookie 时
  云端接口返回 `503 calendar_cloud_not_configured`。
- 只支持 **create / delete**；改时间 = delete + create（学习通没有 update）。
- HTTP 内部走 `spawn_blocking`；不要在云端接口上做高频轮询。

### 6.3 未实现：手动触发同步

- CLI：`ru41 chaoxing schedule`（插件单向同步落地时再加）。
- HTTP `POST /api/v1/calendar/sync`：需要插件轮询请求文档，当前未做。
- 当前云端读写是**直接同步**的，不需要后台任务；后台任务只用于“本地 → 云端镜像”。

### 6.4 类型

```rust
pub struct CloudEvent {
    pub id: String,
    pub title: String,
    pub start_time: String, // 本地墙钟
    pub end_time: String,
    pub starts_at: i64,     // Unix 秒
    pub ends_at: i64,
}
```

FFI 不新增云端方法：iOS 静态库没有网络/插件能力；外部日程通过反向镜像进本地
`event` 后，`calendar.list` 自然可见。

---

## 7. 实施计划

### 本轮已落地：云端读写接口

- `src/adapters/chaoxing/calendar.rs`：登录/Cookie、office load/save/delete、
  时间解析（3 个单测）。
- `src/app/calendar_cloud.rs`：`CalendarCloudService`、`CloudEvent`。
- `src/ingress/http/calendar_cloud.rs`：`/api/v1/calendar/cloud` 读写。
- SDK：`Ru41::calendar_cloud()`、`upcoming_cloud_events()`。
- 冒烟：`examples/calendar_cloud_smoke.rs`（真实云端读取未来 7 天）。
- 验证：真实账号 create → reload 拿到 id → delete → 复查为空；未留测试数据。

### Phase 1：本地 → 云端单向镜像（已落地）

- `plugins/chaoxing/src/schedule_sync.rs`：本地 `event` → 学习通，
  状态文档 `chaoxing_schedule_state/links`，幂等 + adopt + 未来删除。
- `ChaoxingSection` 新增 `schedule_sync`（默认 true）/ `schedule_sync_secs`（600）/
  `schedule_horizon_days`（14）。
- `DEF.schedule` 注册 `chaoxing-schedule`，`DEF.tracker` 装配；
  CLI `ru41 chaoxing schedule`；compose 增加 `chaoxing-schedule` 服务。
- 实测（真实账号）：
  - 第一轮 `desired=14, adopted=13, created=1, links=14`；
  - 第二轮 `desired=14, unchanged=14, created=0`（幂等通过）；
  - 本地课表事件与云端已上传条目按 `(title,start)` 认领，没有重复。
- 仍保留：本地 `event` 与提醒（LEGACY 注释），`/api/v1/calendar` 默认读本地。

### Phase 2：反向镜像（已落地）

- 云端条目（无 outbound link）→ 本地 `evt_cx_<id>`（`source.channel="chaoxing"`）；
- 课表类按 `jwxt_timetable` 键去重，不产生本地重复副本；
- 云端删除 → 本地镜像 `cancelled`；
- 实测：手建一条云端事件 → `pulled=1`；删云端 → `pulled_cancelled=1`；
  之前误抄的 14 条课表镜像已全部取消。
- 未做：`GET /api/v1/calendar/sync` 状态接口（可选）。

### Phase 3：切换默认来源（2026-12-25 已落地）

- 学习通被明确为**规范来源**；本地 `event` 降级为缓存，代码保留。
- **写入全部写穿**：CLI `event add/cancel`、HTTP `POST /api/v1/calendar`、
  SDK `add_event`、QQ `/记日程` `/取消日程`、校园通知识别（notices）
  先落本地缓存（提醒立即可见），再立即推学习通；失败由镜像重试。
- **读取合并云端并补缓存**：HTTP/SDK/CLI 的 list/today/conflicts 在本地缓存之外
  再拉云端实时结果，按 `(标题, 地点, 开始时间)` 去重；云端失败自动回退缓存。
  读到的云端独有条目会顺手写入本地缓存（`cache_cloud_occurrences`），
  这样它们能被提醒，也能用 `evt_cx_<id>` 直接取消。
  课表类条目按 `domain::timetable::timetable_keys` 去重，不抄第二份。
- **提醒继续由 Ru41 发**：`todo-remind` / `class-remind` 读本地缓存；
  云端手建日程经反向镜像进入缓存后同样会被提醒。
- FFI 仍是薄核心：只读本地缓存，不联网（iOS 静态库没有插件/网络能力）。

### Phase 4：核心统一源（只在需要时）

- `ports::calendar::CalendarSource` trait、多 provider、读时合并；
- 不建议现在做：会把插件凭证/网络逻辑拉进核心。

---

## 8. 风险与坑

1. **save 不返回 id**：必须 save 后再 load 按 `(title,start)` 找 id；并发下可能拿错，
   所以同步必须低并发、串行。
2. **没有 update**：改时间只能 delete + save；失败窗口内可能短暂缺失。
3. **标题冲突**：两个不同本地事件同标题同开始时间会撞 key；建议标题带地点，
   冲突时按 event_id 顺序处理并记日志。
4. **用户手删外部日程**：link 还在、外部 id 没了 → 下一轮重新创建；若用户是想删，
   需要 Phase 2 的「外部删除 → 本地取消」或人工白名单。
5. **历史日程**：只对未来的 link 做 delete，过去只删 link，避免抹历史。
6. **时区**：统一用 `TodoOptions.offset_seconds` 的本地墙钟；不要用 UTC 直接格式化。
7. **节假日/调课**：课表原样同步；元旦等假期需要人工删或后续加校历。
8. **凭证/限流**：复用插件登录，频率 10 分钟；不要每次同步重新登录。
9. **隐私**：课程名/教室/个人行程标题会进学习通；`schedule_sync` 默认开，
   介意就设 `schedule_sync = false`。
10. **不要同步 `source.channel="chaoxing"` 的事件**：Phase 2 反向镜像后否则会成环。

---

## 9. 验收标准

- 本地新建一个未来事件 → 10 分钟内出现在学习通日程；
- 取消/改时间 → 外部对应条目删除/重建，不重复；
- jwxt 课表跑一轮 → 本地 event 生成 → 外部出现，重复跑无新增；
- 进程重启后再跑一轮，link 幂等，不重复；
- 登录失效：只告警一次/天，不影响本地日程读取；
- `GET /api/v1/calendar`、FFI `calendar.*` 行为不变（若做反向镜像，外部事件可见）。

---

## 10. 建议

云端读写 + 本地→云端单向镜像都已落地并实测幂等。下一步优先做 **Phase 2 反向镜像**，
再切换 `/api/v1/calendar` 默认来源，本地存储降级为缓存（代码保留）。
提醒继续由 Ru41 发；反向镜像保证学习通里手建的日程也能被提醒到。
