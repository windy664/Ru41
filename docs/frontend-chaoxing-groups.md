# 前端学习通群聊接口

给 Flutter / Web 前端的群聊管理接口。当前只做**群列表 / 群成员 / 建群 / 改名**；
发消息和拉历史需要环信 SDK 长连接，暂不开放。

> 注意：这是 Ru41 代理学习通的接口，会操作你账号下的学习通群。
> **不要拿课程班级群做测试**；前端只做只读列表，建群/改名只针对自建群。

---

## 1. 认证

```http
Authorization: Bearer <RU41_API_TOKEN>
```

未配置 `[sources.chaoxing]` 凭证/Cookie 时，所有接口返回：

```http
503 chaoxing_groups_not_configured
```

---

## 2. 群列表

```http
GET /api/v1/chaoxing/groups
```

返回 `ChatGroup[]`：

```json
[
  {
    "id": "72B4F53B2D32C0EA4E7A76B96DE169F8",
    "em_group_id": "327778309308417",
    "name": "大学英语20261011",
    "avatar": "https://photo.chaoxing.com/p/...",
    "disabled": false
  }
]
```

- `id` 是 **Chaoxing 32 位群 id**，群成员接口用它；
- `em_group_id` 是 **Easemob 数字群 id**，历史/解散/成员管理用它；映射不到时为 `null`；
- 课程班级群也会出现在列表里（只读）；
- `disabled` 是平台返回的群状态。

---

## 3. 群成员

```http
GET /api/v1/chaoxing/groups/{id}/members
```

- `id` 必须用群列表里的 **32 位 Chaoxing 群 id**。
- 返回 `GroupMember[]`：

```json
[
  {
    "uid": "423706177",
    "puid": "473292060",
    "name": "成员",
    "avatar": "https://photo.chaoxing.com/p/..."
  }
]
```

- `uid` = 环信账号，`puid` = 学习通网页 id，前端一般只展示 `name/avatar`。

---

## 4. 新建群聊

```http
POST /api/v1/chaoxing/groups
```

```json
{ "name": "我的小组" }
```

返回 `CreatedGroup`：

```json
{
  "em_group_id": "334189086965763",
  "group": {
    "id": "EEE1320BBAD3FF49C0598D78ADEBC190",
    "name": "我的小组",
    "avatar": null,
    "disabled": false
  }
}
```

- `em_group_id` 是 **Easemob 数字群 id**，**改名**要用它；
- `group` 是通讯录里对应的群（32 位 id），可能因平台延迟为 `null`；
  为 `null` 时前端刷新一次群列表即可。
- 建群只带群名；邀请成员走学习通 App/WebIM（暂不开放 HTTP）。

---

## 5. 群历史消息

```http
GET /api/v1/chaoxing/groups/{em_group_id}/history?days=7&limit=100
```

- `em_group_id` 用列表里的数字 id；
- `days` 默认 7，范围 1–30；`limit` 默认 100，范围 1–500；
- 返回文本消息，按时间升序：

```json
[
  {
    "id": "1634424757778652332",
    "from": "423706177",
    "to": "334191922315265",
    "timestamp": 1798108968366,
    "text": "hello"
  }
]
```

- 图片/文件/签到卡片等非文本消息 `text` 为空（当前只解文本）。

## 6. 解散群聊

```http
POST /api/v1/chaoxing/groups/{em_group_id}/dissolve
```

```json
{ "success": true }
```

- **只对自建群使用**；课程班级群不要解散。
- 群主才能解散；解散后不可恢复。

## 7. 改群名

```http
POST /api/v1/chaoxing/groups/{id}/rename
```

```json
{ "name": "新群名" }
```

- `id` 必须用**建群返回的 `em_group_id`**（Easemob 数字 id），
  不是群列表里的 32 位 id。
- 只建议改自建群；课程班级群不要改。

成功：

```json
{ "success": true }
```

---

## 8. 邀请 / 移除成员（未做生产测试）

> 这两条只留了接口代码，**没有在真实群测试**。等有另一个测试账号再验证；
> 现在不要拿课程群或别人的群试。

```http
POST /api/v1/chaoxing/groups/{em_group_id}/members/add
POST /api/v1/chaoxing/groups/{em_group_id}/members/remove
```

```json
// add
{ "uids": ["423706177"] }

// remove
{ "uid": "423706177" }
```

- `uids/uid` 用群成员接口返回的 **Easemob uid**，不是 puid；
- 成功返回 `{"success": true}`；
- 群主不能移除自己（解散用 dissolve）。

## 9. 暂不提供

- **发消息 / 撤回消息**：这两条只能走环信 WebSocket 长连接/SDK，**不是 HTTP**。
  Ru41 需要额外接一层 IM bridge（浏览器 SDK 或 Rust websocket）才能开放；
  当前没有可用的 HTTP 端点，前端先不要接。
- 群**历史消息**已提供（只读文本）；解散、邀请、移除已提供。

---

## 10. 两套群 id（前端务必区分）

| 字段 | 形态 | 用途 |
|---|---|---|
| `ChatGroup.id` | 32 位 hex | 群列表、群成员 |
| `ChatGroup.em_group_id` / `CreatedGroup.em_group_id` | 数字 | 历史、解散、改名、成员管理 |

**不要混用**：拿 32 位 id 去改名会失败；拿数字 id 去查成员会失败。

---

## 11. 错误格式

```json
{"error":{"code":"invalid_argument","message":"...","retryable":false}}
```

常见：

- `400 invalid_argument`：群名为空/过长、群 id 为空、建群/改名失败；
- `503 chaoxing_groups_not_configured`：未配置学习通凭证。
