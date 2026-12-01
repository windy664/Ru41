#!/usr/bin/env python3
"""严谨解析 digest 对照实验输出：只信 message_end 事件。

为什么要这么严：
  - `message_update` 事件里的 content 是**累积**的完整数组 ⇒ 直接累加会重复计数；
  - `message_update` 的 usage 是流式增量/累计值 ⇒ 中途取值会失真。
  ⇒ 只取 message_end 里的最终 usage 和最终内容块。

口径：每组给出 stopReason / output / reasoning / 正文长度 / 思考长度 / 工具调用数。
"""

import json
import sys


def parse(path):
    stop = None
    usage = {}
    text_len = 0
    thinking_len = 0
    tool_calls = 0
    kinds = []
    with open(path, encoding="utf-8", errors="replace") as fh:
        for line in fh:
            line = line.strip()
            if not line.startswith("{"):
                continue
            try:
                ev = json.loads(line)
            except Exception:
                continue
            if ev.get("type") != "message_end":
                continue
            msg = ev.get("message")
            if not isinstance(msg, dict):
                continue
            if msg.get("stopReason"):
                stop = msg["stopReason"]
            if msg.get("usage"):
                usage = msg["usage"]
            content = msg.get("content")
            if not isinstance(content, list):
                continue
            kinds = [b.get("type") for b in content if isinstance(b, dict)]
            for blk in content:
                if not isinstance(blk, dict):
                    continue
                if blk.get("type") == "text":
                    text_len += len(blk.get("text", ""))
                elif blk.get("type") == "thinking":
                    thinking_len += len(blk.get("thinking", ""))
                elif blk.get("type") in ("toolCall", "tool_use"):
                    tool_calls += 1
    return {
        "stop": stop,
        "output": usage.get("output"),
        "reasoning": usage.get("reasoning"),
        "input": usage.get("input"),
        "text_len": text_len,
        "thinking_len": thinking_len,
        "tool_calls": tool_calls,
        "kinds": kinds,
    }


def main():
    paths = sys.argv[1:]
    if not paths:
        print("用法：parse_digest_exp_strict.py <file.json ...>")
        return 2
    for path in paths:
        try:
            r = parse(path)
        except FileNotFoundError:
            print(f"=== {path}: 文件不存在")
            continue
        ok = "✅" if r["stop"] == "stop" else "❌"
        print(
            f"{ok} {path}: stop={r['stop']} out={r['output']} reasoning={r['reasoning']} "
            f"in={r['input']} 正文{ r['text_len'] }字 思考{ r['thinking_len'] }字 "
            f"工具{r['tool_calls']}次 blocks={r['kinds']}"
        )
    return 0


if __name__ == "__main__":
    sys.exit(main())
