#!/usr/bin/env bash
# `ru41-client --serve` 端到端冒烟（C1/C7）：
# 一个进程里起 API + （可选）引擎，前端直连 127.0.0.1。
#
# 判据：
#   1. 无令牌 401、带令牌 200；
#   2. 写入的待办能通过 HTTP 读回（同一份 SQLite）；
#   3. Ctrl-C 之后进程退出。
set -euo pipefail

bin="${1:-${RU41_CLIENT_BIN:-crates/ru41-client/target/release/ru41-client}}"
[[ -x "$bin" ]] || {
  echo "找不到 $bin：先 cargo build --release --manifest-path crates/ru41-client/Cargo.toml" >&2
  exit 1
}

work="$(mktemp -d)"
port=$((41000 + RANDOM % 1000))
token="local-smoke-token-0123456789abcdef"
pid=""
# Windows（git-bash）没有 POSIX SIGINT：Ctrl-C 不会让 Rust 进程退出，
# 只能用 taskkill 强制收掉；启动/HTTP/SQLite 判据照常。
windows=0
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) windows=1 ;; esac
stop_pid() {
  [[ -z "$pid" ]] && return 0
  if [[ "$windows" == 1 ]]; then
    # Git Bash 的 $! 是 MSYS pid，taskkill //PID 要的是 Windows pid，直接按镜像名收；
    # 也绝不 `wait`：MSYS 对原生进程的 wait 可能永远不返回（实测把 job 拖到 90 分钟超时）。
    taskkill //F //IM ru41-client.exe >/dev/null 2>&1 || true
    pid=""
    return 0
  fi
  kill -INT "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  pid=""
}
cleanup() {
  stop_pid
  rm -rf "$work"
}
trap cleanup EXIT

"$bin" --serve --db "$work/state.db" --port "$port" --token "$token" --no-engine \
  >"$work/serve.log" 2>&1 &
pid=$!

code=000
for _ in $(seq 1 50); do
  code=$(curl -s -o /dev/null -w '%{http_code}' \
    -H "Authorization: Bearer $token" \
    "http://127.0.0.1:$port/api/v1/status" || true)
  [[ "$code" == "200" ]] && break
  sleep 0.2
done
if [[ "$code" != "200" ]]; then
  echo "本地栈没起来（最后一次 $code）" >&2
  cat "$work/serve.log" >&2
  exit 1
fi

unauth=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$port/api/v1/status")
if [[ "$unauth" != "401" ]]; then
  echo "未认证请求应返回 401，实际 $unauth" >&2
  exit 1
fi

curl -s -X POST \
  -H "Authorization: Bearer $token" \
  -H 'content-type: application/json' \
  -d '{"title":"serve smoke"}' \
  "http://127.0.0.1:$port/api/v1/todos" >/dev/null

if ! curl -s -H "Authorization: Bearer $token" \
  "http://127.0.0.1:$port/api/v1/todos?view=all" | grep -q "serve smoke"; then
  echo "HTTP 没读回刚写入的待办" >&2
  exit 1
fi

if [[ "$windows" == 1 ]]; then
  echo "Windows 无 POSIX SIGINT：强制结束（启动/HTTP/读写已通过）"
  stop_pid
else
  kill -INT "$pid"
  for _ in $(seq 1 30); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
  done
  if kill -0 "$pid" 2>/dev/null; then
    echo "Ctrl-C 之后进程没有退出" >&2
    exit 1
  fi
  pid=""
fi
echo "serve smoke ok（端口 $port，单进程 API + SQLite）"
