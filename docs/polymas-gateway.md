# 课程 AI 网关（polymas）接入

`polymas-openai` 是一个 OpenAI 兼容网关（`/v1/chat/completions`、
`/v1/models`，支持 `tools` → 标准 `tool_calls`）。Ru41 直接**复用它的源码**
（普通库依赖，不再只作为可选的打包依赖）：

```
polymas 仓库（git branch refactor2/rs）
  lib: upstream / envelope / server / openai / serve::start ...
        ↑
Ru41:  - 智慧树群聊（adapters::zhihuishu，读 cookie + 上游协议）
       - 进程内嵌入网关（默认）：src/gateway_process.rs 调 polymas::serve::start
       - 独立薄壳：ru41-gateway（src/bin/ru41-gateway.rs），兼容旧部署
       - ru41 serve 可把 /v1/* 反代到同一个内嵌网关
```

**2026-12-27 起是自动接入**：`[gateway].enable = true` 后，Ru41 在
`serve` 与 `worker` 进程内直接起网关，并自动把网关注册成 Pi 供应方
（网关 `/v1/models` 返回的**全部模型**，当前生产 134 个，如
`polymas/deepseek-v4.1-flash`、`polymas/kg-kimi`）。不再要求手写
`[agent.pi.providers.polymas]`。`worker` 内嵌尤其重要：Pi 真正在 worker
里跑，指向 serve 容器的 `127.0.0.1` 是连不上的。

- `src/envelope/` 是工具调用信封的唯一入口；这里只依赖上游最新代码
  （`cargo update -p polymas` / `deploy/bump-polymas.sh`），**不要复制一份**；
- `--features gateway` 仍保留用于构建 `ru41-gateway` 薄壳；
  polymas 本身已改为常驻库依赖（智慧树聊天也要用）。

## 为什么不是把代码拷进来，也不是塞进 worker

- 信封（tag 协议）修复会持续发生：复制代码必然两边漂移；
- 网关要长期在线、单独重启、单独看日志，和 worker 生命周期解耦；
- polymas 保持独立可运行，Ru41 只是多编一个壳，调用同一个 `serve::main`。

## 构建

```bash
# 主二进制（现在也会编译 polymas，因为智慧树聊天复用其 upstream 代码）
cargo build --release --bin ru41

# 网关薄壳（CI/发布包仍按这个目标构建）
cargo build --release --bin ru41-gateway --features gateway
```

发布包与 Docker 镜像都带 `ru41-gateway`（`/usr/local/bin/ru41-gateway`）。
polymas 自 2026-12-20 起三平台兼容（平台差异收口在 `src/sys`），Windows 的
CLI 产物同样包含 `ru41-gateway.exe`。

## 嵌入 `ru41 serve` 的 `/v1`（推荐）

配置：

```toml
[gateway]
enable = true
listen = "127.0.0.1:18402"      # 只绑本机，不对外
api_key_env = "POLYMAS_GATEWAY_KEY"
```

`ru41 serve` / `ru41 worker` 启动时会在**本进程内**起网关（`polymas::serve::start`，
无需外部二进制），serve 还把 **同一个端口**上的 `/v1/*` 反代过去。显式配了
`[gateway].bin` 时才回退到子进程模式：

```bash
curl -H "Authorization: Bearer $RU41_API_TOKEN" \
  http://127.0.0.1:4141/v1/models
```

- 外部只需要 Ru41 的 Bearer token；网关自己的 `POLYMAS_API_KEY` 由代理注入；
- SSE 流式响应按字节流转发，不整包缓冲；
- **Pi 不再需要手写供应方**：`[gateway].enable = true` 会自动拉取
  `/v1/models`，把**全部模型**注册为 `polymas/<模型 id>`（base_url 由
  `listen` 推导，apiKey 环境变量同 `api_key_env`）。默认只在
  `[agent.pi]` 完全没配模型时用 `polymas/polymas` 当主模型；显式主模型
  不会被覆盖，所有网关模型都作为任务级可选模型出现在 `/backends`
  的 `models` 里。要强制/追加：

```toml
[gateway]
pi_primary = true    # 强制当主模型
# 或
pi_fallback = true   # 追加到 fallback_models；主模型 429 时切过去
```

跨容器/远程网关（例如 worker 要用 serve 容器里的网关）用 `pi_base_url`
显式覆盖：

```toml
[gateway]
pi_base_url = "http://ru41-api:4141/v1"
```

## 独立运行

```bash
# 最小起法（默认不监听；8402 需要 ALLOW_PROD_PORT）
POLYMAS_RUST_HTTP=1 \
POLYMAS_ADDR=127.0.0.1:8402 \
POLYMAS_ALLOW_PROD_PORT=1 \
POLYMAS_API_KEY='<随机串>' \
ru41-gateway

curl -s -H "Authorization: Bearer $POLYMAS_API_KEY" \
  http://127.0.0.1:8402/v1/models
```

独立使用 polymas 时同样可以 `cargo build --bin polymas`，那个二进制与
`ru41-gateway` 共用同一份实现，行为一致（`--version` / `--help` / `log`）。

## 配置到 agent（自动接入）

```toml
[gateway]
enable = true
api_key_env = "POLYMAS_GATEWAY_KEY"
# 默认：供应方 polymas / 模型 polymas 自动注册
# 默认：只有 [agent.pi] 完全没配 provider/model 时才自动当主模型
# pi_primary = true   # 强制当主模型
# pi_fallback = true  # 追加到 fallback_models
```

密钥只写环境变量名；真值进 Ru41 进程环境（容器里用
`deploy/roll-set-env.sh` 补 `POLYMAS_GATEWAY_KEY`）。网关没设 key 时
`POLYMAS_API_KEY` 为空、鉴权放行，自动注册也不会给 Pi 写 apiKey。

手动配置仍然兼容（显式 `[agent.pi.providers.polymas]` 永远优先，自动注册
不会覆盖同名供应方）：

```toml
[agent.pi.providers.polymas]
base_url = "http://127.0.0.1:8402/v1"
api = "openai-completions"
api_key_env = "POLYMAS_GATEWAY_KEY"

provider = "polymas"
model = "polymas"
# fallback_models = ["polymas/polymas"]
```

## 跟进上游修复（信封）

git 依赖的 revision 钉在 `Cargo.lock`，`--locked` 构建不会自动去拉分支头。
要吃到 polymas 的最新修复：

```bash
deploy/bump-polymas.sh
```

脚本做三件事：`cargo update -p polymas` → 用 `--locked` 编一次薄壳 →
跑 `--version` 冒烟。之后正常提交 `Cargo.lock` 即可。

- 正式 release：保持 lock 里的 revision，产物可复现；
- 开发/预发：随时 bump；
- CI 有一个**非阻塞**的 `gateway` job：polymas 分支坏掉时只它红，
  不连累 Ru41 核心的 fmt/clippy/test 与镜像。

## 凭证与 cookie（后续）

polymas 读 sidecar 的 `cookies.json`（Playwright storage_state），Ru41 的
`zhihuishu-login` job 已经在写同一份文件。当前两边只是**文件契约**复用；
把 CAS/SSO 抽成公共 crate 的计划见后续 `campus-auth`（不影响本接入）。

## Docker

镜像里已带 `ru41-gateway`。容器访问宿主机网关时用
`http://172.17.0.1:8402/v1`（网关只绑 docker0/127.0.0.1，不对外网开放），
或给容器加 `host.docker.internal:host-gateway`。

## 排障

```bash
ru41-gateway --version          # 确认薄壳能起
POLYMAS_RUST_HTTP=1 ru41-gateway # 看启动日志（监听地址/workers/凭证来源）
ru41-gateway log                # 网关自己的日志查看器
```
