#!/usr/bin/env bash
# 取 jwxt 插件当前的 CAS TGT（学习平台登录要借它）。
# 宿主机直接读 jwxt 的会话文件，不再经 docker exec。
set -euo pipefail

FILE=${RU41_JWXT_SESSION_FILE:-/data/jwxt/session.json}
python3 - "$FILE" <<'PY'
import json
import sys

try:
    with open(sys.argv[1]) as fh:
        print(json.load(fh).get("cas_tgt", ""))
except Exception:
    print("")
PY
