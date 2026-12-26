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
DATA_DIR=${RU41_ZHS_DATA:-/home/windy2/Projects/zhihuishu-sidecar/data}
PROBE="$DATA_DIR/login_probe.json"

# 兜底清理：不管这次是验活跳过、登录成功还是中途出错，都把本工具遗留的
# Chromium 进程与临时 profile 收掉。
# 2026-12-26 实测事故：zhs-sso-browser 打完结果正常退出后，sidecar 里留了一个
# 190MB 的孤儿 chromium 跑了 11 小时，profile 目录也没删——只靠 Rust 侧清理不够，
# 宿主脚本这层也必须有最后一道闸。
# ⚠️ pkill 和 rm 必须拆成两条 docker exec：同在一条 sh -c 里时，sh 自己的命令行
#    含 "rm -rf /tmp/zhs-sso-profile-*" ⇒ 会被 `pkill -9 -f "[z]hs-sso-profile"`
#    一起杀掉，rm 永远执行不到（实测踩过）。[z] 写法本身仍保留，避免匹配到自己。
cleanup() {
  docker exec -u "$USER_OPT" -e HOME=/tmp "$CONTAINER" \
    sh -c 'pkill -9 -f "[z]hs-sso-profile" 2>/dev/null || true' >/dev/null 2>&1 || true
  docker exec -u "$USER_OPT" -e HOME=/tmp "$CONTAINER" \
    sh -c 'rm -rf /tmp/zhs-sso-profile-* 2>/dev/null || true' >/dev/null 2>&1 || true
}
trap cleanup EXIT

# 采集器门户探针：collector 用**真浏览器**打开 passport 判定网页会话，并把结论写进
# login_probe.json。polymas 验活（ai-poly）200 并不代表 onlineweb 门户还活着——
# 2026-12-26 事故：ai-poly 一直 200，网页会话已掉，采集器连跑两轮都是「仍停在登录域」，
# 而 --verify-only 一直返回有效 ⇒ 从不触发浏览器 ⇒ 作业停更两天。
# 所以探针报 portal_ok=false 时，即便 polymas 验活通过也强制走一次完整登录。
if [ -f "$PROBE" ] && python3 - "$PROBE" <<'PY'
import json, sys, time
try:
    d = json.load(open(sys.argv[1]))
except Exception:
    sys.exit(1)
# 36h 内仍作数：采集器每天只跑两轮（04:30 / 23:30），探针要活到下一轮重写。
sys.exit(0 if (not d.get("portal_ok", True)) and time.time() - float(d.get("ts", 0)) < 36 * 3600 else 1)
PY
then
  echo "[login] 采集探针：门户会话失效（polymas 仍有效）⇒ 强制走浏览器登录"
  if docker exec -u "$USER_OPT" -e HOME=/tmp -e RU41_ZHS_CDP_URL=ws://ru41-browser:3000/chromium?headed=1 "$CONTAINER" "$BIN"; then
    # 浏览器已完整登录，旧探针作废；下一轮采集会按实际结果重写。
    rm -f "$PROBE"
    exit 0
  fi
  exit 1
fi

if docker exec -u "$USER_OPT" -e HOME=/tmp "$CONTAINER" "$BIN" --verify-only >/dev/null 2>&1; then
  echo "[login] 会话有效，跳过"
  exit 0
fi

echo "[login] 会话已失效 ⇒ 走学校 CAS 单点登录（浏览器）"
docker exec -u "$USER_OPT" -e HOME=/tmp -e RU41_ZHS_CDP_URL=ws://ru41-browser:3000/chromium?headed=1 "$CONTAINER" "$BIN"
