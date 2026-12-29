---
type: research-decision
status: implemented
target: 智慧树单点登录（学校联奕 CAS）
updated: 2026-12-12
tags: [Ru41, zhihuishu, sso, cas, rust]
---

# 智慧树单点登录：纯 HTTP 实现（Rust）

**结论：不需要浏览器。** 2026-12-12 用 Rust（reqwest + 核心 cas_login）跑通全链路，
从「没有任何 polymas 凭证」的 cookie 起步，换出新的 ai-poly 并验活 code=200。

## 1. 为什么之前以为是「必须浏览器」

2026-12-11 的实现（Python + Playwright）结论是「登录中心的 SESSION 是 JS 写的，
纯 HTTP 拿不到」。那句话只对了一半：中转页确实是 JS，但**它的跳转规则是纯字符串变换**，
而真正卡住的其实是一个没记下来的参数 —— CAS 的 service。

## 2. 线路事实（照着抄就能复现）

### 2.1 CAS 的 service 不是 gologin

浏览器「机构登录 → 广州软件学院」之后落到的 CAS URL 是（2026-12-12 实测）：

    https://cas.gzus.edu.cn/lyuapServer/login?service=<URL编码的下面这串>

service 原文：

    https://zhsoc.zhihuishu.com/api/callback?source=gzus&platformType=1&targetUrl=
      https%3A%2F%2Fcloudapi.polymas.com%2Foauth%2Flogin%2FssoLogin%3Fredirect%3D
      https%253A%252F%252Fonlineservice-api.zhihuishu.com%252Fgateway%252Ff%252Fv1%252Flogin%252Fgologin

⚠️ 直接拿 gologin 当 service，CAS 会回 NOREGISTER（该应用未给此用户开通）。
参数里还带 source=gzus（学校代号），换学校要重新抓。

### 2.2 回跳链（5 跳）

    [1] 302 zhsoc.zhihuishu.com/api/callback?...            种 acw_tc/SERVERID
    [2] 302 user.zhihuishu.com/zhsuser/oauth/school/ssologin/callback
            ?roleType=1&userName=<姓名>&code=2                种 JSESSIONID
    [3] 200 login.zhihuishu.com/wxTransit/3?cacheId=...      前端壳
    [4] 302 passport.zhihuishu.com/login?service=<ssoLogin>
    [5] 302 cloudapi.polymas.com/oauth/login/ssoLogin?redirect=<gologin>
        → onlineservice-api.zhihuishu.com/.../gologin       种 ai-poly / polymas-token
        落点 onlineweb.zhihuishu.com

### 2.3 wxTransit 的跳转规则（pre-login.js 的 buildSsoRedirectUrl）

    service   = query.redirect || query.service
    decoded   = decodeURIComponent(service)
    isDirect  = decoded 含 "oauth/login/ssoLogin" 或命中 oauth.zhihuishu.com/authorize
    redirect  = (isDirect || query.source === "custom")
                ? service                                    # 原样透传
                : encodeURIComponent(SSO_LOGIN_URL + "?redirect=" + encodeURIComponent(decoded))
    next      = "https://passport.zhihuishu.com/login?service=" + redirect

Rust 侧见 plugins/zhihuishu/src/sso.rs 的 transit_next_url()（有单测）。

### 2.4 ⭐ 存量 cookie 必须预灌进 jar

全新空 jar 走这条链：CAS 通过、callback 带回学号姓名、也种了 JSESSIONID，
但 user.zhihuishu.com/zhsuser/login/isLogin 返回 rt:false，
passport 于是停在登录页 —— 拿不到 ai-poly。

把**现有的 cookies.json** 先灌进 jar（不含 ai-poly 也行），同一流程立刻变成
rt:true 且 passport 302 到 ssoLogin。所以「它其实一直有效，只是我们丢了自己」：
智慧树侧会话（aic-zhs-u / zhs-jt-cas / CASLOGC 等）才是这条链的地基。

## 3. 代码位置

| 层 | 位置 | 职责 |
|---|---|---|
| CAS 客户端（通用） | src/adapters/cas_login.rs | 验证码取图/求解、Ohdave RSA、/v1/tickets、换 ST、票据受理、TGT 持久化 |
| CAS 常量 | src/adapters/cas.rs | GZUS_CAS_BASE / MODULUS / EXPONENT（教务与智慧树共用一份） |
| 智慧树入口常量 | crates/cas-captcha/src/zhihuishu.rs | SSO_LOGIN / GOLOGIN / AUTHORIZE_PREFIX / CALLBACK_SERVICE（HTTP 与浏览器两条链共用） |
| 智慧树 service + 验活 | plugins/zhihuishu/src/sso.rs | ZHS_SERVICE、wxTransit 规则、polymas 验活、写回 cookies.json |
| 调度 / CLI | plugins/zhihuishu/src/lib.rs | zhihuishu-login job（默认 30 分钟）、ru41 zhihuishu login [--force] |

## 4. 验证方法（可复现）

    # 在 .223（能解析校内域名、有 cas_creds.json 的机器）
    docker run --rm -u 0 --entrypoint sh \
      -v /tmp/sso_smoke:/sso_smoke:ro \
      -v $HOME/Projects/zhihuishu-sidecar/data:/data:ro \
      ru41:local -c 'cp /data/_seed.json /tmp/c.json && RU41_ZHS_COOKIE=/tmp/c.json /sso_smoke'

    # 期望：status=refreshed、code=200、changed 里出现 ai-poly(new)

冒烟入口：plugins/zhihuishu/examples/sso_smoke.rs（RU41_ZHS_TRACE=1 逐跳打印）。

## 5. 生产接线（2026-12-12 上线）

| 项 | 值 | 为什么 |
|---|---|---|
| 数据目录挂载 | 「~/Projects/zhihuishu-sidecar/data:/data/zhihuishu」**rw**（原 ro） | Rust 要写 cookies.json；这里是唯一改动 |
| cookies.json 属主 | 「1000:1000 0600」（容器用户 node=1000=宿主 windy2） | 原来是 root:root，容器读不到；目录属主是 1000，rename 替换本来就能过 |
| 凭据来源 | 「/data/zhihuishu/cas_creds.json」（插件自动读，配置项 cas_creds_path 可覆盖） | 不把学号密码塞进环境变量或配置，docker inspect 里看不到 |
| TGT 落盘 | 插件配置 「sso_session_path = 磁盘路径」 | 默认值 .ru41/… 是相对路径，容器 cwd 在 / 写不进去 |
| 调度 | 「zhihuishu-login」（poll_command: zhihuishu login，默认 1800s） | 每 30 分钟验活；TGT 有效时零验证码 |
| 定时容器 | `ru41-zhihuishu-login`（cmd: `schedule run zhihuishu-login`） | 本仓库一个 job 一个容器（同 jwxt / course-brush），30 分钟一轮验活 |

回滚材料（2026-12-12 上线时留的）：

- 旧容器 `ru41-zhihuishu.old-20261212-200125`（已停），回滚 = `docker rm -f ru41-zhihuishu && docker rename ru41-zhihuishu.old-20261212-200125 ru41-zhihuishu && docker start ru41-zhihuishu`；
- 旧 .so `/tmp/libru41_plugin_zhihuishu.so.bak-*`；
- 旧 sidecar 登录脚本 `~/zhs-login-backup-*.tgz`；
- 旧 inspect `~/roll-backup-ru41-zhihuishu-*.json`。

上线后实测（2026-12-12 20:10）：sidecar 里跑 `collector.py --out /tmp/report-verify.json` 得到
`login_ok=True`、11 门课、26 个任务、321 秒，与基线（11/26/341s）一致。

⚠️ 热更 .so 的前提：只改了 plugins/（ABI 硬门是 plugin-api 的版本 + 源码摘要，
git commit 只打诊断日志）。改了 src/ 后 .so 仍能加载，但宿主二进制不会跟着变 ——
宿主侧行为要一起改时必须走完整镜像部署。

## 6. ⚠️ 2026-12-12 晚：HTTP 链路在热态下也会落到 passport 登录页（未解决）

事实（都要保留，避免下次重复推理）：

1. **CAS 没有独立的「网页登录流程」**：登录页是 JS 单页（LY-IAP-CAS-UI），它自己调的就是
   `GET /kaptcha`、`POST /v1/tickets`、`POST /v1/tickets/{CASTGC}` 三个 REST 接口；
   页面里唯一的额外逻辑是「浏览器里有 CASTGC cookie 就自动换票并跳转」。
   ⇒ 再写一套所谓的 webflow 只会是同一套请求的重复实现。
2. 21:30 用**热态**会话（21:19 浏览器登录成功、21:25 采集 11 课程）再跑 HTTP 刷新，
   仍然停在 `passport.zhihuishu.com/login`；同一时刻浏览器侧门户正常。
   19:49–20:09 同样的代码却能落到 `onlineweb`，差异尚未定位。
3. 因此**没有**删除浏览器兜底：冷启动与当前异常都还依赖它。
   `ru41-zhihuishu-login` 定时容器已 `docker stop`，避免每 30 分钟对着 CAS 反复登录。

下一步（待做）：同 cookie 对照实验——清掉网页会话 cookie 后，分别跑浏览器链与 HTTP 链，
抓两边完整请求（方法/URL/请求头/Set-Cookie）做逐跳 diff，定位缺的那步。

## 7. 浏览器兜底：Rust 实现（2026-12-13 端到端验证通过）

HTTP 链路能在会话还活着时续期，但**网页会话整体过期后必须让登录中心的 JS 跑一次**。
这一层现在也是 Rust：`sidecar/zhihuishu-sidecar/sso-browser/`（chromiumoxide + CDP，
驱动 sidecar 镜像里现成的 Chromium），musl 静态编译，不依赖容器 glibc。

### 7.1 链路（每一步都实测过）

    DoH 取 cas.gzus.edu.cn 的 A 记录 → --host-resolver-rules 钉住
    → GET https://zhsoc.zhihuishu.com/api/authorize?source=gzus&targetUrl=<ssoLogin(redirect=gologin)>
    → CAS 登录页（#userName/#password/#captcha）→ 算术验证码本地求解 → 提交
    → 落到 polymas chooseOrgan（此时已拿到 ai-poly）
    → 回 https://login.zhihuishu.com/?origin=zhs&service=<gologin>
      登录中心的 JS 用 CASTGC 自动换票 → onlineweb.zhihuishu.com   ← 网页会话在这里才种下
    → 走访 passport.zhihuishu.com/login（采集器的登录判定就是打开它）
    → 累积导出 24 条 cookie 写回 data/cookies.json（0600，原子替换）

验收：用这份 cookie 跑 `collector.py` → **11 课程 / 26 任务 / 371 秒**；
装进生产再跑生产单元 → **11 课程 / 26 任务 / 321 秒**，report.json 刷新。

### 7.2 必须记住的坑（都是实测踩出来的）

| 坑 | 现象 | 正确做法 |
|---|---|---|
| **入口走 UI 点「通过机构登录」** | 今天页面上有 `ant-modal-wrap` 弹窗拦截点击；点文字还可能走到另一条 service，落成 chooseOrgan 半登录态 | 直连 `zhsoc/api/authorize?source=gzus&targetUrl=…`，绕开 UI |
| **CAS 表单异步渲染** | 老 Python 脚本一到 CAS 就判「结构变了（没有 #userName）」；今天页面更慢，必然失败 | 轮询 `wait_selector("#userName")`，最多 60s |
| **用 JS 设 value 填表** | 受控输入（Vue/React）收不到状态，提交的是空值 | 用 CDP 真实敲键：聚焦 → `type_str` |
| **把「验证中，请稍等...」当失败** | 校验要十几秒，期间没有验证码图，立刻换图会「取不到验证码」 | 等待结局：离开 CAS = 成功；出现「验证码错误/密码错误」= 换图；否则继续等 |
| **profile 目录用 PID 命名** | 容器里 PID 会重复，复用上一轮登录态 ⇒ 冷启动测试假成功 | 目录名带纳秒时间戳，退出时删除 |
| **只在最后导出一次 cookie** | 中途种下的会话丢了（走到 www 后 ai-poly 没了） | 全程累积快照，同名取最新非空值，**绝不**用空值覆盖 |
| **不走访 passport** | polymas 验活 200，但采集器仍判「停在登录域」 | 登录后走一遍 `passport.zhihuishu.com/login` |
| **容器 DNS 不认校级域名** | `cas.gzus.edu.cn` 解析失败 | DoH（阿里/腾讯/Cloudflare）+ `--host-resolver-rules=MAP …` |
| **root 跑 Chromium** | `Running as root without --no-sandbox is not supported` | 以 `pwuser` 跑，或显式 `--no-sandbox` |
| **本地编译的二进制搬过去** | trixie glibc 2.41 vs sidecar jammy 2.35 | 用 `x86_64-unknown-linux-musl` 静态编 |
| **退出后留下孤儿 chromium** | 2026-12-26 实测：打完结果正常退出，sidecar 里留了个 190MB 的 chromium 跑 11 小时，`/tmp/zhs-sso-profile-*` 没删 | 拉起时 `process_group(0)`，`ChromeGuard::drop` 整组 `SIGKILL` + `wait` + 重试删 profile（`?` 提前返回也收）；宿主 `zhihuishu-login.sh` 再加 `trap cleanup EXIT` 兜底 |

### 7.3 调度

2026-12-28 起 sidecar 全 Rust 化，旧 `deploy/zhihuishu-login.sh`（docker exec 版）已删除；
现在由 `zhihuishu-sidecar login`（`crates/zhihuishu-sidecar/src/login.rs`）+ `.timer`（每 30 分钟）驱动：

    zhs-sso-browser --verify-only    # 秒级：读 cookies.json 打 polymas 接口，code==200 就退出
    zhs-sso-browser                  # 只有失效才启动浏览器，走完整 CAS 单点登录

`zhihuishu-sidecar login` 会先读 `login_probe.json`：门户探针报告失效（36h 内）时强制走浏览器；
否则先 `--verify-only`，无效才走浏览器。

也就是说**平时零浏览器**，只有会话真的过期才拉起一次。

**2026-12-26 起接共享浏览器**：`zhihuishu-login.sh` 给 `zhs-sso-browser` 传
`RU41_ZHS_CDP_URL=ws://ru41-browser:3000/chromium?headed=1`，冷启动直接连
Rust `ru41-browserd` 的 headed 实例（不再自己起 chromium/Xvfb/profile）；
不传该变量时保留旧的「自起 chromium」兜底。`zhs-sso-browser --connect-test`
可单独验证 CDP 连接。

⚠️ **只看 polymas 会漏掉「网页会话先掉」这种情况**（2026-12-26 事故）：`ai-poly` 的寿命
比 onlineweb/passport 网页会话长，`--verify-only` 一直返回 200，登录定时器于是从不拉起
浏览器；而采集器用真浏览器打开 passport 一看，网页会话已掉 ⇒ 连续两轮「仍停在登录域」，
作业停更两天。修法：采集器（`zhs_session.ensure_login`）在浏览器复检门户后，把结论写进
cookies.json 同级的 `login_probe.json`（`portal_ok` / `ts`）；`zhihuishu-login.sh` 先看探针，
`portal_ok=false` 时即便 polymas 验活通过也强制走一次完整浏览器登录，成功后删掉探针
（下一轮采集按实际结果重写），避免每 30 分钟对着 CAS 反复登录。

⚠️ 历史宿主脚本的 `trap cleanup EXIT` / `docker exec` 清理已随去 Docker 一并移除；共享浏览器
由 `ru41-browserd` 统一管理（`zhs-sso-browser` 经 CDP 连接时不再自起 Chromium/profile）。
仓库里不再保留 `deploy/zhihuishu-login.sh`。

### 7.4 与 Ru41 插件的关系

- `ru41 zhihuishu login`（HTTP 版）仍可用于「会话还活着」的快速续期；
- 真正的冷启动归 sidecar 侧的 `zhs-sso-browser`；
- 两边写的是**同一个** `data/cookies.json`，互不干扰（都是 0600 + 原子替换）。
