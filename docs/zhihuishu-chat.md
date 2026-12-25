# 智慧树群聊接入记录（2026-12-25）

> 目标：把智慧树群聊接进 Ru41 的统一消息接口。
> 已接入：群列表、历史、成员、发送、撤回。
> **发送/撤回代码已按官方 SDK 帧复刻，但没有跑真实发送测试**（不要往别人群里发言）。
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

- 跳过 `SYSTEM_MSG`（“加入群聊”等）与 `REVOKE`；
- `TIMTextElem` → `kind = text`；
- 有 `resources` → `kind = other`（当前不下载附件）；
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
**登录 + 成员列表已用真实账号验证**；发送/撤回只复刻了官方帧，未实际发送。

## 3. Ru41 侧实现

- 适配器：`src/adapters/zhihuishu.rs`（REST 历史）+ `src/adapters/zhihuishu_tim.rs`（TIM）
- 平台后端：`src/app/zhihuishu_chat.rs`（`MessagingBackend for zhihuishu`）
- 能力：`members / history / send_text / recall = true`；
  建群/改名/解散/邀请/移除仍为 `false`
- 发送返回的 `id` 形如 `seq:<TIM 序号>`；撤回既接受它，也接受历史里的 `msgId`
  （按历史反查 `msgSeq`）
- 配置：`[sources.zhihuishu].polymas_cookie_path` 或环境变量 `POLYMAS_COOKIE_FILE`

```bash
curl -H "Authorization: Bearer $RU41_API_TOKEN" \
  "http://127.0.0.1:4141/api/v1/messages/zhihuishu/conversations"
curl -H "Authorization: Bearer $RU41_API_TOKEN" \
  "http://127.0.0.1:4141/api/v1/messages/zhihuishu/conversations/<friendNid>/history?days=30&limit=100"
```

## 4. 明确不做 / 未验证

- **不跑真实发送测试**：发送/撤回只做代码实现，测试阶段不往任何群发言；
- **加入群聊**：入口没有意义（用户 2026-12-25 明确指出），不再验证；
- 建群/改名/解散/邀请/移除：暂未接入（能力声明 `false`）。
