# zhs-sso-browser

智慧树机构单点登录（学校联奕 CAS）的**浏览器兜底**，纯 Rust（chromiumoxide + CDP），
驱动 sidecar 镜像里现成的 Chromium。协议与全部坑见 `docs/zhihuishu-sso.md` §7。

## 为什么需要它

联奕 CAS 的票据可以用纯 HTTP 换（`plugins/zhihuishu/src/sso.rs` + `src/adapters/cas_login.rs`），
但**智慧树网页会话整体过期后**，登录中心是 JS 单页、要用 CASTGC 由页面自己换票，
纯 HTTP 建立不出 onlineweb 会话（落点停在 passport 登录页，采集器随即判「未登录」）。
这一层只在冷启动时被叫起来一次。

## 用法

```bash
# 离线验活（秒级，不起浏览器）：code==200 退出 0，否则 1
/scripts/zhs-sso-browser --verify-only

# 完整登录：CAS → 验证码 → CASTGC 换票 → 导出 cookies.json（0600）
/scripts/zhs-sso-browser
```

环境变量：`RU41_ZHS_CAS_CREDS`（默认 `/app/data/cas_creds.json`，格式 `{"username","password"}`）、
`RU41_ZHS_COOKIES`（默认 `/app/data/cookies.json`）、`RU41_ZHS_SCHOOL`（默认 广州软件学院）、
`CHROME`（默认 `/usr/local/bin/zhihuishu-chromium`）、`RU41_ZHS_PORT`（CDP 端口，默认 9222）。

## 构建（必须静态编，容器是 jammy/glibc 2.35）

```bash
docker run --rm -v "$PWD/../../..:/repo" -w /repo/sidecar/zhihuishu-sidecar/sso-browser \
  rust:1.98-trixie bash -c '
    apt-get update -qq && apt-get install -y -qq musl-tools &&
    rustup target add x86_64-unknown-linux-musl &&
    cargo build --release --target x86_64-unknown-linux-musl'
```

产物 `target/x86_64-unknown-linux-musl/release/zhs-sso-browser`，拷进容器 `/scripts/`（宿主
`~/Projects/zhihuishu-sidecar/scripts/`）即可，以 `pwuser` 运行。