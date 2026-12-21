# 学习通 / 萤火虫 AI 模型笔记（2026-12-21）

只记「模型」相关的事实：能选哪些、怎么指定、默认是谁、速度多少、有哪些坑。
签到/作业/日程/群聊等协议细节在 `docs/chaoxing-mobile-recon.md`，
压测原始数据在 `docs/chaoxing-firefly-stress.md`。

> 本文不写手机号、密码、Cookie、token、邀请码、姓名。

---

## 1. 结论先行

- 当前账号的聊天模型选择器只有两个：
  - **DeepSeek V4.1-Flash**
  - **Qwen3.8-Flash**
- 请求体里的 `model` 字段可以指定模型；CLI 用 `--model`。
- 前端默认取 `/api/model/list` 的**第一项**，当前是 DeepSeek V4.1-Flash。
- 响应**不回显模型名**；传一个不存在的 `model` 也正常返回（不校验），
  模型自述也统一隐藏成「我是萤火虫」。
  ⇒ 只能「按契约指定」，**无法从响应侧证明服务端真的切了模型**。
- 短问答 TTFT ~2.3–2.9s；长输出约 **90 字/秒 ≈ 73–111 token/秒**；
  思考档位额外 +约 5s；60 秒空闲没有观察到冷启动。
- 有时「答得差」不是模型问题：部分问题会被意图路由转到 `educlaw` 应用，
  然后 40405 / 流读取失败（新会话也复现）。

---

## 2. 模型清单与入口

### 2.1 聊天模型列表

```
GET https://cxfirefly.com/api/model/list
```

返回（当前账号）：

```json
[
  {"id": "56420d35-...-f199648a9fxu", "name": "DeepSeek V4.1-Flash"},
  {"id": "3301d65e-...-ccd7f599d5et", "name": "Qwen3.8-Flash"}
]
```

- 加 `type=all` / `scope=all` / `source=all` 仍然只有这两条。
- `/api/front/llm/getModels`、`/api/setting/model`、`/api/model/config` 等旁路接口
  当前返回 500，不能拿来枚举更多模型。
- 结论：**当前账号/当前组织在聊天选择器里只有两个**。不代表平台只有两个；
  机构配置、智能体/应用、生图链路可能用别的模型。

### 2.2 其它 AI 入口（模型不透明）

- 萤火虫对话/意图路由：`robot.chaoxing.com`（`/v1/api/sse/chat`、
  `/v1/api-agent/taskflow/stream`）。
- 课程内 AI 助教：`/course-ans/ai/*`。
- AI 工作台 / Coze 智能体：`aicore/coze/*`（APK 类名）。
- 课程伴学：`robot-lc.chaoxing.com/v1/front/mobileLearnComp`。
- 这些入口不暴露「用哪个基座模型」；聊天选择器里的两个模型不能代表全部。

---

## 3. 怎么指定模型

### 3.1 直接调 API

`POST https://cxfirefly.com/api/chat/stream`（SSE），body：

```json
{
  "sessionId": "...",
  "content": "你的问题",
  "mode": "chat",
  "thinking": false,
  "model": "56420d35-...-f199648a9fxu",
  "files": [],
  "skillIds": [],
  "knowledgeBaseIds": [],
  "knowledgeBaseNames": []
}
```

- `model` 传 `/api/model/list` 里的 `id`。
- 不传 `model` 也能正常返回；前端会默认选第一项。
- `mode` 可以是 `chat` 或 `task`；`task` 会走技能/工具链。

### 3.2 用仓库里的脚本

```bash
export RU41_XXT_PHONE=...
export RU41_XXT_PASSWORD=...

# 默认（不传 --model）
python3 tools/chaoxing_firefly.py chat "只回复OK"

# 指定模型
python3 tools/chaoxing_firefly.py chat "只回复OK" --model "DeepSeek V4.1-Flash"
python3 tools/chaoxing_firefly.py chat "只回复OK" --model "Qwen3.8-Flash"

# 思考档位
python3 tools/chaoxing_firefly.py chat "1+1等于几？" --thinking

# 技能/任务
python3 tools/chaoxing_firefly.py chat "把这三项整理成思维导图：苹果、香蕉、橙子" --skill 思维导图整理
python3 tools/chaoxing_firefly.py chat "列出我本学期课程名称" --mode task --skill 泛雅基础信息查询
```

脚本会缓存 Cookie 到 `~/.cache/ru41-chaoxing/ff-cookies.json`（0600），
不会把凭证写进仓库。

---

## 4. 实测性能

环境：家用宽带，单机 Python，短提示/长文各一组。详细数据见
`docs/chaoxing-firefly-stress.md`。

### 4.1 延迟

| 场景 | DeepSeek | Qwen |
|---|---:|---:|
| 短回答 TTFT p50 | 2.31s | 2.62s |
| 短回答 total p50 | 2.31s | 2.62s |
| 长回答 TTFT | 3.49s | 4.46s |
| 思考档位 TTFT | 7.44s | — |

### 4.2 输出速度

| 模型 | 输出 | 流式时长 | 字/秒 | token/s（cl100k / o200k） |
|---|---:|---:|---:|---:|
| DeepSeek V4.1-Flash | 1030 字 | 11.09s | 92.9 | 110.6 / 73.7 |
| Qwen3.8-Flash | 1007 字 | 10.94s | 92.0 | 111.1 / 72.8 |

- 实际 tokenizer 在两者之间，合理区间 **73–111 token/s**，中文约 **90 token/s**。
- API 不返回 usage，以上 token 数是离线对正文计数的结果，不是服务端账单。
- 输出是突发式的：`delta` 间隔 p50 0ms，最大 1.1–1.5s。

### 4.3 并发与冷启动

- 并发 5/10/20 全部成功，20 并发 wall 3.81s，**没有 429**。
- 空闲 60 秒后新 TCP 请求 TTFT 2.56–2.76s，与热态一致，**60 秒无冷启动**。
- 更长空闲（10 分钟以上）未测。

### 4.4 上下文

- 同一 `sessionId` 内上下文持久：
  - `记住数字42` → `数字是多少？` → `42`
  - `只回复收到` → `刚才我说了什么？` → 正确复述
- 新会话互相隔离；历史在服务端 `/api/chat/history/titles`。
- 删除会话用 `DELETE /api/sessions/chat/{session_id}`。

---

## 5. 坑

1. **模型不回显**：响应没有模型名字段，模型自述也隐藏；无法从响应证明路由。
2. **非法 model 不报错**：传 `not-a-real-model` 也正常返回，可能静默回退默认模型。
3. **意图路由会截胡**：部分问题被转到 `educlaw` 应用，返回 40405 / 流读取失败；
   新会话单独问也复现，不是上下文问题。
4. **思考档位 +5s**：短问答默认关；长文/推理再开。
5. **没有 usage**：无法精确统计 token 消耗，只能离线分词或看账号额度页。
6. **技能数据路径按身份分叉**：`泛雅基础信息查询` 走了教师课程路径，
   学生账号查到空；「作业管理」也没能直接查到个人作业。
7. **不要在模型里做写操作**：加好友、提交作业、发消息等社交/教务写操作
   不要交给模型自动执行，风控和误操作成本都高。

---

## 6. 相关脚本与记录

| 文件 | 用途 |
|---|---|
| `tools/chaoxing_firefly.py` | 萤火虫客户端：登录、模型/技能、SSE 对话、多轮会话、历史清理、压测 |
| `tools/chaoxing_schedule_upload.py` | 把 Ru41 课表写入学习通日程（默认 dry-run） |
| `docs/chaoxing-firefly-stress.md` | 模型/速率/并发/Agent 原始压测记录 |
| `docs/chaoxing-mobile-recon.md` | 学习通手机端/萤火虫整体协议摸底 |

依赖：`requests`、`pycryptodome`；token 计数另需 `tiktoken`（仅离线统计用）。

---

## 7. 还没确认的

- 前端默认第一项是 DeepSeek，但服务端不传 `model` 时是否一定用 DeepSeek，无法从响应证明。
- 其它组织/角色是否能看到更多模型。
- 长空闲（10 分钟以上）是否有模型冷启动。
- 账号的 token 配额/计费口径。
