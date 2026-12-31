#!/usr/bin/env bash
# 单进程静态客户端的端到端冒烟（M1：平台目录 + OS 凭据库）。
#
#   crates/ru41-client/smoke.sh
#
# 全程不碰 Docker / .so / 端口 / 容器路径：
#   1. 在临时目录里造一个「空 HOME + 空 XDG + 本地 bare 仓库 + vault」；
#   2. 配置只写在 <config_dir>/ru41/ru41.toml，不传 --config（验证平台目录发现）；
#   3. 凭据只写进 OS 凭据库，环境变量全程 unset（验证无环境变量路径）；
#   4. 跑 obsidian / jobs / papers 三个真实插件 job，断言产出与账本。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK="${RU41_CLIENT_SMOKE_DIR:-$(mktemp -d /tmp/ru41-client-smoke.XXXXXX)}"
BIN="${RU41_CLIENT_BIN:-}"
JOB_LIST="${RU41_CLIENT_SMOKE_JOBS:-obsidian,jobs,papers}"
CRED_NAME="${RU41_CLIENT_SMOKE_CRED:-RU41_CLIENT_SMOKE_CRED}"

echo "=== 工作目录：$WORK"

if [[ -z "$BIN" ]]; then
  TARGET_DIR="${CARGO_TARGET_DIR:-$WORK/target}"
  echo "=== 构建 ru41-client（default-features=false + 4 个插件 rlib）"
  ( cd "$HERE" && cargo build --offline --quiet --target-dir "$TARGET_DIR" )
  BIN="$TARGET_DIR/debug/ru41-client"
fi

# 空 HOME + 空 XDG：客户端必须自己落到平台目录，而不是 /etc/ru41、/data。
SMOKE_HOME="$WORK/home"
mkdir -p "$SMOKE_HOME/config/ru41/plugins.d/papers" "$SMOKE_HOME/data"
export HOME="$SMOKE_HOME"
export XDG_CONFIG_HOME="$SMOKE_HOME/config"
export XDG_DATA_HOME="$SMOKE_HOME/data"
unset RU41_HOME RU41_CONFIG RU41_DB RU41_PLUGIN_CONFIG_ROOT || true
unset "$CRED_NAME" || true

client() { "$BIN" "$@"; }

# --- 本地 git 远端 + vault 工作副本（不联网） -------------------------------
git init --quiet --bare -b main "$WORK/remote.git"
git init --quiet -b main "$WORK/vault"
git -C "$WORK/vault" config user.name "Ru41 Smoke"
git -C "$WORK/vault" config user.email "smoke@ru41.local"
printf '# Vault\n' > "$WORK/vault/README.md"
git -C "$WORK/vault" add README.md
git -C "$WORK/vault" commit --quiet -m "init"
git -C "$WORK/vault" remote add origin "$WORK/remote.git"
git -C "$WORK/vault" push --quiet -u origin main

# --- 配置只放平台目录（不传 --config） --------------------------------------
cat > "$SMOKE_HOME/config/ru41/ru41.toml" <<TOML
[obsidian]
vault_path = "$WORK/vault"
# 插件里 remote 是 git fetch 的 remote 参数，用已配置的名字（origin）；
# 写裸路径也能 push，但 git rev-parse <path>/main 找不到跟踪引用。
remote = "origin"
branch = "main"
interval_secs = 60
notify = false
merge_ai = false
TOML

# 插件自有配置在 plugins.d/<插件>/config.toml（与宿主同一套布局）。
cat > "$SMOKE_HOME/config/ru41/plugins.d/papers/config.toml" <<'TOML'
[arxiv]
categories = ["cs.AI"]
max_results = 5
interval_secs = 86400
notify = false
TOML

echo "=== 平台目录解析（空 HOME）"
PATHS_JSON="$(client --print-paths)"
echo "$PATHS_JSON"
for needle in "\"data_dir\": \"$SMOKE_HOME/data/ru41\"" "\"plugin_root\": \"$SMOKE_HOME/config/ru41/plugins.d\""; do
  grep -qF "$needle" <<<"$PATHS_JSON" || { echo "路径没有落在平台目录：$needle" >&2; exit 1; }
done
if grep -qE '"data_dir": "/(data|etc)' <<<"$PATHS_JSON"; then
  echo "仍在用容器路径（/data 或 /etc）" >&2
  exit 1
fi

# --- 凭据：只进 OS 凭据库，环境变量 unset --------------------------------
VALUE="smoke-$(date +%s)-$RANDOM"
printf '%s' "$VALUE" | client credentials set "$CRED_NAME" >/dev/null
CHECK_JSON="$(env -u "$CRED_NAME" "$BIN" credentials check "$CRED_NAME")"
echo "=== 无环境变量下的凭据解析：$CHECK_JSON"
grep -q '"source": "keyring"' <<<"$CHECK_JSON" || {
  echo "凭据没有从 OS 凭据库解析（可能后端不可用）" >&2
  exit 1
}
if grep -qF "$VALUE" <<<"$CHECK_JSON"; then
  echo "check 泄漏了明文" >&2
  exit 1
fi

echo "=== 注册表（静态编入的插件，无 .so 目录）"
client --list

# --- 跑真实插件 job：凭据只由 keyring 注入 --------------------------------
echo "=== 跑 $JOB_LIST 一轮（环境变量 $CRED_NAME 未设置，靠 --credential 注入）"
set +e
client --credential "$CRED_NAME" --require-env "$CRED_NAME" \
  --jobs "$JOB_LIST" --once
rc=$?
set -e
echo "=== exit=$rc"

echo "=== 账本"
client --status

echo "=== 没有 .so / 插件目录 / 容器路径"
find "$WORK" -path '*/target/*' -prune -o -name '*.so' -print | grep -q . && {
  echo "发现了 .so —— 这不是静态客户端" >&2
  exit 1
}
[[ -f "$SMOKE_HOME/data/ru41/state.db" ]] || {
  echo "数据库没有落在平台数据目录" >&2
  exit 1
}
echo "data dir: $SMOKE_HOME/data/ru41"

echo "=== vault 远端历史（插件确实走了 git）"
git -C "$WORK/remote.git" log --oneline -3

# 真实副作用：jobs 插件把总览写进 vault 并自提交（`[ru41] 岗位总览`）。
OVERVIEW="$WORK/vault/05-Opportunities-机会/Internships-实习/岗位总览.md"
if [[ ",$JOB_LIST," == *",jobs,"* ]]; then
  if [[ -f "$OVERVIEW" ]]; then
    echo "=== 岗位总览已写入：$(wc -l < "$OVERVIEW") 行"
    head -8 "$OVERVIEW"
  else
    echo "jobs 跑了但没有产出岗位总览" >&2
    rc=1
  fi
fi

# 清理测试凭据（keyutils 里不落盘，但别在桌面 keyring 里留垃圾）。
client credentials delete "$CRED_NAME" >/dev/null || true

exit "$rc"
