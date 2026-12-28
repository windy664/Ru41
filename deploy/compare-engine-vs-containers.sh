#!/usr/bin/env bash
# 对照实验：把 compose 里「一个 job 一个容器」的纯 HTTP 任务，
# 合并成「一个进程跑多个 job」，量进程数 / 内存 / 一轮耗时。
#
#   RU41_PLUGIN_DIR=/path/to/plugins/release RU41_BIN=/path/to/ru41 \
#     deploy/compare-engine-vs-containers.sh
#
# 环境变量：
#   RU41_BIN        宿主二进制（需含 `engine` 子命令）
#   RU41_CLIENT_BIN 静态客户端（可选；有就多跑一列）
#   RU41_PLUGIN_DIR 插件 .so 目录（engine 模式用）
#   JOBS            任务列表，默认 jobs,papers,events,rss
#   WORK            工作目录（默认 mktemp）
#
# 它不碰 Docker：三种运行形态都是本机进程，配置/数据库都在临时目录。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
WORK="${WORK:-$(mktemp -d /tmp/ru41-merge.XXXXXX)}"
JOBS="${JOBS:-jobs,papers,events,rss}"
BIN="${RU41_BIN:-$ROOT/target/release/ru41}"
PLUGINS="${RU41_PLUGIN_DIR:-}"
CLIENT="${RU41_CLIENT_BIN:-}"

[[ -x "$BIN" ]] || { echo "找不到宿主二进制：$BIN（设置 RU41_BIN）" >&2; exit 1; }
[[ -n "$PLUGINS" && -d "$PLUGINS" ]] || { echo "找不到插件目录（设置 RU41_PLUGIN_DIR）" >&2; exit 1; }

echo "=== 工作目录：$WORK"
echo "=== 宿主：$BIN"
echo "=== 插件：$PLUGINS"

# --- 本地 RSS feed（不依赖外网） -------------------------------------------
PORT=$((18000 + RANDOM % 2000))
mkdir -p "$WORK/feed"
cat > "$WORK/feed/feed.xml" <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
<title>ru41 smoke feed</title><link>http://localhost/</link>
<description>local</description>
<item><title>第一条本地资讯</title><link>http://localhost/1</link>
<description>hello</description><pubDate>Mon, 28 Dec 2026 00:00:00 GMT</pubDate></item>
<item><title>第二条本地资讯</title><link>http://localhost/2</link>
<description>world</description><pubDate>Mon, 28 Dec 2026 01:00:00 GMT</pubDate></item>
</channel></rss>
XML
python3 -m http.server "$PORT" --bind 127.0.0.1 --directory "$WORK/feed" >/dev/null 2>&1 &
FEED_PID=$!
trap 'kill $FEED_PID 2>/dev/null || true; [[ -n "${CONTAINER_PIDS:-}" ]] && kill ${CONTAINER_PIDS} 2>/dev/null || true' EXIT
sleep 0.5

# --- 本地 vault + bare 远端（jobs/obsidian 写盘用） ------------------------
git init -q --bare -b main "$WORK/remote.git"
git init -q -b main "$WORK/vault"
git -C "$WORK/vault" config user.name "Ru41 Merge"
git -C "$WORK/vault" config user.email "merge@ru41.local"
printf '# Vault\n' > "$WORK/vault/README.md"
git -C "$WORK/vault" add README.md && git -C "$WORK/vault" commit -qm init
git -C "$WORK/vault" remote add origin "$WORK/remote.git"
git -C "$WORK/vault" push -qu origin main

mkdir -p "$WORK/plugins.d/rss" "$WORK/plugins.d/papers"
cat > "$WORK/ru41.toml" <<TOML
[plugins]
dir = "$PLUGINS"

[obsidian]
vault_path = "$WORK/vault"
remote = "origin"
branch = "main"
interval_secs = 60
notify = false
merge_ai = false
TOML
cat > "$WORK/plugins.d/rss/config.toml" <<TOML
[rss]
feeds = ["http://127.0.0.1:$PORT/feed.xml"]
interval_secs = 3600
notify = false
TOML
cat > "$WORK/plugins.d/papers/config.toml" <<'TOML'
[arxiv]
categories = ["cs.AI"]
max_results = 3
interval_secs = 86400
notify = false
TOML

config=(--config "$WORK/ru41.toml")

rss_kb() { awk '/VmRSS/{print $2}' "/proc/$1/status" 2>/dev/null || echo 0; }

# --- 形态 1：逐容器（一个 job 一个常驻进程，等价 compose 现状） ----------
echo
echo "=== 形态 1：逐容器 = ${JOBS//,/ + }（每个 job 一个常驻进程）"
CONTAINER_PIDS=""
CONTAINER_RSS=0
CONTAINER_COUNT=0
for job in ${JOBS//,/ }; do
  "$BIN" "${config[@]}" --db "$WORK/state-containers.db" "$job" run >/dev/null 2>&1 &
  CONTAINER_PIDS="$CONTAINER_PIDS $!"
  CONTAINER_COUNT=$((CONTAINER_COUNT + 1))
done
sleep 5
for pid in $CONTAINER_PIDS; do
  CONTAINER_RSS=$((CONTAINER_RSS + $(rss_kb "$pid")))
done
kill $CONTAINER_PIDS 2>/dev/null || true
wait $CONTAINER_PIDS 2>/dev/null || true
CONTAINER_PIDS=""
echo "常驻进程：$CONTAINER_COUNT；采样 RSS 合计：$((CONTAINER_RSS / 1024)) MiB"
echo "一轮账本：无（逐容器模式没有跨 job 的调度账本）"

# --- 形态 2：engine（一个进程，插件 .so） --------------------------------
echo
echo "=== 形态 2：ru41 engine run（1 个进程 + $JOBS）"
ENGINE_START=$(date +%s%N)
"$BIN" "${config[@]}" --db "$WORK/state-engine.db" \
  engine run --jobs "$JOBS" --once >"$WORK/engine.json" 2>"$WORK/engine.err" &
ENGINE_PID=$!
ENGINE_RSS=0
for _ in $(seq 1 60); do
  if [[ -r "/proc/$ENGINE_PID/status" ]]; then
    current=$(rss_kb "$ENGINE_PID")
    [[ "$current" -gt "$ENGINE_RSS" ]] && ENGINE_RSS=$current
  else
    break
  fi
  sleep 0.5
done
wait $ENGINE_PID
ENGINE_END=$(date +%s%N)
ENGINE_MS=$(( (ENGINE_END - ENGINE_START) / 1000000 ))
ENGINE_OK=$(grep -c '"status": "ok"' "$WORK/engine.json" || true)
echo "进程数：1；峰值 RSS：$((ENGINE_RSS / 1024)) MiB；一轮耗时：${ENGINE_MS}ms；ok job：$ENGINE_OK"
cp "$WORK/engine.json" "$WORK/engine-report.json"

# --- 形态 3：静态客户端（可选） -------------------------------------------
if [[ -n "$CLIENT" && -x "$CLIENT" ]]; then
  echo
  echo "=== 形态 3：ru41-client（1 个进程，插件 rlib 编入，无 .so）"
  CLIENT_START=$(date +%s%N)
  "$CLIENT" "${config[@]}" --db "$WORK/state-client.db" --jobs "$JOBS" --once \
    >"$WORK/client.json" 2>"$WORK/client.err" &
  CLIENT_PID=$!
  CLIENT_RSS=0
  for _ in $(seq 1 60); do
    if [[ -r "/proc/$CLIENT_PID/status" ]]; then
      current=$(rss_kb "$CLIENT_PID")
      [[ "$current" -gt "$CLIENT_RSS" ]] && CLIENT_RSS=$current
    else
      break
    fi
    sleep 0.5
  done
  wait $CLIENT_PID
  CLIENT_END=$(date +%s%N)
  CLIENT_MS=$(( (CLIENT_END - CLIENT_START) / 1000000 ))
  CLIENT_OK=$(grep -c '"status": "ok"' "$WORK/client.json" || true)
  echo "进程数：1；峰值 RSS：$((CLIENT_RSS / 1024)) MiB；一轮耗时：${CLIENT_MS}ms；ok job：$CLIENT_OK"
fi

echo
echo "=== 汇总"
printf '%-24s %-10s %-14s %-10s\n' 形态 进程数 一轮耗时 账本
printf '%-24s %-10s %-14s %-10s\n' "逐容器（现状）" "$CONTAINER_COUNT" "-" "无"
printf '%-24s %-10s %-14s %-10s\n' "engine（.so）" "1" "${ENGINE_MS}ms" "有"
if [[ -n "${CLIENT_MS:-}" ]]; then
  printf '%-24s %-10s %-14s %-10s\n' "静态客户端（rlib）" "1" "${CLIENT_MS}ms" "有"
fi

echo
echo "=== engine 报告（前 40 行）"
head -40 "$WORK/engine-report.json"
echo
echo "=== 保留现场：$WORK"
