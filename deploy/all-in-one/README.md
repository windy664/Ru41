# 单容器全栈部署（宿主机只留一层容器）

目标形态（2026-12-30 起）：

```
宿主机
└── docker: ru41-all        ← 唯一一层容器（整个端）
    ├── ru41 serve          API + 后台 worker + 终态通知 + QQ 网关
    ├── ru41 engine         24 个 job 的单进程引擎
    ├── ru41 telegram       通知进程
    ├── ru41 schedule run notes / course-brush / zhihuishu-login
    ├── ru41 library run
    ├── ru41-browserd       共享浏览器（chromium + Xvfb，headed CDP）
    ├── ru41-sidecar        智慧树 sidecar（:9100）
    └── uvicorn ASR         本地 paraformer（:50001）
```

容器内部**不再嵌套 docker**，仍然是去容器化的单进程引擎；这一层容器只是
部署边界与跨平台测试载体：换 `BASE` 镜像（Linux → Android 用户态 → Windows
用户态的同源镜像），entrypoint 与二进制不动。

## 为什么这样比「宿主 systemd」好测

- 依赖（chromium/Xvfb/ASR/ffmpeg）随镜像走，换机器不用重装；
- 跨平台验证只需换基础镜像，不用在每台机器上复刻 systemd unit；
- 回滚 = 停容器 + 恢复 systemd unit，二者共用 `/data/state.db`，原子认领保证
  不会双跑。

## 构建与启动

官方镜像**本身就是单容器全栈镜像**（伴生进程已并进根 `Dockerfile`），不用再
二次构建：

```bash
cd ~/ru41-all
RU41_IMAGE=ghcr.io/windy664/ru41:<40位SHA> \
  docker compose up -d
```

首次启动：拉官方镜像（含 ru41 + 27 插件 + 技能 + browserd + sidecar + ASR +
chromium/Xvfb），按 `/etc/ru41/all.env` 起 10 个进程。

## 环境变量

`/etc/ru41/all.env` 是 engine.env、serve.env、browser.env、sidecar.env 的并集，
外加：

```ini
HOME=/home/windy2
TZ=Asia/Shanghai
RU41_ZHS_DATA_DIR=/home/windy2/Projects/zhihuishu-sidecar/data
RU41_ASR_DIR=/opt/asr
RU41_ALL_SERVICES=serve,engine,telegram,notes,course-brush,library,zhihuishu-login,browser,sidecar,asr
# 调试时可只起一部分，例如：
# RU41_ALL_SERVICES=serve,engine
```

## 从 systemd 迁到容器（含回滚）

```bash
# 迁入
systemctl --user disable --now \
  ru41-serve ru41-engine ru41-telegram ru41-chaoxing-notes \
  ru41-course-brush ru41-library ru41-zhihuishu-login \
  ru41-browser ru41-sidecar ru41-asr
docker compose -f deploy/all-in-one/compose.yaml up -d --build

# 验证
docker logs -f ru41-all-1 | grep '\[all\]'
curl -s -H "Authorization: Bearer $RU41_API_TOKEN" http://127.0.0.1:4141/api/v1/messages/platforms

# 回滚
docker compose -f deploy/all-in-one/compose.yaml down
systemctl --user enable --now <上面那一串 unit>
```

## CI 测试（GitHub Actions）

`ci.yml` 的 `all-in-one / linux` job（`needs: [image]`）会在 GitHub runner 上：

1. 以本次 commit 的官方镜像（`ghcr.io/windy664/ru41:<sha>`）为基础构建 `ru41-all:ci`；
2. 检查镜像内容（`ru41` / `browserd` / `sidecar` / `zhs-brush` / `chromium` / `Xvfb` /
   `ffmpeg` / ASR venv 依赖）；
3. 用 `ru41.example.toml` 加载插件（`schedule list`）；
4. 真起 `serve`（`RU41_ALL_QQ=0`）并请求 `/api/v1/tasks` 断言 200；
5. 真起 `browserd` 并请求 `/health` 断言 200。

跨平台用户态镜像**不在**这里跑：Windows 容器只能运行在 Windows 宿主，Android
容器需要专门的用户态基础镜像。

## 注意

- **不要同时跑容器和 systemd unit**：两个 serve 会抢 QQ 网关，两个 engine 会
  互相抢 job（原子认领保证不重复执行，但账本与日志会乱）。
- 浏览器/sidecar/ASR 都用 `127.0.0.1`：容器走 `network_mode: host`，地址与
  宿主 systemd 时代完全一致，配置不用改。
- Windows 容器只能在 Windows 宿主上跑，Android 容器（如 redroid）没有 systemd，
  所以入口必须是普通 shell 脚本而不是 systemd —— 这也是本方案把监督放在
  entrypoint 里的原因。
