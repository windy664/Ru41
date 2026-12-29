# 部署: 智慧树作业提醒闭环（宿主机 Rust 版）

2026-12-28 起 sidecar 全 Rust 化 + 去 Docker：

```
[zhihuishu-targets.timer] 18:45  zhihuishu-sidecar plan-targets
        │ 读 data/report.json → 写 config.ini [course-url] + data/targets.json
[zhihuishu-brush.timer]   19:00  ru41-zhs-brush brush-targets（纯 Rust 协议）
[zhihuishu-collector.timer] 23:30/04:30  zhihuishu-sidecar collect（CDP 只读采集）
        │ 写 data/report.json
        ▼
[Ru41] zhihuishu poll / schedule run zhihuishu → [notify] 出口提醒
```

常驻 HTTP（`/status` `/brush` `/targets/refresh`）由 `ru41-sidecar.service`
（`zhihuishu-sidecar serve`）提供；浏览器统一用 `ru41-browserd` 的 headed CDP。

## 安装

```bash
# 1. 构建并安装二进制（见 ../../../crates/zhihuishu-sidecar/README.md）
#    放到 ~/Projects/zhihuishu-sidecar/scripts/：
#      zhihuishu-sidecar, ru41-zhs-brush, ru41-ahk-brush, zhs-sso-browser

# 2. 目录与数据权限（宿主服务以当前用户运行，不要残留 root 属主文件）
mkdir -p ~/Projects/zhihuishu-sidecar/{data,scripts}
chown -R "$(id -u):$(id -g)" ~/Projects/zhihuishu-sidecar/data
cp config.ini.example config.ini   # 按需填写；账号密码登录已由 Ru41 Rust SSO 接管

# 3. 安装用户级 systemd 单元
cp deploy/*.service deploy/*.timer ~/.config/systemd/user/
cp deploy/ru41-sidecar-serve.service ~/.config/systemd/user/ru41-sidecar.service
# get-cas-tgt.sh 留在 deploy/ 目录（systemd unit 引用的是 deploy/get-cas-tgt.sh）
systemctl --user daemon-reload
systemctl --user enable --now zhihuishu-collector.timer zhihuishu-targets.timer \
  zhihuishu-brush.timer zhihuishu-ahk-brush.timer zhihuishu-login.timer
```

- `zhihuishu-login.timer`（每 30 分钟）调用 `zhihuishu-sidecar login`，先离线验活，
  失效才拉起 `zhs-sso-browser`（连接 `ws://127.0.0.1:3001/chromium?headed=1`）。
- Ru41 主进程侧另有 `zhihuishu-login` job（纯 HTTP 续期），两者共用 `data/cookies.json`。
- 旧的 `zhihuishu-signin-watch.*`（签到监测只到侦察阶段）与 `zhihuishu-watch.*`
  （Autovisor 旧刷课）已删除。

## 采集端数据契约

`data/report.json` 契约见 `../../../docs/sources-zhihuishu.md`。扫描失败时保留既有
report；详情附件落 `data/attachments/{task_id}/`；`wenda_raw.jsonl` 留原始条目校准。

## 红线

- 只读采集；考试式任务只采元数据，不自动作答；签到监测功能未实现（不代签）。
- `data/cookies.json`、`config.ini`、`data/cas_creds.json` 均为私密文件，不进 git。
