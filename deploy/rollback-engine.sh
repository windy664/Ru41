#!/usr/bin/env bash
# 回滚：从「engine 一进程多 job」退回「一个 job 一个容器」。
#
#   RU41_VAULT_PATH=/path/to/vault deploy/rollback-engine.sh
#   RU41_VAULT_PATH=/path/to/vault deploy/rollback-engine.sh --dry-run
#
# 它只做两件事：
#   1. 停掉并删除 engine 容器（按 compose 标签 `service=engine` 定位，不依赖项目名）；
#   2. 用同一个镜像、同一份配置/数据库，按原来的挂载与命令拉起 4 个 per-job 容器
#      （ru41-jobs / ru41-papers / ru41-events / ru41-rss）。
#
# 两个形态共用 state.db 是安全的：账本是新增的 records kind，per-job 容器不读它；
# 不回滚任何数据，也不需要迁移。
#
# 环境变量：
#   RU41_IMAGE      镜像（默认 ru41:local）
#   RU41_ROOT       部署根（默认仓库根：ru41.toml / .ru41 / plugins.d 所在目录）
#   RU41_VAULT_PATH vault 克隆目录（jobs/events 需要）
#   RU41_NET        网络（默认 ru41-net）
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="${RU41_ROOT:-$(cd "$HERE/.." && pwd)}"
IMAGE="${RU41_IMAGE:-ru41:local}"
NET="${RU41_NET:-ru41-net}"
VAULT="${RU41_VAULT_PATH:-}"
DRY_RUN=0
[[ "${1:-}" == "--dry-run" ]] && DRY_RUN=1

run() {
  if [[ "$DRY_RUN" == 1 ]]; then
    printf '[dry-run] %s\n' "$*"
  else
    "$@"
  fi
}

[[ -f "$ROOT/ru41.toml" ]] || { echo "找不到 $ROOT/ru41.toml（设置 RU41_ROOT）" >&2; exit 1; }

echo "=== 确保网络 $NET 存在"
run docker network inspect "$NET" >/dev/null 2>&1 || run docker network create "$NET"

echo "=== 停掉 engine（若有）"
ENGINE_IDS="$(docker ps -aq --filter 'label=com.docker.compose.service=engine' || true)"
if [[ -n "$ENGINE_IDS" ]]; then
  run docker stop $ENGINE_IDS
  run docker rm $ENGINE_IDS
else
  echo "（没有运行中的 engine 容器）"
fi

start_job() {
  local job="$1" name="$2" needs_vault="$3"
  local volumes=(
    -v "$ROOT/ru41.toml:/etc/ru41/ru41.toml:ro"
    -v "$ROOT/.ru41:/data"
    -v "$ROOT/.ru41/plugins:/etc/ru41/plugins:ro"
    -v "$ROOT/plugins.d:/etc/ru41/plugins.d:ro"
  )
  if [[ "$needs_vault" == 1 ]]; then
    [[ -n "$VAULT" ]] || { echo "jobs/events 需要 RU41_VAULT_PATH" >&2; exit 1; }
    volumes+=(-v "$VAULT:/vault")
  fi
  echo "=== 拉起 $name（$job run）"
  run docker rm -f "$name" >/dev/null 2>&1 || true
  run docker run -d \
    --name "$name" \
    --init \
    --restart unless-stopped \
    --network "$NET" \
    -e RU41_CONFIG=/etc/ru41/ru41.toml \
    -e RU41_DB=/data/state.db \
    "${volumes[@]}" \
    "$IMAGE" --config /etc/ru41/ru41.toml --db /data/state.db "$job" run
}

start_job jobs ru41-jobs 1
start_job papers ru41-papers 0
start_job events ru41-events 1
start_job rss ru41-rss 0

echo
if [[ "$DRY_RUN" == 0 ]]; then
  docker ps --filter 'name=ru41-jobs' --filter 'name=ru41-papers' \
    --filter 'name=ru41-events' --filter 'name=ru41-rss' \
    --format '{{.Names}}  {{.Status}}'
fi
echo "回滚完成。要重新切回 engine：docker compose -f $HERE/compose.yaml up -d engine"
