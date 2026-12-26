# 智慧树群聊接入记录（2026-12-25）

> 目标：把智慧树群聊接进 Ru41 的统一消息接口。
> 已接入：群列表、历史、成员、发送、撤回、TIM 群消息拉取。
> 发送/撤回/接收都只在**自建的临时测试群**验证过；不要往别人/课程群里发言。
> 不进群（用户明确说过加入群聊接口没有意义）。

## 1. 已实测接口

凭证：polymas 的 cookie 文件（`POLYMAS_COOKIE_FILE`，缺省
`~/.local/share/polymas-openai/cookies.json`）。请求头与 polymas 网关一致
（Cookie / Authorization / Zhsuid / Origin / Referer / route / UA），直接复用
`polymas::upstream::{creds, headers, consts}`。

### 1.1 课程列表

```http
POST https://cloudapi.polymas.com/student-course/student/index/queryStudentCourse
{ "keyword": "", "term": "", "schoolId": "<schoolId>", "status": 2, "page": 1, "size": 16 }
```

`schoolId` 从 `AI-POLY-UINFO` cookie 的 `schoolId` 取。

### 1.2 群列表

对每门课：

```http
POST https://cloudapi.polymas.com/polymasApp/user/relation/new/agent/list
{
  "userNid": "<AI-POLY-UINFO.nid>",
  "terminalType": "PC",
  "term": "<termList[0].termId>",
  "roleTypeForPC": "PC_STUDENT",
  "courseId": "<courseId>"
}
```

取 `appType == "GROUP_CHAT"` 的条目：

- `friendNid` = 群 id（历史接口的 `toUserNid`）；
- `friendNickName` = 群名；
- `friendAvatar` = 逗号分隔头像列表（取第一个）；
- `unreadMsgNumber` = 未读数。

⚠️ `termId` 是**数字**（如 `20271`），不是字符串。

### 1.3 群历史

```http
POST https://cloudapi.polymas.com/chatim/v1/robot/chat/history
{ "page": 1, "pageSize": 20, "fromUserNid": "<userNid>", "toUserNid": "<群 friendNid>" }
```

返回 `data.list`（按时间倒序）与 `data.totalPage`。

消息字段：

- `msgId` / `nid`：消息 id；
- `fromUserNid` + `fromUserInfo.name/avatar`：发送者；
- `msgType`：`TIMTextElem`（文本）/ `TIMCustomElem`（附件/自定义）/ `TIMGroupTipElem`（系统提示）；
- `customMsgType`：`TIM_NORM_MSG` / `GROUP_MSG` / `SYSTEM_MSG`；
- `msgText`：文本正文；
- `resources[]`：图片/文件（`resourceContent` 是 JSON 字符串）；
- `msgStatus == "REVOKE"`：已撤回；
- `msgTime`：平台墙钟 `YYYY-MM-DD HH:MM:SS`（UTC+8）。

只读映射规则（Ru41）：

- `SYSTEM_MSG` / `TIMGroupTipElem` → `kind = system`（正文如「加入群聊」；发送者字段清空）；
- `msgStatus=REVOKE` / TIM `IsRevoked` → `kind = recalled`，`text` 空，保留原发送者与 id；
- `TIMTextElem` → `kind = text`；
- `resources[]` / TIM 媒体 elem → `image` / `file` / `audio` / `video`（按 `resourceType` 与文件名后缀）；
  `text` 用文件名或 `[图片]` 等占位；附件下载地址登记进媒体注册表，
  前端经 `/api/v1/messages/media/{id}` 取字节（polymas OSS / TIM CDN 公开直读，不带登录态）；
- 未识别类型 → `kind = other`，`text` 必非空（如 `[表情]` / `[卡片]` / `[非文本消息]`）；
- 时间按 UTC+8 → Unix 毫秒。

## 2. 发送 / 撤回 / 成员（腾讯云 IM）

智慧树群聊是**腾讯云 IM（TIM）**，不是智慧树 REST：

- `POST /chatim-user/v1/query/user-sig` 拿 UserSig；
- UserSig 里 `TLS.sdkappid = 1600078850`；
- 官方 Web SDK 连 `wss://wss.im.qcloud.com/info?...`，JSON 文本帧；
- 命令：
  - 发送：`group_open_http_svc.send_group_msg`
  - 撤回：`group_open_http_svc.group_msg_recall`
  - 成员：`get_group_self_member_info` + `get_group_member_info` + `profile.portrait_get_all`

Rust 实现：`src/adapters/zhihuishu_tim.rs`（登录、CRC32 校验、a2/tinyid、上述命令）。
已验证：登录、成员、发消息、拉取消息（`group_msg_get`）、撤回。

## 3. Ru41 侧实现

- 适配器：`src/adapters/zhihuishu.rs`（REST 历史）+ `src/adapters/zhihuishu_tim.rs`（TIM）
- 平台后端：`src/app/zhihuishu_chat.rs`（`MessagingBackend for zhihuishu`）
- 能力：`members / history / send_text / recall / add_members / remove_members = true`；
  建群/改名/解散仍为 `false`
- 发送返回的 `id` 形如 `seq:<TIM 序号>`；撤回既接受它，也接受历史里的 `msgId`
  （按历史反查 `msgSeq`）；
- `@TGS#...` 的 TIM 群不在智慧树 REST 历史里，`history` 会自动改用 TIM
  `group_msg_get` 拉取
- 配置：`[sources.zhihuishu].polymas_cookie_path` 或环境变量 `POLYMAS_COOKIE_FILE`
- **生产（2026-12-25）**：`ru41-api` / `ru41-mimo-worker` 必须挂 sidecar 续期的
  cookie，并设 `POLYMAS_COOKIE_FILE=/home/node/.local/share/polymas-openai/cookies.json`
  （宿主机源：`~/Projects/zhihuishu-sidecar/data/cookies.json`）。未挂时
  `GET /api/v1/messages/platforms` 只有 `chaoxing`。不要挂到 `/data/...` 下再靠
  symlink——会被 `/data` 卷盖住。
- **内存短缓存（2026-12-25）**：群列表 30s、通讯录 5min、UserSig 25min、历史 8s、
  成员 30s；课程 relation 请求并行。发送/撤回/加撤成员会失效对应缓存。
  之前每次进页签都会对每门课串行打上游（约 2s+）。
- **历史分页（TG 式）**：`limit` 默认 50、最大 100；用 `before_id` 上翻更旧一页。
  响应是 `{messages, has_more, next_before_id}`，不是裸数组。`days` 默认 90、最大 180，
  只作上游兜底时间窗——课程群若只有更早的作业讨论，`days=7` 会空。
- **自建 `@TGS#` 群**：不在智慧树关系列表；`conversations` 会从 TIM
  `recentcontact.page_get` 把 `@TGS#...` 孤儿群合并进来。

```bash
curl -H "Authorization: Bearer $RU41_API_TOKEN" \
  "http://127.0.0.1:4141/api/v1/messages/zhihuishu/conversations"
curl -H "Authorization: Bearer $RU41_API_TOKEN" \
  "http://127.0.0.1:4141/api/v1/messages/zhihuishu/conversations/<friendNid>/history?limit=50"
curl -H "Authorization: Bearer $RU41_API_TOKEN" \
  "http://127.0.0.1:4141/api/v1/messages/zhihuishu/conversations/<friendNid>/history?before_id=<next_before_id>&limit=50"
```

## 4. 建群实验（2026-12-25）

用 TIM 客户端协议实测：

- `group_open_http_svc.create_group`
  body `{"Type":"Private","Name":"...","Owner_Account":"<uid>","WebPushFlag":1,"FaceUrl":""}`
  → **可以建群**，返回 `GroupId`（形如 `@TGS#1IG5LOLVB`）；
- 但这是一个**孤儿群**：不在智慧树 `relation/new/agent/list` 里，智慧树 UI 看不到；
- `group_open_http_svc.destroy_group`（`{"GroupId":"..."}`）对普通账号恒返回
  `10004 forbidden`，官方 Web SDK 也一样——**用户无法自行解散**；
- 因此「TIM 建群」**没有作为智慧树能力开放**：能力声明里建群/改名/解散仍是 `false`。
  真正的“智慧树建群”需要平台自己的接口（尚未找到/未验证）。

> 测试遗留群：`@TGS#1IG5LOLVB`，已改名为中性的「临时测试群（可删）」；
> 里面发过几条测试消息都已撤回。用户侧无法解散，需要平台/腾讯云后台清理。
> **平台可见的测试名称/消息不要带项目名**。

## 5. 通讯录 / 单聊探查（2026-12-25）

和 **polymas-openai 课程 AI 网关**不是同一条链路：网关是 OpenAI 兼容的学伴
对话；同学/群聊走腾讯云 IM（TIM）。两边**共用** polymas 的 cookie / 请求头 /
`user-sig`，但协议与产品面不同。

- `getFriendList` → 空（智慧树没有把同学做成 TIM 好友）；
- `getConversationList` → 课程群 + AI 助手单聊若干（“小德”“安安”“职引”等）；
  真人学生单聊在没发过消息前通常不出现；
- 同学名单从**群成员**拿：`get_group_member_info` + `profile.portrait_get_all`；
- **真实姓名来源**：`POST /chatim-user/v2/query/friend/list`
  body `{"userNid":"<自己>","terminalType":"PC","roleTypeForPC":"PC_STUDENT","pageNo":1,"pageSize":50,"excludeFriendNids":[]}`
  → `data.list[].friendNid / friendNickName / friendUserTagDesc / friendAvatar / courseNames`；
  官方前端的通讯录就是这条（何毅的 `friendNickName` 是“何毅”，不是 TIM 昵称“在何之洲”）；
- Ru41 的 `members` 现在会先取通讯录，把 TIM 昵称替换成平台真名（取不到才回退昵称）；
- 对真人学生直接 `getMessageList({conversationID: "C2C<uid>"})` 在未聊过时返回 0 条；
  发第一条 C2C 才会建立会话。适配器里已有 `send_c2c_text` / `recall_c2c_message`；
- **2026-12-25**：对何毅（`PKaQP6z7ra`）实测发送 C2C「。」；统一消息已开放
  `capabilities.direct=true`：通讯录真人进 `conversations`（`kind=direct`），
  历史走 REST，发送/撤回走 TIM；消息 id 为 `c2c:{seq}_{random}_{time}`。

结论：

- 能进**群对话**（列表/历史/成员/发撤回，已进统一接口）；
- **同学私聊**已进统一接口（仅 `REAL_USER` + `USER_SINGLE_CHAT`，不含 AI 学伴）；
- AI 学伴仍走 polymas 网关，不进 `/api/v1/messages`；
- 通讯录范围以 friend list 为准。

## 6. 明确不做 / 未验证

- 发送/撤回/拉取只在**自建测试群**验证；不往课程群/他人群发言；
- **加入群聊**：入口没有意义（用户 2026-12-25 明确指出），不再验证；
- 建群/改名/解散：TIM 协议代码在，但**未作为能力开放**
  （建群是孤儿群、无法解散；能力声明 `false`）；
- 邀请/移除：已在自建测试群 + 一名真实成员验证（验证后立即移除），能力已开放；
  **不要批量邀请/移除，也不要对陌生人做测试**。
