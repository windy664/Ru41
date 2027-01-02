# 学习通签到监控说明

学习通（超星）课程签到活动的检测与提醒。与智慧树不同，学习通协议是活的纯 HTTP
（无浏览器、无验证码路径），因此**不经过 sidecar**，协议端直连实现在 Rust 模块内，
形态与 ecard 一致。协议调研见 docs/chaoxing-recon.md。

## 架构分工

- `modules/chaoxing/source.rs`：协议客户端——`fanyalogin` 登录（AES-128-CBC 加密账密）、
  `courselistdata` 课程列表（HTML 解析）、`activelist` 签到活动（JSON）、`preSign` + `stuSignajax` 手动签到。
- `modules/chaoxing/service.rs`：轮询编排——新活动落 records 去重，待签活动经默认通知出口提醒。
- 凭证在 `[sources.chaoxing]`（建议环境变量 `RU41_XXT_PHONE` / `RU41_XXT_PASSWORD` 注入）；
  会话 cookie 持久化在 `.ru41/chaoxing/cookies.json`（gitignored），复用避免反复账密登录。

## 登录方式（2027-01-02 新增 CAS）

| `login_mode` | 链路 | 凭证 |
|---|---|---|
| `password`（默认，向后兼容） | `passport2.chaoxing.com/fanyalogin` | `RU41_XXT_PHONE` / `RU41_XXT_PASSWORD` |
| `cas` | 正方 CAS → 超星统一认证 → `passport2.chaoxing.com/wlogin` | 复用 `[sources.jwxt]` 或 `RU41_JWXT_USERNAME/PASSWORD` |

- 共享实现在核心 `src/adapters/chaoxing_sso.rs`（与 `library` 的 CAS→超星链同一条：
  `unified-auth.chaoxing.com/login_auth/v2/gzus/*`）；插件只负责把拿到的
  `.chaoxing.com` cookie 写进 `cookies.json`。
- CAS 的 TGT/cookie 另存 `cas-session.json`（与 cookies.json 同目录），不污染
  jwxt/library 的会话文件。
- 2027-01-02 实测：`cargo run --example chaoxing_sso_probe -- ru41.toml` 返回
  23 条 cookie（`_uid/fid/p_auth_token/vc3/xxtenc/...`）；清空 cookies.json 后
  `RU41_XXT_LOGIN_MODE=cas ru41-client --jobs chaoxing --once` 重新走 CAS
  登录并 `status=ok`（12.7s，含 CAS 算术验证码）。
- 没配 CAS 凭据时自动回退 `password`（只打日志，不阻塞只读容器）。

## 配置（ru41.toml）

```toml
[sources.chaoxing]
# phone = "10000000000"        # 或环境变量 RU41_XXT_PHONE
# password = "..."             # 或环境变量 RU41_XXT_PASSWORD
# cookie_path = ".ru41/chaoxing/cookies.json"
# interval_secs = 60           # 轮询间隔；签到窗口常为 1-2 分钟，太疏会漏
# notify = true                # 待签活动经 [notify] 默认出口推送
# enc_sample_path = "/data/chaoxing/enc-samples.jsonl"  # enc 科研线样本库；置 null 关闭
```

## 运行

```bash
ru41 chaoxing poll                          # 采集一轮并按需提醒（cron 友好）
ru41 chaoxing run                           # 常驻轮询（schedule run chaoxing 等价）
ru41 chaoxing sign 1000174332257            # 手动签普通/手势/签到码
ru41 chaoxing sign 1000174332257            # 位置签到（坐标缺省用 default_lat/lon/addr 配置）
ru41 chaoxing sign 1000174332257 --lat 30.1 --lon 120.2 --addr "教学楼"   # 显式覆盖位置
ru41 chaoxing sign 1000174332257 --enc "XXXX"        # 二维码签到（enc 来自现场二维码）
ru41 chaoxing sign 1000174332257 --photo ~/me.jpg    # 拍照签到（缺省用 photo_path 配置）
```

## 作业监控（chaoxing-work，独立低频任务）

纯 Rust 直采（无 sidecar），与签到共用登录会话和 cookie：

```
stucoursemiddle（进课）→ 提取 enc/openc/workEnc 三件套
  → mooc2/work/list（enc 必须用 workEnc，t/stuenc 伴随）
  → 未交作业才拉详情页 work/task 取截止时间（请求预算控制）
```

- 轮询间隔默认 1800s（`work_poll_secs`），与签到 60s 是两个独立调度任务
- records kind `chaoxing_work`（key `{courseId}#{workId}`）快照去重；
  临期/过期每日最多提醒一次（kind `chaoxing_work_alert`）
- 新作业提醒一次；未交→已交变迁 → ✅ 回执并自动回勾待办（`work_todo_sync`，默认开）
- **完成判定只来自平台状态**（2026-11-29 起，2026-11-30 定稿）：临期提醒是**一条纯消息
  通知**（课程｜作业｜截止｜还剩多久），**不建交互卡片、没有按钮**。用户点任何按钮都不能
  代表他交了 ⇒ 回勾待办与收口提醒一律走上面那条「未交→已交」的平台判定。按钮早期叫
  「已完成」、点了直接勾待办，等于把「有没有交作业」交给用户自己判断 ⇒ 用户点完提醒还停了，
  平台其实没交 ⇒ 漏提醒。中途试过加「我已提交」按钮（语义「用户声称做完了，请去平台核实」，
  核实前每 2 小时继续提醒），最后连卡片整个拆掉：**完成与否由平台决定 ⇒ 提醒就不该有
  按钮**。没有按钮 ⇒ 没有「点一下就不再提醒」的停止条件 ⇒ 临期改**每天最多一条**。
- **Obsidian 聚合**（`work_vault_sync`，默认开）：每课写 `学习通作业.md` 课程索引 +
  `{截止日}_{作业名}/作业说明.md`（结构与智慧树同构），并聚合两平台快照写学期级
  `作业总表.md`；`vault_course_dir` 缺省与 zhihuishu 相同学期目录，`vault_courses`
  映射跨平台同名课程到同一目录。后续新作业平台按同一结构接入。
- 红线：作业只提醒/跟踪/归档，不做自动作答（自动答题=代写）
- QQ 查询：`/作业` 是跨平台聚合命令（`modules/homework`），学习通 records 快照 +
  智慧树 sidecar 报告合并出一张清单；注册顺序保证它先于单平台 handler 命中。

```bash
ru41 chaoxing work     # 采集一轮作业并按需提醒/同步（cron 友好）
```

## 日程镜像（chaoxing-schedule，2026-12-23）

把本地 `event`（个人行程 + jwxt 课表生成的事件）单向镜像到学习通「我的日程」。
独立低频任务，与签到/作业互不影响。

```toml
[chaoxing]
# 默认 true；false 关闭镜像
schedule_sync = true
# 轮询间隔（秒），默认 600
schedule_sync_secs = 600
# 向前看多少天，默认 14
schedule_horizon_days = 14
```

```bash
ru41 chaoxing schedule                 # 手动跑一轮
ru41 schedule run chaoxing-schedule    # 常驻（compose 有 chaoxing-schedule 服务）
```

- 幂等键：`event_id@occurrence_starts_at`，映射存
  `chaoxing_schedule_state/links`（整份文档 + revision CAS）。
- 周期事件先展开成 occurrence 再推（学习通没有 weekly 重复）。
- 标题带地点：`课程 @教室`。
- 跳过 `source.channel="chaoxing"`，防止反向镜像成环。
- **反向镜像**：云端里没有 outbound link 的条目会写成本地
  `evt_cx_<云端id>`（`source.channel="chaoxing"`），云端删除后本地镜像置 `cancelled`。
  课表类条目按 `jwxt_timetable` 的 `(课程 @教室, 开始秒)` 去重，不抄重复副本。
- 只删**未来**的外部条目；过去只删映射，不抹历史。
- 学习通没有 update：改时间 = delete + save；`save` 不返回 id，必须再 load 找 id。
- 云端直读/直写接口：`/api/v1/calendar/cloud`（见 `docs/calendar-integration.md`）。
- 隐私：开启后个人行程标题/地点会进学习通；默认开，介意就设 `schedule_sync = false`。
- **本地提醒默认开启**：学习通只是云端日程数据库，通知仍由 Ru41 发；
  反向镜像把云端手建日程写成本地 `event`，同样会被提醒。
  临时关闭：`RU41_LOCAL_SCHEDULE_REMINDERS=0`。
  ⚠️ Ru41 不读学习通的通知；学习通 App 自己的提醒是另一条通道。

## 数据模型与幂等键

- records kind `chaoxing_sign`，key `{courseId}#{activityId}`：活动快照
  （课程、类型、起止时间、状态）。首次发现入库；此后只在状态变迁时经乐观并发
  （revision CAS）更新快照并产出回执，天然去重。
- records kind `chaoxing_alert`，key `login:{date}`：登录态失效告警每日最多一次。

## 通知策略

三类消息都走 `[notify]` 默认出口，推给宿主：

1. **待签提醒**（活动首次发现且进行中未签）：
   `【学习通签到】N门课程 M 个签到活动，K 个待签 - ⏰课程｜类型｜进行中，截止 …｜id=…`
   消息带 activity_id，可直接 `chaoxing sign <id>`。
2. **结果回执**（poll 检测到状态变迁，无论从哪里签的）：
   `【学习通签到回执】 - ✅课程｜类型｜签到成功 / - ❌课程｜类型｜已结束，仍未签到`
   只认两类变迁：未签→已签（✅）、进行中→结束未签（❌）；已签后的收尾状态
   变化（(1,0)→(2,0)）不重复播报。
3. **命令行签到回执**：`chaoxing sign` 成功 → `✅ 学习通签到成功：…（平台响应：…）`；
   平台拒绝 → `❌ 学习通签到失败：…`。命令行签到会同步把快照标为已签，
   下一轮 poll 不会重复播报同一条。

## 签到类型支持

全部类型共用 `stuSignajax` 一个端点，差异只在参数填充（对齐社区长期在用的实现）：

| 类型 | 命令行支持 | 参数差异 |
| --- | --- | --- |
| 普通(0) / 手势(3) / 签到码(5) | ✅ 直接签 | `objectId=aaa`、`lat/lon=-1`；先 preSign |
| 位置(4) | ✅ 坐标缺省用配置 | `name`=姓名、`address`=地址文本、真实 `latitude/longitude`、`ifTiJiao=1` |
| 二维码(2) | ✅ 需 `--enc` | `enc`=现场二维码里的时效 token + `location` JSON 参数 |
| 拍照(1) | ✅ 照片可配置 | 先传云盘（uservalid → /upload）换 `objectId` 再签；不走 preSign |

坐标与照片的缺省来源（命令行参数 > 配置 > 内置兜底）：

- 位置/二维码：`default_lat` / `default_lon` / `default_addr`（宿舍坐标与地址文本）；
- 拍照：`photo_path` 指定的本地照片；都没配时用内置兜底照片（一张已在平台验证过的图片）。
- 二维码 enc 没有缺省——它由服务端生成、只随二维码图片分发，物理上必须现场获取。

## 二维码照片签到（图片驱动）

**enc 的来源与有效性**（2026-10-23 生产实测修正）：平台**会**校验 enc 真实性，
伪造值得到「签到失败，请重新扫描。」（社区流传的「不校验」结论已被证伪，
相关代码已删除）。但窗口内任意一个**历史** enc 始终有效——二维码 10 秒轮换
不影响旧 token（这也是学生扫同学几分钟前截图能成功的原因）。

因此自动签 QR 的正道是**图片驱动**：把二维码拍照/截图/转发给机器人（QQ 单聊），
机器人自动下载图片 → rqrr 解码出 `activeId` + `enc` → 以真实 enc 签到 →
✅/❌ 回执。识别不出签到码的图片照常走 agent 通道，无误触发。

注册方式：`ModuleDef.qq_image_consumers`（ModuleDef 第 4 闭包，与 qq_handlers
同构的数据驱动注册）；实现 `ports::commands::ImageConsumer`，渠道不感知业务。
 Cookie 与签到轮询各一份（`cookies.qr.json`），避免两进程争写同一会话文件。

## enc 科研线（B 探测 + C 采样）

目标：判定 enc 是否可推导（若可推导则 QR 无需照片即完全自动）。

- **C 被动采样**：照片解码出的每个 enc 都落 JSONL（`enc_sample_path` 配置，
  缺省 `/data/chaoxing/enc-samples.jsonl`，持久卷）；成败都记，平台拒绝原文是
  token 有效期分析的关键数据。多进程追加写，任何 I/O 失败静默（永不影响签到）。
- **B 窗口探测**：tracker 见 QR 待签即后台抓学生端详情页 HTML + preSign 响应体，
  正则抽 enc 候选入库（`source=probe`）；原始工件落 `样本库目录/probe/{活动id}/`。
  若平台把当前 enc 泄漏给学生可见接口 → 完全自动化的钥匙（8 年无公开先例，
  探测成本≈0）。
- **离线分析**：`scripts/enc-analysis.py`（字符集/长度分布、相邻样本差异位、
  base32/base36 嵌入 epoch 探测）。

## 自动签到（auto_sign）

`auto_sign = true` 时进入 agent 模式：poll 发现待签活动的**当场就签**（≤60s 延迟），
全类型除二维码外全自动：

| 类型 | 自动签行为 |
| --- | --- |
| 普通/手势/签到码 | 直接签，✅ 回执 |
| 位置 | 用默认位置（default_lat/lon/addr）自动签 |
| 拍照 | 用 photo_path 或内置照片自动签 |
| 二维码 | enc 只在二维码图片里 → ⏰ 提醒 + **照片发给机器人即签**（见上节） |

失败语义（防风控的核心设计）：

- **平台明确拒绝** → 打 `auto_attempted` 标记 + ❌ 回执（含平台原话），**绝不自动重试**
  ——对同一活动反复撞接口是最典型的机器特征；人工判断后可 `chaoxing sign <id>` 重签；
- **网络等瞬时错误** → 快照不动，下一轮 poll 自然重试（窗口常为 1-2 分钟，最多撞 1-2 次）；
- 每次自动签都有 QQ 回执可审计：✅/❌ + 平台原话。

## 边界

1. 位置签到的地址文本与教师设定的签到点距离由平台校验；坐标/地址来自宿主配置。
2. 轮询是只读枚举（accountManage 校验 + 课程列表 + 每课活动列表，每轮 3+N 个请求）；
   登录优先复用持久化 cookie，账密登录只在会话失效时发生，降频保号。
3. 凭证只存 gitignored 的本地配置或环境变量；cookie 文件等同登录态，不入库。

## 边界与限制

- 课程列表只读主列表（courseFolderId=0），课程文件夹内的课程不展开（当前账号无此需求）。
- `sign` 需要活动在课程列表中可见且未结束；已结束活动平台会拒绝。
- 页面改版风险集中在 `decode_course_list`（HTML 分块正则）——协议库用 BeautifulSoup
  做同样的事，改版时对照 docs/chaoxing-recon.md 里存档的响应样本修这一个函数。
- 登录若触发平台风控（验证码），模块只能报错提醒，需人工手机端登录后重试。

## 限流与轮询节奏（2026-11-27 实测：这套机制从落地那天起就没生效过）

限流是**我们自己做的**：10-29 加的课表窗口自适应轮询（`56d24ae`），11-03 迁插件时
补上限流冷却（`61eb17f`）。但它一直没生效——记账键写错了。

| 键 | 用途 | 写法 | 后果 |
|---|---|---|---|
| `chaoxing_meta/last_full_poll` | 窗口外「每 30 分钟兜底一轮」的配额记账 | `put_document(..., None, ...)` | insert-or-ignore ⇒ 时间戳停在 10-29 ⇒ `now - last >= 30min` 恒真 ⇒ **退避完全失效** |
| `chaoxing_meta/course_titles` | 课表窗口按学习通课程名模糊过滤 | 同上 | 停在 10-29，窗口过滤用旧名单 |
| `chaoxing_meta/rate_limited_until` | 命中限流后的冷却期 | 同上 | 停在 10-31（已过期）⇒ **限流后连喘息期都没有** |

⇒ 2026-11-27 生产实测：`ru41-chaoxing` 每 61 秒轮询一次 activelist，平台从 12:2x
起持续回「活动列表返回异常: 请勿频繁操作」⇒ `sign_activities` 恒 0 ⇒ **签到监控
整天失明**（真签到来了也看不见）。`activity_fail` 日告警 11-26 就推过一次。

**修法**：`put_meta()` helper —— 先读 revision 再带 revision 做 CAS 写（与智慧树
`write_meta` 同一写法），三个写入点全改走它。2026-11-27 13:04 上线后实测：三个键
时间戳全部刷新到 13:04，13:05 起每轮 `window_skipped: true`（不再发任何网络请求）。

### 窗口内也要尊重限流冷却

冷却原本只作用于**窗口外**（「窗口内不受影响，签到时效优先」）。但平台已经在拒收时，
每 61 秒重试不会让它放行，只会把封禁拖长 ⇒ 整个签到窗口都签不到。所以窗口内也退避，
但用**短冷却**（5 分钟）：平台一放行就能马上补签，不至于把整个窗口赔进去。

`rate_limited_until` 文档现在存两个时间：`ts`（窗口外 2 小时）与 `window_ts`
（窗口内 5 分钟）；旧数据只有 `ts` 时回退到 `ts`（保守，宁可多等）。
报告新增 `rate_limit_backoff` 字段，日志里能区分「不在窗口」与「窗口内但因限流跳过」。

### 教训

`put_document(kind, id, None, v)` 是 **insert-or-ignore**，不是覆盖写：第二次写不覆盖，
值永远停在第一次写的那天。凡是「每次轮询都要刷新」的时间戳/状态键，一律要带
revision 做 CAS；`alert` 去重键、首次插入语义正确的键才可以用 `None`。
