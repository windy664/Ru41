# 学习通云笔记 / 云盘 协议笔记（2026-12-20）

把 ru41 的 vault 之类 Markdown 内容放进学习通「笔记本」的可行性调研与实测记录。
配套脚本：`tools/chaoxing-notes/`。

## 结论

- **读**：纯 HTTP 可用（列表、详情、文件夹树），20 并发无异常；
- **写**：正文走 Yjs 快照（`coopResource`），可纯 HTTP 完成，不再需要编辑器；
  早期「必须走编辑器」的结论已推翻（2026-12-24）。文件夹写有 ~32 次/30s 配额；
- **内容**：笔记正文是纯文本（无 Markdown 语义），回读要反转义 HTML 实体；
- **冲突**：每篇笔记独立对象、后写覆盖，不存在全库冲突；
- **分享**：`setNoteShareScope` 可生成单篇分享链接；
- **隐私**：笔记对象含 `hasSensitive` 字段，平台会做内容审查；正文可客户端加密后再上传。

## 入口与认证

| 用途 | 地址 |
|---|---|
| 个人空间 | `https://i.chaoxing.com/base?ws=1` |
| 我的笔记本 | `https://noteyd.chaoxing.com/pc/note_notebook/myNotebooksLatest` |
| 云盘（轻量上传面） | `https://pan-yz.chaoxing.com/` |
| 云盘（完整 UI） | `https://pan-yz.cldisk.com/pcuserpan/index?s=<space-token>` |
| 笔记分享 | `https://sharewh1.xuexi365.com/share/<uuid>?t=3` |

登录：`POST https://passport2.chaoxing.com/fanyalogin`，`uname`/`password` 用
AES-128-CBC（key=iv=`u2oh6Vu^HWe4_AES`，PKCS7，base64）加密，
`refer=https%3A%2F%2Fi.chaoxing.com`。会话 cookie 绑出口 IP，且 `#HttpOnly_` 的
`p_auth_token`/`_uid` 丢失会退化成「只能读」。

## 笔记接口

| 操作 | 方法与路径 | 备注 |
|---|---|---|
| 目录列表 | `GET /pc/note_notebook/getNotebooksLatest?querySubFolder=0&pageSize=200` | 根列表会把后代一起带回，按 `pid/pcid` 建树 |
| 子目录 | `GET /pc/note_notebook/getNotebooksLatest?querySubFolder=1&notebookCid=<cid>` | |
| 文件夹详情 | `GET /pc/note_notebook/getNotebook?cid=<cid>` | `pid`、`pcid`、`xpath`、`note_count` |
| 建文件夹 | `POST /pc/note_notebook/createNotebookLatest` | `name`=encodeURIComponent、`cid`=客户端 UUID、`notebookPCid`=父 **cid** |
| 改名 | `POST /pc/note_notebook/updateNotebookLatest` | 返回的 `newCid` 可能变，需重查 |
| 移动文件夹 | `POST /pc/note_notebook/moveNotebookInBulk` | `notebookCids`, `newNotebookCid` |
| 删文件夹 | `POST /pc/note_notebook/deleteNotebookInBulk` | `notebookCids` |
| 笔记列表 | `GET /pc/note_note/myNotesLatest?notebookCid=<cid>&top=0&pageSize=200` | **`top=1` 是置顶筛选**，会返回空 |
| 笔记详情 | `GET /pc/note_note/getNoteDetail?cid=<cid>&needCoopResource=0` | 返回 `content`（纯文本）、`rtf_content`（XML） |
| 建笔记 | `POST /pc/note_note/createNote?cid=<uuid>` | 只写元数据；正文靠编辑器 ydoc 同步 |
| 改笔记 | 编辑器 `/pc/<cid>?isEdit=1&type=1` 保存 | 等价 `noteEditLatest` |
| 移动/删笔记 | `moveNoteInBulk` / `deleteNoteInBulk` | |
| 分享 | `GET /pc/note_note/setNoteShareScope?noteCid=<cid>&shareScope=1` | 详情里的 `shareUrl` |

### 写入通道

- 新建（纯 HTTP）：`POST /pc/note_note/createNote?cid=<uuid>`，表单里的
  `content`/`rtf_content`/`title` **留空**，正文与标题都放进 `coopResource`：
  `base64(Y.encodeStateAsUpdate(doc))`，doc 结构为
  `docInfo.title` + `prosemirror` → `<paragraph>正文</paragraph>`；
  `extension={"cooperateVersion":1}`、`isRichText=1&isCooperate=1&isNewNote=1`。
- 更新（纯 HTTP）：`POST /pc/note_note/<cid>/noteEditLatest`，同样用**全量** Yjs 快照，
  服务端按快照覆盖（实测不会追加重复段落）；`extension` 额外带
  `storeType:"2"`、`useMySQL:true`。
- 标题不在 DB 字段里：服务器从 `docInfo.title` 回填，列表 `title` 与详情
  `content`/`rtf_content` 都会同步。
- 编辑器路径仍保留为回退（协议变化时兜底），但正常写入不再开编辑器。

### 内容模型

- `content` 是纯文本，`>` 等会变成 `&gt;`；表格/加粗不渲染，回读要反转义；
- `rtf_content` 是每行一个 `<paragraph>` 的 XML；
- 单篇上限 **实测 20000 字符**（`rtf_content` 名义 400KB，但服务端在 20000 字符处截断）；超出需分片成 `标题~i/N`，脚本会自动切分并在 `pull` 时合并；
- 附件/图片走 `attachment` + 云盘 objectId；加密图片第一阶段已实现（AES-256-GCM + `ru41img-<HMAC>.bin`），md 占位与拉取解密待做。

## 限流实测

| 类型 | 结果 |
|---|---|
| 读 | 串行 p50 62ms；并发 5/10/20 的 p95 分别 239/456/1030ms；80 次 20 并发（~67 req/s）0 失败 |
| 文件夹写 | 满速 32 次 / 4.5s 通过，第 33 次 `操作过于频繁，请稍后再试`；约 30s 恢复；每 2s 一对可持续 |
| 笔记写 | 15 篇 / 125s（8.4s/篇）、58 篇 / 10min，均未触发限流；`--concurrency 4` ≈ 15-20 篇/分钟，6 页在空载时 ~30 篇/分钟，8 页会全部超时（本机 8 核） |

## 云盘（pan）

轻量上传面 `pan-yz.chaoxing.com` 实测：

| 操作 | 方法 | 结果 |
|---|---|---|
| 取 token | `GET /api/token/uservalid` | `{"result":true,"_token":"..."}` |
| 容量 | `GET /pcuserpan/getCapacityInfo` | **10 GB**，used 0 B |
| 上传 | `POST /upload?_from=mobilelearn&_token=<token>`（multipart：`file`、`puid`） | 1MB 400ms；20MB 6.9s；返回 `objectId/resid/crc/encryptedId` |
| 去重 | 同内容重复上传 | 返回**同一个 objectId/crc**，只换 resid（秒传） |
| 下载 | `/download?objectId=`→404；`p.ananas.chaoxing.com/star3/origin/<objectId>`→按类型跳转 | 需正确扩展名/类型 |
| 管理（列表/删除等） | 在 `pan-yz.cldisk.com`：`/pcuserpan/opt/listres`、`opt/delres`、`move`、`rename`、`createFolder`、`shareScope` | 需要入口 `s`/`p_auth_token`，过期会提示「链接已失效，请从原入口重新打开」 |

注意：上传图片/文件会占云盘配额，但**笔记不占**——传完 644 篇加密笔记后，云盘
`getCapacityInfo` 仍是 `used ≈ 366KB / 10GB`（366KB 全是图片/测试文件）。20MB 上传成功
说明单文件上限至少 20MB；完整云盘 UI 的入口 token 由个人空间下发，失效需重新登录空间。

### 分享与公开访问（实测）

| 对象 | 分享方式 | 匿名可访问 |
|---|---|---|
| 笔记 | `setNoteShareScope` → `sharewh1/2.xuexi365.com/share/<uuid>?t=3` | **可以**（200，页面内嵌正文；加密笔记只暴露密文） |
| 云盘文件 | `POST /share/create`（`resids`,`type=SHARE_NORMAL|SHARE_WITH_PASSWORD`,`vt=VT_FOREVER`）→ `weburl=/share/info/<hash>` | **不可以**：匿名 302 到 passport 登录，文件页需学习通账号 |
| CDN（ananas） | `p.ananas.chaoxing.com/star3|star4/...` | **403**（上传对象是私有桶）；`downloadFileV2` 还必须带 `p_auth_token` |

结论：想要「所有人可打开」的池子只能用**笔记分享**或**云盘外链**；云盘 `/share/info/` 分享
是「登录可见」；外链（`/v2/external/resourceDetail.html`）实测**无需登录**，见下。

### 云盘外链（external resourceDetail）

外链形如：

```
https://pan-yz.cldisk.com/v2/external/resourceDetail.html
  ?appid=...&nonce=...&timestamp=...&puid=...&resid=...&signature=...
```

- 打开会先走 SSO（302 + 一段 JS 跳转，带 `_yunpan_crossdomain_source`），最终详情页**匿名可开**；
- 页面内联了签名下载地址：
  `https://d0.cldisk.com/download/<objectId>?at_=...&ak_=...&ad_=...&fn=...`
- 下载**不需要 cookie**，但要求 `Referer: https://pan-yz.cldisk.com/`（防盗链），否则 403；
- `at_/ak_/ad_` 每次打开详情页都会重新签发；稳定入口是外链本身；
- 脚本：`node recon.mjs ext-resolve <外链> [--out file]`（已实测下载到 374,871B 的 docx）。

### 公开文件池（已跑通全流程）

```
上传 /upload  →  objectId + encryptedId
  → GET https://sharewh.chaoxing.com/pc/forward/getCloudResourceUrl
        ?crossOrigin=true&resid=<encryptedId>&objectid=<objectId>&udvc3_enc=<token>
  → 返回 external resourceDetail 链接（appid/nonce/timestamp/signature）
  → ext-resolve：解析出 fileinfo.download → 带 Referer 匿名下载
```

- `udvc3_enc` 是云盘分享插件的会话令牌：在云盘里对任一文件点「转发 → 复制链接」即可从
  `getCloudResourceUrl` 请求里抓到；同一会话内可复用（实测可跨文件）；
- 该 API **不带 cookie** 也能返回外链（令牌在 query 里）；
- 同一内容重复上传会命中同一个 `objectId`（秒传），外链随之可复用；
- 脚本：`pool-publish <file> [--out f]` 一条命令完成「上传 → 外链 → 匿名下载校验」，
  令牌缓存于 `~/.cache/ru41/chaoxing-udvc3`，失效时自动走 UI 重抓。

## 客户端加密（已跑通）

- 算法：**AES-256-GCM**，随机 12B nonce + 16B tag，密钥是 32 字节随机数
  （`~/.config/ru41/chaoxing-notes.key`，0600，自动生成，无口令派生）；
- 格式：`RU41ENC1:` + base64url(nonce+tag+密文)，每 1000 字符换行；
- `--cjk` 乱码模式：密文按 **GBK 双字节字符**编码（3 字节 → 2 字符，前缀 `锟斤`），
  平台上显示为「浣犲ソ / 鏁板」这类乱码；仍是同一套 AES，只是编码层；
- 实测：Markdown → 加密 → 上传 → 读回 → 解密，除 frontmatter 外**逐字节一致**；
  4KB 笔记在乱码模式下 3/3 往返成功；
- 平台侧 `content` 只有密文/乱码；标题可用 `--opaque` 换成 HMAC 哈希；
- `--moji` 让**文件夹名和标题**也变成乱码：确定性 nonce（HMAC 派生）+ AES-GCM + GBK 映射，
  同一明文稳定得到同一串，`pull` 自动还原；实测目录/标题/正文三层都是乱码且可逆；
- 只保护正文，标题/文件夹名/时间戳仍是元数据。

### 乱码模式的两个坑（已踩）

- 最初用「字节 → U+4E00+b」映射，产出的是**生僻字**（乤乢亍），不是常见乱码；
  且生僻字会被编辑器规范化，超过 2KB 的笔记在 ~75% 处损坏（3/3 失败）；
- 改成 GBK 双字节映射后，字符是「浣犲ソ」这类真乱码，4KB 笔记 3/3 正常；
- GBK 里有私有区码位，个别客户端会显示方框，但不影响存储与解密。

## 安全边界

- 平台有内容审查（`hasSensitive`），默认把云笔记当**不可信存储**；
- 开发/测试先用非敏感库（如数学），正式使用建议专用账号；
- 需要历史/回滚时保留本地快照，不要只信云端。

## 存档索引（2026-12-21）

脚本（`tools/chaoxing-notes/`）：

| 文件 | 能力 |
|---|---|
| `lib.mjs` | CDP 连接、cookie 注入、页面内 fetch、建/改笔记 |
| `cxnotes.mjs` | 笔记：`ls/tree/push/pull/note/share/rm-note/rm-folder`，支持 `--encrypt/--opaque` |
| `enc.mjs` | AES-256-GCM + 标题 HMAC |
| `recon.mjs` | 云盘/接口：`pan-quota/pan-upload/pan-share/ext-resolve/pool-token/pool-publish/cdn-check/rate-*/note-rate` |
| `states/math-enc-2026-12-20.json` | 数学库 58 篇的 path→cid 映射（加密版） |

本轮实测记录：

- 2026-12-20：58 篇数学笔记 `--encrypt --opaque` 上传成功（0 失败）；`note-share` 匿名可开（只含密文）；
- 2026-12-20：限流——读 20 并发 ≈67 req/s 无损；文件夹写 32 次/30s；笔记写 8.4s/篇未限流；
- 2026-12-20：云盘 10 GB，1MB/20MB 上传成功，同内容秒传（同 objectId）；
- 2026-12-21：云盘外链 `/v2/external/resourceDetail` 匿名可开；`d0.cldisk.com` 签名下载仅需 Referer；
- 2026-12-21：`pool-publish` 端到端跑通（上传→外链→匿名下载，内容逐字节一致）。

一次性探针（rate/pan/share/forward 等临时脚本）已经收敛进 `recon.mjs`，不再单独入库，
避免仓库里堆不可维护的脚本。
