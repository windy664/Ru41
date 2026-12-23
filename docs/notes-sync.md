# 学习通笔记同步（`ru41 notes`）

把 Obsidian Vault 与学习通笔记本做双向同步：正文 AES-256-GCM + gzip + GBK 乱码，
大文件按 20000 字符上限自动分片，插件只负责触发。

## 命令

```bash
ru41 notes status
ru41 notes folders [--parent root]
ru41 notes run  --folder <Vault cid> --vault "$VAULT" --depth 10
ru41 notes pull --folder <cid> --out ./export --depth 2
ru41 notes push --folder <cid> --file note.md
```

`notes` 在 `cli_ops` 里提前处理，不加载配置/数据库；只依赖一个已登录学习通的
Chromium（`--cdp`，默认 `http://127.0.0.1:9222`）。

## 同步语义

- 状态在 `~/.local/state/ru41-notes/state.json`（path ↔ cid/hash/part）；
- `run` 先推本地新增/改动，再拉远端；本地与远端都改时写 `xxx.conflict-<ts>.md`；
- 单篇超过 19000 字符（密文）自动分片为 `标题~i/N`，拉取时按 `~i/N` 合并；
- 分片数变化暂不自动更新（会跳过并打印）。

## 插件

独立仓库 `~/Projects/ru41-notes-plugin`（Obsidian 薄壳）：
命令面板「立即同步 / 同步 Vault / 推送当前文件 / 查看状态」，spawn `ru41 notes ...`。
插件不碰浏览器、cookie、密钥。

## 加密

- 正文：`RU41ENC1:` base64 或 `锟斤` GBK 乱码，gzip 可选；
- 名称：`锟名` 确定性加密（HMAC 派生 nonce）；
- 密钥：`~/.config/ru41/chaoxing-notes.key`；
- 20000 字符硬上限来自服务端实测，超过会被静默截断。
