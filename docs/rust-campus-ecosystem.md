---
type: research-decision
status: draft
updated: 2026-12-26
tags: [Ru41, rust, browser, automation, zhihuishu, chaoxing, research]
---

# Rust 化调研：浏览器自动化与校园平台客户端

> 问题：把 `ru41-sidecar`（Python + Playwright）继续 Rust 化，有没有人已经用 Rust
> 写过类似的东西？浏览器自动化该用哪套库？哪些校园平台已经有人做过纯协议实现？
>
> 方法：GitHub 仓库搜索（2026-12-26，`gh api search/repositories`，按 star 排序），
> 克隆关键仓库读源码与依赖；只做代码阅读，不运行他人代码。star/更新时间是当天快照。

## 1. 结论

1. **有，而且不止一个。** 智慧树、学习通、雨课堂、U 校园、运动世界校园都已有 Rust
   客户端/协议实现。
2. **主流路线是「纯 HTTP 协议 + WebView 只做登录」，不是 Playwright 式浏览器自动化。**
   例如智慧树 `FuckZhihuishuPro`、学习通 `FuckXuexitongPro`/`fkChaoxing`：
   视频进度、心跳上报、任务点完成全部用 `reqwest + AES/MD5` 直接打平台接口；
   浏览器只用来扫码/登录后取 Cookie（Windows 上直接读 WebView2 CookieManager）。
3. **我们 sidecar 的「Playwright 点页面」不是唯一解**：浏览器自动化只在「页面 JS
   才能完成/风控需要真实渲染」时才必要。刷课/采集主体可以按已有 Rust 项目改成协议实现。
4. **浏览器自动化库成熟度足够**：`chromiumoxide`（Rust CDP，Apache-2.0，1.4k star）
   已经够用（我们 `zhs-sso-browser` 在用）；高层 API 还可看 `headless_chrome`
   （MIT，2.9k）和新一些的 `chromey`（Apache-2.0，CDP/Puppeteer 风格）。
5. **许可证是硬约束**：智慧树/学习通两个最完整的 Rust 项目**没有 LICENSE**
   （默认保留所有权利），只能读协议思路、不能复制代码；`courseflow-zhs`（MIT）、
   `xuexitong-cli-rs`（MIT）、`pace-forge`（MIT）、`yuketang-autolearn`（MIT）可复用。

## 2. 校园平台 Rust 实现（直接相关）

| 仓库 | star / 更新 | 许可 | 平台/能力 | 实现方式 |
|---|---|---|---|---|
| [declanhe/FuckZhihuishuPro](https://github.com/declanhe/FuckZhihuishuPro) | 9 / 2026-12-04 | **无** | 智慧树共享课 + 校内学分课(hike) + AI 智慧课程，扫码/账密/内嵌浏览器登录，进度上报、弹题 | **纯 HTTP**（reqwest + AES-CBC `secretStr` + hike MD5 签名）；Tauri 2 + WebView2 仅登录取 Cookie |
| [Course-Flow-Lab/courseflow-zhs](https://github.com/Course-Flow-Lab/courseflow-zhs) | 1 / 2026-11-25 | **MIT** | 智慧树：扫码登录、课程目录、学习写入、作业/考试、掌握度、见面课、问答、成绩 | 纯协议 Rust（rsa/aes/cbc/scraper）；宿主框架负责 HTTP/Cookie/浏览器 |
| [declanhe/FuckXuexitongPro](https://github.com/declanhe/FuckXuexitongPro) | 2 / 2026-12-05 | **无** | 学习通：视频/音频任务点、心跳上报、文档、章节测验、题库 | **纯 HTTP**（reqwest + AES/MD5 + scraper）；Tauri 2 + WebView2 仅登录 |
| [7z0423arsenova/fkChaoxing](https://github.com/7z0423arsenova/fkChaoxing) | 12 / 2026-12-05 | **GPL-3.0** | 学习通：视频/音频/文档/直播/章节测验、作业导出与提交、题库/AI、内置 OCR | Rust CLI，纯 HTTP；`tract-onnx` 内嵌 ddddocr 模型做验证码 OCR；含抓包进度 `replay` |
| [E7G/xuexitong-cli-rs](https://github.com/E7G/xuexitong-cli-rs) | 0 / 2026-12-22 | **MIT** | 学习通**只读**：课程、作业题干、附件、资料下载、MCP | Rust CLI，纯 HTTP（reqwest + cookie_store + scraper），无浏览器 |
| [mahe-404/study-assistant-rs](https://github.com/mahe-404/study-assistant-rs) | 0 / 2026-12-24 | **无** | 学习通/MOOC 的**纯逻辑内核**（题目解析、时段、每日计数、抖动熔断、字体 cmap） | Rust core + WASM + CLI；DOM 层仍在 userscript，不碰浏览器 |
| [nil-is-lin/yuketang-autolearn](https://github.com/nil-is-lin/yuketang-autolearn) | 0 / 2026-10-18 | **MIT** | 雨课堂：自动进入课程/章节、播放、2x、静音、自动切换 | **Rust + WebView2**（JS 注入/求值、页面探测），单文件 exe |
| [yatori-dev/yatori-unipus](https://github.com/yatori-dev/yatori-unipus) | 1 / 2026-11-11 | **GPL-3.0** | U 校园 AI 版纯协议刷课 SDK | Rust 协议实现 |
| [IRmsk/pace-forge](https://github.com/IRmsk/pace-forge) | **270** / 2026-12-24 | **MIT** | 运动世界校园：登录、轨迹生成、成绩提交、semester 查询、Web/CLI | **纯 Rust 协议客户端**（我们生产机上的 `pace-forge` 服务正是它，0.2.1） |
| [xiebrooooo/XieRun](https://github.com/xiebrooooo/XieRun) | 32 / 2026-11-09 | NOASSERTION | 运动世界校园：协议自动化 + egui GUI/CLI | Rust |
| [climate-13/xuexitong-matrix](https://github.com/climate-13/xuexitong-matrix) | 1 / 2026-10-18 | GPL-3.0 | 学习通多账号矩阵，真实 WebView 拼盘、后台运行 | Tauri + Vue + Rust，**WebView 承载播放** |

补充：`yatori-dev/yatori-go-console`（Go，634 star）和 Python 的 `Autovisor`
（1350 star）说明这个领域社区很大，但 **Rust 版已经有人把最难的部分做过**。

### 2.1 可借鉴的具体协议面（不复制代码）

智慧树（来自 FuckZhihuishuPro 源码阅读）：

```
studyservice-api.zhihuishu.com/gateway/t/v1/learning/queryCourse
.../learning/videolist、queryStuyInfo、prelearningNote
.../learning/saveDatabaseIntervalTimeV2     ← 共享课进度上报
.../popupAnswer/lessonPopupExam、loadVideoPointerInfo
newbase.zhihuishu.com/video/initVideo
hike-teaching.zhihuishu.com/stuStudy/saveStuStudyRecord  ← 校内课(MD5 签名)
AI 智慧课程：studyRecord/report（约 2 秒一次）
```

学习通：

```
/mooc-ans/multimedia/log/a/{cpi}/{dtoken}  ← 视频/音频心跳，playingTime + 加密 video_log_enc
章节检测、作业、题库、验证码 OCR（tract-onnx + ddddocr 模型）
```

这些说明：**刷课并不必须开浏览器**；浏览器主要在「登录/扫码/验证码/风控降级」时用。

## 3. Rust 浏览器自动化栈

| 库 | star / 更新 | 许可 | 特点 | 适合我们吗 |
|---|---|---|---|---|
| [chromiumoxide](https://github.com/mattsse/chromiumoxide) | 1462 / 2026-04 | Apache-2.0 | async CDP，Page/Element、`find_element`、`click`、`type_str`、iframe、`evaluate`、截图 | ✅ 已在用（sso-browser）；browserd 可继续用 raw CDP |
| [rust-headless-chrome](https://github.com/rust-headless-chrome/rust-headless-chrome) | 2970 / 2026-06 | MIT | 同步、Puppeteer 风格，Tab/Element 操作 | 可参考，但同步 API 不利于现有 async |
| [chromey](https://github.com/spider-rs/chromey) | 56 / 2026-12 | Apache-2.0 | “Puppeteer on tokio” 的 CDP 高层封装 | 新，可做 PoC 对比 |
| [fantoccini](https://github.com/jonhoo/fantoccini) | 2041 / 2026-12 | Apache-2.0 | WebDriver 客户端（需要 chromedriver） | 多一个驱动进程，不优先 |
| [thirtyfour](https://github.com/stevepryde/thirtyfour) | 1458 / 2026-12 | NOASSERTION | Selenium/WebDriver | 同上 |
| [playwright-rust](https://github.com/padamson/playwright-rust) | 181 / 2026-12 | Apache-2.0 | Playwright 的 Rust 绑定 | 仍依赖 Playwright 驱动，不符合“去 Node” |
| [rustwright](https://github.com/Skyvern-AI/rustwright) | 1007 / 2026-12 | MIT | **Rust CDP 引擎 + Playwright API 供 Python/Node** | 架构值得参考；不是 Rust 高层 API |
| [wry](https://github.com/tauri-apps/wry) | 5113 / 2026-12 | Apache-2.0 | 跨平台 WebView（Tauri 底层） | ✅ 客户端登录/播放的 WebView 方案 |
| [webview2-com](https://crates.io/crates/webview2-com) | — | MIT/Apache | Windows WebView2 COM，可直接注入 JS/读 Cookie | 参考 yuketang-autolearn 的登录方案 |

结论：**继续用 chromiumoxide（或 browserd 的 raw CDP）驱动浏览器；需要高层 DOM 时
优先给 chromiumoxide 补 “wait/selector/click” 小封装**，不必引入 Playwright/Node。
WebView 路线用于客户端登录/播放（`wry` 跨平台，Windows 可直读 WebView2 Cookie）。

## 4. 对我们 Rust 化路线的影响（修正）

原计划：把 sidecar 的 Playwright DOM 操作逐段换成 Rust CDP。
调研后建议改为 **HTTP 优先 + 浏览器兜底**：

```
登录/扫码/验证码/风控降级  → WebView（桌面 wry / 移动系统 WebView）或 browserd CDP
课程目录/作业/进度上报/心跳 → Rust HTTP 协议（reqwest + cookie_store + crypto）
确实需要页面 JS 的少数步骤 → browserd headless/headed CDP
```

这样：

- **collector**：课程/任务/作业大部分已有 API（我们已经在用 `activityTask/list`），
  可完全 Rust HTTP 化；附件下载也可 HTTP。
- **brush**：共享课/校内课/AI 课程的上报协议已被 Rust 项目验证；可以不再依赖
  Playwright 播放视频，风险是需要逐平台对齐签名/节奏/风控。
- **signin_watch**：若无纯 API，保留 browserd CDP；或后续按抓包协议实现。
- **sidecar 最终**：只留「登录 WebView + 少量 CDP 兜底」，Python/Playwright 可删除。

### 4.1 许可与复用边界

- **不可复制代码**：FuckZhihuishuPro / FuckXuexitongPro 无 LICENSE；fkChaoxing、
  yatori-unipus、xuexitong-matrix 是 GPL-3.0（Ru41 若不开源 GPL 不能吸收）。
  可以读协议、自己重写；不能拷源码。
- **可复用（需保留版权/许可声明）**：`courseflow-zhs`（MIT，覆盖智慧树主要学习/作业接口）、
  `xuexitong-cli-rs`（MIT，只读接口）、`pace-forge`（MIT）、`yuketang-autolearn`（MIT）。
  若引入，建 `THIRD_PARTY_NOTICES`。
- `study-assistant-rs` 无许可，仅作算法参考。
- `chromiumoxide`/`chromey`/`wry`/`rust-headless-chrome` 均为宽松许可，可直接依赖。

### 4.2 推荐落地顺序（Rust 化 sidecar）

1. **`plan_targets` + `brush_log` + `course_state` + `polymas_state`** → Rust
   （纯数据，1–2 天，先去掉一批 Python）。
2. **`collector` 只读部分** → Rust HTTP：课程列表、任务列表、作业题干、附件下载。
   参考 MIT 的 `xuexitong-cli-rs` 结构（scraper + cookie_store）与 FuckZHS 的智慧树接口。
3. **`serve.py`** → Rust HTTP（`/status` `/brush` `/targets/refresh`），内部调用 Rust 引擎。
4. **刷课协议** → Rust：先共享课 `saveDatabaseIntervalTimeV2`，再 hike `saveStuStudyRecord`
   （MD5），最后 AI 课程 `studyRecord/report`。每一步用真实账号 + 平台回读验收。
5. **登录** → 保留 WebView（桌面 `wry`/WebView2，读 Cookie）或扫码；CAS 已 Rust。
6. **signin_watch / 少数页面动作** → browserd CDP（现有），或按抓包补齐协议。
7. 删除 sidecar 的 Python/Playwright/Autovisor，镜像拆成 `browser-runtime`
   （chromium+Xvfb）与纯 Rust 服务。

估算：1–2 周可去掉纯数据/HTTP collector；刷课协议 3–5 周（真实账号验收是瓶颈）；
登录 WebView 1–2 周；signin 视协议 1–2 周。**比原计划（4–8 周纯 CDP 重写 Playwright）
更短，而且运行时更轻。**

## 5. 风险

1. **平台改版/签名变化**：协议实现需要持续维护；FuckZHS 都用“硬编码盐/版本”并明确
   会随厂商升级失效。
2. **风控**：纯协议心跳与真实播放的行为差异可能被检测；需要节奏/随机化/回读；
   浏览器兜底仍要保留。
3. **许可证**：不能把无许可/GPL 项目的代码直接搬进 Ru41；只能重写或引入 MIT 项目。
4. **账号验证成本**：刷课/作业相关操作必须用真实账号逐项回读验证，测试只能用 fixture。
5. **多校适配**：智慧树/学习通之外（雨课堂、U 校园等）协议不同，仍按插件逐个做。

## 5.1 已落地（2026-12-26）

`crates/ru41-zhs-brush`：纯 Rust 智慧树刷课 CLI，复用 sidecar 的 `data/cookies.json`，
不负责登录/Cookie：

- `list` / `hike-list` / `ai-list`（只读）
- `brush zhidao|hike|ai --id ... [--class-id] [--speed] [--limit-min] [--end-thre]`
- 已实测（生产 cookies）：列出 hike 3 门、AI 2 门课程；`brush hike --id 11527976`
  成功加载课程并走完目录（该课无未完成视频，未产生写操作）。
- 11 个协议/加密单测通过（AES、ev 编码、hms、WatchPoint、session 等）。
- **已接入 serve**：`serve.py /brush` 现在是 `ru41-zhs-brush brush-targets`，
  由 Rust 写 `brush_log.json`；`POST /brush` 实测返回 200、
  `outcome=nothing_to_do`（targets 为空），插件 `ru41 course-brush brush` 也走通。
  `zhihuishu-brush.service` 的 ExecStart 已改成 Rust CLI；
  `brush_courses/brush_polymas/brush_aismart*` 已删除（git 历史保留）。
- `/status` 仍由 serve.py 计算（读 Rust 写的 brush_log），`/targets/refresh` 仍跑
  Python `plan_targets.py`；下一阶段再把这两块也 Rust 化。

## 6. 参考链接

- 智慧树：<https://github.com/declanhe/FuckZhihuishuPro> · <https://github.com/Course-Flow-Lab/courseflow-zhs>
- 学习通：<https://github.com/declanhe/FuckXuexitongPro> · <https://github.com/7z0423arsenova/fkChaoxing> · <https://github.com/E7G/xuexitong-cli-rs>
- 雨课堂：<https://github.com/nil-is-lin/yuketang-autolearn>
- 运动世界校园：<https://github.com/IRmsk/pace-forge> · <https://github.com/xiebrooooo/XieRun>
- Rust 浏览器：<https://github.com/mattsse/chromiumoxide> · <https://github.com/rust-headless-chrome/rust-headless-chrome> · <https://github.com/spider-rs/chromey> · <https://github.com/tauri-apps/wry>
