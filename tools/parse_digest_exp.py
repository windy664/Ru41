#!/usr/bin/env python3
"""解析 digest 对照实验的 pi --print --mode json 输出。

只读 stdout 里的 JSON 行，统计 stopReason / usage / 内容块类型 / 工具调用数。
一次可以传多个 tag（对应 /tmp/digest_exp_<tag>.json）。
"""

import collections
import json
import sys


def parse(path):
    stop = None
    usage = {}
    blocks = collections.Counter()
    tools = 0
    msgs = []
    with open(path, encoding="utf-8", errors="replace") as fh:
        for line in fh:
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                ev = json.loads(line)
            except Exception:
                continue
            msg = ev.get("message")
            if not isinstance(msg, dict):
                continue
            content = msg.get("content")
            if isinstance(content, list):
                for blk in content:
                    if not isinstance(blk, dict):
                        continue
                    blocks[blk.get("type")] += 1
                    if blk.get("type") in ("toolCall", "tool_use"):
                        tools += 1
            if msg.get("stopReason"):
                stop = msg["stopReason"]
            if msg.get("usage"):
                usage = msg["usage"]
            if ev.get("type") == "message_end":
                text = 0
                thinking = 0
                kinds = []
                if isinstance(content, list):
                    for blk in content:
                        if not isinstance(blk, dict):
                            continue
                        kinds.append(blk.get("type"))
                        if blk.get("type") == "text":
                            text += len(blk.get("text", ""))
                        elif blk.get("type") == "thinking":
                            thinking += len(blk.get("thinking", ""))
                msgs.append((msg.get("role"), msg.get("stopReason"), text, thinking, kinds))
    return {
        "stop": stop,
        "output": usage.get("output"),
        "reasoning": usage.get("reasoning"),
        "input": usage.get("input"),
        "tools": tools,
        "blocks": dict(blocks),
        "msgs": msgs,
    }


def main():
    tags = sys.argv[1:] or ["A", "B", "C"]
    for tag in tags:
        path = f"/tmp/digest_exp_{tag}.json"
        try:
            r = parse(path)
        except FileNotFoundError:
            print(f"=== {tag}: 文件不存在")
            continue
        print(
            f"=== {tag}: stop={r['stop']} out={r['output']} reasoning={r['reasoning']} "
            f"in={r['input']} tool_calls={r['tools']}"
        )
        print("    blocks:", r["blocks"])
        for i, m in enumerate(r["msgs"]):
            print("    msg", i, m)
    return 0


if __name__ == "__main__":
    sys.exit(main())
