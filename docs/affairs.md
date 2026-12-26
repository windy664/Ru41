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
GET  /api/v1/affairs/{id}/form
POST /api/v1/affairs/{id}/submit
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


## 表单 schema / 提交

`kind=form` 的卡片分两类：

1. **ehall BPM 表单**（`/bpm/r?wf_num=...&wf_processid=...`）：
   - `GET /api/v1/affairs/{id}/form` 用 ehall/SHIRO 会话取表单 HTML，解析
     `linkeyform` 里的控件并归一化为 `{title, submit_label, fields}`；
   - 打开表单时会生成一个 `WF_DocUnid`，服务端内存缓存 30 分钟，`submit`
     时把用户 `values` 覆盖回隐藏字段与控件，自动选择下一环节/审批人（含政审
     按政治面貌选团员/非团员节点），POST `/bpm/r?wf_num=R_S003_B035`；
   - 返回 `{"ok":true,"instance_id":"<WF_DocUnid>","message":"..."}`。
   - 预填字段（`display:none` + `_show` 文本）不进 schema，提交时原样带回；
     可见预填字段会展示为 placeholder 并在留空时沿用默认值。
   - 附件上传、动态下拉、多选复选框、动态表格暂不支持原生渲染，schema 里以
     `type: "upload" | "dynamic_select" | "checkbox_group" | "dynamic_table"`
     返回，前端会显示「暂不支持」并禁用提交按钮。
2. **学工流程动态表单**（`/xglckz/#/processRun?processId=...`）：
   - `GET /form` 走
     `xglckz/api/sm-bpm-expansion/processdefine/getProcessFormParams` +
     `dynamicShow/queryZdflInfo` + `dynamicShow/queryBdzdInfo`，把可见可编辑
     字段归一化为同一份 schema（选项从 `sm-dynamic-form/proData/selectDataList`
     拉取）；附件/多选/复杂控件同样标为 unsupported。
   - 这类流程涉及多分类/多表业务数据保存，**原生提交暂不支持**，`submit`
     返回 `{"ok":false,"message":"学工流程表单暂不支持原生提交，请在网页版办理"}`。

表单 schema 只包含可见、可编辑字段；`required`/`options` 由平台 HTML 或字段配置
归一化。表单过期/未先取 schema 时 `submit` 返回 `{"ok":false,"message":"表单已过期..."}`。
