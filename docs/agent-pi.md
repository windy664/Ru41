# Pi 底座

适配 Pi coding agent 1.2.0 的 JSONL RPC。参考 [官方 RPC 文档](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/rpc.md)，以本机 --help 和随包协议文档核对。

```toml
[agent.pi]
enabled = true
bin = "pi"
# model = "提供方/模型ID"
# provider = "提供方" # 指定 provider 时必须同时指定 model
# base_url = "https://example.com/anthropic" # 自定义兼容端点
# api = "anthropic-messages" # anthropic-messages / openai-completions / openai-responses
# api_key_env = "MINIMAX_API_KEY" # 密钥来源环境变量；值只进子进程环境
# session = true # 会话持久化，可按 session_id 恢复
# session_dir = "/data/pi-sessions"
# tools = "read,write,edit,bash" # 工具白名单；留空则禁用全部工具
```

切底座不需要改核心：QQ 入口的底座由 `[channel.qq] backend` 决定，
填 `pi` 即走 Pi；worker 侧只需在 `[agent.pi]` 里配好模型与密钥变量。

```sh
ru41 --config ru41.toml backends
ru41 --config ru41.toml task add --backend pi --key pi:example:1 --prompt "总结下面提供的材料……"
ru41 --config ru41.toml worker --once
```

认证、模型提供方和自定义 API 配置由 Pi 原生环境变量与配置管理，Ru41 不复制密钥。启用后同一 Worker 注册表包含 Codex 与 Pi；默认不启用 Pi。

## 当前范围

- 只实现 analysis_v1：输入脱敏后的文本，**最后一条 assistant 消息的正文就是交付物**
  （2026-12-24 起不再要求 JSON 信封，见 `docs/agent-backends.md`）。
- 不把 prompt 接受回执或 agent_end 当作完成；等待 agent_settled，再验证最终 assistant message 的 stopReason 和内容。
- 工具按配置白名单开放（生产含 `read,write,edit,bash,browser_execute`）；扩展只显式加载配置写下的文件，不做扩展发现。
- 浏览器走 Pi 生态的 `pi-chrome-use` 扩展：Pi 原生拿到 `browser_execute` 工具，实际 Chromium 是 Ru41 部署的共享 `ru41-browser` 容器，经 CDP 连接。
- 会话持久化可选：`session = true` 时通过 `get_state` 取会话 ID，后续按 `resume_session_id` 用 `--fork` 续跑；会话底座单独注册为 `pi-session`。
- **前端聊天（GZSpace）走原生会话（2026-12-26）**：`POST /api/v1/tasks` 的
  `request_key` 形如 `ui:conv:<会话 id>:msg:<n>` 时，serve 自动把 `pi` 切到
  `pi-session`，worker 用它做会话键 ⇒ 同一会话的多轮消息由 Pi 原生续接；
  其它后端/后台任务不受影响。
- **技能交还 Pi 原生发现（2026-12-26）**：技能包仍 materialize 到运行目录的
  `.agents/skills/`，但**不再**由 Ru41 拼一份技能索引塞进 prompt——Pi 自己会
  发现并生成索引（之前那份索引占了 prompt 90% 以上，把用户请求挤到末尾）。
  只有无工具的纯文本任务才 `--no-skills` + 内联全文（它读不到文件）。
- 交互（2026-11-08 起）：pi 原生 `extension_ui_request` 的 `select`/`confirm`/`input`/`editor` 经宿主交互通道转发（QQ 卡片 + `/答复`），confirm 超时=拒绝，其余按 pi 协议的取消语义继续，运行不中断。
- 插话（2026-11-08 起）：会话繁忙时用户续发的消息经合并排水（12s 窗口）写入 `steer`
  记录，运行循环每 2s 泵入 pi 进程（`steer` 命令），不再打断重跑；
  超 30s 未消费的孤儿插话由 dispatcher 转成新任务，话不落空。
- 超时、取消、租约与回填复用 Worker；取消时终止进程组并回收直接子进程。
- stdout 按有界 JSONL 读取，stderr 持续排空并限制总量。
- 关闭工具属于 Pi 启动配置，不是独立的操作系统沙箱；不可信可执行程序仍可能读取宿主环境。

## 与 Codex 底座的对等项

两个底座共用 `AgentBackend` 抽象（契约、描述符、结果与用量口径一致），差异只在协议：

- **token 用量**：Pi 在 `message_update` 事件里上报累计用量（input/output/cacheRead/totalTokens），
  适配器折算成统一的 `TokenUsage`；Codex 走 `token_count` 事件，字段名不同但口径一致。
- **自定义端点**：`base_url` + `api` 写进运行目录下的临时 agent 目录（`models.json`），
  Pi 通过 `PI_CODING_AGENT_DIR` 读取；密钥只以 `$ENV` 引用出现在文件里，真实值只留在子进程环境。
- **密钥**：`api_key_env` 指定变量名，宿主从自身环境取值注入子进程；配置、日志、错误信息里只有变量名。
  Pi 原生 provider（如 MiniMax 用 `MINIMAX_API_KEY`）也直接认同名环境变量。
- **会话与恢复**：`session = true` 时不再传 `--no-session`，运行结束通过 `get_state` 取会话 ID，
  后续按 `resume_session_id` 以 `--session <id>` 续跑；会话底座单独注册为 `pi-session`。
- **网络**：不再强制 `--offline`——那会挡住模型调用；离网需求由部署环境的出口策略保证。
- **用量分摊**：底座上报「实际使用的模型」，用量按模型聚合（`/用量` 的「7 天分模型」、
  `ru41 task usage` 的 `by_model`）。换供应方或走 fallback 后，账目仍然对得上。
- **fallback 链**：`fallback_models = ["供应方/模型", ...]` 列出备用模型；适配器把它
  翻译成 Pi 原生 virtual model（`ru41/auto`）与 `models.json`，由同一个 Pi 进程在
  retry 时切换模型，不再由 Ru41 外层重启候选链。实际回答的物理模型从 assistant
  消息回写 attempts.model，用量据此分摊。
- **跨供应方 fallback**：备用模型可以属于另一家供应方——在 `models.json` 里每个供应方
  是独立条目（各自的 baseUrl / api / apiKey）。额外供应方这样配：

  ```toml
  [agent.pi]
  fallback_models = ["intern/Sage-S2.1-Flash"]

  [agent.pi.providers.intern]
  base_url = "https://discovery-api.intern-ai.org.cn"
  api = "anthropic-messages"
  api_key_env = "INTERN_API_KEY"
  ```

  密钥只写环境变量名，真值留在进程环境里（和主供应方一个规矩）。fallback 引用了
  没配的供应方会在配置阶段直接报错——不静默忽略，否则 Pi 那边只会报一句
  "not in the catalog"，根本看不出是配置漏了。

## 契约解析：summary 里再套一层围栏（2026-11-18 课堂笔记踩到）

模型有时把契约 JSON **又包一层** ` ```json ` 围栏塞进 summary：

```json
{"summary": "```json\n{\"summary\": \"## 本次笔记要点…\"}\n```"}
```

`extract_contract_json` 抓到的是**外层**那个对象 → 投递出去的是一坨带转义的
原始 JSON，用户在 QQ 里看到的是 `{"summary": "```json…` 而不是 Markdown 笔记。

修法：取到 summary 后再剥一层围栏（`unwrap_summary`），最多剥三层防自我嵌套。
**但要保守**：围栏之外还剩下一堆正文 → 那是报告里**引用**的 JSON 代码片段，
不能剥（否则报告里的代码示例会凭空消失）。

另有一个坑：`extract_contract_json` 只认「能配平且能解析成 JSON」的对象，
测试里手拼字符串很容易拼出**非法 JSON**（内层引号没转义）→ 契约直接认不出来，
表现同样是「投递出去的是原文」。写这类用例一律用 `serde_json::json!` 构造。
- **失败原因透传**：`stopReason` 不是 `stop` 时，错误信息带上 Pi 给的 `errorMessage`
  （429 配额用尽、401 key 失效、协议中断……），不再一律显示「did not finish normally」。

## 输出额度与思考档位（2026-12-01 晚报任务 3 连败的根因）

生产现象：`rss:digest:evening` 连试 3 次全灭，报
`agent process failed: Pi assistant did not finish normally（length）`。

Pi 事件流里的真相：唯一一条 assistant 消息只含 `thinking` 块，
`usage = {input: 13953, output: 16384, reasoning: 16384}`，`stopReason: length`，
正文 0 字、工具调用 0 次。**思考把输出额度烧光了，一个字正文都没写。**

## 机制：Pi 侧与端点侧各有一半

Ru41 生成的 `models.json` 只写 `id` 和 `input`。两个字段缺一不可：

| 字段 | 缺了会怎样 | 出处 |
|---|---|---|
| `maxTokens` | Pi 用默认 **16384** 作为单次输出上限 | `provider-composer.js`：`maxTokens: definition.maxTokens ?? 16384` |
| `reasoning` | Pi 的 `getSupportedThinkingLevels` 第一行 `if (!model.reasoning) return ["off"]` ⇒ 思考档位被钳成 **off** ⇒ `--thinking` 变死参数 ⇒ 请求里**不带** `thinking` 字段 | `pi-ai/dist/models.js` |

抓包实证（容器内假端点接管 `http://127.0.0.1:18081`）：

- 声明前：`max_tokens: 65536`，`thinking: null`，事件里 `thinkingLevel: "off"`；
- 声明 `reasoning: true` + `--thinking low` 后：
  `max_tokens: 65536`，`thinking: {"type":"enabled","budget_tokens":2048,"display":"summarized"}`。

⇒ **Pi 侧完全按预期工作；问题在模型定义和端点行为两处。**

## 端点无视思考预算 ⇒ 降档位救不了

Pi 内部 `adjustMaxTokensForThinking` 会算 `thinkingBudgetTokens`
（minimal 1024 / low 2048 / medium 8192 / high 16384），
最终 `maxTokens = min(baseMaxTokens + budget, model.maxTokens)`。

但**书生端点无视这个 budget**：2026-12-01 三组同窗对照（同一份真实晚报 prompt，
只改 `maxTokens` 与 `--thinking`）：

| 组 | maxTokens | thinking | stopReason | output | reasoning | 正文 |
|---|---|---|---|---|---|---|
| A | 16384 | medium | `length` | 16384 | 16384 | 0 字 |
| B | 32768 | low | `length` | 32768 | **28068** | 8452 字（截断） |
| C | 65536 | medium | `stop` ✅ | 28778 | 25135 | 6576 字 |

B 组的 low 档预算只有 2048，实际烧了 28068 ⇒ **端点只认 `max_tokens` 这一个天花板**。

⇒ 修法是抬 `max_tokens`（+ 必要时声明 `reasoning` 让 `--thinking` 真的能接线），
**不是**降思考档位。

## 复跑：65536 通过率 4/4

单次成功不能当结论（上游有随机性）⇒ 又跑了 3 次 65536 + 1 次 131072，
**同窗**、同一份真实晚报 prompt、判据是 `stopReason == "stop"` 且正文非空：

| 臂 | maxTokens | 结果 | 耗时 | 正文 |
|---|---|---|---|---|
| C1 | 65536 | ✅ stop | 1465s | 非空 |
| C2 | 65536 | ✅ stop | 1059s | 非空 |
| C3 | 65536 | ✅ stop | 737s | 非空 |
| C（第一轮） | 65536 | ✅ stop | 793s | 非空 |
| D | 131072 | ✅ stop | 934s | 非空 |

⇒ **65536 通过率 4/4**；16384 与 32768 各失败 1/1（都撞 length）。

⚠️ **但耗时才是真门槛**：4 次成功里有 3 次超过生产 `[worker] timeout_secs = 900`。
长上下文的日报题端点要思考 12~24 分钟 ⇒ 只修 length 不够，**超时也要一起放宽**。

⚠️ 别拿复跑的 token 数当精度：书生的 `usage` 回报不稳（同一组里出现过
`output=4854` 而正文 28879 字、`reasoning=72` 而思考文本 53762 字）。
判据只用 `stopReason` 和正文是否非空。

## 配置

```toml
[agent.pi]
max_tokens = 65536   # 写进 models.json 的 maxTokens；只对自定义端点生效
reasoning = true     # 写进 models.json 的 reasoning；不声明则 --thinking 是死参数
thinking = "low"     # 可选；端点若无视 budget，这个旋钮不起作用
```

三个值都**留空 = 行为与改动前逐字一致**（不写 `maxTokens` 键、不写 `reasoning` 键、
不传 `--thinking`）。`thinking` 的档位由 Ru41 自己校验——Pi 写错只记一条 warning
然后照默认值跑（`cli/args.js`），不能让配置笔误静默变成「没改」。

## 测试覆盖

测试覆盖正常完成、重试中间事件、失败/中止、非法结果、输出上限、取消和同一 Worker 多底座路由。
本机 Pi 1.2.0 已通过真实 get_state RPC 握手，未调用模型；模型推理和提供方认证不在离线测试验证范围内。

`max_tokens` / `reasoning` / `thinking` 三项各有单测：写进 models.json、不配就不写、
`--thinking` 真的进了命令行、不配就不进、**非法档位必须在装配阶段就红**。
