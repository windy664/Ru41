#!/usr/bin/env bash
# 用 docker compose 起一遍「engine 版部署」，并与逐容器（一个 job 一个容器）比对产出。
#
#   RU41_BIN=target/release/ru41 \
#   RU41_PLUGIN_DIR=/path/to/target-plugins-exp/release \
#     deploy/verify-engine-compose.sh
#
# 说明：本地验证不重建 3GB 镜像，而是把**本分支现编的二进制与插件**挂进
# `ru41:local` 的基础镜像（生产用 CI 从同一分支出的镜像，二进制与插件在镜像里）。
# 这样验证的是部署形状（挂载 / 配置 / 单进程 / 账本），不是镜像构建。
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$HERE/.." && pwd)"
WORK="${WORK:-$(mktemp -d /tmp/ru41-compose-engine.XXXXXX)}"
BIN="${RU41_BIN:-$ROOT/target/release/ru41}"
PLUGINS="${RU41_PLUGIN_DIR:-$ROOT/plugins/target-plugins/release}"
# 默认从默认部署文件里读 engine 的 --jobs，保证「验证的就是部署的」。
if [[ -z "${JOBS:-}" ]]; then
  JOBS="$(python3 - "$ROOT/deploy/compose.yaml" <<'PYEOF'
import re, sys
text = open(sys.argv[1]).read()
match = re.search(r'^\s*- (jobs,[a-z0-9,-]+)$', text, re.M)
print(match.group(1).strip() if match else "")
PYEOF
)"
fi
[[ -n "$JOBS" ]] || { echo "读不到 engine 的 --jobs（设置 JOBS）" >&2; exit 1; }

[[ -x "$BIN" ]] || { echo "找不到二进制：$BIN（设置 RU41_BIN，先 cargo build --release --bin ru41）" >&2; exit 1; }
[[ -d "$PLUGINS" ]] || { echo "找不到插件目录：$PLUGINS（设置 RU41_PLUGIN_DIR）" >&2; exit 1; }

echo "=== 工作目录：$WORK"
echo "=== 二进制：$BIN"
echo "=== 插件：$PLUGINS"
echo "=== 任务：$JOBS"

# --- 本地 RSS feed（容器通过 host.docker.internal 访问） -------------------
PORT=$((18000 + RANDOM % 2000))
mkdir -p "$WORK/feed"
cat > "$WORK/feed/feed.xml" <<'XML'
<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
<title>ru41 compose feed</title><link>http://localhost/</link><description>local</description>
<item><title>compose 本地资讯一</title><link>http://localhost/1</link>
<description>hello</description><pubDate>Mon, 28 Dec 2026 00:00:00 GMT</pubDate></item>
<item><title>compose 本地资讯二</title><link>http://localhost/2</link>
<description>world</description><pubDate>Mon, 28 Dec 2026 01:00:00 GMT</pubDate></item>
</channel></rss>
XML
python3 -m http.server "$PORT" --bind 0.0.0.0 --directory "$WORK/feed" >/dev/null 2>&1 &
FEED_PID=$!
trap 'kill $FEED_PID 2>/dev/null || true' EXIT
sleep 0.5

# --- vault + bare 远端（宿主机上，容器内同一绝对路径） --------------------
git init -q --bare -b main "$WORK/remote.git"
git init -q -b main "$WORK/vault"
git -C "$WORK/vault" config user.name "Ru41 Compose"
git -C "$WORK/vault" config user.email "compose@ru41.local"
printf '# Vault\n' > "$WORK/vault/README.md"
git -C "$WORK/vault" add README.md && git -C "$WORK/vault" commit -qm init
git -C "$WORK/vault" remote add origin "$WORK/remote.git"
git -C "$WORK/vault" push -qu origin main

mkdir -p "$WORK/plugins.d/rss" "$WORK/plugins.d/papers" "$WORK/plugins.d/youtube" \
  "$WORK/plugins.d/lecture" "$WORK/plugins.d/blog" "$WORK/lecture" "$WORK/data"
cat > "$WORK/ru41.toml" <<TOML
[plugins]
dir = "/etc/ru41/plugins"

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
feeds = ["http://host.docker.internal:$PORT/feed.xml"]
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
cat > "$WORK/plugins.d/youtube/config.toml" <<'TOML'
[youtube]
channels = ["https://www.youtube.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw"]
interval_secs = 3600
notify = false
TOML
# blog：本地 bare 远端 + 空 _posts，验证 blog job 可跑通（无文章可发布时是 ok）。
git init -q --bare -b main "$WORK/blog-remote.git"
mkdir -p "$WORK/blog/source/_posts"
git -C "$WORK/blog" init -q -b main
git -C "$WORK/blog" config user.name "Ru41 Compose"
git -C "$WORK/blog" config user.email "compose@ru41.local"
printf '# blog\n' > "$WORK/blog/README.md"
git -C "$WORK/blog" add -A && git -C "$WORK/blog" commit -qm init
git -C "$WORK/blog" remote add origin "$WORK/blog-remote.git"
git -C "$WORK/blog" push -qu origin main
cat > "$WORK/plugins.d/blog/config.toml" <<TOML
[blog]
repo_path = "$WORK/blog"
remote = "origin"
branch = "main"
interval_secs = 300
notify = false
TOML
cat > "$WORK/plugins.d/lecture/config.toml" <<TOML
[lecture]
# 验证用假 key：队列为空时不会真的调 ASR；只为让 tracker 可构造。
api_key = "verify-dummy"
workspace = "$WORK/lecture"
vault_dir = "01-Courses-课程"
vault_root = "$WORK/vault"
inbox_dir = "00-Inbox-收件箱"
TOML

# --- compose override：挂本分支二进制/插件/临时部署根 ----------------------
cat > "$WORK/override.yaml" <<YAML
services:
  engine:
    entrypoint: ["/opt/ru41-exp/ru41"]
    extra_hosts: ["host.docker.internal:host-gateway"]
    volumes:
      - "$BIN:/opt/ru41-exp/ru41:ro"
      - "$PLUGINS:/etc/ru41/plugins:ro"
      - "$WORK/ru41.toml:/etc/ru41/ru41.toml:ro"
      - "$WORK/plugins.d:/etc/ru41/plugins.d:ro"
      - "$WORK:$WORK"
YAML

# compose 文件里其它（保留的）服务也要求这些变量，验证时不启动它们但要能解析。
export RU41_VAULT_PATH="$WORK/vault"
export RU41_BLOG_PATH="$WORK/vault"
export RU41_COMPSHARE_COOKIE="unused"
export RU41_TODO_NOTIFY_TARGET="user:unused"
export COMPOSE_PROJECT_NAME="ru41-engine-verify-$$"

COMPOSE_FILE="${RU41_COMPOSE_FILE:-$ROOT/deploy/compose.yaml}"
compose() {
  docker compose -p "$COMPOSE_PROJECT_NAME" \
    -f "$COMPOSE_FILE" -f "$WORK/override.yaml" "$@"
}

# 收尾：停掉 feed 服务与空的 compose 网络（run --rm 不会自动删网络）。
cleanup() {
  kill "$FEED_PID" 2>/dev/null || true
  compose down --remove-orphans >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "=== compose 配置校验（engine 版）"
compose config -q && echo "compose config OK"
compose config --services | sort | tr '\n' ' '; echo

# 只比对**渲染产物**（*.md）：插件内部游标（.jobs-state.json 等）记录
# 「哪些 JD 已补过、上次合并到哪」，两轮之间本来就会变，不属于产出差异。
snapshot() {
  local out="$1"
  : > "$out"
  while IFS= read -r file; do
    local rel="${file#"$WORK"/vault/}"
    printf '%s  %s\n' "$(sha256sum "$file" | cut -d' ' -f1)" "$rel" >> "$out"
  # competitions 的日程总览来自多个实时上游：两轮之间行集可能不同，属于数据源
  # 抖动而不是形态差异，故不参与「产出等价」断言。
  done < <(find "$WORK/vault" -type f -name '*.md' -not -path '*/.git/*' \
    -not -path '*/Competitions-竞赛/日程总览.md' | sort)
}

# --- 形态 A：engine 一个容器跑全部 job ------------------------------------
echo
echo "=== A. engine 容器（1 个进程）"
# 有未配置凭证的 job 是预期的：允许非零退出，后面逐 job 对比状态。
compose run --rm --no-deps -e RU41_DB="$WORK/data/engine.db" engine \
  engine run --jobs "$JOBS" --once > "$WORK/engine.json" 2> "$WORK/engine.err" || true
cat "$WORK/engine.json"
snapshot "$WORK/vault-engine.txt"
echo "--- engine 账本"
compose run --rm --no-deps -e RU41_DB="$WORK/data/engine.db" engine engine status \
  > "$WORK/engine-status.json" 2>/dev/null
grep -E '"name"|"last_status"|"runs"' "$WORK/engine-status.json" || true

# --- 形态 B：逐容器（每个 job 一个容器、一轮 poll） ------------------------
echo
echo "=== B. 逐容器（每个 job 一个容器，串行共用同一份 vault/db）"
git -C "$WORK/vault" checkout -q -- . && git -C "$WORK/vault" clean -fdq
: > "$WORK/containers-status.txt"
for job in ${JOBS//,/ }; do
  if compose run --rm --no-deps -e RU41_DB="$WORK/data/containers.db" engine \
      engine run --jobs "$job" --once > "$WORK/poll-$job.json" 2> "$WORK/poll-$job.err"; then
    echo "$job ok" >> "$WORK/containers-status.txt"
  else
    echo "$job error" >> "$WORK/containers-status.txt"
    echo "--- $job FAILED（与 engine 模式逐项对比）"
  fi
done
snapshot "$WORK/vault-containers.txt"

# --- 对比 ------------------------------------------------------------------
echo
echo "=== 产出对比（vault 里的 markdown 内容哈希）"
if diff -u "$WORK/vault-engine.txt" "$WORK/vault-containers.txt"; then
  echo "vault 产出完全一致：$(wc -l < "$WORK/vault-engine.txt") 个文件"
else
  echo "vault 产出不一致（见上）" >&2
fi

echo
echo "=== 数据库里的任务数（papers/rss 每轮会入队 digest 任务）"
count_tasks() {
  compose run --rm --no-deps -e RU41_DB="$1" engine task list --limit 100 2>/dev/null \
    | grep -c '"id"' || true
}
ENGINE_TASKS=$(count_tasks "$WORK/data/engine.db")
CONTAINER_TASKS=$(count_tasks "$WORK/data/containers.db")
echo "engine: $ENGINE_TASKS 个任务；逐容器: $CONTAINER_TASKS 个任务"

echo
echo "=== 逐 job 状态对比（engine vs 每 job 一个容器）"
python3 - "$WORK/engine.json" "$WORK/containers-status.txt" <<'PYEOF'
import json, sys
engine = json.load(open(sys.argv[1]))
engine_status = {job["name"]: job["status"] for job in engine["jobs"]}
container_status = {}
for line in open(sys.argv[2]):
    name, status = line.split()
    container_status[name] = status
mismatch = []
for name in sorted(engine_status):
    a = engine_status[name]
    b = "ok" if container_status.get(name) == "ok" else "error"
    mark = "==" if a == b else "!="
    print(f"  {name:20} engine={a:8} container={b:8} {mark}")
    if a != b:
        mismatch.append(name)
ok = sum(1 for s in engine_status.values() if s == "ok")
print(f"engine ok: {ok}/{len(engine_status)}；不一致: {mismatch if mismatch else '无'}")
if mismatch:
    sys.exit(1)
PYEOF

echo
echo "=== 保留现场：$WORK"
echo "回滚：RU41_VAULT_PATH=... deploy/rollback-engine.sh（停 engine + 按 --jobs 逐个拉起 per-job 容器，无数据迁移）。"
