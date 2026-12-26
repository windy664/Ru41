# 聊天后端能力对比：学习通 vs 智慧树

> 2026-12-25 重新梳理，只对比**平台接口/协议能力**，不讨论前端渲染。
> 状态标记：✅ 已实测；⚠️ 接口存在但未实测/未接；❌ 平台不提供或不可用。

## 1. 底层与鉴权

| | 学习通 | 智慧树 |
|---|---|---|
| 群聊底层 | 环信 Easemob（REST + WebSocket） | 智慧树 REST（历史/关系）+ 腾讯云 IM（发送/撤回/成员/群管理） |
| 鉴权 | 学习通 Cookie / 账号密码 → `hxToken` | polymas cookie → UserSig（`sdkappid=1600078850`） |
| 身份 id | Easemob uid（数字）+ puid | `userNid`（10 位 Base62）+ `zhsUid`（数字） |
| 群 id | Easemob 数字 id + Chaoxing 32 位 hex | `friendNid`（10 位）；TIM 自建群 `@TGS#...` |
| 消息 id | Easemob 服务端消息 id | REST `msgId`；TIM `seq:<序号>` |

## 2. 群/会话发现

| 能力 | 学习通 | 智慧树 |
|---|---|---|
| 群列表 | ✅ 课程群 + 自建群（通讯录 + Easemob 两套列表合并） | ✅ 仅课程群（关系列表 `GROUP_CHAT`） |
| 列表稳定性 | ✅ 群名/课程名 + 成员 uid 集合配对（容忍群主只在一边）；名字/头像以 Easemob 课程信息为准 | ✅ 关系列表直接给 `friendNid` |
| 自建群可见性 | ✅ 正常出现在群列表 | ❌ TIM 自建群不在智慧树关系列表（孤儿群） |
| 会话列表 | 群列表即会话；无单聊列表 | TIM `getConversationList` 有群 + AI 助手单聊；未接入统一接口 |

## 3. 成员 / 通讯录

| 能力 | 学习通 | 智慧树 |
|---|---|---|
| 群成员 | ✅ uid / puid / 姓名 / 头像（contactsyd） | ✅ uid / 姓名 / 头像 / 角色（TIM + 通讯录） |
| 真实姓名 | ✅ 成员接口直接给 `name` | ✅ v2 通讯录 `friendNickName`（TIM 昵称可能只是微信名） |
| 通讯录列表 | ⚠️ roster / 关注接口探索过，未接入消息面 | ✅ `/chatim-user/v2/query/friend/list`，15 人，带“学生”标签 |
| 角色 | ❌ 无 | ✅ Owner / Member |
| 未读数 | ❌ 未暴露 | ✅ 通讯录/群列表有，统一模型暂无字段 |

## 4. 消息读取

| 能力 | 学习通 | 智慧树 |
|---|---|---|
| 群历史 | ✅ Easemob 漫游；统一接口 TG 式 `limit`+`before_id` 分页 | ✅ REST/TIM；同上，响应 `{messages,has_more,next_before_id}` |
| `@TGS#` 群历史 | — | ✅ 自动回退 TIM `group_msg_get` |
| 发送者姓名 | ✅ `sender_id`=成员 uid，并尽量带 `sender_name` | ✅ 历史/TIM 都带 `sender_name` |
| 消息类型 | ✅ 文本 + 图/音/视/文件 kind；附件走 `/messages/media/{id}` 代理下载 | ✅ text/system/recalled + resources→图音视文件 kind；附件同走 media 代理 |
| 撤回墓碑 | ⚠️ 漫游常直接消失；若有 REVOKE 标记则 `kind=recalled` | ✅ REST `REVOKE` / TIM `IsRevoked` → `kind=recalled`（text 空，保留发送者） |
| 系统消息 | 通常不含入群 tip | ✅ `SYSTEM_MSG` / `TIMGroupTipElem` → `kind=system` |

## 5. 写操作

| 能力 | 学习通 | 智慧树 |
|---|---|---|
| 发文本 | ✅ 环信 WebSocket，已实测 | ✅ TIM WebSocket，自建测试群已实测 |
| 撤回 | ✅ 两帧，已实测 | ✅ TIM `group_msg_recall`，自建测试群已实测 |
| 邀请成员 | ⚠️ 环信 REST 代码已写，未实测 | ✅ TIM `add_group_member`，测试群 + 真实成员已验证后移除 |
| 移除成员 | ⚠️ 同上 | ✅ TIM `delete_group_member`，同上 |
| 建群 | ✅ H5 REST，已实测 | ⚠️ TIM `create_group` 能建，但孤儿群、不可解散 |
| 改群名 | ✅ H5 REST，已实测 | ⚠️ TIM 可改（孤儿群实测），课程群未验证 |
| 解散群 | ✅ Easemob REST，已实测 | ❌ `destroy_group` 恒 `10004 forbidden` |

## 6. 单聊 / 社交

| 能力 | 学习通 | 智慧树 |
|---|---|---|
| 真人单聊 | ❌ 未接（通讯录/关注接口存在） | ✅ 统一接口 `kind=direct`（何毅实测发送）；历史 REST + 发撤回 TIM |
| AI 助手单聊 | — | ❌ 不进统一接口；走 polymas 学伴网关（与 IM 同学私聊分开） |
| 好友关系 | 通讯录/关注（未接） | ❌ 无好友体系；通讯录是“同群关系” |

## 7. 共同缺口

- 图片/文件/语音只标类型，不下载、不渲染；
- 未读数未进统一模型；
- 消息已读/撤回墓碑不统一；
- 没有“群消息 → 任务”的入站；
- 没有真人单聊产品能力。

## 8. 结论

- **学习通：群管理最完整**（建/改/解散全通），成员有姓名头像；历史缺发送者姓名（用 members 补）。未命名班级群的通讯录名是成员姓名拼接、头像是成员头像拼接——真实群名/群头像取 Easemob `courseInfo`。
- **智慧树：消息与成员最完整**（发送/撤回/拉取/真名/角色/邀请移除），但群生命周期残缺（解散被禁、建群孤儿）、无真人单聊。
- 两边都适合做“课程群消息”，不适合做“熟人社交”。
