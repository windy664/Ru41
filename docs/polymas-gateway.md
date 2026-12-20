# 课程 AI 网关（polymas）接入

`polymas-openai` 是一个独立的 OpenAI 兼容网关（`/v1/chat/completions`、
`/v1/models`，支持 `tools` → 标准 `tool_calls`）。Ru41 以**源码依赖 + 独立进程**
的方式接入它：

```
polymas 仓库                    Ru41 仓库
  lib: polymas::serve::main  ←── src/bin/ru41-gateway.rs（三行薄壳）
  bin: polymas               ←── 独立部署/开发用
                                      ↑
                         --features gateway 时才编译
```

## 为什么不是把代码拷进来，也不是塞进 worker

- 信封（tag 协议）修复会持续发生：复制代码必然两边漂移；
- 网关要长期在线、单独重启、单独看日志，和 worker 生命周期解耦；
- polymas 保持独立可运行，Ru41 只是多编一个壳，调用同一个 `serve::main`。

## 构建

```bash
# 主二进制：不拉 polymas（插件热更构建时间不变）
cargo build --release --bin ru41

# 网关薄壳：只有这个目标会编 polymas
cargo build --release --bin ru41-gateway --features gateway
```

发布包与 Docker 镜像都带 `ru41-gateway`（`/usr/local/bin/ru41-gateway`）。

**Windows 不提供 `ru41-gateway`**：polymas 依赖 Unix 的本地时间
（`libc::localtime_r` / `tm_gmtoff`）与 SSH 语义，Windows 的 CLI 产物只含
`ru41` 本体；不要在 Windows 上构建 `--features gateway`。

## 运行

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

## 配置到 agent

```toml
[agent.pi.providers.polymas]
base_url = "http://127.0.0.1:8402/v1"
api = "openai-completions"
api_key_env = "POLYMAS_GATEWAY_KEY"

# 主模型
provider = "polymas"
model = "polymas"

# 或只当 fallback
# fallback_models = ["polymas/polymas"]
```

密钥只写环境变量名；真值进 Ru41 进程环境（容器里用
`deploy/roll-set-env.sh` 补 `POLYMAS_GATEWAY_KEY`）。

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
