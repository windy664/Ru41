# 失败分类与重试预算

> 2026-11-30 晚定稿。起因：一条课堂笔记任务连烧 3 次重试预算、全灭，
> 而两次尝试**走的都是同一条路**（供应方额度没恢复）。

## 0. 一句话

失败分三类，**三条互不消耗的预算**：

| 类别 | 例子 | 间隔 | 预算 | 终态 |
|---|---|---|---|---|
| **瞬态** Transient | 网络抖动、进程崩了、输出不合契约 | 指数退避 + 抖动（10/20/40s…） | `attempt_count` / `max_attempts`（默认 3 次） | 预算耗尽 ⇒ failed |
| **延后** Deferred | **配额耗尽**、**跑太慢没跑完** | 固定长间隔（默认 600s） | `deferred_attempts`（独立，默认 6 次） | 延后预算耗尽 ⇒ failed |
| **永久** Permanent | 配置错误、审批过期 | —— | 不消耗 | 立即 failed |

代码：`src/domain/error.rs`（分类）、`src/runtime/worker.rs`（间隔与预算分派）、
`src/adapters/agent/pi/rpc.rs`（把底座错误翻译成分类）、
`crates/ru41-plugin-api/src/ports/storage.rs`（`TaskStore::fail` 的 `retryable` / `deferred` 两个开关）。

## 1. 为什么必须分开

**Pi 的回退是成功的，任务却失败了。** 2026-11-30 晚的实测链路：

```
首发 minimax/MiniMax-M3
  → HTTP 429「Token Plan usage limit reached」(2056)   ← 配额耗尽
  → Pi 判它可重试（Pi 的 NON_RETRYABLE 表里没有这条措辞）
  → Pi 排 2 秒退避重试（auto_retry_start {attempt:1, maxAttempts:3, delayMs:2000}）
  → 重试时 virtual model 切到备用模型 intern/Sage-S2.1-Flash
  → Pi 认为成功（auto_retry_end {success:true}）
  → 备用模型那条路径多跑 4 轮、13 轮累计 253 秒还没跑完
  → 我们的 worker.timeout_secs=300 到了 → 掐掉 Pi 进程
  → 判 Timeout（当时算 Transient）→ 烧一次重试预算
  → 10/20/40 秒后再来一次 → 额度还是没恢复 → 同一条路 → 再超时
  → 3 次预算 20 分钟烧光，3 条失败通知
```

三个结论：

1. **Pi 的重试层不是死代码，也没白烧**：它重试 1 次就成功了（转交备用模型）。
   它解决的是「这次调用发不出去」。
2. **失败的是超时，不是配额**：配额只导致「换模型」，任务是被我们自己掐掉的。
3. **外层重试救不了**：它重试的是一个**确定性失败模式**（额度没恢复 ⇒
   每次都走同一条路）。所以「Pi 有回退为什么还要外层」这个问题的答案是：
   两层层级不同（调用级 vs 任务级），但**当时外层那层是净亏**。

⇒ 修法不是「拆掉外层」，而是**把分类补上**。

## 2. 三条具体规则

### 2.1 超时 ≠ 错，是「慢」

`Ru41Error::Timeout` 归 **Deferred**，不再烧瞬态预算。
理由：重跑一遍同样慢，烧掉预算毫无意义（「慢没有关系，完成大于完美」）。

### 2.2 配额耗尽 ≠ 限流

供应方**额度用尽**（MiniMax「Token Plan usage limit reached」、OpenAI
`insufficient_quota`…）按周期恢复 ⇒ 归 **Deferred**。

⚠️ 只认**额度用尽**的措辞，**绝不认**裸的 `429` / `rate_limit`——
那是秒级限流，重试有用，必须留在瞬态里。判据：`is_quota_exhausted()`
（`src/adapters/agent/pi/rpc.rs`）。

⚠️ Pi 自己的表（`pi-ai/dist/utils/retry.js` 的
`NON_RETRYABLE_PROVIDER_LIMIT_ERROR_PATTERN`）漏了 MiniMax 这条措辞。
我们**不改第三方包**，在自己的适配层补这一层分类。

#### 真实数据抓到的缺口：402 insufficient_balance

2026-12-01 10:05，task 541（arxiv digest）连续 3 次 attempt 全撞
`402 {"type":"insufficient_balance_error","message":"insufficient balance (1008)"}`。
**判据表里没有这条措辞** ⇒ 被当成普通失败（瞬态）⇒ 白烧 3 次预算 ⇒ 任务判死。

⇒ 补进表里：`insufficient balance` / `insufficient_balance` /
`payment required` / `credit balance is too low` /
`account balance is too low` / `out of credit` /
`exceeded your current quota` / `billing`。

⚠️ 仍然**不认**裸 `402` 与裸 `429`：前者会撞 request_id 里的数字串，
后者是秒级限流（重试有用），必须留在瞬态里。

⇒ **教训**：判据表不会自己长全。真实失败一次，就会暴露一条漏掉的措辞。
每次线上撞到新措辞，都要回填表 + 加一条单测。

### 2.3 延后类不偷吃瞬态预算

`deferred_attempts` 是独立计数器；延后类失败时 `attempt_count` **退回**
（认领时涨的那 1）。所以：

- 瞬态预算烧满后撞上配额耗尽 ⇒ 配额重投**仍然能排上队**（认领条件放宽）；
- 延后预算独立有上限（`MAX_DEFERRED_ATTEMPTS = 6`），不会无限重投。

## 3. 通知策略

- 瞬态首次失败 ⇒ 「首次执行失败，已自动安排重试」（沿用旧文案）。
- 延后类 ⇒ **只提醒一次**（task 级去重键 ⇒ insert-or-ignore），
  文案说明「暂时卡住，已推迟重试（不占用其它任务的重试额度）」。
  6 次延后 = 6 条提醒是不可接受的（用户明确要求不要噪音）。

## 4. 配置

```toml
[worker]
timeout_secs = 900
# 瞬态重试间隔基数（秒），按尝试次数指数退避并加抖动
retry_delay_secs = 10
# 延后类重投间隔（秒）
deferred_retry_delay_secs = 600
```

⚠️ `retry_delay_secs` 以前是**硬编码 10**（`src/main.rs`），现已可配。

## 4.1 主力模型（2026-12-01 换）

生产主力已从 `minimax/MiniMax-M3` 换成 **`intern/Sage-S2.1-Flash`**：

```toml
model = "intern/Sage-S2.1-Flash"
provider = "intern"
api_key_env = "INTERN_API_KEY"
base_url = "https://discovery-api.intern-ai.org.cn"
api = "anthropic-messages"
fallback_models = []          # ← 故意留空
```

- **不留 MiniMax 兜底**：MiniMax 那个 key 额度彻底用尽，402 `insufficient_balance`
  连一次调用都过不了 ⇒ 留在 fallback 链里等于 **Pi 每次重试都切过去再失败一次**
  （多花时间、还污染失败原因）。配置段 `[agent.pi.providers.minimax]` 仍保留备用。
- 换完后的生产实证：task 541 前 3 次 attempt（MiniMax）全撞 402 ⇒ 第 4 次
  （attempt 770，intern）**145 秒成功**；task 542 首次 attempt（intern）**131 秒成功**。
- 教训：**兜底链里的每一条都必须是「此刻真的能用」的**，否则兜底本身变成故障源。

## 5. 判据

| 层 | 文件 | 覆盖 |
|---|---|---|
| 分类 | `src/domain/error.rs`（单测） | 超时/配额 ⇒ Deferred；进程崩 ⇒ Transient；配置错 ⇒ Permanent |
| 底座翻译 | `src/adapters/agent/pi/rpc.rs`（单测） | 认得 MiniMax 额度用尽；**不**把裸 429 当额度 |
| 存储 | `tests/deferred_retry.rs` | 不烧瞬态预算 / 瞬态照烧 / 延后预算有上限 / 延后重投不受瞬态预算限制 |
| 调度 | `tests/worker.rs` | 超时与配额的重试次数超过瞬态预算；延后类只提醒一次 |

对照实验脚本 `tools/contrast_retry_fix.py`：把每处修复改回去，
确认对应判据**真的变红**（7/7 通过）。

## 6. 还没做的

- **尊重服务端 `retry-after`**：opencode 会取 `max(退避, retry-after)`（封顶 15 分钟）。
  我们现在只有固定长间隔。
- **Pi 侧的白等**：Pi 把额度用尽当普通限流，2 秒后重试一次（那一次转交备用模型，
  所以不算白等，但多花 2 秒）。改第三方包的成本/收益要再评估。
- **超时预算的独立计数**：目前超时与配额共用 `deferred_attempts`。
  「跑太慢」和「额度用尽」的恢复时间尺度不同，理想上该分开。
