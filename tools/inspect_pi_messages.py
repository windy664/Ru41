#!/usr/bin/env python3
"""看 3 条 assistant message 各自的内容与 stopReason。"""
import json, sys

path = sys.argv[1]
msgs = []
with open(path, encoding="utf-8", errors="replace") as fh:
    for line in fh:
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        if ev.get("type") in ("message_start", "message_end", "agent_end"):
            m = ev.get("message")
            if isinstance(m, dict):
                content = m.get("content")
                kinds = [c.get("type") for c in content] if isinstance(content, list) else type(content).__name__
                txt = ""
                if isinstance(content, list):
                    for c in content:
                        if isinstance(c, dict) and c.get("type") == "text":
                            txt += c.get("text", "")
                print(f"[{ev['type']}] role={m.get('role')} stopReason={m.get('stopReason')} "
                      f"blocks={kinds} usage_out={(m.get('usage') or {}).get('output')} "
                      f"reasoning={(m.get('usage') or {}).get('reasoning')} text_len={len(txt)}")
                if txt:
                    print("    text:", repr(txt[:200]))
                think = ""
                if isinstance(content, list):
                    for c in content:
                        if isinstance(c, dict) and c.get("type") == "thinking":
                            think += c.get("thinking", "")
                if think:
                    print(f"    thinking({len(think)}字):", repr(think[:300]))
                    print("    thinking 尾部:", repr(think[-300:]))
