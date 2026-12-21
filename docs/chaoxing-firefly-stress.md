# 萤火虫（cxfirefly.com）模型 / 速率 / Agent 压测（2026-12-21）

模型本身的单独笔记见 `docs/chaoxing-ai-models.md`；本文只放压测原始数据。

对象：超星萤火虫 Web API `https://cxfirefly.com/api/*`（学习通升级版）。
账号：本人学生账号；只发短提示，避免长上下文和长输出把测试变成额度消耗。
网络：家用宽带（非校园网），单机 Python `requests`。
工具：`tools/chaoxing_firefly.py`（本文所有数字都可用它复现）。

> 结论先行：**短对话延迟主要在 2–3 秒；20 并发全部成功、没有 429；
> 思考档位把 TTFT 从 ~2.3s 拉到 ~7.4s；技能/任务模式能触发 tool_calls，
> 但具体技能是否真的查到数据取决于技能实现和账号身份。**

---

## 1. 测试方法

- 接口：`POST /api/chat/stream`（SSE），body 里带 `sessionId/content/mode/thinking/skillIds/model`。
- 每次请求新建一个会话，避免同一会话并发串话。
- 指标：
  - **TTFT**：从发请求到第一条 `delta` 的时间。
  - **total**：到 `done` 事件或流结束的总时间。
  - **chars**：正文长度（`delta` 累加）。
  - **events**：SSE 事件类型计数（`turn_start/delta/tool_calls/tool_progress/done` 等）。
- 模型（`GET /api/model/list`）：
  - `DeepSeek V4.1-Flash`
  - `Qwen3.8-Flash`
- 提示：`只回复两个字：收到` / `只回复OK`（避免输出长度干扰延迟）。
- 并发：`ThreadPoolExecutor`，每个线程独立 `requests.Session`。

---

## 2. 模型延迟（顺序）

| 模型 | 请求数 | 成功 | TTFT p50 | TTFT p95 | total p50 | total p95 |
|---|---:|---:|---:|---:|---:|---:|
| DeepSeek V4.1-Flash | 3 | 3 | 2.31s | 2.68s | 2.31s | 2.68s |
| Qwen3.8-Flash | 3 | 3 | 2.62s | 2.87s | 2.62s | 2.87s |

- 两个模型在短回答上差异不大；**固定开销约 2.2–2.9s**（建会话、检索、首 token）。
- 单条 `只回复OK` 的 DeepSeek 总耗时 2.59s，Qwen 2.47s（另一轮抽样）。

当前账号的 `/api/model/list` 只返回这两条；加 `type=all` / `scope=all` / `source=all`
也还是两条，`/api/front/llm/getModels` 等旁路接口返回 500。
**这只能说明「当前账号/当前组织在聊天选择器里只有两个」**，不代表平台只有两个模型——
机构配置、智能体/应用、生图等链路可能用别的模型。

### 思考档位

| 场景 | 请求数 | total | 输出 |
|---|---:|---:|---|
| `thinking=true` + `1+1等于几？只回答数字。` | 1 | **7.44s** | `2` |

- 思考档位对简单题也是 ~5 秒额外开销；不适合高频短问答。
- 响应 `done` 事件只回 `content/reasoning/turns/references/chatId`，**不回显模型名和 token 用量**，
  所以「模型是否真的切换」只能从请求侧保证（`model` 字段），响应侧无法核对。

---

### 输出速度（流式）

用长回答测流式吞吐（按 `delta` 到达时间算，不是总时间）：

| 模型 | 提示 | 输出 | TTFT | 流式时长 | 速度 |
|---|---|---:|---:|---:|---:|
| DeepSeek V4.1-Flash | 约 300 字短文 | 384 字 | 3.49s | 4.31s | **89 字/秒** |
| Qwen3.8-Flash | 约 300 字短文 | 384 字 | 4.46s | 3.40s | **113 字/秒** |
| DeepSeek V4.1-Flash | 约 800 字文章 | 941 字 | 3.32s | 10.16s | **92.6 字/秒** |

- 长输出稳定在 **90 字/秒上下**。
- 用两个分词器对同一段 1000 字左右的输出计数：
  - DeepSeek：1030 字 / 11.09s ⇒ `cl100k` 1226 token（110.6 tok/s）、`o200k` 817 token（73.7 tok/s）
  - Qwen：1007 字 / 10.94s ⇒ `cl100k` 1215 token（111.1 tok/s）、`o200k` 796 token（72.8 tok/s）
- 实际 Qwen/DeepSeek 的 tokenizer 在两者之间；按中文约 1 字≈1 token 估算，
  **约 90 token/秒**，区间 **73–111 token/秒**。
- 输出是**突发式**的：`delta` 间隔 p50 为 0ms（一次到多个字），但最大间隔有 1.1–1.5s；
  所以短回答看起来「顿一下再吐完」，长回答整体速度稳定在 90 字/秒左右。
- API 不返回 usage，以上 token 数是离线用分词器对正文计数的结果，不是服务端账单。

### 冷启动

- 空闲 60 秒后，新 `requests.Session` 发短请求：
  - 会话 A：TTFT **2.76s**，total 2.76s
  - 会话 B（另一条新 TCP）：TTFT **2.56s**，total 2.57s
- 与热态短请求（2.3–2.9s）基本一致，**60 秒空闲没有观察到冷启动**。
- 更长空闲（10 分钟以上）没测；如果模型是共享池，长空闲后可能有首次加载，
  但从 60 秒看没有明显额外开销。

---

## 3. 并发 / 速率

| 场景 | 并发 | wall | 成功 | total p50 | total max |
|---|---:|---:|---:|---:|---:|
| 并发 2 | 2 | 3.56s | 2/2 | 2.77s | 2.84s |
| 并发 5 | 5 | 4.09s | 5/5 | 2.74s | 3.39s |
| 并发 10 | 10 | 3.94s | 10/10 | 2.89s | 3.32s |
| 并发 20 | 20 | **3.81s** | **20/20** | **2.47s** | **3.40s** |
| 连续 10 条（无间隔） | 1 | 29.53s | 10/10 | 2.43s | 3.17s |

- **20 并发没有 429 / 5xx**，wall 只比 10 并发多一点点 ⇒ 服务端并发能力足够；
  单条延迟仍由首 token 的固定开销决定。
- 连续 10 条的顺序请求约 0.34 条/秒，同样没有触发限流。
- 未继续往上压（50/100 并发）是刻意的：这是共享的生产服务，20 并发已经足够说明
  「短请求 + 低并发场景不会被限」，再往上意义不大且容易误伤账号。

---

## 4. Agent / 技能能力

### 4.1 任务模式 + 泛雅基础信息查询

```
mode=task
skill=泛雅基础信息查询
prompt=列出我本学期课程名称
```

- total **5.22s**，334 字。
- SSE 事件：`round=1`、`turn_start=4`、`delta=84`、**`tool_calls=3`**、
  **`tool_progress=6`**、`turn_end=4`、`done=1`。
- 说明：模型确实读了技能说明并**发起了工具调用**，不是纯文本回答。
- 结果：技能走了「教师课程」路径，`endCourseList/topCourseList/allCourse` 都为空；
  模型自己解释「当前账号主要作为学生身份使用」，并提示可以换学生路径再查。
- 结论：**Agent 工具链是通的**；具体技能的数据路径是否正确，要单独看技能实现。

### 4.2 思维导图整理

```
skill=思维导图整理
prompt=把这三项整理成思维导图：苹果、香蕉、橙子
```

- total **4.91s**，320 字，输出结构化 Markdown（三级要点）。
- 事件：`title/turn_start/delta/done`，没有 `tool_calls`（纯指令型技能）。

### 4.3 作业管理

```
skill=作业管理
prompt=我有哪些未交作业？
```

- total **3.11s**，111 字。
- 事件：`search_status/search_keywords/turn_start/delta/done`，**没有 tool_calls**。
- 回答是「未找到提交记录 / 无法访问你的个人账号」，属于技能没查到数据。
- 结论：技能之间差异很大：有的会调工具（泛雅信息），有的只是提示词/检索（作业管理）。

---

## 5. 观察与限制

1. **延迟下限 ~2.2s**：即使只回 2 个字也要 2.3s，适合异步/后台调用，不适合
   要求亚秒响应的交互。
2. **思考档位 +5s**：短问答默认关；需要推理时再开。
3. **20 并发无 429**：短请求下服务端很稳；长输出/长上下文未测，不能外推。
4. **响应不含 usage**：`done` 只有 `content/reasoning/turns/references/chatId`，
   无法从响应直接统计 token；要计量得在请求侧估算或看账号额度页。
5. **模型不回显**：请求里的 `model` 字段是否生效，响应侧无法确认；延迟差异也不显著。
   前端 `ChatComposer` 的默认逻辑是「取 `/model/list` 第一项」——当前第一项是
   `DeepSeek V4.1-Flash`，不是 Qwen。服务端对非法 `model` 也不报错（传 `not-a-real-model`
   仍正常返回），模型自述也被统一成「我是萤火虫」，所以只能按契约指定，无法从响应证明路由。
6. **Agent 能力是「技能 + 工具」**：任务模式会发 `tool_calls`，但技能的数据路径
   可能按教师/学生身份分叉，学生账号可能查到空。
7. **成本**：本次全部是短提示，总额度消耗很小；但压测仍会消耗账号额度，
   不要在生产账号上无上限跑。

---

## 6. 会话 / 上下文 / 清空历史

### 6.1 上下文是持久的

同一个 `sessionId` 下多轮对话会保留上下文，实测：

| 轮次 | 输入 | 输出 |
|---|---|---|
| 1 | `记住数字42。只回复收到。` | `收到。` |
| 2 | `数字是多少？只回答数字。` | `收到。\n\n42` |
| 3（另一组） | `只回复收到` → `刚才我说了什么？` | `你刚才说的是“只回复收到”。` |

### 6.2 新会话是隔离的

- `POST /api/sessions` 创建新会话（UI 的「新聊天」）。
- 新会话不知道旧会话的内容（上下文按 `sessionId` 隔离）。
- 历史是服务端保存的：
  - `GET /api/chat/history/titles?page=&pageSize=` → 会话列表（标题/时间/`session_id`）；
  - `GET /api/sessions/{session_id}/messages` → 该会话的消息。
- 不是「一直在一个窗口」：Web/App 里每个「新聊天」就是一个独立会话，
  侧边栏「历史对话」可以切换。

### 6.3 清空历史

- **删单个会话**：`DELETE /api/sessions/chat/{session_id}`（实测 `code=0`，
  消息数归零、历史总数减一）。
- **不要用** `DELETE /api/sessions/chat/{chatId}`（消息 id，会 500）；
  也不要用 `DELETE /api/sessions/{session_id}`（聊天会话会返回「会话不存在」）。
- 任务模式（`mode=task`）的会话在 `GET /api/sessions` 里，
  用 `DELETE /api/sessions/{id}` 删除。
- UI 的「删除会话 / 清除」就是走这套接口；本次压测产生的 70 个测试会话
  已用 `DELETE /api/sessions/chat/{session_id}` 全部清掉，历史归零。

### 6.4 一个平台 Bug（不是上下文问题）

问「我的暗号是什么？」这类问题时，意图路由会把请求转到 `educlaw` 应用，
然后流读取失败：

```json
{"type":"route","appCode":"educlaw","intentName":"change_educlaw","source":"intent"}
{"type":"error","message":"流读取失败：\n not found: limit=67 content=7b22636f6465223a34303430352c..."}
```

- 新会话里单独问也会复现，所以**不是上下文丢失**，是路由/下游应用的问题。
- 换正常问题（数字、重复、总结）都正常。
- 这也解释了为什么有时感觉「它变笨了」：不是模型答不出，是请求被路由到了坏掉的应用。

## 7. 复现

```bash
export RU41_XXT_PHONE=...
export RU41_XXT_PASSWORD=...

# 登录并缓存 Cookie
python3 tools/chaoxing_firefly.py login

# 单轮
python3 tools/chaoxing_firefly.py chat "只回复OK"
python3 tools/chaoxing_firefly.py chat "1+1等于几？只回答数字。" --thinking

# 技能
python3 tools/chaoxing_firefly.py chat "把这三项整理成思维导图：苹果、香蕉、橙子" --skill 思维导图整理

# 压测（顺序 5 + 并发 2/5）
python3 tools/chaoxing_firefly.py stress --requests 5 --concurrency 2 5
```

Cookie 缓存默认在 `~/.cache/ru41-chaoxing/ff-cookies.json`（0600），
不要提交到仓库。
