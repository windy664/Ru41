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
- 云端删笔记：state 里的记录忘掉；本地若还有文件，会重新上传（不静默删本地）；
- 删除是**幂等**的：云端已不存在也算成功；
- state 记录首次同步的 vault 绝对路径；换 vault 路径时**不执行本地删除 → 删云端**，只拉取；
- 重命名 = 删除 + 新建（还没有 move 优化）；
- 拉取覆盖本地时，如果本地有 YAML frontmatter 且正文一致，会保留 frontmatter（云端只存正文）。

## 插件

独立项目：[windy664/chaoxing-notes](https://github.com/windy664/chaoxing-notes)（Rust 引擎 + `obsidian-plugin/`，与 git-sync 同构）：
命令面板「立即同步 / 同步 Vault / 推送当前文件 / 查看状态」，spawn 独立引擎 `chaoxing-notes ...`。
插件不碰浏览器、cookie、密钥。

## 图片（已实现）

- push：`![[x.png]]` / `![](x.png)` → AES-256-GCM（`RU41IMG1`）→ 云盘 `ru41img-<id>.bin`，
  正文改成 `![[ru41-img:<id>]]`；
- manifest：本地 `~/.local/state/ru41-notes/images.json` + 云端加密笔记 `_manifest`（拉取时自动跳过）；
- pull：manifest（本地优先，缺失从云端解密）→ 下载（cldisk `downloadFileV2` 302 到 d0 签名 URL）
  → 解密 → 写 `attachments/<name>` → 正文还原 `![[<name>]]`；
- 实测：2 张 PNG，push 上传、拉回解密后**逐字节一致**；图片占云盘 10GB（笔记不占）。

## 加密

- 正文：`RU41ENC1:` base64 或 `锟斤` GBK 乱码，gzip 可选；
- 名称：`锟名` 确定性加密（HMAC 派生 nonce）；
- 密钥：`~/.config/ru41/chaoxing-notes.key`；
- 20000 字符硬上限来自服务端实测，超过会被静默截断。
