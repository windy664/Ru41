# 流式思考 / 工具事件（设计决定，未实现）

> 状态：**已实现 v1**。运行流写入 `run_events` 表，接口为
> `GET /api/v1/tasks/{id}/stream?after=<seq>`；现有 `/events` 仍只推进状态。

## 决定（已落地）

**不**给现有 `DomainEvent` 加 `payload`。原因：

1. `DomainEvent` 在 `crates/ru41-plugin-api`，任何公开字段变更都要 bump API 版本，
   全部插件必须重编，代价与收益不成比例。
2. `events` 是业务状态日志（task/interaction 状态），会被所有 SSE 客户端消费；
   把 token 级增量塞进去会放大表体积与重放成本。

改为**按任务的运行流**（已实现）：

- `migrations/010_run_events.sql` / `migrations/postgres/008_run_events.sql` 新表；
- `ActivityStreamer` 尾随底座 `events.jsonl`，把增量写入 `run_events`；
- `GET /api/v1/tasks/{id}/stream?after=<seq>` SSE；
- 每个 task 保留最近 2000 条，避免无限增长；
- 现有 `/api/v1/events` 继续只推状态事件。

## 事件形状

```json
{"kind":"run.delta","task_id":123,"run_id":"run-123-4","seq":10,"payload":{"text":"..."}}
{"kind":"run.thinking","task_id":123,"run_id":"run-123-4","seq":11,"payload":{"text":"..."}}
{"kind":"run.tool","task_id":123,"run_id":"run-123-4","seq":12,"payload":{"tool":"read","phase":"start","detail":{"path":"..."}}}
```

- `run.thinking` **默认关闭**；worker 容器由 `deploy/roll.sh` 自动注入
  `RU41_STREAM_THINKING=1`（本地手动启动需自己设）。思考内容可能含敏感上下文。
- `run.tool` 的 `phase` 为 `start|end`；`detail` 截断到合理长度。
- 每个 run 保留最近 N 条（环形覆盖），避免 token 流无限增长。
- `after` 使用运行流自己的 seq，不复用业务事件游标。

## 实现顺序

1. worker 解析 codex `item.updated`/pi `message_update` 等增量事件；
2. 批量写入运行流（100~200ms 合并，降低写放大）；
3. 新增按任务 SSE 与 OpenAPI；
4. 前端把现有渲染从 `/events` 切到 `/tasks/{id}/stream`；
5. 思考开关默认 off，加一条隐私说明。

## 备选

如果暂时不接 SSE，可先提供 `GET /api/v1/tasks/{id}/transcript`（从
`activity`/run 记录汇总，非流式）。体验差一档，但不需要新表；确认需要再排期。
