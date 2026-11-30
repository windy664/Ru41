---
type: source-adapter
status: implemented
source: 智慧树 sidecar 报告文件（.ru41/zhihuishu/report.json）
updated: 2026-10-19
tags: [Ru41, 智慧树, 作业, deadline, source]
---

# 智慧树作业提醒说明

校园课程作业 deadline 提醒模块：读取 sidecar 采集器写出的报告文件，新任务落 records 去重，未完成任务按截止时间分类（新作业 / 临近截止 / 已过期 / 考试式），纯 Rust 规则判断（不经 Agent），经 `[notify]` 默认出口提醒。代码：`src/modules/zhihuishu/`（config/source/service）；配套调研与决策见 [智慧树侦察](zhihuishu-recon.md)。

## 架构分工（重要）

- **采集端不在 Ru41 内**：登录智慧树、枚举课程与任务、写 `report.json` 全部由独立 Docker sidecar（`~/Projects/zhihuishu-sidecar/`，Playwright + Xvfb）完成。Ru41 是纯消费端，不接触智慧树网络协议，不持有账号密码。
- **视频学习自动化同样不在 Ru41 内**：Autovisor sidecar 负责；本模块未来只消费其产出。
- 契约是 `report.json` 一个文件；sidecar 挂了只影响当轮数据新鲜度，不影响 Ru41 运行。

## 报告文件契约（v1）

默认路径 `.ru41/zhihuishu/report.json`，JSON 结构（`//` 后为说明，实际文件不含）：

```jsonc
{
  "generated_at": "2026-10-19 15:30:00",     // sidecar 本地时间，可选
  "login_ok": true,                          // false 时每日提醒一次「需重新登录」
  "courses": [
    {
      "title": "职业生涯规划",                // 必填；参与幂等键
      "platform": "polymas",                 // polymas | wenda，可选
      "course_home_url": "https://…",        // 可选
      "content_published": true,             // 视频内容是否已发布（刷课解锁信号）；null=无法判断
      "progress": 42,                         // 「总学习进度」百分比 0-100；null=读不到（页面没开/版式变了）
      "catalog": null,                        // 上游 Autovisor 认得的课程目录类型（wisdom/fusion/hike/legacy）；null=上游刷不了这门课
      "tasks": [
        {
          "activity_task_id": "9VDE…",       // 必填；平台任务 ID
          "title": "第五节课 课前测",         // 必填
          "kind": "assignment",              // assignment | group | exam | other，可选
          "start_at": "2026-10-23 00:00:00", // 布置时间（顶层 startTime 缺失时回退 classTaskTimeList[0]），可选
          "end_at": "2026-10-31 00:00:00",   // 截止时间，可选（无则不参与到期分类）
          "completed": false,                // 已完成则跳过所有提醒；null=平台没给完成态(未知)
          "total_score": 20.0,
          "exam_duration_minutes": null,     // >0 即考试式
          "video_invigilate": null,          // true 即考试式
          "late_submit": false,                // 详情页 isDelay；仅未完成且非考试式任务会被抓取
          "content": "作业描述…"               // 列表 content，详情页 requirements 更富时被覆盖
          "attachments": [                     // 详情页附件（sidecar 已下载；file 相对数据根）
            {"name": "作业要求.docx", "file": "attachments/{task_id}/作业要求.docx"}
          ]              // 列表 API 的 content 字段，空则 null；进入 Vault 作业说明
        }
      ]
    }
  ]
}
```

除各层 `title` / `activity_task_id` 外字段均可缺省；未知字段会被拒（`deny_unknown_fields`，方便契约演进时及时发现版本不匹配）。

## 配置（ru41.toml）

```toml
[notify]
channel = "feishu"

[sources.zhihuishu]
report_path = ".ru41/zhihuishu/report.json"  # 缺省即此路径
deadline_days = 3                            # 截止前 N 天进入每日提醒，默认 3
interval_secs = 21600                        # zhihuishu run 轮询间隔，默认 6 小时
notify = true                                # false 则只记 records 不推送
todo_sync = true                             # 未完成作业自动写进待办并在平台完成时回勾，默认 true
vault_sync = true                            # 作业清单/说明同步进 Obsidian 课程目录（需 [obsidian]），默认 true
# vault_course_dir = "01-Courses-课程/2026-Fall-大一上"   # 学期目录，默认此值
# vault_courses = { "职业生涯规划" = "大学生职业生涯规划" } # 覆盖内置课程名映射
```

## 运行

```bash
cargo run --locked -- zhihuishu poll   # 读一轮报告并按需提醒（适合系统 cron）
cargo run --locked -- zhihuishu run    # 常驻周期轮询
```

建议节奏：systemd timer 每晚先跑 sidecar 采集器，再由 `zhihuishu poll`（或常驻 `zhihuishu run`）消费新鲜报告。

## Obsidian 课程目录同步

`[obsidian]` 配置就绪时（`vault_sync` 默认开），每轮轮询把报告覆写进 Vault 课程目录：

```
01-Courses-课程/2026-Fall-大一上/
  大学生职业生涯规划/
    智慧树作业.md                          # 课程索引：未完成/已完成清单，任务行双链到作业说明
    2026.10.13_第三讲 小组课堂表现题（8分）/
      作业说明.md                          # frontmatter(course/task/kind/due/score/status) + 平台描述
      第三讲 小组课堂表现题.docx            # 平台附件（sidecar 自动下载，原名拷入）
    2026.09.29_随堂练习：生涯类书籍思维导图/
      作业说明.md
```

- 文件夹名 `{YYYY.MM.DD}_{作业名}`，日期取布置日（缺省截止日）；作业名中的文件系统不友好字符替换为「－」。
- 附件由 sidecar 从详情页 `requirementFileList` 等下载（登录态直连 OSS），Ru41 按原名拷入作业文件夹；缺失只跳过。
- 每轮整体覆写，内容无变化则不 commit 不播报；提交信息带 `[ru41]` 前缀，obsidian 整理游标只推进不重整。
- 课程名 → Vault 目录名经 `vault_courses` 映射（缺省内置当前学期映射），未映射课程按原名建目录。
- 只写 `ports/vault` 端口；`[obsidian]` 未配置或 `vault_sync = false` 时整段跳过。同步失败降级为一条 ⚠️ 提示，不影响任务与待办。

QQ 侧另有查询命令（装配层自动注册）：单聊发送 `/作业` 或直接问「作业还有哪些没交」，机器人给出**跨平台聚合**清单（学习通 + 智慧树，新平台随接入追加），按已过期/临近截止/稍后分组；需先 `绑定 <口令>`，群聊不展示（个人数据）。

## 通知策略与幂等键

| 事件 | 行为 | 幂等键（records kind `zhihuishu_task` / `zhihuishu_alert` / `zhihuishu_content`） |
| --- | --- | --- |
| 任务首次出现 | 提醒一次（考试式标注「需人工」） | `{课程标题}#{activity_task_id}`，任务快照 |
| 未完成且临近截止 / 已过期 | 每日最多提醒一次 | 同上 + `:{YYYY-MM-DD}` |
| 登录态失效 | 每日最多提醒一次 | `login:{YYYY-MM-DD}` |
| 课程视频内容首次发布 | 播报一次（Autovisor 解锁信号） | `content:{课程标题}` |
| 未完成作业首次出现 | 自动创建待办（`todo_item`，考试式 🔒 + High，remind_at=截止时刻） | 随任务快照 `todo_id` 落库 |
| 平台侧作业完成 | 回勾对应待办并播报一次；待办已被人工完成/取消则静默跳过 | 快照 `todo_synced` 标记 |

- 已完成（`completed: true`）的任务不触发任何提醒，只入快照。
- **完成判定只来自平台状态**（2026-11-29 起，2026-11-30 定稿）：临期提醒是**一条纯消息
  通知**（课程｜作业｜截止｜还剩多久），**不建交互卡片、没有按钮**。用户点任何按钮都不能
  代表他交了 ⇒ 回勾待办与收口提醒一律走上面「平台侧作业完成」那条平台判定。按钮早期叫
  「已完成」、点了直接勾待办，等于把「有没有交作业」交给用户自己判断 ⇒ 用户点完提醒还停了，
  平台其实没交 ⇒ 漏提醒。中途试过加「我已提交」按钮（语义「用户声称做完了，请去平台
  核实」，核实前每 2 小时继续提醒），最后连这个也去掉，**整个卡片机制都拆了**。
  没有按钮 ⇒ 也就没有「点一下就不再提醒」这个停止条件 ⇒ 临期改成**每天最多一条**的通知
  （与选做、过期提醒同口径），别刷屏。
- **完成态三态化（2026-11-13 起）**：`completed` 有 `true` / `false` / `null`（未知）三态。
  只有「平台明确说未完成」（`false`）才算**重开**（老师打回/开放补交）→ 重建待办 + 推送；
  `null`（接口没给完成态）**不触发**翻转——旧实现把未知猜成 `false`，于是已完成的作业
  被反复判成「老师打回」，重建待办并反复提醒（军事理论「第一次线上作业」实况：
  平台已批阅且 85 分，却被长期列为未完成）。
- 待办同步是单向的（平台 → 待办）：在待办里手动勾掉不影响平台状态，作业没交就仍会触发「临近截止」提醒。
- 重开时旧待办会作废（`cancel`），同一条作业只留一条 active 待办——旧实现只新建不关，
  待办列表会出现两条同作业的重复条目。
- **僵尸快照归档（2026-11-13 起）**：平台把作业重发一遍会换 `activityTaskId`，旧 key 从此
  不再出现在报告里；快照若一直留着 `completed=false`，`/作业` 会永远挂一条其实早已交完的
  作业（思想道德与法治「德法第一次线上作业」旧 id → 新 id 已完成）。
  归档规则（保守，宁可多留也不误删）：
  - 同课程同标题出现新 key → 立即归档，记 `superseded_by`；
  - 课程本轮仍采到任务、但该 key 连续 2 轮没出现 → 归档（容忍偶发漏采一轮）；
  - 本轮整门课没采到任务（采集失败）→ 整门课跳过，不做判定。
  归档后的快照不再出现在 `/作业` 清单里，其待办一并作废；任务重新出现时自动撤销归档。
- 到期分类每轮重算（报告里如实反映），只有**通知发送**受幂等键约束。
- 通知合并为一条消息发送，目标由装配层按 `[notify]` 渠道解析（同 ecard 模式）。

## 红线（与调研文档一致）

- **考试式作业**（`exam_duration_minutes > 0` 或 `video_invigilate = true`）：只提醒人工完成，永不进入任何自动作答流程。
- 本模块只读报告文件，不向平台写回任何数据；作答草稿（未来的 skill）产出也必须经人工审核。

## 边界与限制

- 报告文件缺失或 JSON 损坏：当轮 `poll` 报错退出（cron 场景下次日自愈），不影响 records 中已有状态。
- `end_at` 按本机时区解析（服务器应为 Asia/Shanghai）；平台只提供分钟级时间。
- **时间格式归一化（2026-11-13 起）**：平台的「全局待办」接口（`findNoFinishTaskTotal`）的
  `startTime`/`endTime` 返回毫秒 epoch（如 `"1794628800000"`），而逐课采集接口返回平台已格式化好的
  ISO 串（如 `"2026-11-14 12:00:00"`）——两者是同一时刻却写法不同。sidecar 侧统一归一化到契约格式
  （`normalize_time()`，显式按 UTC+8 换算，**不依赖容器本地时区**：sidecar 容器没设 TZ，是 UTC）；
  Rust 侧 `load_report()` 再兜一层（`normalize_platform_time()`）。未归一化时，同一时刻的两种写法会被
  当成「截止变更」误报并推送卡片，同时 `parse_platform_time` 解析失败会让该作业的截止/临期判定与
  待办 `due_at` 一起失效。
- 任务完成状态来自 sidecar 抓取时刻；交作业后到下次采集之间仍会收到当日提醒，属预期。
- 老平台（wenda）课程任务已于 2026-10-26 补齐结构化解析（sidecar 点「作业考试」读 `examStu/NowExamList` + `homeworkUser/List`；字段名防御式映射，首个真实条目原文留档 `wenda_raw.jsonl` 校准）。
- **wenda 完成态字段（2026-11-13 校准）**：wenda 不下发 `isCompleted/completed/isFinish/finished`，
  真实信号是 `answerScore`（得分）/ `isShowScore`（已显示成绩）/ `status`
  （1=已提交待批阅、4=已批阅、0=未提交）。`isComplete` 字段不可信（已批阅的作业它也报 `"0"`），一律不采信。
  旧映射只看 `status` 且只认 `status==1`，于是「交作业后 status=1 判对、批阅后 status=4 判错」，
  已完成的作业被判成未完成。
- **全局待办合并不再覆盖逐课真值（2026-11-13 起）**：`merge_global_todo()` 只做两件事——
  补上逐课流没有的任务（跨平台补考等）、补上缺失的截止时间。完成态与 ddl 一律以逐课流为准：
  全局待办是跨课程 pending 视图，平台会把「等老师批阅/加分」的课堂表现类作业也留在里面
  （职业生涯规划 3 个课前测已交但仍列着），而它的截止时间是课程级日期
  （课前测 ddl 曾被从 10-31 改写成 11-30）。逐课流没给完成态（未知）时才用全局流兜底成未完成。
- `late_submit`（是否允许迟交）来自详情页 `isDelay` 字段（文本兜底）；**未完成且非考试式任务**才访问详情页，考试式任务红线跳过、绝不进入答题页（只读文本与网络响应，不点任何提交入口）。
- 详情抓取幂等：`attachments/{task_id}/` 已存在直接复用（删目录强制刷新）；单任务失败只降级，不破坏整轮。
- `content_published` 由 sidecar 点击「我的学习」解析「共 N 个学习资源」得出；wenda 平台与特殊版式（如图谱课）返回 null，宁缺毋滥。首轮部署时已发布的课程会各播报一次，属预期。
- `progress` 是同一次探测里从「总学习进度 42%」读到的**课程整体**进度（2026-11-21 加）。**判「有没有内容」只能用资源数、不能用进度**（「总学习进度」恒在，哪怕 0% 也会假阳性）；但进度值本身可用——它是**刷课目标生成器**（`sidecar/zhihuishu-sidecar/scripts/plan_targets.py`）判断「这门还剩多少」的唯一数据源。
- `catalog` 是同一次探测里数出来的**上游 Autovisor 认得的课程目录类型**（`wisdom`/`fusion`/`hike`/`legacy`，2026-11-21 加）。上游认课**不靠域名、靠 DOM 选择器**（`modules/lesson_navigation.py`），四类都不命中就抛「课程目录加载超时」→ 该门课失败 → **整轮 break**（后面的课一节都刷不到）。实测我们门户上的 9 门课分属三个平台（`ai-smart-course-student-pro.zhihuishu.com` / `hike-teaching-center.polymas.com` / `wenda.zhihuishu.com`），**四类选择器全部命中 0**，所以 `catalog` 目前全是 `null`——上游 Autovisor 刷不了我们的任何一门课，改走自研脚本 `sidecar/zhihuishu-sidecar/scripts/brush_courses.py`（按平台分发到 `brush_polymas.py` / `brush_aismart.py`，见 `docs/zhihuishu-watch.md`）。
- QQ 自然语言拦截刻意保守：须同时含「作业/截止」类词与疑问色彩才应答，其余落 Agent；`/作业` 带参数时不拦截。

## 签到监测（预留章节，进行中）

> 状态：**等手机抓包**（2026-10-26 起）。本节先占位，端点配方抓到后回填。

**目标**：上课时段检测到课堂开放即 QQ 推送「课堂已开放，注意知到 App 签到」。
**红线**：只监测 + 推送，**绝不代签**（不伪造位置/照片、不抢签到码）。

已实测的底子：

- 网页端无签到面：课堂开放窗口内网页零签到 API/零弹窗，签到是知到 App 侧行为。
- `GET https://cloudapi.polymas.com/student-course/lesson/live/list?courseId=<id>&term=20271`
  + `authorization: <JWT>` 头（非 cookie）→ 200；`data` 数组非空 = 有开放课堂
  （载荷含 lessonId/classIds/teacherName）。配方存 sidecar `data/req_headers.json`。
- 2026-10-21 实测：国安教育开放课堂被该信号正确捕获。

路线（已定）：手机 mitm 抓知到 App → 定位签到状态端点 → 上课时段直连轮询（60s）→ 推送。
mitm 环境已就绪：`.223` `mitm-zhs.service`（0.0.0.0:8888，捕获插件只记 zhihuishu/polymas 域），
产出 `sidecar/data/app_traffic.jsonl`。

**待回填**：签到端点路径、请求签名/JWT 刷新方式、上课时段判定（课表已由 jwxt 模块提供）。

## 两个出口的一致性（2026-11-27 实测并修好）

作业状态有**两个出口**：QQ `/作业`（`plugins/homework`，用户问时现算）与 Vault
`01-Courses-课程/2026-Fall-大一上/作业总表.md`（学习通作业轮询顺带覆写）。
两边曾各写各的判据，分叉出两处不一致：

| # | 分叉点 | 现象 | 根因 |
|---|---|---|---|
| 1 | 已归档快照 | 总表挂 9 条未完成，QQ 卡片只有 6 条 | QQ 侧过滤 `archived`，总表侧只看 `completed` |
| 2 | 截止时间格式 | 总表里智慧树的行**永远**没有「⚠️已过期」 | QQ 侧认 `"%Y-%m-%d %H:%M:%S"` + `"%Y-%m-%d %H:%M"`，总表侧只认后者；智慧树的 `end_at` 一律带秒，chrono 的 `parse_from_str` 要求整串消费完 ⇒ 解析失败**静默**返回 `None` |

修法：时间格式收成共享常量 `homework_work::DEADLINE_FORMATS` 两处共用；总表过滤
`archived`。改后两边都是 6 条、逐条一致。

时区方面：sidecar 容器没设 TZ（playwright 基础镜像是 UTC），`collector.now_ts()` 曾用
`datetime.now()` ⇒ `report.generated_at` 是 UTC，与同一份报告里的北京时间混在一起；
`serve.py` 也原样透出 `brush_log.generated_at`（容器本地=UTC）。两处都已改成北京时间，
容器内自测见 `sidecar/zhihuishu-sidecar/scripts/test_timezones.py`、
`test_serve_status_stamp.py`、`test_serve_due_decision.py`。

> 复现细节（两个容器的挂载差异、sidecar 镜像不用重建的原因）见 `zhihuishu-watch.md` §9。

## 2026-11-29 实测：临期提醒的两个修正

### ① 「已完成」按钮不该由用户判定完成 ⇒ 后来连卡片整个拆了

用户反馈：卡片上那个「已完成」按钮——**完成与否应该由系统去平台查**，不是用户点一下就算数。

原来的实现：用户点「已完成」⇒ **直接把待办标记完成** + 临期提醒就此收口。
学习通/智慧树本来就有「未交 → 已交 ⇒ 回勾待办 + 收口提醒」那条**平台判定**路径，
按钮这条路径是**绕过**它的。

⇒ 定稿（2026-11-30 用户明确要求：消息提醒不需要提醒按钮）：**临期提醒不再走交互卡片**
—— 不建卡片、不带任何按钮，只发一条人话文本通知（课程｜作业｜截止｜还剩多久），
**每天最多一条**。完成与否只有平台说了算：回勾待办与收口一律走平台的「未交 → 已交」判定。

来龙去脉（别再走回头路）：
1. 「已完成」(done)：点了直接勾待办 + 提醒收口 ⇒ 等于把「有没有交作业」交给用户判断 ⇒ 作废。
2. 「我已提交」(verify)：语义「用户声称做完了，请去平台核实」，不回勾待办、核实前每 2
   小时继续提醒 ⇒ 用户仍嫌多，撤掉。
3. 只留「知道了」：等于「我看到这条提醒」⇒ 收口提醒但不回勾待办 ⇒ 还是嫌多。
4. **定稿**：提醒 = 消息。没有按钮，也就没有「点一下就不再提醒」这个停止条件 ⇒
   临期改**每天最多一条**（与选做、过期提醒同口径），别刷屏。

⚠️ 顺手把核心层的卡片机制整块删了（`remind_escalating` / `ReminderAction` /
`close_reminder` / `reminder_summary`），只留 `remaining_phrase` 这种小工具 ——
留着死代码，下一个人会以为卡片路径还活着。

### ② 生产上两条已发卡片的实际状态（别误判成漏提醒）

| 卡片 | 作业 | 平台 `completed` | 待办 | 结论 |
|---|---|---|---|---|
| `zsIP3ve45DZ2` | 思想道德与法治实践作业 | **True** | completed | 点「已完成」时恰好真的交了 ✅ |
| `zsI2026` | 高数I 第一次作业-01,15 | False | completed | ⚠️ 但 **sidecar 当前报告里根本没有这条作业** ⇒ 平台侧已撤下 ⇒ 不算漏提醒，不该报警 |

⇒ **判据要站在平台一侧**：查平台快照不够，还得查 sidecar 的当前报告
（`/data/zhihuishu/report.json`）——快照 `archived=True` 是「平台报告里没了」，
不是「用户交了」。

### ③ 顺带挖出：CI 从 11-28 起就是红的

`security::ghsa` / `security::kev` 两个测试的夹具把「近期」条目日期**写死**成
`2026-11-20`，窗口 7 天 ⇒ 过了 11-27 就开始失败 ⇒ **镜像没推上去 ⇒ 生产一直
跑旧镜像**。夹具改成动态日期（「昨天」那条）后 CI 才恢复绿。

⇒ 教训：**夹具里不该有会过期的日期**——那是「把今天的日期钉进断言」，
日期一到就红，而且与被测代码无关。
