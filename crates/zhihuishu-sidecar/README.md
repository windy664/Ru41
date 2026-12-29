# zhihuishu-sidecar

智慧树 sidecar 的纯 Rust 实现（无 Python / Node / Docker 运行时）。

它取代了旧的 `sidecar/zhihuishu-sidecar/scripts/*.py`：

| 旧 Python | 新子命令 |
|---|---|
| `serve.py` | `zhihuishu-sidecar serve` |
| `collector.py` + `course_state.py` | `zhihuishu-sidecar collect` |
| `plan_targets.py` + `brush_log.py` + `no_video_courses.py` + `polymas_state.py` | `zhihuishu-sidecar plan-targets` |
| `deploy/zhihuishu-login.sh` | `zhihuishu-sidecar login` |

## 子命令

```bash
# 常驻 HTTP：GET /health /status，POST /brush /targets/refresh
zhihuishu-sidecar serve --host 127.0.0.1 --port 9100 \
  --data-dir ~/Projects/zhihuishu-sidecar/data \
  --brush-bin ~/Projects/zhihuishu-sidecar/scripts/ru41-zhs-brush

# 单轮作业采集（写 report.json；连接 ru41-browserd 的 headed CDP）
RU41_BROWSER_CDP_URL=ws://127.0.0.1:3001/chromium?headed=1 \
zhihuishu-sidecar collect --out .../data/report.json \
  --cookies .../data/cookies.json --data-dir .../data

# 生成刷课目标（读 data/report.json，写 config.ini [course-url] + data/targets.json）
zhihuishu-sidecar plan-targets

# 登录态维护（先验活，失效才调用 zhs-sso-browser）
zhihuishu-sidecar login --data-dir .../data \
  --sso-browser-bin .../scripts/zhs-sso-browser
```

数据目录默认 `/app/data`，可用 `SIDECAR_DATA` / `--data-dir` 覆盖。时间戳口径与旧
Python 完全一致：`report.json` / `targets.json` 用北京时间，`brush_log.json` 用 UTC naive 串。

## 测试

```bash
cd crates/zhihuishu-sidecar
cargo test
```

单测覆盖旧 Python 自测的等价断言：刷课目标规划（含 config.ini 注释保留、去重、幂等）、
报告字段白名单与课程状态解析、无视频课程记忆 TTL、polymas 资源解析、serve 的 due
判定与 `/status` 轮次视图、完成态三态、时间归一化、全局待办合并。

## 已知限制（暂不泛化）

- `collect` 仍按**页面文案 / 字段名**抓取（例如点击「我的学习」「我的任务」、wenda
  字段候选键 `homeworkTitle/...`、课程卡 DOM 选择器）。这类实现通用性不高，后续再考虑
  配置化 / 协议化；当前优先完成 Rust 化与去 Docker 迁移。
- 旧 Python 的 `signin_watch.py`（签到监测）只到端点侦察阶段、未写完，已删除；
  对应 timer 也一并移除。
- `collect` 复用 `ru41-browserd`（Chromium + Xvfb）作为浏览器运行时，浏览器本身不是
  Rust 实现；跨平台分发时（Windows/macOS/Android/iOS）需要平台 WebView/浏览器替代。
