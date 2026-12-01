#!/usr/bin/env python3
"""恢复 ru41-lecture 容器（带 /vault 挂载）。

参数来自 roll 前的 inspect 备份：
/home/windy2/ru41-mimo-smoke/deploy/inspect-lecture-before-vault.json
"""

import subprocess
import sys

CMD = [
    "docker", "run", "-d", "--name", "ru41-lecture",
    "--restart", "unless-stopped",
    "--network", "ru41-net",
    "--user", "node",
    "-w", "/home/node",
    "-e", "CODEX_HOME=/data/codex",
    "-e", "TZ=Asia/Shanghai",
    "-e", "NODE_VERSION=22.23.4",
    "-e", "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    "-e", "YARN_VERSION=1.22.22",
    "-e", "RU41_LECTURE_ASR_KEY=local-whisper",
    "-e", "HOME=/home/node",
    "-v", "/home/windy2/ru41-mimo-smoke/skills:/usr/share/ru41/plugins:ro",
    "-v", "/home/windy2/ru41-mimo-smoke/data:/data",
    "-v", "/home/windy2/ru41-mimo-smoke:/etc/ru41",
    "-v", "/home/windy2/obsidian-vault:/vault:rw",
    "--entrypoint", "/usr/local/bin/ru41",
    "ru41:local",
    "--config", "/etc/ru41/ru41.toml",
    "--db", "/data/state.db",
    "schedule", "run", "lecture",
]


def main():
    subprocess.run(["docker", "rm", "-f", "ru41-lecture"], capture_output=True, text=True)
    result = subprocess.run(CMD, capture_output=True, text=True)
    print("stdout:", result.stdout.strip())
    print("stderr:", result.stderr.strip()[:600])
    if result.returncode != 0:
        return 1
    check = subprocess.run(
        ["docker", "ps", "--filter", "name=ru41-lecture", "--format", "{{.Names}} | {{.Status}}"],
        capture_output=True, text=True,
    )
    print("状态:", check.stdout.strip() or "（未在运行！）")
    return 0 if check.stdout.strip() else 1


if __name__ == "__main__":
    sys.exit(main())
