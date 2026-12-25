# 智慧树群聊（只读）接入记录（2026-12-25）

> 目标：把智慧树群聊接进 Ru41 的统一消息接口。
> **只读**：拉群列表与历史消息；不发言、不撤回、不加入群聊。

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

## 2. Ru41 侧实现

- 适配器：`src/adapters/zhihuishu.rs`
- 平台后端：`src/app/zhihuishu_chat.rs`（`MessagingBackend for zhihuishu`）
- 能力：`history = true`，其余（发送/撤回/成员/建群/改名/解散）全部 `false`
- 配置：`[sources.zhihuishu].polymas_cookie_path` 或环境变量 `POLYMAS_COOKIE_FILE`

```bash
curl -H "Authorization: Bearer $RU41_API_TOKEN" \
  "http://127.0.0.1:4141/api/v1/messages/zhihuishu/conversations"
curl -H "Authorization: Bearer $RU41_API_TOKEN" \
  "http://127.0.0.1:4141/api/v1/messages/zhihuishu/conversations/<friendNid>/history?days=30&limit=100"
```

## 3. 明确不做

- **发消息 / 撤回**：部分群是老师与同学的聊天，写操作不做；
- **加入群聊**：入口没有意义（用户 2026-12-25 明确指出），不再验证；
- 群成员列表：暂未找到稳定接口，能力声明为 `false`。
