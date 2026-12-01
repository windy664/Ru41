#!/usr/bin/env python3
"""等生产复验任务（task 551）跑完，把关键证据打出来。

判据站在生产一侧：
  - 任务终态是 succeeded（不是 failed）⇒ 晚报能跑完；
  - run 目录里的 .pi-agent/models.json 有 maxTokens=65536 ⇒ 接线对；
  - Pi 事件流里 assistant 消息含 text 块（正文非空）⇒ 不是「思考烧光」；
  - stopReason 不是 length。

跑法（生产机）：python3 /tmp/wait_verify_task.py [task_id] [最长等待秒]
"""

import json
import sqlite3
import sys
import time
from pathlib import Path

STATE_DB = "/home/windy2/ru41-mimo-smoke/data/state.db"
RUNS = Path("/home/windy2/ru41-mimo-smoke/data/runs")


def task_row(task_id: int):
    con = sqlite3.connect(STATE_DB)
    cols = [r[1] for r in con.execute("PRAGMA table_info(tasks)")]
    rows = list(con.execute("select * from tasks where id=?", (task_id,)))
    con.close()
    if not rows:
        return None
    return dict(zip(cols, rows[0]))


def main() -> int:
    task_id = int(sys.argv[1]) if len(sys.argv) > 1 else 551
    deadline = time.time() + (int(sys.argv[2]) if len(sys.argv) > 2 else 3600)
    last = None
    while time.time() < deadline:
        row = task_row(task_id)
        if row:
            state = (row["status"], row["attempt_count"])
            if state != last:
                print(f"[{time.strftime('%H:%M:%S')}] status={row['status']} "
                      f"attempts={row['attempt_count']} err={str(row['last_error'])[:120]}",
                      flush=True)
                last = state
            if row["status"] in ("succeeded", "failed", "cancelled"):
                break
        time.sleep(20)
    else:
        print("等待超时")
        return 2

    row = task_row(task_id)
    print("\n=== 终态 ===")
    print("status:", row["status"])
    print("attempts:", row["attempt_count"])
    print("last_error:", row["last_error"])

    # run 目录与 models.json
    dirs = sorted(RUNS.glob(f"task-{task_id}-attempt-*"))
    print("\n=== run 目录 ===")
    for d in dirs:
        print(" ", d.name)
        models = d / ".pi-agent" / "models.json"
        if models.exists():
            try:
                data = json.loads(models.read_text(encoding="utf-8"))
                for pid, spec in (data.get("providers") or {}).items():
                    for m in spec.get("models", []):
                        print(f"    models.json: {pid}/{m.get('id')} "
                              f"maxTokens={m.get('maxTokens')} reasoning={m.get('reasoning')}")
            except Exception as error:
                print("    models.json 解析失败:", error)

        # 事件流：assistant 消息的内容块
        events = d / "events.jsonl"
        if not events.exists():
            continue
        stop = None
        usage = {}
        blocks = {}
        text_len = 0
        for line in events.read_text(encoding="utf-8", errors="replace").splitlines():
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
            if msg.get("stopReason"):
                stop = msg["stopReason"]
            if msg.get("usage"):
                usage = msg["usage"]
            content = msg.get("content")
            if isinstance(content, list):
                for blk in content:
                    if isinstance(blk, dict) and blk.get("type") == "text":
                        text_len += len(blk.get("text", ""))
                        blocks["text"] = blocks.get("text", 0) + 1
                    elif isinstance(blk, dict) and blk.get("type") == "thinking":
                        blocks["thinking"] = blocks.get("thinking", 0) + 1
        print(f"    事件流: stopReason={stop} usage={json.dumps(usage, ensure_ascii=False)} "
              f"内容块={blocks} 正文累计={text_len} 字")

    print("\n=== 结果 ===")
    ok = row["status"] == "succeeded"
    print("✅ 成功" if ok else f"❌ 未成功（{row['status']}）")
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
