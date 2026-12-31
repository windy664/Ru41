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

## 人员名单（传阅 / 选人弹窗的数据源）

表单里的「传阅」按钮 `seluser('WF_SelCopyUser')` 打开的弹窗是
`/bpm/page?wf_num=P_S007_001&FdName=...`；弹窗左侧组织树读
`/bpm/rule?wf_num=R_S007_B001`，右侧「所有用户列表」读
`/bpm/r?wf_num=D_S007_J001&wf_gridnum=V_S007_G001`（按部门则是
`D_S007_J002` / `V_S007_G002`，参数 `OrgClass` + `Folderid`）。
**不需要真的打开表单点按钮**：登录后直接请求这些数据源即可拿到同一份名单。

CLI（复用 `[sources.jwxt]` 的 CAS 账密/会话）：

```bash
ru41 affairs users --rows 50              # 分页；total 为全校人数
ru41 affairs users --search 2340812       # 注意：服务端只按 Userid 前缀匹配
ru41 affairs users --dept 023             # 部门/班级（Folderid 来自 org 树）
ru41 affairs org                          # 组织架构根节点
ru41 affairs org --id 12618               # 展开下一级
ru41 affairs users --all --out /tmp/users.json          # 全量（约 28 页）
ru41 affairs users --all --local-search 王 --out /tmp/wang.json  # 姓名本地过滤
```

- `users[].userid` 是人员选择器提交时写入 `WF_SelCopyUser` 的值；姓名是 `name`（上游 `CnName`）。
- 服务端 `searchStr` 只匹配 **Userid 前缀**，中文名/部门名搜不到；
  按姓名搜索要先 `--all` 拉全量，再 `--local-search`（或后续在本地建索引）。
- 全量约 27k 条、6 秒左右；响应里的裸控制字符（个别姓名字段带换行）已在
  解析层转义（`adapters::bpm_directory`）。
- 名单含手机号等个人信息，落盘文件不要提交到仓库或放进公开目录。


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

## 附件上传（HTML BPM 表单）

表单 schema 的 `type: "upload"` 字段（`key` 形如 `__file_file1`）额外带：

```json
{
  "key": "__file_file1",
  "label": "附件",
  "type": "upload",
  "required": true,
  "accept": ["ceb", "pdf", "jpg", "png", "…"],
  "max_size": 10485760,
  "multiple": true
}
```

- `accept` 取自 BPM 上传页允许的扩展名（去重小写）；单文件上限 10MB；
  字段 `required` 依据 `formonsubmit()` 里 `#fileX` 校验与当前节点判断。
- 上传接口（multipart/form-data，单文件）：

```
POST /api/v1/affairs/{id}/attachments
file=@材料.pdf
field_key=__file_file1
→ 200 {"ok":true,"attachment_id":"att_xxx","name":"材料.pdf","size":123456}
→ 200 {"ok":false,"message":"文件超过 10MB"}
```

- 提交时 `values` 里对应字段传附件 id 数组：

```json
{"values": {"XH": "2640243101", "__file_file1": ["att_xxx"]}}
```

- 后端在取表单时已经拿到 `WF_DocUnid`，上传时把文件以同一 `DocUnid` +
  `FdName` 传给 BPM（`/bpm/rule?wf_num=R_S004_B002`），提交表单时沿用同一
  `WF_DocUnid`，BPM 按 `DocUnid` 关联附件；因此不需要额外隐藏字段。
- 附件记录只在内存里保存 `att_xxx → (卡片, 字段, DocUnid, BPM 附件 orunid)`：
  重新打开表单会删除旧附件，未提交的附件在 30 分钟后清理（调 BPM 删除接口）。
  提交成功只清理本地记录，不删除已提交的 BPM 附件。
- 当前只支持 HTML BPM 表单；学工动态表单的附件上传返回 `ok:false`。
