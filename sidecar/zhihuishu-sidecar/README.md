# zhihuishu-sidecar

智慧树 sidecar 已全面 Rust 化：实现位于 **`crates/zhihuishu-sidecar/`**（纯 Rust HTTP +
CDP 采集 + 目标规划 + 登录态维护），运行时不再需要 Python / Playwright / Docker。

- Rust 实现与命令：`../../crates/zhihuishu-sidecar/README.md`
- 登录冷启动浏览器兜底：`sso-browser/`（纯 Rust + CDP，`zhs-sso-browser`）
- 共享浏览器：Ru41 `ru41-browserd` 的 headed 实例
  （`RU41_BROWSER_CDP_URL=ws://127.0.0.1:3001/chromium?headed=1`）
- 登录凭据与 cookie：`data/cookies.json` 由 Ru41 的 Rust `zhihuishu-login` job /
  `zhihuishu-sidecar login` 写回；采集器只读验活，不自行登录。
- `config.ini` 只保留 `[course-url]` 等上游兼容字段；`plan-targets` 会保留注释与其他段。

## 构建部署

```bash
# 1. 编译静态二进制（Linux musl）
cd crates/zhihuishu-sidecar
docker run --rm -v "$PWD/../..:/repo" -w /repo/crates/zhihuishu-sidecar rust:1.98-trixie bash -c '
  apt-get update -qq && apt-get install -y -qq musl-tools &&
  rustup target add x86_64-unknown-linux-musl &&
  cargo build --release --target x86_64-unknown-linux-musl'
# 产物: target/x86_64-unknown-linux-musl/release/zhihuishu-sidecar

# 2. 放到 sidecar 目录 scripts/（与 ru41-zhs-brush / ru41-ahk-brush / zhs-sso-browser 同目录）
#    并安装 deploy/*.service + *.timer 到 ~/.config/systemd/user/

# 3. 登录态维护（可选；Ru41 插件也有 zhihuishu-login job）
systemctl --user enable --now zhihuishu-collector.timer zhihuishu-targets.timer \
  zhihuishu-brush.timer zhihuishu-ahk-brush.timer zhihuishu-login.timer
```

浏览器运行时仍需要 `ru41-browserd` + Chromium + Xvfb（Linux 无头宿主）；这是平台依赖，
不是 Python 逻辑。`scripts/`、`data/`、`config.ini` 都是运行时/私密文件，不进 git。

## 历史与清理

2026-12-28 完成 Rust 化后删除了 `scripts/*.py`（collector / serve / plan_targets /
brush_log / course_state / no_video_courses / polymas_state / signin_watch / 旧
brush_ahk 与全部 probe/dump 排查脚本）、`Dockerfile`、`compose.yaml`、Autovisor 补丁、
`zhihuishu-signin-watch.*` 与旧的 `zhihuishu-watch.*`。历史版本可在 git 中找到。
