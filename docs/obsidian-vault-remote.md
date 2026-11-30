# Obsidian-Vault 的 Git 远端：gitcode 为主，gitee 停推

> 2026-11-30 迁移。Vault（个人笔记库）的主远端从 gitee 换成 **gitcode**。

## 一、为什么换

| | gitee | gitcode |
|---|---|---|
| 仓库容量 | 819MB 警告线 / 实测仓库已 **934.8MB** | **30.0 GB** |
| SSH 公钥有效期 | 永久 | **永久**（页面明确「永不过期」） |
| HTTPS 访问令牌 | 永久 | **硬上限 1 年**（见下） |

gitee 那 934.8MB 里约 **790MB 是历史重写留下的服务端垃圾**（本地两份克隆 gc 后只有 145～147MB）。
本地早就瘦过一轮身（`deploy/vault-slim-and-push.sh` 用 git-filter-repo 清了学生手册 PDF 与
Tsec-Hackathon 残留），但服务端垃圾回收不掉。

## 二、凭证：为什么走 SSH 而不是 HTTPS 令牌

gitcode 的访问令牌（经典）**到期时间平台强制钳在 1 年**：

```
表单里把到期日填成 2099-12-31  →  提交后被服务端改回 2027-11-30
```

`/setting/token`（非经典）路由直接 302 回首页，**没有第二种令牌**。
所以容器如果只能吃 HTTPS 令牌，就得每年手工换一次凭证（还得过浏览器登录态）。

SSH 公钥则明确「永不过期」⇒ 走 SSH。

⚠️ 代价：容器镜像原本**没有 ssh 客户端**（`node:22-trixie-slim` 基础镜像未装），
容器内 git 只能用 HTTPS。已在 `deploy/Dockerfile.patch` 的 apt 清单补了 `openssh-client`
（走 `build-fast.sh` 快速路径，不触发全量镜像构建）。

## 三、拓扑

```
本机 Obsidian ──git-sync 插件──▶ gitcode   (SSH，主通道)
                      └─fallback─▶ gitcode   (HTTPS + 1 年令牌，降级通道)

223 上 6 个容器 ──git push origin──▶ gitcode (SSH)
   ru41-obsidian / ru41-blog / ru41-jobs
   ru41-events / ru41-competitions / ru41-campusrun
```

- 223 上 vault 仓库的 `origin` **直接指向 gitcode**（`git@gitcode.com:Mackon/Obsidian-Vault.git`）。
  宿主机与容器共享同一个 `/vault/.git/config`，所以 obsidian/blog/jobs/… 六个容器
  一并跟着切，**`ru41.toml` 一行都不用改**。
- gitee 保留成名为 `gitee` 的第二远端，只是不再推。回滚只需
  `git remote set-url origin <gitee-url>`（改动前已备份 `.git/config`）。

### 容器怎么拿到 SSH key

`deploy/roll.sh` 给**挂了 `/vault` 的容器**加一条只读挂载：

```
$HOME/ru41-node-ssh  →  /home/node/.ssh:ro
```

宿主目录内容：私钥 `ru41_gitee` + `ssh config`（指定 IdentityFile）+ `known_hosts`。
只给挂 vault 的容器（这六个都会读写并推送 vault），其余 22 个容器不挂。

⚠️ 私钥名必须与 `ssh config` 里的 `IdentityFile` 一致 —— ssh 默认只找
`id_rsa`/`id_ecdsa`/`id_ed25519`，非默认名会直接 `Permission denied (publickey)`。

## 四、⚠️ 切远端的坑：本地提交会被 reset --hard 吃掉

**切 origin 之前，必须先把本地未推送的提交推到新远端。**

obsidian 模块的 sync 流程是「commit → push 待合并分支 → fetch 远端 master →
**reset --hard 到远端 master**」（master 是唯一权威）。本次实际踩到了：

1. 切换 origin → gitcode（此时 gitcode 的 master 还停在 `27b63797`）
2. 这期间 jobs/events 容器已产生 2 个提交（`49e84258` 活动总览、`309c187b` 岗位总览），
   它们只推到了 gitee（切之前 origin 还是 gitee）
3. obsidian 容器下一轮：fetch gitcode/master（`27b63797`）→ `reset --hard`
   → **本地两个提交被丢弃**

好在内容没真丢（gitee 上还留着），但更麻烦的是**不会自愈**：
各 vault 插件靠「已处理游标」判定要不要重写文件，游标没被 reset ⇒
events 容器再跑也认为「数据已处理」⇒ `活动总览.md` 永久停在旧版。
（实测 `{"action":"unchanged","rows":14}` 而文件仍是旧的。）

修法：停掉 6 个容器 → `git reset --hard <gitee 上的提交>` → 强推新远端 → 起回容器。
做完 `git diff <gitee> <gitcode>` 为空、两边 HEAD 一致才算完。

## 五、端到端验证过什么

- 本机：git-sync 在临时克隆里真推 `ru41/local` 到 gitcode（`outcome: pending`），
  测完删远端分支。
- 降级通道：主远端故意指向不存在的远端 ⇒ push 走 fallback（HTTPS+令牌）⇒
  gitcode 上出现 `ru41/local` ⇒ fallback 生效。
- 223：jobs 容器跑真实轮询 ⇒ 产生提交 ⇒ **gitcode 远端 HEAD 跟着前进**。
- 对照实验：`obsidian poll` 报的 `prompt must contain 1..65536 bytes`，
  用迁移前的旧镜像（`ru41:prev`）跑**同样报错** ⇒ 既有问题，与迁移无关。

## 六、gitee 现在是什么状态

停推、内容冻结在 `309c187b`。仓库保留**不删**（删了就没退路了），
需要时 `git remote set-url origin` 就能切回去。
