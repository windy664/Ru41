#!/usr/bin/env python3
"""在生产 worker 容器里入一个复验任务：用真实晚报 prompt，走真实任务链路。

要点：
  - **不加 --notify** ⇒ 终态不推 QQ/Telegram ⇒ 用户不会收到双投的晚报。
  - prompt 从文件读进 argv（不经 shell）⇒ 35KB 的引号/反引号不会被吃掉。
  - key 带 verify 后缀 ⇒ 不与生产 RSS 插件的 request_key 撞车。

跑法（生产机）：docker cp 本脚本进 ru41-mimo-worker，然后
    docker exec ru41-mimo-worker python3 /tmp/add_verify_task.py
"""

import subprocess
import sys
from pathlib import Path

PROMPT_PATH = Path("/tmp/digest_prompt.txt")
KEY = "pi:digest:verify:2026-12-01"


def main() -> int:
    if not PROMPT_PATH.exists():
        print(f"找不到 {PROMPT_PATH}", file=sys.stderr)
        return 1
    prompt = PROMPT_PATH.read_text(encoding="utf-8")
    print(f"prompt 长度 {len(prompt)} 字符")
    res = subprocess.run(
        [
            "ru41",
            "task",
            "add",
            "--backend",
            "pi",
            "--key",
            KEY,
            "--prompt",
            prompt,
        ],
        capture_output=True,
        text=True,
    )
    print("stdout:", res.stdout.strip()[:500])
    if res.stderr.strip():
        print("stderr:", res.stderr.strip()[:500], file=sys.stderr)
    return res.returncode


if __name__ == "__main__":
    sys.exit(main())
