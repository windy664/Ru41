#!/usr/bin/env python3
"""把 campusrun 提交台账按时间排出来，回答一个问题：

**账号被服务端标记之后，提交到底还能不能成？**

判据站在生产一侧：
  - 台账 `campusrun.submit` 里每条有 error 字段 ⇒ 提交被拒；error=null ⇒ 提交成功。
  - 每条带 created_at（Unix 秒）⇒ 排成时间线，和「什么时候被标记」对齐。
  - 再对照 `campusrun.review` 里 flagged=true 的 rrid（判违规的时刻）。

跑法（生产机）：python3 /tmp/campusrun_submit_timeline.py
"""

import datetime
import json
import sqlite3
import sys

STATE_DB = "/home/windy2/ru41-mimo-smoke/data/state.db"


def main() -> int:
    con = sqlite3.connect(STATE_DB)
    rows = list(con.execute("select id, body from records where kind='campusrun.submit'"))
    print(f"=== 提交台账 {len(rows)} 条 ===\n")
    items = []
    for doc_id, body in rows:
        try:
            d = json.loads(body)
        except Exception:
            continue
        created = d.get("created_at")
        when = (
            datetime.datetime.fromtimestamp(created).strftime("%m-%d %H:%M")
            if created
            else "??"
        )
        err = d.get("error")
        if err and "标记为违规" in str(err):
            verdict = "❌ 被闸门拒（账号已标记）"
        elif err:
            verdict = f"❌ 失败：{str(err)[:60]}"
        else:
            verdict = "✅ 提交成功"
        items.append((created or 0, when, doc_id, d.get("distance_km"), verdict))

    for _, when, doc_id, km, verdict in sorted(items):
        print(f"{when}  doc {doc_id}  {km} km  {verdict}")

    # 被判违规的记录 + 它们被标记的时间
    print("\n=== 服务端判违规的记录（复查台账）===")
    for doc_id, body in con.execute(
        "select id, body from records where kind='campusrun.review'"
    ):
        try:
            d = json.loads(body)
        except Exception:
            continue
        if not d.get("flagged"):
            continue
        checked = d.get("checked_at")
        when = (
            datetime.datetime.fromtimestamp(checked / 1000).strftime("%m-%d %H:%M")
            if checked
            else "??"
        )
        print(f"  rrid {d.get('rrid')}  复查于 {when}  原因={d.get('cheat_reasons')}")

    # 判干净、且提交时间在第一条被判违规之后的记录
    print("\n=== 判干净且提交于首次标记之后的记录（= 标记后仍能提交成功的证据）===")
    flagged = []
    clean = []
    for doc_id, body in con.execute(
        "select id, body from records where kind='campusrun.review'"
    ):
        try:
            d = json.loads(body)
        except Exception:
            continue
        start = d.get("start_time")
        if d.get("flagged"):
            flagged.append((start or 0, d.get("rrid")))
        else:
            clean.append((start or 0, d.get("rrid"), d.get("distance_km")))
    if flagged:
        first_flag = min(flagged)[0]
        print(f"  最早被标记的记录起跑时间：{datetime.datetime.fromtimestamp(first_flag/1000).strftime('%m-%d %H:%M')}")
        for start, rrid, km in sorted(clean):
            if start and start > first_flag:
                print(
                    f"  ✅ rrid {rrid}  {km} km  起跑 "
                    f"{datetime.datetime.fromtimestamp(start/1000).strftime('%m-%d %H:%M')}  ← 在被标记之后"
                )
    return 0


if __name__ == "__main__":
    sys.exit(main())
