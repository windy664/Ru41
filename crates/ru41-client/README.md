# ru41-client — 单进程静态客户端

「去 Docker 化」的运行形态实样：**一个普通可执行文件**，插件在编译期以
rlib 编进来（`plugins::register_static`，不经 `dlopen`），调度用
`runtime::engine::run`，数据落本地 SQLite。

- **没有** daemon 化、端口、PID 文件、`.so` 目录、Docker；
- **没有** HTTP / PostgreSQL（`ru41 = { default-features = false }`）；
- 平台自启/托盘/崩溃重启是外面那层监督的事，见 `deploy/units/`。

## 构建

```bash
cargo build --manifest-path crates/ru41-client/Cargo.toml --release
# 产物：crates/ru41-client/target/release/ru41-client
```

独立 Cargo 包（不在主 workspace），与宿主的 `.so` 构建互不影响。

## 用法

```bash
# 注册表：静态编入的插件（obsidian / jobs / events）+ 宿主内建
ru41-client --config ./ru41.toml --db ./state.db --list

# 跑一轮（cron / 自检）
ru41-client --config ./ru41.toml --db ./state.db --jobs obsidian,jobs --once

# 常驻（默认就是 --watch；Ctrl-C 优雅退出）
ru41-client --config ./ru41.toml --db ./state.db --jobs obsidian,jobs

# 调度账本：上次跑没跑、成功没有、下次什么时候跑
ru41-client --config ./ru41.toml --db ./state.db --status
```

加插件 = `Cargo.toml` 加一条 rlib 依赖 + `src/main.rs` 的 `PLUGINS` 加一行；
**不需要**插件目录、ABI 握手、`.so` 热更。

## 端到端冒烟

```bash
crates/ru41-client/smoke.sh
```

它在临时目录里造「本地 bare 仓库 + vault 工作副本」，用静态编入的
`obsidian`（本地 git 同步）与 `jobs`（真实抓取职位表）各跑一轮，断言：

- 注册表里有 3 个静态插件，目录里**没有任何 `.so`**；
- 两个 job 都返回 `ok`，账本落库；
- vault 里出现 `岗位总览.md`，并自动提交 `[ru41] 岗位总览` 推到远端。

`RU41_CLIENT_SMOKE_JOBS=obsidian` 可跳过需要联网的 `jobs`。

## 已知边界（下一步）

- 只编入 3 个「纯 HTTP / 本地 git」插件；依赖 Node/Python/ffmpeg 的插件
  （lecture / youtube / course-brush 等）还没静态化，属于 M3。
- 配置默认路径仍是容器习惯（`/etc/ru41`、`/data`），桌面要换 `dirs` + `keyring`（M1）。
- 移动端目标（iOS/Android）还没接：本 crate 已证明「无 dlopen + 单进程」可行，
  差平台打包与后台调度（S0 剩余 / S3）。
