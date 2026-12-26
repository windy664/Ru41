# 统一消息接口（`/api/v1/messages`）

给前端的跨平台消息 API：会话、成员、历史、发消息、撤回、会话管理。
**平台差异只体现在 `{platform}` 和能力声明里**，前端不用为每个平台写一套逻辑。

当前平台：

| platform | 名称 | 状态 |
|---|---|---|
| `chaoxing` | 学习通（环信群聊） | 已接入并实测 |
| `zhihuishu` | 智慧树群聊 + 同学私聊 | 群：列表/历史/成员/发消息/撤回/邀请/移除；同学私聊：`kind=direct`（`direct=true`） |

> 旧的 `/api/v1/chaoxing/groups` 仍然可用（兼容），新代码建议用本接口。

---

## 1. 平台与能力

```http
GET /api/v1/messages/platforms
```

```json
[
  {
    "id": "chaoxing",
    "name": "学习通",
    "capabilities": {
      "members": true,
      "history": true,
      "send_text": true,
      "recall": true,
      "create_conversation": true,
      "rename_conversation": true,
      "dissolve_conversation": true,
      "add_members": false,
      "remove_members": false,
      "direct": false
    }
  }
]
```

- 只注册**配置了凭证/Cookie**的平台；没配置的平台不会出现；
- 前端按 `capabilities` 决定是否显示“建群/改名/解散/撤回”等按钮；
- 调用平台不支持的能力返回 `400`（消息里写明不支持什么）。

## 1.5 接入顺序（建议）

1. `GET /api/v1/messages/platforms` → 按 `capabilities` 决定显示哪些按钮；
2. `GET /api/v1/messages/{platform}/conversations` → 左栏会话；
3. `GET /api/v1/messages/{platform}/conversations/{id}/history` → 消息；
4. `GET /api/v1/messages/{platform}/conversations/{id}/members` → 发送者名字/头像；
5. 最后再接 `POST .../messages`、`.../recall` 和成员管理。

## 1.6 实时性（当前没有消息推送）

统一消息接口**没有 SSE/WebSocket 推送**，前端先轮询：

```text
每 5–10 秒拉一次 history?days=1&limit=50
用 message.id 去重，只把比当前最新更新的消息 append 到底部
```

- 学习通：`sender_id` 已对齐成员表 `id`，并尽量带 `sender_name`；没有名字时再用 `members` 补；
- 智慧树历史/TIM 拉取自带 `sender_name`；
- 轮询用窄窗口即可，不要每次大 `days` + 大 `limit` 全量刷新。

## 2. 会话列表

```http
GET /api/v1/messages/{platform}/conversations
```

```json
[
  {
    "platform": "chaoxing",
    "id": "327778309308417",
    "native_id": "72B4F53B2D32C0EA4E7A76B96DE169F8",
    "name": "大学英语20261011",
    "avatar": "https://photo.chaoxing.com/p/...",
    "kind": "group",
    "disabled": false
  }
]
```

- `id` 是**统一主 id**：历史 / 发消息 / 撤回 / 改名 / 解散都用它；
- `native_id` 是平台内部辅助 id（学习通是 32 位群 id），一般不用前端关心；
- 学习通的课程班级群也会出现在列表里（只读即可，不要解散）。

## 3. 会话成员

```http
GET /api/v1/messages/{platform}/conversations/{id}/members
```

```json
[
  {
    "platform": "chaoxing",
    "id": "423706177",
    "native_id": "473292060",
    "name": "蔡承峰",
    "avatar": "http://photo.chaoxing.com/p/..."
  }
]
```

- `id` 是平台成员 id（学习通是环信 uid），将来邀请/移除成员用它。

## 4. 历史消息（TG 式按条分页）

**不要一次全量下发。** 打开会话只拿最近一页；上滑再用游标拉更旧；轮询只拉新消息。

```http
GET /api/v1/messages/{platform}/conversations/{id}/history?limit=50
GET /api/v1/messages/{platform}/conversations/{id}/history?before_id=<next_before_id>&limit=50
```

| 参数 | 默认 | 范围 | 说明 |
|------|------|------|------|
| `limit` | `50` | 1–100 | 本页条数；首屏/上翻建议 30–50 |
| `before_id` | 无 | 消息 `id` | 只要比这条**更旧**的消息；上翻时传当前最旧一条 / 上一页的 `next_before_id` |
| `days` | `90` | 1–180 | 上游兜底时间窗，**不是主分页**。首屏可不传；轮询可用 `days=1` |

```json
{
  "messages": [
    {
      "platform": "chaoxing",
      "id": "1634491135789370552",
      "conversation_id": "334208454164483",
      "sender_id": "423706177",
      "sender_name": "蔡承峰",
      "timestamp": 1798124423279,
      "text": "unified hello",
      "kind": "text"
    }
  ],
  "has_more": true,
  "next_before_id": "1634491135789370552"
}
```

### 三种调用

1. **打开会话（首屏）**：`GET .../history?limit=50`（不要传很小的 `days`，课程群容易空）。
2. **上滑更旧**：`has_more === true` 时带 `before_id=next_before_id`，把新页 `messages` **prepend**。
3. **轮询新消息**：`GET .../history?days=1&limit=50`，按 `id` 去重后 append。

### 字段说明

- `messages`：**时间升序**（旧 → 新）；
- `has_more`：是否还有更旧可拉；
- `next_before_id`：下一页上翻用的游标；没有更旧时为 `null` / 省略；
- `timestamp` 是 **Unix 毫秒**；
- `kind`：
  - `text / image / file / audio / video`：正常气泡；
  - `system`：系统提示（入群/退群等）→ 居中灰条，不带头像气泡；`text` 为动作
    文案（如「加入群聊」），**`sender_id` / `sender_name` 是动作主体**（加入者/
    操作者），前端拼「何毅 加入群聊」；上游缺主体时两字段才为空；
  - `recalled`：已撤回占位（推荐方案 A）→ 居中弱提示；**保留原消息 `id` 与发送者**，
    `text` 为空（前端拼「张三撤回了一条消息」）；同一 id 撤回前后合并/替换；
  - `other`：暂未细分，**`text` 必非空**（如 `[表情]` / `[卡片]` / `[位置]`）；
  - 请勿再把系统提示标成 `text`，也勿再出现 `other` + 空 `text`。
  附件见下方 `media` 字段与 4.6 节；可选增强字段 `recalled_at` 尚未提供；
- 学习通：撤回后漫游里原文常直接消失（接近方案 B）；若仍能识别到撤回标记则返回 `recalled`。
  智慧树：`msgStatus=REVOKE` / TIM `IsRevoked` → `recalled` 占位。
- **响应是对象，不是裸数组**——请读 `messages` 字段。
- `media`（可选，仅 `image/file/audio/video` 可能有）：附件元数据，
  **只有不透明 id，没有上游直链**：

```json
{
  "kind": "image",
  "text": "img_1794550886673.jpg",
  "media": {
    "id": "m_400e5dc511a9d67ef692195d",
    "name": "img_1794550886673.jpg",
    "size": 114346,
    "mime": "image/jpeg"
  }
}
```

- UI 建议虚拟列表，只渲染可见区。
- **路径里的 id 一律 URL 编码**：智慧树孤儿群 id 形如 `@TGS#1IG5LOLVB`，
  `#` 不编码会被当成 fragment，请求直接 404（Dio/Uri 构造时注意）。


## 4.5 头像代理（学习通 CDN 需要 Referer）

学习通头像直连会 302 到 `p.cldisk.com`，不带 Referer 时 403；Flutter
`Image.network` 默认不带，所以头像会变占位。前端统一走 Ru41 代理：

```http
GET /api/v1/messages/avatar?url=<encodeURIComponent(原始 avatar)>
Authorization: Bearer <RU41_API_TOKEN>
```

Flutter：

```dart
final src = Uri.encodeComponent(member.avatar!);
Image.network(
  '$base/api/v1/messages/avatar?url=$src',
  headers: {'Authorization': 'Bearer $token'},
  errorBuilder: (_, __, ___) => const Icon(Icons.person),
)
```

- 只代理白名单图床：`photo.chaoxing.com`、`p.cldisk.com`、
  `p.ananas.chaoxing.com`、`im.chaoxing.com`，重定向逐跳校验（防 SSRF）；
- 服务端带 `Referer: https://photo.chaoxing.com/` 和浏览器 UA，跟随 302；
- 返回图片字节 + 原始 `Content-Type`，带 `Cache-Control: public, max-age=86400`；
- 服务端还有 24 小时内存缓存（最多 128 条），不会每次都打 CDN；
- 失败返回 400/502，前端用 `errorBuilder` 占位即可；
- 智慧树头像可以直接用原 URL，也可以走同一个代理（域名不在白名单会 400）。

## 4.6 附件下载（媒体代理，不暴露上游直链）

消息里的图片/文件/语音/视频通过 `media.id` 取字节。**前端永远不访问
学习通/智慧树/TIM 的 CDN**——上游要的 cookie、share-secret、Referer 全由
服务端带上，前后端分离下天然可用：

```http
GET /api/v1/messages/media/{media_id}
Authorization: Bearer <RU41_API_TOKEN>
```

Flutter：

```dart
Image.network(
  '$base/api/v1/messages/media/${message.media!.id}',
  headers: {'Authorization': 'Bearer $token'},
  errorBuilder: (_, __, ___) => const Icon(Icons.broken_image),
)
```

约定：

- `media.id` 是**不透明 token**（`m_` 开头），不要解析；同一条附件反复轮询
  id 不变，可以按 id 缓存图片；
- 返回真实字节 + 归一化后的 `Content-Type`（上游给裸 `jpg` /
  `application/octet-stream` 时服务端按魔数/文件名修正）；
- 图片/音视频 `Content-Disposition: inline`，文件类 `attachment`（带文件名）；
- `Cache-Control: private, max-age=3600`；单文件上限 50MB；
- **404** = id 未知或过期（服务端重启/超 24 小时未轮询到）→ 重拉一次 history
  即可重新登记，再取字节；
- **502** = 上游下载失败；前端用占位图/重试按钮；
- 域名白名单 + 重定向逐跳校验（防 SSRF），JSON 与错误信息里都不出现上游 URL；
- 没有 `media` 的 `image/file/...` 消息（上游没给下载地址）只显示 `text` 占位。

## 4.7 统一找人（id / 真名 / 微信昵称）

```http
GET /api/v1/messages/people?q=<关键词>&platform=<可选>
Authorization: Bearer <RU41_API_TOKEN>
```

- 匹配轴：**id 精确/前缀**（含 `native_id`）→ **真名/昵称前缀** → **真名/昵称/email 子串**；
  结果按该秩排序；`q` 空 = 全量（选择器用）；
- 范围 = 你能看到的范围：学习通 = 已加入群成员并集（跨群去重）；
  智慧树 = 通讯录（同群关系聚合）+ TIM 微信昵称；**不是全平台搜索**；
- 返回：

```json
[
  {
    "platform": "zhihuishu",
    "id": "PKaQP6z7ra",
    "name": "何毅",
    "nick": "在何之洲",
    "avatar": "https://image.zhihuishu.com/...",
    "sources": [],
    "direct": true
  }
]
```

- `sources`：此人出现的会话 id（学习通跨群聚合填；智慧树通讯录不含群 id，留空）；
- `direct`：能否直接私聊（智慧树真人同学 true；学习通 false）；
- `nick`：微信昵称（智慧树 TIM 资料）；群成员列表里也带同名字段；
- `email`：预留字段，后续 email 找人接入后参与匹配，当前省略；
- 服务端缓存 60s 且 **stale-while-revalidate**：过期也立即回旧数据、后台刷新，
  请求不会等上游；平台间并行、群成员并行拉；
- **推荐前端做法**：进页拉一次 `q=` 全量（几十人量级），之后每次键击在**本地滤**
  （id/真名/昵称子串），零网络零卡顿；每 60s 或下拉时再拉一次全量刷新即可；
  若坚持服务端搜索，请 debounce ~300ms；
- 头像仍按 4.5 节规则走代理（学习通域名）。

## 5. 发消息

```http
POST /api/v1/messages/{platform}/conversations/{id}/messages
Content-Type: application/json

{ "text": "大家好" }
```

返回一条 `ConversationMessage`（同第 4 节），其中 `id` 是**服务端消息 id**，撤回时用它。

- 学习通：只支持文本；服务端是环信，Ru41 内部走 WebSocket 代发；
- 发送耗时约 1–2 秒（每次新开一条长连接），前端做发送中状态即可。

## 6. 撤回

```http
POST /api/v1/messages/{platform}/conversations/{id}/messages/{message_id}/recall
```

```json
{ "success": true }
```

- `message_id` 用历史或发送返回的 `id`；
- 学习通撤回受平台时限约束，超时会返回 `400`；
- Ru41 会复核历史，确认消息确实消失才返回成功。

## 7. 会话管理

```http
POST /api/v1/messages/{platform}/conversations          { "name": "新群" }
POST /api/v1/messages/{platform}/conversations/{id}/rename    { "name": "新名字" }
POST /api/v1/messages/{platform}/conversations/{id}/dissolve
POST /api/v1/messages/{platform}/conversations/{id}/members/add     { "member_ids": ["423706177"] }
POST /api/v1/messages/{platform}/conversations/{id}/members/remove  { "member_id": "423706177" }
```

- 学习通的建群/改名/解散已实测；**邀请/移除成员代码已有但未做真实测试**，
  能力声明里暂时是 `false`，等第二个测试账号验证后再打开；
- **只对自建会话做管理**，不要解散课程班级群。

## 8. 智慧树

- `platform = "zhihuishu"`；凭证复用 polymas 的 cookie 文件
  （`POLYMAS_COOKIE_FILE`，缺省 `~/.local/share/polymas-openai/cookies.json`）；
- 已提供：**群列表**、**群历史**、**群成员**、**发消息**、**撤回**、**邀请/移除成员**、
  **同学私聊**（`capabilities.direct = true`）；
- 未提供：建群、改名、解散（能力声明 `false`）；
- **AI 学伴**（小德/安安/职引）不进统一消息列表——走 polymas 网关，不是同学 IM；
- 群 `id` 是智慧树的 `friendNid`，`native_id` 是课程 id；
- 同学私聊 `id` 是对方 `friendNid`（如何毅 `PKaQP6z7ra`），`kind = "direct"`，
  `native_id` 为标签（如「学生」）；
- 历史接口含文本/附件（`media` + 4.6 节代理下载）；系统提示 `kind=system`；已撤回 `kind=recalled`（text 空）；
- `timestamp` 按平台墙钟（UTC+8）换算成 Unix 毫秒；
- 群发消息走 TIM，返回的 `id` 形如 `seq:<序号>`；撤回既接受它，也接受历史里的 `msgId`；
- 私聊发消息返回 / 历史上翻的 `id` 形如 `c2c:{seq}_{random}_{time}`，撤回用这个完整 id；
- ✅ 群：自建测试群已验证；私聊：对何毅发送「。」已验证。仍不要往课程群乱发言。
- `@TGS#...` 的 TIM 群历史会自动走 TIM 拉取（不走智慧树 REST）。

## 9. 错误

```json
{"error":{"code":"invalid_argument","message":"平台 chaoxing 不支持邀请成员","retryable":false}}
```

- `404 not_found`：未知 `{platform}`；
- `400 invalid_argument`：平台不支持该能力、参数错误或平台侧失败；
- `503`：消息服务未装配 / 未配置任何平台。

## 10. 接更多平台时怎么扩展

实现 `ports::messaging::MessagingBackend`（例如 `platform() = "feishu"`），
在 `app::messages::MessageService::from_config` 里注册即可；
HTTP 路径、返回结构、SDK 都不变。能力声明按智慧树实际支持的范围填。
