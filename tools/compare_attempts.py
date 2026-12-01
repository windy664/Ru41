#!/usr/bin/env python3
"""对比：最近若干 attempt 的模型 / 输出 token / 停止原因，看是不是换模型导致的回归。"""

import sqlite3, json, datetime

con = sqlite3.connect('/home/windy2/ru41-mimo-smoke/data/state.db')
cols = [r[1] for r in con.execute('PRAGMA table_info(attempts)')]
print(f"{'attempt':>8} {'task':>5} {'model':<26} {'status':<10} {'in':>7} {'out':>7} {'time':<8} err")
for r in con.execute("select * from attempts where id >= 740 order by id"):
    a = dict(zip(cols, r))
    t = a.get('task_id')
    rk = ""
    if t:
        row = list(con.execute("select request_key from tasks where id=?", (t,)))
        rk = row[0][0] if row else ""
    tm = datetime.datetime.fromtimestamp(a.get('started_at') or 0).strftime('%m-%d %H:%M')
    print(f"{a['id']:>8} {t:>5} {str(a.get('model')):<26} {str(a.get('status')):<10} "
          f"{a.get('input_tokens') or 0:>7} {a.get('output_tokens') or 0:>7} {tm:<8} "
          f"{str(a.get('error'))[:60]}  [{rk}]")
