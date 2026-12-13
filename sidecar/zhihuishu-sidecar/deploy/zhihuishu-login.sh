#!/bin/sh
# 智慧树登录态维护：先离线验活（秒级，不起浏览器），失效才走机构 SSO。
#
# 为什么在 sidecar 侧跑而不是 Ru41 插件里：冷启动那一步需要真浏览器（登录中心
# 是 JS 单页，票据要由页面自己的 JS 换），所以整条链路放在有 Chromium 的这个容器里。
# 学校单点登录（CAS）的账号密码来自 data/cas_creds.json（0600，不进环境变量）。
set -eu

CONTAINER=${RU41_ZHS_CONTAINER:-ru41-sidecar}
BIN=/scripts/zhs-sso-browser
USER_OPT=${RU41_ZHS_USER:-pwuser}

if docker exec -u "$USER_OPT" -e HOME=/tmp "$CONTAINER" "$BIN" --verify-only >/dev/null 2>&1; then
  echo "[login] 会话有效，跳过"
  exit 0
fi

echo "[login] 会话已失效 ⇒ 走学校 CAS 单点登录（浏览器）"
docker exec -u "$USER_OPT" -e HOME=/tmp "$CONTAINER" "$BIN"
