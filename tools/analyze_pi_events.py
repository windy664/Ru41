#!/usr/bin/env python3
"""分析 Pi 的 events.jsonl：最后发生了什么、token 用了多少、stop_reason 是什么。"""

import json
import sys
from collections import Counter

path = sys.argv[1]
types = Counter()
last = []
usage = {}
stop = None
roles = Counter()
tool_names = Counter()
texts = []

with open(path, encoding="utf-8", errors="replace") as fh:
    for line in fh:
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        t = ev.get("type") or ev.get("event") or "?"
        types[t] += 1
        last.append(ev)
        if len(last) > 40:
            last.pop(0)
        # 抓 stop / usage
        for key in ("stopReason", "stop_reason", "finishReason"):
            if ev.get(key):
                stop = (key, ev.get(key))
        if isinstance(ev.get("message"), dict):
            m = ev["message"]
            if m.get("stopReason"):
                stop = ("message.stopReason", m["stopReason"])
            if m.get("usage"):
                usage = m["usage"]
            if m.get("role"):
                roles[m["role"]] += 1
            content = m.get("content")
            if isinstance(content, list):
                for c in content:
                    if isinstance(c, dict):
                        if c.get("type") == "toolCall":
                            tool_names[c.get("name", "?")] += 1
                        if c.get("type") == "text" and c.get("text"):
                            texts.append(c["text"])

print("=== 事件类型统计（前 15）===")
for t, c in types.most_common(15):
    print(f"  {t}: {c}")
print("\n=== 消息角色 ===", dict(roles))
print("=== 工具调用统计 ===", dict(tool_names))
print("\n=== 最后的 usage ===", json.dumps(usage, ensure_ascii=False)[:600])
print("=== stop_reason ===", stop)
print(f"\n=== 文本块数 {len(texts)}，总长 {sum(len(t) for t in texts)} ===")
for t in texts[-4:]:
    print("  ...", repr(t[-400:]))
print("\n=== 最后 12 个事件（摘要）===")
for ev in last[-12:]:
    t = ev.get("type") or ev.get("event") or "?"
    s = json.dumps(ev, ensure_ascii=False)
    print(f"  [{t}] {s[:300]}")
