# 邮件接入统一消息接口（广软 / 亿邮）

学校邮箱是**亿邮 eYou**（`eyouws/1.22.x`，`smail.gzus.edu.cn`），
已作为一个普通平台接进 `ports::messaging::MessagingBackend`：

| 平台 id | 显示名 | 协议 |
|---|---|---|
| `chaoxing` | 学习通 | 环信（环信 REST + WS） |
| `zhihuishu` | 智慧树 | polymas REST + 腾讯云 IM |
| `mail` | 广软邮件 | IMAP（收）+ SMTP（发） |

前端只认 `/api/v1/messages/{platform}/...`，三个平台共用一套路径与 DTO，
不需要为邮件单独写 UI。

## 依赖（都是现成 crate，没有自己实现协议）

| 职责 | crate | 说明 |
|---|---|---|
| IMAP 收信 | `async-imap` 0.12 | 只管协议；传输层由 `tokio-rustls` 包（993 隐式 TLS） |
| SMTP 发信 | `lettre` 0.11 | `tokio1-rustls-tls`，465 SMTPS |
| MIME 解析 | `mail-parser` 1.x | `full_encoding`，GB2312/GBK 邮件不乱码 |
| HTML→Markdown | `htmd` 0.8 | turndown 同源实现，支持表格；只依赖 html5ever + ego-tree |

对应 feature `mail`（默认开启）。`--no-default-features` 的 SDK / FFI / 移动端
构建不包含邮件与网络传输。

## 会话模型：一位通信对象 = 一个单聊

- `Conversation.id` = 对方邮箱地址（小写），`kind = direct`，`member_count = 2`；
- 会话名字优先用对方显示名（如「教务处」），没有就用地址；
- 只收**本校域**邮件：`[mail].domains`，默认 `gzus.edu.cn`
  （子域如 `mail.gzus.edu.cn` 也算）；外域邮件不产生会话，也**不允许**成为发信对象；
- 自己发给自己的邮件是**独立会话**（手机 ↔ 电脑的多设备通道）；
- 历史 = 收件箱（`INBOX`）里 `From` 是对方 + 已发送文件夹里 `To` 是对方的邮件，
  按 `days` 窗口过滤后走通用 `paginate_messages` 分页（和聊天一致）。

## 正文：HTML 优先转 Markdown

1. 有 `text/html` → `htmd::convert` → 收敛空行后的 Markdown；
2. 没有 HTML 或转换失败 → 回落到 `text/plain`；
3. 气泡正文格式：`**主题**` + 空行 + Markdown 正文 + `📎 附件：a.pdf、b.png`。

群发模板的尾部声明会剥掉：正文里一旦出现
「该邮件为群发邮件，若有疑问请直接与落款部门联系：」，从这一行起到结尾
（含教务/财务/学生处等落款部门与邮箱清单）都不进气泡，紧邻的分隔线也一并丢掉。

## 发件人屏蔽：只针对 mail-noreply

`mail-noreply@...`（任何域；亿邮实测有 `snail.gzus.edu.cn` 与 `smail.gzus.edu.cn`）
的邮件**整封不进消息接口**（不产生会话、不出现在历史/找人里，也不能作为发信对象）。

**postmaster 不整封屏蔽**：邮件照常进消息接口，只是正文里的群发声明会被剥掉
（见上）。屏蔽按 local part 判定，与域无关。

## 附件：真 media token + 按类型给 kind

- 第一个附件按扩展名定 `kind`（png/jpg/gif… → `image`，mp4/mov… → `video`，
  mp3/m4a… → `audio`，其余 → `file`）；
- 同时登记到共享 `MediaRegistry`，历史里给 `media.id = m_<hash>`，
  前端用 `GET /api/v1/messages/media/{id}` 取字节；
- 下载走 IMAP：引用是内部的 `mail://{文件夹}/{uid}/{序号}`，前端看不到；
  服务端选文件夹 → `UID FETCH` 整封 → 按序号取解码后的 MIME part；
- 单文件上限 50MB（`MEDIA_MAX_BYTES`）；
- 一封邮件有多个附件时，**只有第一个**能通过 `media` 下载，其余仍只在
  `📎 附件：` 列表里列名字（统一消息 DTO 的 `media` 是单数）。


## 配置

```toml
[mail]
enabled = true
imap_host = "smail.gzus.edu.cn"
imap_port = 993          # 隐式 TLS
smtp_host = "smail.gzus.edu.cn"
smtp_port = 465          # SMTPS（亿邮 587 不通）
from_name = "你的名字"
domains = ["gzus.edu.cn"]
scan_limit = 200         # 每个文件夹最近 200 封（上限 500）
timeout_secs = 20
```

凭证只走环境变量：

```bash
RU41_MAIL_USER=20230001@smail.gzus.edu.cn
RU41_MAIL_PASSWORD=...   # 「客户端独立密码」或网页主密码（独立密码关闭时）
```

密码解析顺序是 **`data/mail/password.txt`（0600，自动改密写入）→
`RU41_MAIL_PASSWORD`**，每次连接重新读，所以自动改密后不用重启 serve。
关闭「客户端独立密码」后 IMAP/SMTP 直接用网页主密码；自动改密流程见
[邮箱密码自动维护](mail-password.md)。

缺任一变量时 `MessageService` **不注册** `mail` 平台（不会拖慢启动、不会报错），
`/api/v1/messages/platforms` 里看不到它。

## HTTP 行为

| 操作 | 结果 |
|---|---|
| `GET /messages/mail/conversations` | 最近邮件按通信对象聚合，按最后时间倒序 |
| `GET /messages/mail/conversations/{addr}/history` | 与 `{addr}` 的往来邮件，`days/limit/before_id` 与聊天一致 |
| `POST /messages/mail/conversations/{addr}/messages` | 发一封纯文本邮件；主题取正文第一行（≤60 字），拒绝非本校域 |
| `GET /messages/mail/conversations/{addr}/members` | 自己 + 对方 |
| `GET /messages/people?platform=mail` | 最近邮件里出现过的校内地址 |
| `POST .../recall` | 不支持（`capabilities.recall = false`） |
| 建群 / 改群名 / 邀请 / 移除 | 不支持（邮件没有群语义） |

## 已知限制

- **一封邮件只能有一个会话对象**：群发邮件只按第一个校内收件人归档；
- **一封邮件只能下载一个附件**：只有第一个附件有 `media` token（见上）；
- **主题即第一行**：发出去的邮件不维护 `In-Reply-To` 线程头，
  对方客户端里不会串成一条会话（收信侧仍按人聚合）；
- **扫描窗口**：只扫每个文件夹最近 `scan_limit` 封，更早的邮件不会出现；
  亿邮设置页「客户端保持同步数量」也要选足够大（建议「全部」）；
- **没有 IDLE**：每次请求按需拉取（60 秒缓存），不是实时推送；
- **内网地址**：`smail.gzus.edu.cn` 解析到 `172.16.2.24`，依赖路由器上的
  校园网路由；断网时接口会报超时，不会静默返回空列表。

## 验证

只收不发（不会给任何人发信）：

```bash
RU41_MAIL_USER='...' RU41_MAIL_PASSWORD='...' \
  cargo run --features mail --example mail_probe
```

单测（HTML/表格、GBK 主题、附件名、会话聚合、域过滤、主题截断）：

```bash
cargo test --lib mail
```

走统一消息接口（和前端同一路径）看会话/历史/找人：

```bash
RU41_MAIL_USER='...' RU41_MAIL_PASSWORD='...' \
  cargo run --features mail --example mail_probe -- --conversations
```

2026-12-29 实测（`ccf2610@smail.gzus.edu.cn`）：收件箱+已发送 187 封，
本校域会话 3 个（Postmaster / mail-noreply / chkcode），
HTML 营销邮件转 Markdown 后不再带 CSS，外域（HSBC / Springer）不进消息接口。
2026-12-30 起 mail-noreply 已被整封屏蔽（会话只剩 chkcode / Postmaster 这类真实对象），
群发邮件尾部声明被剥掉，附件开始给 media token（首附件）。


## 加密（2026-12-31 起）

本校内部邮件（`postmaster` 除外）正文走 PQC 信封（X25519 + ML-KEM-768 + XChaCha20），
详见 `docs/crypto-envelope.md`。平台侧只看到 `E2EE1:…（旧 RU41ENC1 兼容）`，消息接口读出明文。
