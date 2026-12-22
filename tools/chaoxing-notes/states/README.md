# 状态文件（本地路径 → 学通 cid 映射）

`cxnotes.mjs push` 每次写入后会把映射写成 JSON：

```json
{"folders": {"数学/子目录": "<cid>"},
 "notes": {"数学/子目录/x.md": {"cid": "...", "title": "n-...", "hash": "...", "enc": true}}}
```

用途：增量同步（hash 未变就跳过）、以后更新/删除对应笔记。

| 文件 | 说明 |
|---|---|
| `math-enc-2026-12-20.json` | 数学知识库 58 篇的加密版映射（根目录 `Mathematics-数学`，`--encrypt --opaque`） |
| （不入库）`~/.local/state/ru41/chaoxing-vault.state.json` | 整个 Vault 的映射：621 个 md → 644 篇笔记（含分片、文件夹 cid）。路径敏感，**只留本机** |

注意：

- 这些 cid 属于某个学习通账号，换账号/云笔记被删后失效，需要重新 push；
- 文件里没有密钥、没有正文；标题是 HMAC（opaque）时也不泄露原文；
- 不要把 `cookies.json`、密钥文件放进仓库。
