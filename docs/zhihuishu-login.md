# 智慧树登录：抽象、扫码链路与通知接口

> 2026-12-29。背景：部分学校的统一身份认证（SSO）已关闭；账号密码登录卡在人机验证；
> 保留旧代码，但生产登录入口需要可替换的抽象，并新增知到 App 扫码登录。

## 1. 登录方式抽象

插件内统一通过 `plugins/zhihuishu/src/login.rs` 的 `LoginService` 进入：

| 方式 | `login_method` | 现状 |
|---|---|---|
| 学校 SSO（CAS） | `sso` | 代码保留；接口被学校关闭时不可用，**不再作为兜底主动重试** |
| 账号密码 | `password` | TODO：CAS 算术验证码过不去；当前直接返回失败，不触发风控 |
| 知到 App 扫码 | `qrcode` | `plugins/zhihuishu/src/qr.rs` |

- 配置：`plugins.d/zhihuishu/config.toml` 的 `login_method = "sso|password|qrcode"`
- 命令行：
  - `ru41 zhihuishu login [--method qrcode] [--force]`
  - `ru41 zhihuishu qr [--wait]`：生成二维码链接；`--wait` 轮询到扫码确认并写回 cookies
- 所有方式最终都走同一份 `data/cookies.json` 和同一个 polymas 验活口径；
  新增方式只加 provider 分支，不改采集器/刷课器/侧车。

## 2. 扫码登录链路（已抓包确认）

```text
GET https://passport.zhihuishu.com/qrCodeLogin/getLoginQrImg
  -> { "img": "<base64 PNG>", "qrToken": "..." }

二维码 PNG 解码后：
  https://t.g2s.cn/l8O5?token=<qrToken>

轮询：
GET https://passport.zhihuishu.com/qrCodeLogin/getLoginQrInfo?qrToken=<qrToken>
  status = -1 等待 / 0 已扫描 / 1 已确认 / 2 失效 / 3 取消
  status == 1 时返回 oncePassword（和 uuid）

确认后：
POST https://passport.zhihuishu.com/user/abnormalLogin  (uuid)
GET  https://passport.zhihuishu.com/login?pwd=<oncePassword>&service=<gologin>
  -> 跟随后写回 cookies.json，再 polymas 验活
```

注意：`t.g2s.cn` 短链是给**知到 App 扫码**用的。2026-12-29 实测手机/桌面浏览器打开它只会
`302 -> https://www.zhihuishu.com/?token=...`（首页），不会自动进入登录或建立会话；
且 `t.g2s.cn` 的证书 `notAfter=2023-04-12`，现代手机会先报证书过期。
所以「手机点链接自动登录」不能只靠这个短链；手机端要么用知到 App 扫码，
要么在 App/Universal Link 层做深链，或者由前端展示二维码图片。

## 3. 后端接口（已实现，给桌面弹窗/手机前端）

已实现于 Ru41 HTTP API（`/api/v1`，Bearer 鉴权；生产已部署）：

```http
POST /api/v1/zhihuishu/login/qr
  -> 201 {"session_id":"qr_...", "method":"qrcode",
          "qr_link":"https://t.g2s.cn/...", "qr_image_base64":"...",
          "expires_at":"2026-12-29T15:00:00+08:00"}

GET /api/v1/zhihuishu/login/qr/{session_id}
  -> {"status":"pending|scanned|confirmed|expired|failed",
      "message":"...", "outcome":{...}}   // confirmed 时后端已完成 cookies 写回

POST /api/v1/zhihuishu/login/qr/{session_id}/cancel
  -> 204
```

- `session_id` 由后端内存/records 保存，带 TTL；QR token、cookie jar 快照、service 一起保存。
- 前端弹窗：`POST` 拿图片/链接 → 展示二维码 → 每秒 `GET` 状态；`confirmed` 后关闭弹窗。
- 电脑端不需要后端直接弹窗：后端只发结构化状态，弹窗与系统通知由前端做。
- 后台运行（前端没打开）时，后端继续轮询；确认后写 cookies；登录失败/需要扫码时走
  `[notify]` 的 QQ/Telegram，或前端注册的推送通道。

## 4. 通知分层（跨平台）

| 场景 | 负责方 | 机制 |
|---|---|---|
| 前端正在运行 | 前端 | 订阅 `/api/v1/events` 或轮询任务/登录状态，自己弹窗/系统通知 |
| 桌面 App 未打开 | 前端/平台 | 托盘/后台进程或系统本地通知；没有运行就退回外部通知 |
| 手机 App 未打开 | 后端 + 推送网关 | APNs/FCM/WebPush；前端注册 device token，后端推送结构化消息 |
| 所有平台兜底 | 后端 | 现有 QQ/Telegram `[notify]` 出口（后台日报、作业提醒、登录失效） |

原则：**后端不直接调用各平台 OS 通知 API**（桌面 Linux/macOS/Windows、Android、iOS 各一套，
且权限/点击回跳都在前端）；后端只提供「状态 + 事件 + 推送消息」，系统通知由前端实现。
后续可把 `[notify]` 抽象成 `NotificationSink`：`qq` / `telegram` / `push` / `none`，
后台任务继续用统一 dispatcher，前端 push 作为一个 sink 接入。
