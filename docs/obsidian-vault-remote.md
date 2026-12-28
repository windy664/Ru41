# Obsidian-Vault 的 Git 远端

> 2026-11-30 定的现状。Vault（个人笔记库）的远端是 **gitcode**，
> 传输通道走 **SSH**（公钥永不过期）。

## 一、远端与拓扑

```
本机 Obsidian ──git-sync 插件──▶ 远端   (SSH，主通道)
                      └─fallback─▶ 远端   (HTTPS + 访问令牌，降级通道)

223 上 6 个容器 ──git push origin──▶ 远端   (SSH)
   ru41-obsidian / ru41-blog / ru41-jobs
   ru41-events / ru41-competitions / ru41-campusrun
```

- 223 上 vault 仓库只有**一个**远端 `origin` = `git@gitcode.com:Mackon/Obsidian-Vault.git`。
  宿主机与容器共享同一个 `/vault/.git/config`，所以那六个容器一并跟着切，
  **`ru41.toml` 一行都不用改**。
- 本机 vault 同样只有 `origin` 一个远端，插件配置里 `remote = "origin"`。
- 降级通道（`fallbackRemote`）指向**同一个远端的 HTTPS 地址**：
  同平台、不同通道，比跨平台兜底更合理（跨平台那个已经不用了）。

## 二、为什么走 SSH 而不是 HTTPS 令牌

访问令牌的到期时间**平台强制钳在 1 年**：表单里填 `2099-12-31`，
提交后服务端会改回「一年后」；而且没有第二种令牌页。
⇒ 只能每年手工换一次凭证（还得过浏览器登录态）。

SSH 公钥则明确「永不过期」⇒ 走 SSH。

⚠️ 代价：容器镜像原本**没有 ssh 客户端**（`node:22-trixie-slim` 基础镜像未装），
容器内 git 只能走 HTTPS。已在 `deploy/Dockerfile.patch` 的 apt 清单补了
`openssh-client`（走 `build-fast.sh` 快速路径，不触发全量镜像构建），
`build-fast.sh` 的工具校验同步加了 `ssh`，缺包直接构建失败。

## 三、容器怎么拿到 SSH key

`deploy/roll.sh` 给**挂了 `/vault` 的容器**加一条只读挂载：

```
$HOME/ru41-node-ssh  →  /home/node/.ssh:ro
```

宿主目录内容：私钥 + `ssh config`（指定 IdentityFile）+ `known_hosts`。
只给挂 vault 的容器（这六个都会读写并推送 vault），其余 22 个容器不挂。

⚠️ 私钥名必须与 `ssh config` 里的 `IdentityFile` 一致 —— ssh 默认只找
`id_rsa`/`id_ecdsa`/`id_ed25519`，非默认名会直接 `Permission denied (publickey)`。
改名要同步三处：宿主机 `~/.ssh/`、挂载目录 `~/ru41-node-ssh/`、
以及两处的 `ssh config`。

## 四、⚠️ 换远端前，先把本地未推送的提交推出去

**换 origin 之前，必须先把本地未推送的提交推到新远端。**

obsidian 模块的 sync 流程是「commit → push 待合并分支 → fetch 远端 master →
**reset --hard 到远端 master**」（master 是唯一权威）。踩过一次：

1. 切换 origin（此时新远端的 master 还停在旧提交）
2. 这期间 jobs/events 容器已产生 2 个提交，它们推到了**旧**远端
3. obsidian 容器下一轮：fetch 新远端/master → `reset --hard`
   → **本地两个提交被丢弃**

内容当时没真丢（旧远端还留着），但更麻烦的是**不会自愈**：
各 vault 插件靠「已处理游标」判定要不要重写文件，游标没被 reset ⇒
events 容器再跑也认为「数据已处理」⇒ 那个文件永久停在旧版
（实测 `{"action":"unchanged","rows":14}` 而文件仍是旧的）。

修法：停掉相关容器 → 对齐到含最新内容的提交 → 强推新远端 → 起回容器。
做完 `git diff <旧远端> <新远端>` 为空、两边 HEAD 一致才算完。

## 五、端到端验证过什么

- 本机：git-sync 在临时克隆里真推 `ru41/local` 到远端（`outcome: pending`），
  测完删远端分支。
- 降级通道：主远端故意指向不存在的远端 ⇒ push 走 fallback（HTTPS+令牌）⇒
  远端上出现 `ru41/local` ⇒ fallback 生效。
- 223：jobs 容器跑真实轮询 ⇒ 产生提交 ⇒ **远端 HEAD 跟着前进**。
- 对照实验：`obsidian poll` 报的 `prompt must contain 1..65536 bytes`，
  用换远端**之前**的旧镜像（`ru41:prev`）跑**同样报错** ⇒ 既有问题，与迁移无关。

## gix 只读/历史子集（实验）

`RU41_VAULT_BACKEND=gix` 时 Vault 客户端换成 `adapters::vault_gix::GixVault`：
只读/历史（HEAD、提交标题、tree diff、ls-tree、`git show` 等价、祖先判断）
与本地提交（`commit_all`：.gitignore 感知遍历 + blob/tree + 重建 index）走 gix；
写文件、fetch/push/rebase/merge 仍委托 `GitVault`（git CLI）。
默认仍是 CLI 实现。对照测试：`tests/vault_gix.rs`。
