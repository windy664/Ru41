# 前端日程接口（统一日程缓存）

给 Flutter / Web 前端的日程接入说明。

> 架构前提：**学习通是云端统一日程库**；Ru41 负责把课表/本地事件写进学习通，
> 再把学习通日程同步成本地缓存。前端只读这份**统一缓存**，不直接碰学习通。
>
> 内部接口 `/api/v1/calendar/cloud` 是运维/调试用的，**不要给前端**。

---

## 1. 认证

所有 HTTP 请求带：

```http
Authorization: Bearer <RU41_API_TOKEN>
```

Flutter 同进程走 FFI 时不需要 token。

---

## 2. 前端只用这一组接口

### 2.1 查询

```http
GET /api/v1/calendar?days=7&limit=100
GET /api/v1/calendar/today
GET /api/v1/calendar/conflicts?start=<unix秒>&end=<unix秒>
```

- `days`：未来多少天，默认 7，范围 1–365。
- `limit`：默认 100，范围 1–500。
- 返回 `EventOccurrence[]`，按 `starts_at` 升序。

```json
{
  "event_id": "evt_xxx",
  "title": "组会",
  "location": "线上",
  "starts_at": 1766400000,
  "ends_at": 1766403600,
  "recurring": false
}
```

### 2.2 新建

```http
POST /api/v1/calendar
```

```json
{
  "title": "组会",
  "starts_at": 1766400000,
  "ends_at": 1766403600,
  "location": "线上",
  "recurrence": "none"
}
```

- `recurrence` 可省略，默认 `"none"`；周期事件用
  `{"weekly":{"weekday_mask":1}}`（bit0=周一）。
- 返回 `EventItem`。

### 2.3 取消

```http
POST /api/v1/calendar/{id}/cancel
```

- `id` 用 `EventOccurrence.event_id` 或 `EventItem.id`。
- 返回取消后的 `EventItem`（`status: "cancelled"`）。

### 2.4 Flutter 同进程 FFI

不经过 HTTP，参数/返回与上面一致：

```text
calendar.list
calendar.today
calendar.conflicts
calendar.create
calendar.cancel
```

---

## 3. 同步语义（前端要知道的）

- **课表自动写入学习通**：jwxt 课表会进学习通云端。
- **学习通里手建的日程自动回缓存**：反向镜像会把它写成本地缓存，前端查询能看到。
- **不会重复**：Ru41 自己推上去的云端条目不会被反向再抄一份；
  学习通手建的条目会补进缓存。前端拿到的就是一份去重后的统一日程。
- **写入延迟**：`POST /api/v1/calendar` 先写 Ru41 缓存，后台最多 10 分钟同步到学习通；
  读取立即可见。
- **提醒由 Ru41 发**：日程提醒是 Ru41 后台任务，前端不用实现。
- **缓存窗口**：云端反向镜像当前覆盖未来 **14 天**；月视图如果发现远端日程缺失，
  可以把 `[sources.chaoxing].schedule_horizon_days` 调大（如 30/45）。

---

## 4. 注意

1. 时间全部是 **Unix 秒**，前端自己转本地时区。
2. 学习通云端没有“修改”接口：改时间 = 先 cancel 再 create；
   走 Ru41 的 `/api/v1/calendar` 时也一样。
3. id 不要跨接口混用：`/api/v1/calendar` 返回的 id 只给
   `/api/v1/calendar/{id}/cancel`。
4. 错误格式：

```json
{"error":{"code":"invalid_argument","message":"...","retryable":false}}
```

5. `/api/v1/calendar/cloud` 是内部接口，前端不要接。
