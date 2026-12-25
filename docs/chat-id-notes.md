# 聊天平台 ID 命名观察（待后续，可能涉及密码学）

> 2026-12-25 记录，先留档，后续再研究生成/校验规则。

## 智慧树

- 用户 `userNid` / `friendNid`：**固定 10 位**，字符集 `0-9A-Za-z`（Base62），  
  大小写混合、首字符可为数字，例：`rHSwcfWYnt`、`PKaQP6z7ra`。
- 课程群 `friendNid`：**同样 10 位 Base62**，与用户 id 同一命名空间，  
  不能仅凭格式区分用户/群，要靠 `friendType` / `appType`。
- TIM 自动建群：`@TGS#` + 9 位 Base62（如 `@TGS#1IG5LOLVB`）。
- 会话 id：`C2C<userNid>` / `GROUP<GroupId>`。

## 其他数字 id

| 名称 | 形态 | 说明 |
|---|---|---|
| `zhsUid` / `userId` | 9 位数字（如 `904964285`） | 平台业务用户 id |
| TIM `tinyid` | 18 位数字（如 `144115254069644956`） | TIM 内部数字 id |
| `msgId` / `MsgKey` | `tinyid-时间戳-随机数` | 消息定位 |
| `msgSeq` | 群内递增整数 | 撤回用 |

## 待查

- 10 位 Base62 **是否由数字 id 做 Base62/哈希/加密得到**：  
  拿 `zhsUid=904964285` 做 Base62 互转对不上 `rHSwcfWYnt`，  
  可能是 `hash(salt + uid)`、随机生成或加密 token；
- 是否带校验位、是否能枚举；
- 群 id 与用户 id 同格式，是否意味着同一套生成器/命名空间。

⚠️ 现阶段一律当**不透明字符串**，不要解析或尝试逆向生成。
