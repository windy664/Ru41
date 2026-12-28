# ru41-client — 单进程静态客户端

「去 Docker 化」的运行形态实样：**一个普通可执行文件**，插件在编译期以
rlib 编进来（`plugins::register_static`，不经 `dlopen`），调度用
`runtime::engine::run`，数据落本地 SQLite。

- **没有** daemon 化、端口、PID 文件、`.so` 目录、Docker；
- **没有** HTTP / PostgreSQL（`ru41 = { default-features = false }`）；
- **不默认** `/etc/ru41`、`/data`、环境变量凭据（M1 已落地）：
  - 配置/数据走平台目录（`dirs`：XDG / Application Support / AppData）；
  - 凭据走 OS 凭据库（Keychain / Credential Manager / Secret Service /
    内核 keyutils），环境变量保留为显式覆盖与容器兼容；
- 平台自启/托盘/崩溃重启是外面那层监督的事，见 `deploy/units/`。

## 构建

```bash
cargo build --manifest-path crates/ru41-client/Cargo.toml --release
# 产物：crates/ru41-client/target/release/ru41-client
```

独立 Cargo 包（不在主 workspace），与宿主的 `.so` 构建互不影响。

## 路径（平台目录，不是容器路径）

| 用途 | 顺序 |
|---|---|
| 主配置 | `--config` → `$RU41_CONFIG` → `$RU41_HOME/ru41.toml` → `<config_dir>/ru41/ru41.toml` → `<config_dir>/ru41/config.toml` → `./ru41.toml` |
| 插件配置 | `$RU41_HOME/plugins.d` → `<主配置所在目录>/plugins.d` → `<config_dir>/ru41/plugins.d` |
| 数据/数据库 | `$RU41_HOME/data` → `<data_dir>/ru41`（`state.db`） |

`<config_dir>` / `<data_dir>` 来自 `dirs`：Linux 是 `$XDG_CONFIG_HOME` /
`$XDG_DATA_HOME`，macOS 是 `~/Library/Application Support`，Windows 是
`%APPDATA%` / `%LOCALAPPDATA%`。用 `--print-paths` 看解析结果。

## 凭据（OS 凭据库优先）

名字就是**环境变量名**（插件内部读 `std::env::var`，无需改代码）：

```bash
printf '%s' "$PASSWORD" | ru41-client credentials set RU41_ECARD_PASSWORD
ru41-client credentials check RU41_ECARD_PASSWORD     # 只报来源，不打印明文
ru41-client credentials status                        # 当前后端
ru41-client credentials delete RU41_ECARD_PASSWORD

# 启动时从凭据库注入环境（环境变量已设置则不覆盖）
ru41-client --credential RU41_ECARD_PASSWORD --jobs ecard
```

后端选择：Linux 桌面用 Secret Service（没有 D-Bus 会话则回退内核 keyutils），
macOS 用 Keychain，Windows 用 Credential Manager。值只从 stdin 读，不进 argv。

## 用法

```bash
ru41-client --list
ru41-client --jobs obsidian,jobs,papers --once     # 一轮（cron / 自检）
ru41-client --jobs obsidian,jobs,papers            # 常驻，Ctrl-C 优雅退出
ru41-client --status                               # 账本：上次/下次/成败
```

已静态编入：`obsidian`、`jobs`、`events`、`papers`、`rss`。
加插件 = `Cargo.toml` 加一条 rlib 依赖 + `src/main.rs` 的 `PLUGINS` 加一行；
**不需要**插件目录、ABI 握手、`.so` 热更。

## 端到端冒烟

```bash
crates/ru41-client/smoke.sh
```

它在一个**空 HOME + 空 XDG** 的临时目录里：

1. 只把配置写进 `<config_dir>/ru41/ru41.toml`，不传 `--config`；
2. 把凭据只写进 OS 凭据库，环境变量全程 unset，`credentials check` 断言
   `source = keyring`；
3. 用 `--credential` 注入后跑 `obsidian` / `jobs` / `papers` 三个真实 job；
4. 断言：注册表里 5 个插件、没有 `.so`、数据库落在平台数据目录、
   vault 出现 `岗位总览.md` 并自提交 `[ru41] 岗位总览`。

`RU41_CLIENT_SMOKE_JOBS=obsidian` 可跳过需要联网的 job。

## 已知边界（下一步）

- 只编入 5 个「纯 HTTP / 本地 git」插件；依赖 Node/Python/ffmpeg 的插件
  （lecture / youtube / course-brush 等）还没静态化，属于 M3。
- 移动端目标（iOS/Android）还没接：本 crate 已证明「无 dlopen + 单进程 +
  平台路径 + 凭据库」可行，差平台打包与后台调度（S0 剩余 / S3）。
