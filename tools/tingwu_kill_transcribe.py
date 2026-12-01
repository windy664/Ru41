#!/usr/bin/env python3
"""停掉容器里正在跑的 tingwu 转写进程（用 `sh -s` 喂 stdin，避免 pkill 匹配自己）。"""

import subprocess
import sys

CONTAINER = sys.argv[1] if len(sys.argv) > 1 else "ru41-mimo-worker"

script = """
pkill -9 -f "tingwu transcribe" || true
sleep 1
ps aux | grep "[t]ingwu transcribe" | head -3 || true
echo done
"""
result = subprocess.run(
    ["docker", "exec", "-i", CONTAINER, "sh", "-s"],
    input=script, capture_output=True, text=True,
)
print(result.stdout.strip() or result.stderr.strip())
