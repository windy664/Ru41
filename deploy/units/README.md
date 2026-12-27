# 平台监督层（示例；正式用法是 `ru41 service install`）

> 2026-12-28 起仓库自带安装命令：
> ```bash
> ru41 service install --config … --db …
> ru41 service status
> ru41 service uninstall
> ```
> 它写的就是下面的文件/命令（Linux systemd user、macOS LaunchAgent、
> Windows 计划任务），`--dry-run` 可先看计划。下面的示例保留给手工部署参考。

引擎（`ru41 engine run`）是普通前台进程；这里只是**示例**，告诉你各平台怎么
让它开机自启、崩了重启。仓库不自动安装，生产部署链（compose / roll.sh）未接入。

## 剩余进程 → 宿主服务

| 进程 | 建议安装方式 |
|---|---|
| `engine`（23+ job） | `ru41 service install`（默认就是 engine run） |
| `serve`（API + worker + notify + qq） | `ru41 service install --name ru41-serve --args "serve --listen 127.0.0.1:4141 --qq" --workdir ~/.local/share/ru41`；密钥放 `EnvironmentFile=` |
| `browser`（chromium 隔离） | `ru41 service install --name ru41-browser --exe ~/ru41-mimo-smoke/browserd/ru41-browserd --workdir ~/ru41-mimo-smoke/browserd` |
| `chaoxing-notes`（学习通笔记同步） | `ru41 service install --name chaoxing-notes --args "schedule run notes"`，并在 unit 里设 `Environment=HOME=/data/notes-home CXNOTES_KEY_FILE=…` |
| `boss-crawler` | 独立 Python 镜像；保留容器或换宿主机 cron/timer |

`ru41 service install --args …` 是通用入口：显式参数会**替换**默认的
`engine run`；`--workdir` 写进 unit/plist 的 WorkingDirectory。

共同前提：

- `ru41` 在 `PATH` 里（或改成绝对路径）。
- 配置文件与数据库用 `--config` / `--db` 显式指定，别依赖当前目录。
- 首次启动前跑一次 `ru41 config check` 与 `ru41 engine list`。

## Linux（systemd user unit）

`~/.config/systemd/user/ru41-engine.service`：

```ini
[Unit]
Description=Ru41 engine (scheduled jobs)
After=network-online.target

[Service]
Type=simple
ExecStart=%h/.local/bin/ru41 engine run --config %h/.config/ru41/ru41.toml --db %h/.local/share/ru41/state.db
Restart=on-failure
RestartSec=10
# 引擎自己的单轮超时是 1800s；systemd 的停止宽限要大于在跑的一轮
TimeoutStopSec=60

[Install]
WantedBy=default.target
```

```bash
systemctl --user daemon-reload
systemctl --user enable --now ru41-engine
journalctl --user -u ru41-engine -f
```

免登录常驻：`loginctl enable-linger $USER`。

## macOS（launchd）

`~/Library/LaunchAgents/com.ru41.engine.plist`：

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.ru41.engine</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/local/bin/ru41</string>
    <string>engine</string><string>run</string>
    <string>--config</string><string>/Users/CHANGE_ME/.config/ru41/ru41.toml</string>
    <string>--db</string><string>/Users/CHANGE_ME/Library/Application Support/ru41/state.db</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key>
  <dict><key>SuccessfulExit</key><false/></dict>
  <key>StandardOutPath</key><string>/tmp/ru41-engine.log</string>
  <key>StandardErrorPath</key><string>/tmp/ru41-engine.err.log</string>
</dict>
</plist>
```

```bash
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.ru41.engine.plist
launchctl kickstart -k gui/$(id -u)/com.ru41.engine
```

## Windows

不常驻服务时用「计划任务」（登录时启动、失败重启）：

```powershell
$action  = New-ScheduledTaskAction -Execute "ru41.exe" `
  -Argument "engine run --config $env:APPDATA\ru41\ru41.toml --db $env:LOCALAPPDATA\ru41\state.db"
$trigger = New-ScheduledTaskTrigger -AtLogOn
$settings = New-ScheduledTaskSettingsSet -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1)
Register-ScheduledTask -TaskName "Ru41Engine" -Action $action -Trigger $trigger -Settings $settings
```

要「无人登录也跑」得做成服务（`sc.exe create` 或 NSSM），那是桌面版安装器的事，
不在本轮范围。

## 移动端（不常驻）

Android / iOS 不允许长驻后台进程：

- **iOS**：`BGAppRefreshTask` 机会式刷新 + **所有已知截止时间预排成本地通知**；
- **Android**：`WorkManager`（≥15min）+ `AlarmManager` 精确闹钟（用户授权）。

两者都只需要 `JobClock::due` 这个纯函数给出的 `next_due`，不需要搬运
`engine run` 循环本身。详见 `docs/cross-platform-client.md` §4.5。
