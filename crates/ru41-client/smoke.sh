#!/usr/bin/env bash
# 单进程静态客户端的端到端冒烟：完全不碰 Docker / .so / 端口。
#
#   crates/ru41-client/smoke.sh
#
# 它在临时目录里造一个「本地 bare 仓库 + vault 工作副本」，用静态编入的
# obsidian 插件跑一轮真实 job（读配置 → 走 git → 写 SQLite → 记账本），
# 然后把账本打出来。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MANIFEST="$HERE/Cargo.toml"
WORK="${RU41_CLIENT_SMOKE_DIR:-$(mktemp -d /tmp/ru41-client-smoke.XXXXXX)}"
BIN="${RU41_CLIENT_BIN:-}"

echo "=== 工作目录：$WORK"

if [[ -z "$BIN" ]]; then
  TARGET_DIR="${CARGO_TARGET_DIR:-$WORK/target}"
  echo "=== 构建 ru41-client（default-features=false + 3 个插件 rlib）"
  ( cd "$HERE" && cargo build --offline --quiet --target-dir "$TARGET_DIR" )
  BIN="$TARGET_DIR/debug/ru41-client"
fi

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

cat > "$WORK/ru41.toml" <<TOML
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

# --- 跑一轮真实插件 job -----------------------------------------------------
JOB_LIST="${RU41_CLIENT_SMOKE_JOBS:-obsidian,jobs}"
echo "=== 注册表（静态编入的插件，无 .so 目录）"
(cd "$WORK" && "$BIN" --config "$WORK/ru41.toml" --db "$WORK/state.db" --list)

echo "=== 跑 $JOB_LIST 一轮"
set +e
(cd "$WORK" && "$BIN" --config "$WORK/ru41.toml" --db "$WORK/state.db" \
  --jobs "$JOB_LIST" --once)
rc=$?
set -e
echo "=== exit=$rc"

echo "=== 账本"
(cd "$WORK" && "$BIN" --config "$WORK/ru41.toml" --db "$WORK/state.db" --status)

echo "=== 目录里没有 plugins / .so / 端口"
ls -A "$WORK"
if find "$WORK" -name '*.so' | grep -q .; then
  echo "发现了 .so —— 这不是静态客户端" >&2
  exit 1
fi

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

exit "$rc"
