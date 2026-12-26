#!/usr/bin/env python3
"""运行 sidecar 脚本，但先把浏览器启动换成连接 ru41-browserd。

用法（容器内）：
    python -u /scripts/ru41_run.py /scripts/collector.py
    python -u /scripts/ru41_run.py /scripts/serve.py --port 9100

只有在设置 RU41_BROWSER_CDP_URL 时才 patch；不设置则完全等同直接运行脚本。
"""
import os
import runpy
import sys

if os.environ.get("RU41_BROWSER_CDP_URL"):
    sys.path.insert(0, "/scripts")
    import ru41_browser_merge

    ru41_browser_merge.patch()

target = sys.argv[1]
sys.argv = sys.argv[1:]
runpy.run_path(target, run_name="__main__")
