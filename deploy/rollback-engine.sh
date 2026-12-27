#!/usr/bin/env bash
# 回滚：从「engine 一进程多 job」退回「一个 job 一个容器」。
#
#   RU41_VAULT_PATH=/path/to/vault deploy/rollback-engine.sh
#   RU41_VAULT_PATH=/path/to/vault deploy/rollback-engine.sh --dry-run
#
# 它只做两件事：
#   1. 停掉并删除 engine 容器（按 compose 标签 `service=engine` 定位，不依赖项目名）；
#   2. 用同一个镜像、同一份配置/数据库，按原来的挂载与命令把每个 job 拉回独立容器
#      （`schedule run <job>`，与旧 compose 服务等价）。
#
# 两个形态共用 state.db 是安全的：账本是新增的 records kind，per-job 容器不读它；
# 不回滚任何数据，也不需要迁移。
#
# 环境变量：
#   RU41_IMAGE           镜像（默认 ru41:local）
#   RU41_ROOT            部署根（默认仓库根：ru41.toml / .ru41 / plugins.d 所在目录）
#   RU41_VAULT_PATH      vault 克隆目录（写 Vault 的 job 需要）
#   RU41_NET             网络（默认 ru41-net）
#   RU41_ROLLBACK_JOBS   要还原的 job 列表（默认与 engine 服务一致）
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="${RU41_ROOT:-$(cd "$HERE/.." && pwd)}"
IMAGE="${RU41_IMAGE:-ru41:local}"
NET="${RU41_NET:-ru41-net}"
VAULT="${RU41_VAULT_PATH:-}"
DRY_RUN=0
[[ "${1:-}" == "--dry-run" ]] && DRY_RUN=1

JOBS="${RU41_ROLLBACK_JOBS:-jobs,papers,events,rss,ecard,compshare,jwxt,jwxt-courses,chaoxing-work,chaoxing-schedule,class-remind,todo-remind,programs,research,competitions,projects,homework,pagewatch,youtube,youtube-review,lecture,obsidian,blog,chaoxing,zhihuishu}"

# 这些凭证只经环境变量注入（与 engine 服务一致）；未设置时传空值，
# 对应 job 会按「未就绪」处理，而不是容器起不来。
PASSTHROUGH_ENV=(
  RU41_TODO_NOTIFY_TARGET
  RU41_ECARD_USERNAME RU41_ECARD_PASSWORD
  RU41_JWXT_USERNAME RU41_JWXT_PASSWORD
  RU41_XXT_PHONE RU41_XXT_PASSWORD
  RU41_COMPSHARE_COOKIE
)

run() {
  if [[ "$DRY_RUN" == 1 ]]; then
    printf '[dry-run] %s\n' "$*"
  else
    "$@"
  fi
}

[[ -f "$ROOT/ru41.toml" ]] || { echo "找不到 $ROOT/ru41.toml（设置 RU41_ROOT）" >&2; exit 1; }
[[ -n "$VAULT" ]] || { echo "需要 RU41_VAULT_PATH（jobs/programs/… 写 Vault）" >&2; exit 1; }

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
  local job="$1"
  local name="ru41-${job//_/-}"
  local env_args=()
  for var in "${PASSTHROUGH_ENV[@]}"; do
    env_args+=(-e "$var")
  done
  local extra=()
  if [[ "$job" == "todo-remind" ]]; then
    extra=(--channel qq)
    [[ -n "${RU41_TODO_NOTIFY_TARGET:-}" ]] && extra+=(--target "$RU41_TODO_NOTIFY_TARGET")
  fi
  echo "=== 拉起 $name（schedule run $job）"
  run docker rm -f "$name" >/dev/null 2>&1 || true
  run docker run -d \
    --name "$name" \
    --init \
    --restart unless-stopped \
    --network "$NET" \
    "${env_args[@]}" \
    -e RU41_CONFIG=/etc/ru41/ru41.toml \
    -e RU41_DB=/data/state.db \
    -v "$ROOT/ru41.toml:/etc/ru41/ru41.toml:ro" \
    -v "$ROOT/.ru41:/data" \
    -v "$ROOT/.ru41/plugins:/etc/ru41/plugins:ro" \
    -v "$ROOT/plugins.d:/etc/ru41/plugins.d:ro" \
    -v "$VAULT:/vault" \
    "$IMAGE" --config /etc/ru41/ru41.toml --db /data/state.db \
    schedule run "$job" "${extra[@]}"
}

for job in ${JOBS//,/ }; do
  start_job "$job"
done

echo
if [[ "$DRY_RUN" == 0 ]]; then
  docker ps --filter 'name=ru41-' --format '{{.Names}}  {{.Status}}' | grep -E 'ru41-(jobs|papers|events|rss|ecard|compshare|jwxt|chaoxing|class-remind|todo|programs|research|competitions|projects|homework|pagewatch)' || true
fi
echo "回滚完成。要重新切回 engine：docker compose -f $HERE/compose.yaml up -d engine"
