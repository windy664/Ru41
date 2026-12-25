# 办事卡片（ehall 事务中心）

前端契约见 GZSpace `docs/backend-proposal-affairs.md`。Ru41 侧只读接入：

- CAS 凭证/会话复用 `[sources.jwxt]`（`RU41_JWXT_USERNAME/PASSWORD`）；
  ehall session 默认 `$RU41_HOME/data/ehall/session.json`。
- jwxt/第二课堂的 launch 需要 jwxt 的 TGT：把 `[sources.jwxt].session_path`
  指到共享路径（生产建议 `/data/jwxt/session.json`），ehall 会用它换对应 service 的 ST。
- ehall base/service 默认 `https://ehall.gzus.edu.cn` / `/shiro-cas`，
  可用 `RU41_EHALL_BASE` / `RU41_EHALL_SERVICE` 覆盖。
- 内存缓存 10 分钟；拉取失败时回退旧缓存。

## 接口

```
GET  /api/v1/affairs/tabs
GET  /api/v1/affairs?tab=bsdt&page=1&size=100&q=政审
POST /api/v1/affairs/{id}/launch
```

`tabs`：

```json
[{"id":"bsdt","name":"办事大厅","categories":[{"id":"...","name":"一网通办类"}]}]
```

`affairs`：

```json
{"total":46,"items":[{
  "id":"...","name":"二级学院代申请政审","department":"学生处",
  "tab":"bsdt","category":"一网通办类","category_id":"...",
  "kind":"form","url":"https://ehall.gzus.edu.cn/bpm/r?...","heat":3,"collected":false
}]}
```

`kind`：`processId` 非空为 `form`，否则 `link`。

`launch`：

```json
{"url":"https://ehall.gzus.edu.cn/shiro-cas?ticket=ST-...",
 "target":"https://ehall.gzus.edu.cn/bpm/r?...","expires_at":1798...}
```

- `form` / ehall 自身：走 `/shiro-cas`；
- jwxt `/sso/lyiotlogin`、第二课堂 `/gzuslogin`：用目标 URL 作为 CAS service；
- 其他第三方：`url == target`，直接打开；
- 前端 WebView 先加载 `url`（种会话）再跳 `target`；
- 不向前端暴露 Cookie/JWT。

未配置 CAS 凭证时接口返回 `503 affairs_unavailable`；ehall 拉取/验票失败返回 502。
