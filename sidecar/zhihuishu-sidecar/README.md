# zhihuishu-sidecar

智慧树水课视频挂机 sidecar：Autovisor/自研脚本的 Playwright 逻辑，浏览器由 Ru41 的 Rust
`ru41-browserd`（headed 实例）提供（2026-12-26 起不再自己起 Chromium/Xvfb）。

- 调研与决策：`../../docs/zhihuishu-recon.md`
- 部署约定：Ru41 `../../deploy/README.md` §5 —— 重依赖（浏览器/Python）独立 sidecar 镜像，与 Ru41 零网络耦合
- 上游：https://github.com/CXRunfree/Autovisor （pinned `5c71562`，2026-10-18）
- **刷课（2026-12-27）**：`serve.py /brush` 调用 `scripts/ru41-zhs-brush`
  （纯 Rust 协议，无 Playwright/浏览器）；`targets.json` 仍由 `plan_targets.py` 生成。
  Python 的 `brush_courses.py` / `brush_polymas.py` / `brush_aismart*.py` 已于
  2026-12-27 删除（git 历史可找回）；只有 `brush_ahk.py`（在线好课）仍保留。
- 浏览器：**2026-12-26 起不再由 sidecar 自己 launch**。sidecar 的 Playwright 通过
  `RU41_BROWSER_CDP_URL=ws://ru41-browser:3000/chromium?headed=1` 连接 Ru41 的
  Rust `ru41-browserd` headed 实例；容器内没有 chromium/Xvfb 进程。入口统一走
  `scripts/ru41_run.py`（把 Autovisor 的 `create_browser_session` 替换成
  `connect_over_cdp`，每次独立 context、关闭只关 context）。
- 历史：镜像内 Chromium 仍存在（编译/兜底用），但正常路径不再启动它。

## 登录态不归 sidecar（2026-12-12）

账号密码、算术验证码、联奕 CAS 票据、智慧树回跳已经全部搬到 Rust：
`plugins/zhihuishu/src/sso.rs` + `src/adapters/cas_login.rs`，由 Ru41 的 `zhihuishu-login`
job（默认每 30 分钟）验活并**写回** `data/cookies.json`。

冷启动（网页会话整体过期）由 `sso-browser/`（纯 Rust + CDP）承担，`deploy/zhihuishu-login.sh`
每 30 分钟先验活、失效才拉起浏览器；协议见 `docs/zhihuishu-sso.md` §7。

sidecar 里**没有 Python 登录代码**了：`polymas_sso_login.py`、`refresh_polymas_session.py`、
`polymas_keepalive.py`、`deploy/captcha_bridge.py` 及其 systemd 单元全部删除。
采集/刷课/签到三个脚本只做「读 cookies → 验活 → 没效就如实报未登录」，
失效时等 Ru41 下一轮续期（或手动 `ru41 zhihuishu login`）。

⚠️ 因此 `data/` 目录必须对 Ru41 侧容器**可写**（原来只挂了只读），否则 Rust 换出来的
cookie 落不了盘。协议、坑与复现步骤见 `docs/zhihuishu-sso.md`。

## 使用

```bash
# 0. 填 config.ini：username / password / URL1…（zhihuishu.com 网页版进课程后复制地址栏）
# 1. 构建
docker compose build
# 2. 手动跑一次，看日志验证
docker compose run --rm zhihuishu
# 3. 装定时器（每晚 19:00 刷课，跑完即退）
cp deploy/zhihuishu-watch.{service,timer} ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now zhihuishu-watch.timer
systemctl --user start zhihuishu-watch.service   # 立即试跑一轮
journalctl --user -u zhihuishu-watch -f
```

**镜像由 CI 出**（`.github/workflows/sidecar-image.yml`）：上游 Autovisor 按钉死的 sha 拉取、
套 `patches/` 再构建，推 `ghcr.io/windy664/zhihuishu-sidecar`。生产机只需 `docker pull`。
本地构建需要先把上游源码放进 build context：`git clone <上游> Autovisor && git -C Autovisor checkout --detach 5c71562`。

**三个单元共用 `data/`（cookies 在里面），必须错开**：