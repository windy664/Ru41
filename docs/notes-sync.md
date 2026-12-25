# 学习通笔记同步（`ru41 notes`）

把 Obsidian Vault 与学习通笔记本做双向同步：正文 AES-256-GCM + gzip + GBK 乱码，
大文件按 20000 字符上限自动分片，插件只负责触发。

## 命令

```bash
ru41 notes status
ru41 notes bootstrap --folder <Vault cid> --vault "$VAULT" --depth 20
ru41 notes folders [--parent root]
ru41 notes run  --folder <Vault cid> --vault "$VAULT" --depth 10
ru41 notes pull --folder <cid> --out ./export --depth 2
ru41 notes push --folder <cid> --file note.md
```

`notes` 在 `cli_ops` 里提前处理，不加载配置/数据库；只依赖一个已登录学习通的
Chromium（`--cdp`，默认 `http://127.0.0.1:9222`）。

## Bootstrap（接管已有云端笔记）

已有云端笔记时，先重建 state，否则 `run` 会把本地文件当新笔记重复上传：

```bash
ru41 notes bootstrap --folder <Vault cid> --vault "$VAULT" --depth 20
```

- 解密云端全部笔记，先按同一相对路径匹配，再按「同目录 + 正文 hash」匹配；
- 分片笔记按拼接后的正文计算 hash；
- `ok=false` 表示有 `mismatched`/`ambiguous`，先人工处理再 `run`；
- 实测真实 Vault：621 篇全部匹配，`mismatched=0 / missing=0 / ambiguous=0`。

## 同步语义

- 状态在 `~/.local/state/ru41-notes/state.json`（path ↔ cid/hash/part）；
- `run` 先推本地新增/改动，再拉远端；本地与远端都改时写 `xxx.conflict-<ts>.md`；
- 单篇超过 19000 字符（密文）自动分片为 `标题~i/N`，拉取时按 `~i/N` 合并；
- 分片数变化（变大/变小）会自动删除旧分片、整篇重新上传，并更新 state；
  推送后会重新拉取远端索引，避免用已删除的旧 cid 拉回空内容。

## 删除 / 重命名

- 本地删文件：下一轮 `run` 删除云端对应 cid（`deleteNoteInBulk`），并从 state 移除；
- 云端删笔记：**远端删除优先**——本地文件 hash 与 state 一致（本地没改）时删除本地文件；
  本地有改动则保留并重新上传（state 忘掉后按新文件推送）；
- 安全阀：一次消失超过全部笔记的 20% 视为远端索引异常，**中止本轮、不删本地**；
- 删除是**幂等**的：云端已不存在也算成功；
- state 记录首次同步的 vault 绝对路径；换 vault 路径时**不执行本地删除 → 删云端**，只拉取；
- 重命名 = 删除 + 新建（还没有 move 优化）；
- 拉取覆盖本地时，如果本地有 YAML frontmatter 且正文一致，会保留 frontmatter（云端只存正文）。
- 云端正文现在带 YAML frontmatter 和 `<!--ru41-path:<base64url(rel)>-->` 路径头
  （`--full` 重传后生效），长标题/换设备能还原原始相对路径与元数据。

## 笔记后端抽象（2026-12-24）

笔记体系是**可切换的同步通道**，不再是写死的 git：

```
插件 → 本地 Vault 文件（ports::vault）
                  │
      ports::notes::NotesBackend
        ├── chaoxing（默认，学习通云笔记 + 云盘附件，加密）
        ├── git（归档，仅应急回退）
        └── （未来）onenote / …
```

- 配置：`[notes].backend = "chaoxing" | "git" | "none"`，`vault_path` 不写则复用
  `[obsidian].vault_path`；
- 命令：`ru41 notes sync [--full]` 按配置跑一轮；`ru41 notes backends` 列出实现；
- 调度：内建 `notes` job（`ru41 schedule list` 可见），`ru41 schedule run notes`
  常驻按 `[notes].interval_secs`（默认 300s）轮询；插件只写本地 Vault 文件，
  同步由这个 job 负责；
- 会话：填 `[notes].cookies = ".ru41/chaoxing/cookies.json"`（复用 chaoxing 插件的
  cookies）即走**纯 HTTP**，服务器不需要 Chromium；不填则用 `cdp`/`spawn_browser`；
- 部署：不新增容器。学习通容器里并行跑 `chaoxing run` 与 `schedule run notes`
  （compose 已改），该容器需挂 `/vault`；见 `deploy/compose.yaml` 的 chaoxing 段。
- 引擎实现在独立项目 `windy664/chaoxing-notes`，ru41 以源码依赖引入
  （`chaoxing-notes = { git = ... }`），不再复制代码；`ru41 notes run/pull/...`
  只是把命令转给该引擎；
- 新后端只实现 `NotesBackend` 并在 `src/notes/backend.rs` 注册，宿主与插件不感知。

## 插件

独立项目：[windy664/chaoxing-notes](https://github.com/windy664/chaoxing-notes)（Rust 引擎 + `obsidian-plugin/`，与 git-sync 同构）：
命令面板「立即同步 / 同步 Vault / 推送当前文件 / 查看状态」，spawn 独立引擎 `chaoxing-notes ...`。
插件不碰浏览器、cookie、密钥。

## 附件（图片 / PDF / DOC / 任意非 md，云盘真·同路径目录）

- 云盘侧按 **原相对路径建文件夹**（`Vault/课程/附件/…`），文件名保持原名；
- 内容一律 AES-256-GCM 加密（`RU41FILE1`，28 字节头 + 密文），云盘只看到密文；
- 云盘拒绝的扩展名（如 `.canvas`）自动改传 `<原名>.bin`，还原时仍写原名；
- 笔记正文里的 `![[x.png]]`、`[[x.pdf]]`、`[PDF](docs/x.pdf)` 等引用改写成
  `![[ru41-file:<id>|x:<base64url(原写法)>]]`；拉取时下载 → 解密 → 按原路径写回
  → 正文还原为原写法；
- manifest：本地 `~/.local/state/chaoxing-notes/files.json` + 云端加密笔记 `_manifest`，
  记录 `rel → resid / encryptedId / objectId / folder_id / sha256`；
- `run --full` 会额外上传**全部**非 md 文件（含未被任何笔记引用的），并把完整正文
  （frontmatter + 路径头）重新加密上传；
- 新设备首次 `run` 会用云端 manifest 把缺失附件补齐；
- 实测：图片 + PDF + 二进制 + 未被引用文件，push 后 fresh-vault 拉回**逐字节一致**；
  附件占云盘 10GB（笔记不占）。

### 云盘 API（逆出来的，2026-12-24）

| 动作 | 请求 |
|---|---|
| 建文件夹 | `POST https://pan-yz.cldisk.com/opt/newRootfolder`，body `parentId=<父id>&name=<名>&selectDlid=onlyme&newfileid=0&cx_p_token=<页面变量>`（**不要带 `p-auth-token`**，带了报 `cx_p_token不能为空`） |
| 列目录 | `GET /opt/listres?puid=&shareid=0&parentId=<id>&page=1&size=100&enc=<根目录 enc>&filterType=&orderField=default&orderType=desc`（带 `p-auth-token`；`enc` 恒用根目录的） |
| 上传到目录 | `POST /pcuserpanUpload/uploadUserFile?uploadtype=normal&prdid=-1&_token=<pan token>&puid=&fldid=<目录id>`，multipart `file/puid/fldid/folderUpload=false/_token/fid` |
| 下载 | `GET /download/downloadFileV2?fleid=<resid>&puid=&currentFolderId=&encryptedId=&p_auth_token=`（302 到 d0 签名地址） |

## 加密

- 正文：`RU41ENC1:` base64 或 `锟斤` GBK 乱码，gzip 可选；
- 名称：`锟名` 确定性加密（HMAC 派生 nonce）；
- 密钥：`~/.config/ru41/chaoxing-notes.key`；
- 20000 字符硬上限来自服务端实测，超过会被静默截断。
- 写入是纯 HTTP：标题与正文编码进 Yjs 快照 `coopResource`（`createNote` /
  `noteEditLatest`），不再逐篇驱动编辑器；编辑器只在 HTTP 失败时兜底。
  协议细节见 `docs/chaoxing-notes-recon.md`。
