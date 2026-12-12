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
