# 学习通云笔记 / 云盘 脚本

把本地 Markdown 目录镜像成学习通的「笔记本 + 笔记」，支持客户端加密；也可把笔记导出回 Markdown。
纯脚本，不进插件、不改 `src/`。

## 为什么必须开浏览器

新版笔记正文是 ProseMirror + Yjs（ydoc），`createNote` 只写元数据，正文必须先经编辑器
websocket 同步，纯 HTTP 会报「笔记内容未同步完整」。所以**写**走 CDP（chromium），
**读**（列表/详情）走 HTTP。

## 前置

- Node >= 22（内置 `WebSocket` / `fetch`），无需 npm 依赖；
- 一个已登录学习通的 chromium：

```bash
# 会话绑出口 IP，本地要和服务器同出口时用 SSH SOCKS
ssh -N -D 1081 ru41-prod &

chromium --headless=new --remote-debugging-port=9222 \
  --user-data-dir=/tmp/cx-profile \
  --proxy-server="socks5://127.0.0.1:1081"
```

- cookies（JSON 数组，`[{name,value,httpOnly?}]`）。最稳的做法是在与浏览器**同出口**的机器上
  用 curl 登录一次拿到 Netscape jar，再转成 JSON（登录接口见 `docs/chaoxing-notes-recon.md`）：

```bash
# jar.txt 是 curl -c 生成的 Netscape cookie jar（含 #HttpOnly_ 行）
python3 - <<'PY'
import json
rows = []
for line in open('jar.txt'):
    line = line.rstrip('\n')
    if not line:
        continue
    http = False
    if line.startswith('#HttpOnly_'):
        http = True
        line = line[len('#HttpOnly_'):]
    elif line.startswith('#'):
        continue
    f = line.split('\t')
    if len(f) >= 7:
        rows.append({'domain': f[0], 'name': f[5], 'value': f[6], 'httpOnly': http})
json.dump(rows, open('cookies.json', 'w'))
PY
```

**不要丢 `#HttpOnly_` 开头的行**（`p_auth_token`、`_uid` 在里头），否则只能读不能写。
容器里的 `/home/node/.ru41/chaoxing/cookies.json` 是 mooc 会话，空间/云盘可能不认——
空间入口要 `passport2.chaoxing.com/fanyalogin`（refer=`https://i.chaoxing.com`）。

## 用法

```bash
node cxnotes.mjs --cookies cookies.json ls                    # 根目录（会带出后代，按 pid 建树）
node cxnotes.mjs --cookies cookies.json tree --depth 3
node cxnotes.mjs --cookies cookies.json push ~/notes/math --name 数学
node cxnotes.mjs --cookies cookies.json push ~/notes/math --name 数学 --encrypt --opaque
node cxnotes.mjs --cookies cookies.json push ~/notes/math --name 数学 --encrypt --cjk --moji
node cxnotes.mjs --cookies cookies.json push ~/notes/math --name Vault --plain-root \
  --encrypt --cjk --moji --concurrency 4        # 4 个独立标签页并发（实测最稳）
node cxnotes.mjs --cookies cookies.json push ~/notes/math --name Sub --parent <父文件夹cid>
node cxnotes.mjs --cookies cookies.json pull <文件夹cid> --out ./export
node cxnotes.mjs --cookies cookies.json note <笔记cid>
node cxnotes.mjs --cookies cookies.json share <笔记cid>
node cxnotes.mjs --cookies cookies.json rm-note <cid...>
node cxnotes.mjs --cookies cookies.json rm-folder <cid...>
```

`--state` 指定映射文件（默认 `chaoxing-notes.state.json`），记录 `本地路径 → cid + 内容 hash`，
重复 push 会跳过未变文件、更新已变文件。

## 加密

`--encrypt` 时正文是 `AES-256-GCM` 密文（格式 `RU41ENC1:<base64url>`），平台只看到密文。
密钥默认 `~/.config/ru41/chaoxing-notes.key`（0600，自动生成），可用 `CXNOTES_KEY_FILE` 指定。

- `--opaque`：标题替换成 `n-<HMAC>`，避免标题泄露（但目录名仍是明文）；
- `--cjk`：**真·乱码模式**——密文按 GBK 双字节字符编码（3 字节 → 2 个汉字，
  前缀 `锟斤`），平台上看起来就是「浣犲ソ / 鏁板 / 锟斤拷」那种乱码；
  仍是同一套 AES-256-GCM，只是多一层编码，**不增加安全性**；`note/pull` 会自动识别并解密。
  注意：GBK 字符集里有私有区字符，个别客户端可能显示成方框；4KB 笔记实测 3/3 可往返。
  （旧的「字节 → U+4E00」生僻字方案已弃用：生僻字会被编辑器规范化，>2KB 会损坏。）
- `--moji`：**文件夹名和笔记标题也乱码**——用 HMAC 派生 nonce 做确定性 AES-GCM，再按 GBK
  映射成乱码（前缀 `锟名`）。同一明文永远得到同一串（push 幂等/复用文件夹），`pull` 会自动
  还原成中文目录名/文件名；标题编码前截到 40 字符，避免超长。
- 加密后单篇上限受笔记 400KB 限制，当前限制在 ~300KB 密文，超出会跳过；
- 已验证：明文 → 加密上传 → 读回解密，除 frontmatter 外**逐字节一致**；
- 只保护正文；标题/文件夹/时间戳是平台可见的元数据。

## 探针 / 复盘（recon.mjs）

不产生业务数据的接口探针，结果已整理进 `docs/chaoxing-notes-recon.md`：

```bash
node recon.mjs --cookies cookies.json pan-quota
node recon.mjs --cookies cookies.json pan-upload ./a.bin
node recon.mjs --cookies cookies.json pan-share <resid> [--password 1234]
node recon.mjs --cookies cookies.json note-share <笔记cid>
node recon.mjs cdn-check <objectId> --ext txt        # 匿名探测 ananas
node recon.mjs ext-resolve '<cldisk 外链>' --out a.docx   # 外链解析 + 匿名下载
node recon.mjs --cookies cookies.json pool-publish ./a.md --out got.md  # 上传→外链→下载校验
node recon.mjs --cookies cookies.json pool-token          # 重抓分享令牌（缓存失效时）
node recon.mjs --cookies cookies.json rate-read --n 30 --conc 5
node recon.mjs --cookies cookies.json rate-write --n 20 --gap 200
node recon.mjs --cookies cookies.json note-rate --n 10
```

`pan-share` 会顺带做一次匿名访问检查；`rate-write` 在被限流时停止；`note-rate` 用临时文件夹跑完即删。

## 状态文件

`states/` 存 `push` 的路径 → cid 映射（增量同步用），说明见 `states/README.md`。
换账号或云端被删后映射失效，重新 `push` 即可；不要把 cookies/密钥放进仓库。

## 图片（加密，第一阶段）

```bash
node images.mjs --cookies cookies.json push <vaultDir>
```

- 扫描 md 里的 `![[x.png]]` / `![](x.png)`；
- 图片 **AES-256-GCM**（`RU41IMG1|nonce|tag|密文`）后传云盘，文件名 `ru41img-<HMAC(id)>.bin`；
- manifest 在 `~/.local/state/ru41/chaoxing-images.json`（objectId/encryptedId/sha256）；
- 待做：md 改写为 `ru41-img:<id>`、manifest 加密成笔记、pull 下载并解密还原。

## 实测限制

| 项 | 值 |
|---|---|
| 读接口 | 20 并发 ≈ 67 req/s，无限流 |
| 文件夹写 | ~32 次 / 30s，超出 `操作过于频繁`，约 30s 恢复 |
| 笔记写 | ~8.4s/篇（编辑器往返）；`--concurrency 4` 实测约 4 倍速（~15-20 篇/分钟），未触发笔记侧限流 |
| 单篇正文 | **实测 20000 字符硬上限**（超出会被服务端截断）；超出自动分片成 `标题~i/N`，`pull` 会合并回一篇 |
| 大文件 | 加密默认 gzip；320KB 明文压缩后 ~192KB，仍可能超 20000 字符，靠分片解决 |
| 笔记存储 | 不占云盘 10GB（644 篇笔记后云盘 used 仍只有 366KB，全是图片/测试文件） |

## 已知坑

- 文件夹名必须 `encodeURIComponent`，否则乱码、子文件夹报「父文件夹不存在」；
- 新建父目录后立刻建子目录有竞态，需要 1~2s 等待/重试；
- 标题过长或含特殊字符可能保存失败，脚本会截断到 80 字符并重试一次；
- 列笔记必须 `top=0`（`top=1` 是「置顶」筛选，会返回空）；
- 根目录 `getNotebooksLatest` 会把所有后代一起返回，建树要看 `pid/pcid`。
