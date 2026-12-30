#!/usr/bin/env bash
# Ru41 单容器入口：一个容器里跑「整个端」——API/worker/QQ、调度引擎、
# 通知、笔记、刷课、智慧树 sidecar、共享浏览器、本地 ASR。
#
# 设计取向（2026-12-30）：宿主机只保留 **一层容器** 作为部署/测试边界，
# 容器内部仍然是我们去容器化的单进程引擎（不再嵌套 docker）。换基础镜像
# （Linux → Android/Windows 用户态）就能验证跨平台能力。
#
# 每个子进程都有独立的自动重启循环；容器本身只负责收尸与整体重启。
set -uo pipefail

CONFIG="${RU41_CONFIG:-/etc/ru41/ru41.toml}"
DB="${RU41_DB:-/data/state.db}"
LISTEN="${RU41_LISTEN:-0.0.0.0:4141}"
JOBS="${RU41_ALL_JOBS:-jobs,papers,events,rss,ecard,compshare,jwxt,jwxt-courses,chaoxing-work,chaoxing-schedule,class-remind,todo-remind,mail-password,programs,research,competitions,projects,pagewatch,youtube,youtube-review,lecture,obsidian,blog,chaoxing,zhihuishu}"
ENABLED="${RU41_ALL_SERVICES:-serve,engine,telegram,notes,course-brush,library,zhihuishu-login,browser,sidecar,asr}"
ZHS_DATA="${RU41_ZHS_DATA_DIR:-/home/windy2/Projects/zhihuishu-sidecar/data}"
ASR_DIR="${RU41_ASR_DIR:-/opt/asr}"

log() { printf '[all] %s\n' "$*"; }

pids=()
spawn() {
  local name="$1"
  shift
  (
    while true; do
      "$@"
      local code=$?
      log "$name 退出（code=$code），5s 后重启"
      sleep 5
    done
  ) &
  pids+=("$!")
}

enabled() {
  case ",$ENABLED," in
    *",$1,"*) return 0 ;;
    *) return 1 ;;
  esac
}

ru41() { /usr/local/bin/ru41 --config "$CONFIG" --db "$DB" "$@"; }

trap 'log "收到退出信号，停止子进程"; kill "${pids[@]}" 2>/dev/null; wait; exit 0' TERM INT

log "config=$CONFIG db=$DB services=$ENABLED"
log "tools: $(command -v chromium || echo no-chromium) / $(command -v Xvfb || echo no-xvfb) / $(command -v ffmpeg || echo no-ffmpeg)"

if enabled serve; then
  serve_args=(serve --listen "$LISTEN")
  # CI 冒烟没有 QQ 凭证；RU41_ALL_QQ=0 时只起 API/worker/通知。
  if [ "${RU41_ALL_QQ:-1}" = "1" ]; then
    serve_args+=(--qq)
  fi
  spawn serve ru41 "${serve_args[@]}"
fi
if enabled engine; then
  spawn engine ru41 engine run --jobs "$JOBS"
fi
if enabled telegram; then
  spawn telegram ru41 telegram run
fi
if enabled notes; then
  # 学习通笔记同步用独立 HOME（CXNOTES_KEY_FILE 在 /data/notes-home 下），
  # 不能用全局 HOME=/home/windy2。
  spawn notes env HOME="${RU41_NOTES_HOME:-/data/notes-home}" \
    /usr/local/bin/ru41 --config "$CONFIG" --db "$DB" schedule run notes
fi
if enabled course-brush; then
  spawn course-brush ru41 schedule run course-brush
fi
if enabled library; then
  spawn library ru41 library run
fi
if enabled zhihuishu-login; then
  spawn zhihuishu-login ru41 schedule run zhihuishu-login
fi
if enabled browser; then
  spawn browser /usr/local/bin/ru41-browserd
fi
if enabled sidecar; then
  spawn sidecar /usr/local/bin/ru41-sidecar serve \
    --host 127.0.0.1 --port 9100 \
    --data-dir "$ZHS_DATA" \
    --brush-bin /usr/local/bin/ru41-zhs-brush
fi
if enabled asr; then
  spawn asr "$ASR_DIR/venv/bin/uvicorn" --app-dir "$ASR_DIR" server:app \
    --host 127.0.0.1 --port 50001
fi

if [ "${#pids[@]}" -eq 0 ]; then
  log "没有启用任何服务（RU41_ALL_SERVICES 为空？）"
  exit 1
fi

# 等任意一个子进程退出（正常情况下只有容器被停才会到这里）。
wait -n "${pids[@]}"
log "有子进程退出，容器退出以便 docker 整体重启"
kill "${pids[@]}" 2>/dev/null
wait
