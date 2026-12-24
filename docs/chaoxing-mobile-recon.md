# 学习通手机端 / 萤火虫 摸底（2026-12-21）

目标：把「手机端有、网页版找不到」的功能摸清楚，重点：新建群聊、新建班级、加好友、
学习通号 / 学习通名片，以及学习通升级后的「萤火虫」到底多了什么。

结论先行：

- **学习通已整体升级为「超星萤火虫」**（2026 年）。萤火虫 Web 端 `cxfirefly.com`
  用同一套学习通账号登录，聊天、知识库、技能、定时任务、产物库都是新能力；
  课程/作业/消息/云盘等旧模块以 iframe 嵌在原位。
- **学习通号 = 个人邀请码（incode）**，不是 `puid` / `uid`。它显示在 App 的
  「个人信息 / 个人名片」和群成员卡片里的「我的学习通号：」。
- 手机端的「消息」是环信（Easemob）IM：群聊、群邀请码、群成员、签到/选人卡片都在这里；
  **新建群聊走的是萤火虫 WebIM 的 H5 接口**，不需要浏览器。
- **新建班级是教师侧功能**（课程 → 我教的课 → 进入课程 → 新建班级），
  学生账号看不到入口；接口是 `teachingClassPhoneManage/phone/createTeachingClass`。
- 加好友 / 按学习通号搜索用户的接口存在，但**部分社交接口有 IP 白名单**，
  家用宽带调用会被拒（`您的ip：x.x.x.x 不被允许访问`）。只读搜索可走 roster 接口。
- 萤火虫的 AI 能力（对话 SSE、技能、知识库、定时任务、产物库）**可以用账号 Cookie 直连**，
  已实测登录、列模型、列技能、列云盘、发一轮对话都成功。

> 本文档不写真实手机号、密码、Cookie、token、邀请码、同学姓名。
> 需要现场复现时从 `[sources.chaoxing]` / 本地 cookie 读取。

---

## 1. 身份三件套：puid / uid / incode

同一账号在不同链路里有三个 id，别混：

| 字段 | 例子形态 | 用途 |
|---|---|---|
| `puid` | 9 位数字 | 学习通网页/社交的主 id；关注、名片、`addUserFollow` 都用它 |
| `uid` | 9 位数字（另一套） | 环信 IM 账号 / 群成员 id；Easemob 登录名 |
| `incode` | 字母数字短码 | **学习通号 = 个人邀请码**，加好友/分享名片用 |

- `incode` 在 APK 的模型字段、`searchUserByPhoenOrIncode` 接口名里都出现；
  App 群成员页的「我的学习通号：」就是它。
- **`puid` 不是学习通号**：用 `puid` 去搜「加好友」搜不到，用邀请码才行。
- 萤火虫登录态里 `/api/auth/me` 返回的 `id` 是 `puid`，不是邀请码。

### 名片 / 二维码

- 萤火虫 Web 的「我的卡片」：
  `GET https://cxfirefly.com/api/user/card`
  → `{name, avatar, certified, dept, phone}`（自己的手机号会显示）。
- App 里叫「个人名片」（APK 字符串），带二维码的分享入口会拼
  `https://app.chaoxing.com?qrcode=<token>&uid=<uid>`（token 由客户端生成，
  不是公开可推导的固定值）。
- 名片本身**不含学习通号**；学习通号在「个人信息」/群成员卡片里单独展示。

---

## 2. 加好友

手机端入口（App）：**消息 → 右上角菜单 → 添加朋友**，或通讯录里的「关注」。
网页版没有对等的「按学习通号加好友」入口，所以会找不到。

### 2.1 原生 App 的搜索接口（按手机号 / 学习通号）

```
GET {social}/apis/user/searchUserByPhoenOrIncode
```

- 名字就是「phone or incode」，即按手机号或学习通号搜人。
- **有 IP 白名单**：从家用宽带/普通云主机调用返回
  `{"result":0,"errorMsg":"您的ip：… 不被允许访问，请联系接口管理员。"}`。
- 结论：能力存在、协议清楚，但能否调用取决于出口 IP（校园网/特定代理）。

### 2.2 WebIM 的 roster 搜索（可用，但范围有限）

```
GET https://structureyd.chaoxing.com/apis/_roster/searchRosterUser
    ?crossOrigin=true
    &kw=<姓名或关键词>
    &fid=<学校 fid>
    &pinyinSearch=1
    &searchMode=3
    &pageSize=100
```

- 实测：不带 `crossOrigin=true` 会给 50001；带上后正常返回
  `{"result":1,"msg":"查询成功","data":{"list":[...]}}`。
- `kw` 不能为空（返回「kw不能为空」）。
- 但在当前账号下按姓名/`puid`/邀请码搜索均为空——它搜的是「单位通讯录」范围，
  不是全站；账号没有单位通讯录时就是空列表。
- 返回字段包含 `uid`、`puid`、`name`、`pic`、`isMyFollower`、`isFollowedByMe` 等。

### 2.3 关注（加好友的另一半）

PC 通讯录用的接口（GET，写操作）：

```
GET https://contactsyd.chaoxing.com/pc/user/addUserFollow?followedPuid=<puid>
GET https://contactsyd.chaoxing.com/pc/user/delUserFollow?followedPuid=<puid>
GET https://contactsyd.chaoxing.com/pc/contacts/getFollowers?isfollower=1&pageSize=100&page=0
```

- 「互相关注」= 好友的实际语义；环信联系人列表（`/users/{uid}/contacts/users`）
  是空的，说明**学习通好友不是环信好友**，只是关注关系。
- 写操作（关注）没有在生产账号上实际执行，避免打扰同学；协议来自页面 JS。

### 2.4 风控边界

- 不建议自动批量加好友/关注：这是最容易被判机器行为的社交写操作。
- 只读搜索可以自动化；「关注」建议保留人工确认。

---

## 3. 新建群聊

手机端入口：**消息 → 左上角菜单 → 新建群聊**（WebIM 里同样有「新建群聊」）。
群聊就是环信群；课程班级群也是同一套。

### 3.1 已实测可用的创建接口

```
POST https://learn.chaoxing.com/apis/im/creatChatGroupsForH5
    ?puid=<puid>&token=<hxToken>&owner=<puid>
Content-Type: application/x-www-form-urlencoded

groupname=<群名>
members=<JSON 数组，可选>
```

- `token` 来自：
  `GET https://learn.chaoxing.com/apis/user/getUserImToken`
  → `msg.hxToken`（同时返回 `uid` / `puid` / 学校）。
- 实测创建成功：
  `{"msg":{"groupid":"333...","count":1},"result":1}`。
- 创建后可在 `contactsyd` 的群列表里看到：
  `GET https://contactsyd.chaoxing.com/pc/contacts/getJoinedChatgroups`
  → `groupid` 是 **32 位 Chaoxing 群 id**，与接口返回的 **Easemob 群 id** 不同，
  两者都要保存，用途不同。

### 3.2 群邀请码（新建群聊的第二半）

WebIM 里创建群后可以生成邀请码：

```
POST https://learn.chaoxing.com/apis/im/createChatGroupIncode?puid=&token=&op=0
     cg={"id":"<群id>","name":"<群名>","logo":[]}
POST https://learn.chaoxing.com/apis/im/updateChatGroupIncode?puid=&token=&cgid=<群id>
     incode=<邀请码>&expireTime=1000
```

- 群邀请码就是「群的短码」，与个人学习通号（incode）同一套形态。

### 3.3 改群名 / 解散

```
POST https://learn.chaoxing.com/apis/im/updatetChatGroupName?puid=&token=&groupid=<em群id>
     groupname=<新群名>
```

- 实测改名成功（`{"msg":"修改成功","result":1}`），说明 token 与群主权限都正常。
- **解散**：`POST .../apis/im/dissolveChatGroup` 用 `groupid` / `cgid` / `id` 都试过，
  始终返回 `{"result":0,"errorMsg":"请求出错[803001]"}`。
  改名能过、解散过不了 ⇒ 该 HTTP 解散接口对 H5/普通账号不可用。
- **实际可用的解散路径（REST，2026-12 复测可自动化）**：
  `DELETE https://a1-vip6.easemob.com/cx-dev/cxstudy/chatgroups/{em群id}?version=v3&resource=webim_webim_web_<uuid>-<uid>`
  + `Authorization: Bearer <hxToken>` + `User-Agent: Easemob-SDK(Android) 4.9.0.1`
  → `{"action":"delete","data":{"success":true,"id":"..."}}`。
  **注意 host**：`a3-vip6.easemob.com` 对同一条 DELETE 返回 401/404，必须用 `a1-vip6`。
  早期记的「DELETE 401」是打错 host 导致的，不是权限问题。
- 实测完整生命周期：H5 创建 → 改名 → REST 解散，均成功；解散后
  `getJoinedChatgroups` 里不再出现该群。

### 3.5 群历史 / 发消息 / 撤回（2026-12 实测）

- **历史（REST）**：
  `POST https://a1-vip6.easemob.com/cx-dev/cxstudy/users/{uid}/messageroaming`
  body `{"start":<ms>,"end":<ms>,"queue":"<em群id>@conference.easemob.com"}`，
  Bearer `hxToken`。返回 `data.msgs[].msg` 是 base64 protobuf：
  顶层 `1=服务端消息id, 2=from, 3=to, 4=毫秒时间戳, 6=MessageBody`，
  MessageBody `4=Content`，Content `1=类型(0文本), 2=文本`。
  ⚠️ `start=0` 返回空，要用 `now-7d` 之类的时间窗；消息被撤回后会从漫游里消失。
- **发消息 / 撤回没有 REST**：`POST /messages` 401、`POST /chatgroups/{id}/messages` 404，
  只能走 WebSocket。
- **WebSocket 协议**（已用 Rust 实现，`src/adapters/chaoxing/im.rs`）：
  - 连接 `wss://im-api-vip6-v2.easemob.com/ws/{000-999}/{8hex}/websocket`；
  - 登录帧用 WebIM 的格式（`field2={appKey,uid,easemob.com,resource}`、
    `field9.field18={"token":"$t$<hxToken>"}`），**所有帧都以 `["<base64>"]` 文本发送**；
    裸 base64 会被服务端直接断开（CLOSE 1000）；
  - 发群消息前先发 presence：`field9.field3={2:群id, 3:"conference.easemob.com"}`；
  - 文本消息：`field9.field1.Meta{1:客户端id,3:MUC,5:1,6:MessageBody,7:0}`，
    MessageBody `1=2,2=from,3=to,4=Content{1:0,2:text},5=KV{encryptStr},7=0`；
  - `encryptStr` 由 `POST https://im.chaoxing.com/webim/message/getEncryptStrList?crossOrigin=true`
    按群领取（body `{"chatList":[{"chatId":"<em群id>","isGroup":true}]}`）；
  - 发送回执 `field9={2:客户端id,3:服务端id,8:毫秒时间戳}`；
  - 撤回连发两帧：`type=6` 命令帧（`field6=目标消息id` + `field8=recallMessageExtensionInfo`）
    与 `REVOKE_FLAG` 消息帧（Content `{1:6,10:"REVOKE_FLAG"}`，KV 带
    `msgId/msgId_from/msgId_time/encryptStr`）。

### 3.6 成员管理

原生接口（APK 字符串）包括：
`addUsersToGroupBatchV2`、`addUsersToGroupBatchFor104V2`、`delUsersToGroupBatch`、
`addUser2Chatgroup4C`、`muteChatGroup`、`syncChatGroupAdmin` 等。
实测这些原生接口对 H5 账号返回 803001；H5 只开放了创建/改名/邀请码。
环信 REST 的 `POST/DELETE /chatgroups/{id}/users` 大概率可用，但 **Ru41 侧只写了代码、
未做真实测试**（避免用唯一账号误踢课程群），等有第二个测试账号再验证。

---

## 4. 新建班级

**这是教师功能，学生账号没有入口。** APK 无障碍文案写得很清楚：

> 课程 → 课程列表（全部课程 / 我教的课 / 我学的课）→ 进入我教的一门课 → 新建班级

### 4.1 建班接口

```
POST https://mooc1.chaoxing.com/teachingClassPhoneManage/phone/createTeachingClass
```

- GET 返回 405（只接受 POST）。
- 空表单实测返回 `{"msg":"班级名称不能为空","status":false}`——接口可达，
  第一个必填项是班级名称。
- 其余参数（课程 id、班级名、学期等）需从创建页表单取；**没有实际建班**，
  避免在学生账号上产生真实班级。

### 4.2 建班时顺带建群

```
POST https://mooc1.chaoxing.com/teachingClassPhoneManage/phone/create-clazz-chat
```

- 实测返回 `{"result":0,"errorMsg":"无效的登陆者"}`：需要正确的班级/课程参数与教师身份，
  不是当前学生账号能直接用的。

### 4.3 「新建团队」不等于「新建班级」

通讯录 PC 页还有一个「新建团队」：

```
POST https://contactsyd.chaoxing.com/pc/contacts/createCustomDept
     name=<团队名>&puids=<puid,...>
```

- 这是自建团队/分组（可用于拉一个小圈子），不是教务意义上的班级。
- 在 App 里容易被叫成「新建班级」，但两者数据模型不同：
  班级属于课程（`clazz`），团队属于通讯录（custom dept）。

---

## 5. 手机端课程功能地图（网页版找不到的那些）

课程首页的导航（`mooc2-ans` 中间页）就直接暴露了入口：

| 功能 | 入口 / 接口 |
|---|---|
| 任务（签到/选人/作业聚合） | `GET mobilelearn.chaoxing.com/v2/apis/active/student/activelist` |
| 章节 | `/mooc2-ans/mycourse/studentcourse`（任务点完成度） |
| 讨论 | `groupweb.chaoxing.com/course/topic/topicList`（需正确 enc/参数） |
| 作业 | `mooc1.chaoxing.com/mooc2/work/list`（需 workEnc） |
| 考试 | `exam-ans/mooc2/exam/exam-list`（需 enc/openc，参数不对会「参数传递不正确」） |
| 资料 | `/mooc2-ans/coursedata/stu-datalist` |
| 错题集 | `/mooc2-ans/wrongque/page` |
| 学习记录 | `stat2-ans.chaoxing.com/study-data/index` |
| 课程图谱 | `topic-ans/knowgraph` |
| AI 助教 | `mooc1/course-ans/ai/getStuAiWorkBench`（需正确参数） |

「学习记录」页信息量最大，包含：
章节任务点、在线学习、课程积分、签到出勤、章节测验、在线考试、课程作业、AI 实践、
互动测验、分组任务、讨论、泛雅课堂、直播、智能学习规划。
它背后的 JSON 接口在 `stat2-ans` 的 `studyData.js` 里：
`/study-data/{sign,work,test,job,live,point,score,weekTask,nearTask,behindTask,...}`。
这些接口多数要求 `courseid/clazzid/cpi`，部分为 POST。

`activelist` 的 `activeType` 不只签到：实测同班还有
`2=签到`、`5=作业`、`11=选人` 等；现有 chaoxing 插件只消费 `2`，
其余类型目前只是「任务列表里能看到」。

---

## 5.5 待办（个人待办，未完全打通）

入口（手机端独有，网页版没有）：

- 消息 → 待办
- 我 → 待办事项

它不是课程任务/作业：课程任务在 `activelist`（签到/选人/作业），
待办是**个人级**的，和办公 OA 的日程模块在一起（APK 里的
`com.chaoxing.mobile.mobileoa.schedule.ui.TodoHeaderView`）。

### 5.5.1 已找到的接口

```
GET  https://todo.chaoxing.com/interface/synchrodata/pulldata?modifyTime=<ms>
POST https://todo.chaoxing.com/interface/synchrodata/pushtodo
POST https://todo.chaoxing.com/interface/todo/addtodo
POST https://todo.chaoxing.com/interface/todo/edittodo
POST https://todo.chaoxing.com/interface/todo/deltodo
```

- `pushtodo` 的 400 报错暴露了控制器
  `com.chaoxing.xuexitong.controller.todo.SynchroDataController`。
- `pulldata` 只接受 GET；`addtodo/edittodo/deltodo/pushtodo` 只接受 POST。

### 5.5.2 卡住的点：鉴权三件套

`pulldata` 不只靠登录 Cookie，还要：

```
uid=<学习通 uid>
sign=officeApp
todo_acount=<待办账号>
todo_enc=<加密串>
todo_time=<时间戳>
```

- 先访问 `office.chaoxing.com/front/apps/schedule/index` 会种下
  `oa_uid` / `oa_enc` / `oa_deptid`，但**直接拿 `oa_enc` 当 `todo_enc` 不行**。
- 试过 `todo_acount` = `puid` / `uid` / 手机号 / 学号 / `oa_uid`，
  `todo_time` 用秒/毫秒，`todo_enc` 用 `oa_enc`、`p_auth_token`、`vc3`、
  以及 `md5/sha1/sha256(账号+时间+静态串)` 的多种拼接，全部返回
  `{"errorMsg":"请求失败！","result":0}`。
- 结论：三件套大概率由 App 端某个办公登录/本地存储生成，不是现有 Cookie 能直接推出来的。

### 5.5.3 下一步

- 最可靠：Android 模拟器装 APK + mitmproxy，抓一次「打开待办」的
  `pulldata` 请求，三件套就齐了。
- 或者先在 App 里确认待办是否真的走服务端同步（有些版本是本地先存、
  登录 OA 后才同步）。

---

## 5.6 日程（已打通）

手机端入口：**消息 → 日程**（右上角）；Web 端同一个应用：
`https://office.chaoxing.com/front/apps/schedule/index`（标题「我的日程」）。

它和「待办」不是一回事：日程是带起止时间的日历事件，可以邀请参与人/部门；
待办是没有时间块的清单。课表又是第三个东西（见下）。

### 5.6.1 接口（全部实测可用）

```
GET  https://office.chaoxing.com/data/apps/schedule/load?year=<YYYY>&month=<MM>&load=0
GET  https://office.chaoxing.com/data/apps/schedule/details?scheduleId=<id>
POST https://office.chaoxing.com/data/apps/schedule/save            # JSON body
POST https://office.chaoxing.com/data/apps/schedule/details/delete  # form: scheduleId=<id>
POST https://office.chaoxing.com/data/apps/schedule/add             # form: scheduleId=<id>（把别人分享的日程加入自己的）
```

`save` 的 body：

```json
{
  "schedule": {
    "id": "",
    "title": "日程标题",
    "quickTimeType": 0,
    "startTime": "YYYY-MM-DD HH:mm:ss",
    "endTime": "YYYY-MM-DD HH:mm:ss"
  },
  "scheduleUsers": [],
  "scheduleDepts": [],
  "scheduleDeleteDepts": [],
  "scheduleDeleteUsers": []
}
```

- `quickTimeType`：0=自定义时间，1=上午，2=中午，3=下午，4=晚上，5=全天。
- `scheduleUsers` / `scheduleDepts`：参与人 / 参与部门；`scheduleDelete*` 用于编辑时移除。
- `details` 返回 `{schedule, scheduleUsers, scheduleDepts, status}`；
  `schedule` 里还有 `remind`、`status`、`createUid`、`inserttime`、`updatetime`。

### 5.6.2 鉴权

只需要 `office.chaoxing.com` 的会话 Cookie（`oa_uid` / `oa_enc` / `oa_deptid`），
**没有**待办那种 `todo_acount/todo_enc/todo_time` 签名三件套。

### 5.6.3 实测生命周期

用一个远期测试事件（2030-01）验证：

1. `save` → `{"data":"保存日程信息成功","success":true}`
2. `load?year=2030&month=01` 能查到该事件，带 `id`
3. `details?scheduleId=<id>` 返回完整字段
4. `details/delete` → `{"success":true}`
5. 再 `load`，该事件已消失

测试事件已删除，没有留下数据。

### 5.6.4 相关但不同的功能

- **课表**：`https://kb.chaoxing.com/res/app/curriculum/schedule.html?role=1`
  「课表」页，数据来自教务系统导入，不是个人日程。
- **待办**：`todo.chaoxing.com`，见 5.5；鉴权三件套尚未打通。
- **教学日历**：部分接口带 `isTeachingCalendar=1`，属于教务/教学安排。

### 5.6.5 实做：把 Ru41 课表写进学习通日程

已用本地 `.ru41/state.db` 的 `jwxt_timetable` + `jwxt_meta.section_times` 生成事件，
上传到 `office.chaoxing.com` 的个人日程：

- 范围：**整个学期（第 2–19 周）**，共 **215 条**（原 216 条里有一组
  `(标题, 开始时间)` 完全相同的重复，已去重）
- 标题格式：`<课程> @<教室>`（按用户要求不再带 `[ru41]` 前缀）
- 时间：`start_section` / `end_section` 映射到 `section_times`，结束时间 =
  最后一节开始 + `class_duration_mins`
- 去重：上传前按 `(title, startTime)` 查当月已有事件，重复则跳过
- 过程：先上传过第 17–19 周 31 条带 `[ru41]` 前缀的测试事件，确认可用后
  **全部删除**，再一次性写入整学期 215 条无前缀事件
- 复核：`load` 聚合唯一事件 215 条，`[ru41]` 残留 0
- 分布：2026-09 12 / 2026-10 49 / 2026-11 74 / 2026-12 75 / 2027-01 5

注意：这是「课表原样」，不处理节假日/调课；元旦（2027-01-01）等假期需要手动调整。

---

## 6. 萤火虫（超星学习通升级版）

### 6.1 入口与登录

- Web 入口：`https://cxfirefly.com`（SPA）。
- 登录页：`https://passport2.cxfirefly.com/login?refer=/`
  - 与学习通同一套账号；`POST /fanyalogin`，账密同样 AES-128-CBC 加密。
  - 成功后 cookie 种在 `.cxfirefly.com`，`/api/auth/me` 就能拿到用户。
- `GET /api/auth/me` → `{org, name, id(puid), avatar}`。
- `GET /api/org/list` → 单位列表（多学校/多单位切换）。

### 6.2 菜单 / 功能

萤火虫左侧导航：

| 导航 | 实现 |
|---|---|
| 新聊天 | 萤火虫 AI 对话 |
| 消息 | iframe：`fe.cxfirefly.com/front/webim/index.html#/main/home`（环信 WebIM） |
| 收件箱 | iframe：`notice.cxfirefly.com/pc/notice/myNotice` |
| 应用 | iframe：`imooc.cxfirefly.com/base/app` |
| 课程 | iframe：`mooc2-ans.cxfirefly.com/visit/interaction` |
| 笔记 | iframe：`groupyd2.cxfirefly.com/pc/activity/activityList` |
| 小组 | iframe：`groupweb.cxfirefly.com/pc/circle/circleIndex` |
| 云盘 | iframe：`pan-yz.cxfirefly.com/pcuserpan/...` |
| 知识库 | `/api/knowledge/frame` |
| 技能 | `/skill/list`、`/skill/bound` |
| 定时任务 | `/cron/*` |
| 产物库 | `/workspace/*` |

### 6.3 AI 对话接口（已实测）

```
POST https://cxfirefly.com/api/chat/stream           # SSE
POST https://cxfirefly.com/api/chat/dispatch/stream  # 任务模式/应用分发
POST https://cxfirefly.com/api/chat/stop
```

请求体（JSON）：

```json
{
  "sessionId": "...",
  "content": "用一句话介绍你自己",
  "mode": "chat",
  "thinking": false,
  "files": [],
  "skillIds": [],
  "knowledgeBaseIds": [],
  "knowledgeBaseNames": []
}
```

- 响应是 `text/event-stream`，事件类型：
  `title` / `search_status` / `search_keywords` / `turn_start` / `delta` / `done`。
- 实测模型自我介绍：**「我是萤火虫，由超星集团基于大模型技术构建的 AI 助手……」**
- 可选模型（`GET /api/model/list`）：`DeepSeek V4.1-Flash`、`Qwen3.8-Flash`。
- 图片/文档：`/files/upload`、`/files/image/upload`、`/files/doc/upload`、
  `/files/parse/status`；云盘：`/files/pan/list`、`/files/pan/import`。
- 会话：`POST /api/sessions` 新建（UI「新聊天」）、`GET /api/sessions/{id}/messages`、
  `GET /api/chat/history/titles` 列历史、`DELETE /api/sessions/chat/{session_id}` 删会话。
  同一 `session_id` 内**上下文是持久的**（实测「记住数字42」→「42」）；
  新会话互相隔离。注意删聊天会话要用 `/api/sessions/chat/{session_id}`，
  传消息 id 或 `/api/sessions/{session_id}` 都不行。
- 已知平台 Bug：部分问题（如「我的暗号是什么？」）会被意图路由转到 `educlaw`，
  然后流读取失败（40405）；新会话单独问也复现，不是上下文丢失。

### 6.4 技能 / 知识库 / 定时任务 / 产物库

- 技能：`/skill/list`、`/skill/categories`、`/skill/bound`。
  实测已绑定 20 个内置技能，覆盖：
  课堂/会议管理、教学配图、大雅查重、通知收件箱、知识图谱、泛雅基础信息、
  学习资料处理、论文选题、简历诊断、思维导图、MBTI、深度学习引导、英语作文润色、
  职业兴趣量表、作业管理、课程任务点、研究生成绩、泛雅成绩、研究生课表、课堂活动发布。
- 知识库：`/knowledge/bases`、`/knowledge/files`、`/knowledge/frame`。
- 定时任务：`/cron/create|list|update|toggle|delete|execute|runs|stats`（服务端 cron，不是本地）。
- 产物库：`/workspace/list`、`/workspace/dir`、`/workspace/delete`、`/workspace/to-pan`。
- 记忆：`/setting/memory/*`；邮件通知：`/setting/email/*`。

### 6.5 课程内的「萤火虫」

- 课程导航里的 **AI 助教**：`/course-ans/ai/getStuAiWorkBench`。
- **智能学习规划**：学习记录页里根据「临近截止 / 班级进度 / 薄弱章节 / 低分作业」生成建议。
- **AI 解析资料**：资料页的摘要 / 脑图 / 词云。
- **课程图谱**：知识点关系图。
- **AI 实践 / 互动测验 / 分组任务**：学习记录页的统计项。
- 独立机器人域名：
  - `https://robot.chaoxing.com/v1/api/sse/chat`
  - `https://robot.chaoxing.com/v1/api-agent/taskflow/stream`
  - `https://robot-lc.chaoxing.com/v1/front/mobileLearnComp?...`（课程伴学，需正确 enc）

---

## 6.5 工具与压测记录

- `docs/chaoxing-ai-models.md`：**模型单独笔记**（可选模型、默认模型、token/s、冷启动、坑）。
- `tools/chaoxing_firefly.py`：萤火虫最小客户端（登录、`/api/auth/me`、模型、技能、
  SSE 对话、压测）。凭证只从 `RU41_XXT_PHONE` / `RU41_XXT_PASSWORD` 读。
- `tools/chaoxing_schedule_upload.py`：把 `.ru41/state.db` 的课表写进学习通日程；
  **默认 dry-run**，加 `--apply` 才写；支持 `--weeks`、`--prefix`、`--delete-prefix`。
- `docs/chaoxing-firefly-stress.md`：模型延迟、并发/速率、Agent/技能实测记录。

压测结论（短提示、家用宽带）：

- 短对话 TTFT ~2.3–2.9s；思考档位 +约 5s；
- 长输出流式速度 ~90–113 字/秒，按分词器估算 **73–111 token/秒**（中文约 90 token/s）；
- 空闲 60 秒后 TTFT 2.6–2.8s，没有观察到冷启动；
- 并发 5/10/20 全部成功，20 并发 wall 3.81s，**没有 429**；
- 任务模式触发 `tool_calls`，技能「泛雅基础信息查询」走教师路径查到空，
  说明 Agent 工具链通、但技能数据路径要按身份核对。

## 7. 复现要点与坑

1. **Cookie 域不同**：学习通是 `.chaoxing.com`，萤火虫是 `.cxfirefly.com`；
   两套都要单独登录，不能直接互用。
2. **IM token 有两条路**：
   - `learn.chaoxing.com/apis/user/getUserImToken` → `hxToken`（WebIM/H5 用）；
   - `sso.chaoxing.com/apis/login/userLogin4Uname.do` → `imAccount.password`
     换 Easemob token（原生/漫游用）。
3. **跨域参数**：很多 `im.chaoxing.com` / `learn.chaoxing.com` 接口要求
   `?crossOrigin=true`，否则可能 50001 或空响应。
4. **IP 白名单**：`apis/user/searchUserByPhoenOrIncode`、`apis/user/getUser`、
   `apis/im/getImUserinfo` 等社交接口对出口 IP 有要求；家用宽带会被拒。
   `webim/user/*` 与 `structureyd/_roster/*`（带 `crossOrigin=true`）可用。
5. **两套群 id**：Easemob `groupid`（数字）与 Chaoxing `groupid`（32 位 hex）
   不是同一个值；创建/改名/邀请码用 Easemob id，通讯录列表用 Chaoxing id。
6. **解散群聊别用 `dissolveChatGroup`**：该接口恒 803001；用 `a1-vip6` 的
   `DELETE /chatgroups/{em群id}?resource=...`（Bearer `hxToken`）。
7. **学习通号不是 puid**：按学习通号搜人要用 `incode`，用 `puid` 搜不到。
8. **群聊写操作只用自建测试群**：发消息/撤回/解散都已在独立测试群验证；
   不要拿课程班级群或其他人的群做实验，社交写操作风控最敏感。

---

## 8. 待办 / 未做

- [x] 日程：`load/save/details/delete/add` 已实测打通（创建→查询→删除闭环）。
- [ ] 在校园网/白名单 IP 上验证 `searchUserByPhoenOrIncode` 与 `addUserFollow` 的完整闭环。
- [ ] 用 Android 模拟器 + mitmproxy 抓一次 `todo.chaoxing.com/interface/synchrodata/pulldata`，
      补齐 `todo_acount` / `todo_enc` / `todo_time` 三件套。
- [x] 用环信协议把「H5 建群 + REST 解散 + 历史 + 发消息 + 撤回」固化进 Ru41
      （`src/adapters/chaoxing/{group,im}.rs`，已用独立测试群验证）。
- [ ] 把 `activelist` 的 `activeType` 5/11 等接入任务聚合（目前只消费 2=签到）。
- [ ] 验证「新建班级」完整表单参数（需要教师账号）。
- [ ] 评估把萤火虫 SSE 对话接进 Ru41（需要决定是否绕过现有 pi 底座）。
