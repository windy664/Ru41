#!/usr/bin/env python3
import sqlite3, json, datetime

con = sqlite3.connect('/home/windy2/ru41-mimo-smoke/data/state.db')
cols = [r[1] for r in con.execute('PRAGMA table_info(attempts)')]
print("attempts 表字段:", cols)
for r in con.execute('select * from attempts where id in (777,778,779) order by id'):
    a = dict(zip(cols, r))
    out = a.get('output') or a.get('result') or ''
    if isinstance(out, (dict, list)):
        out = json.dumps(out, ensure_ascii=False)
    out = str(out)
    print(f"\n--- attempt {a.get('id')} (task {a.get('task_id')}) ---")
    print("  status:", a.get('status'))
    print("  error:", str(a.get('error'))[:160])
    for k in cols:
        if k in ('output', 'result'):
            continue
        v = str(a.get(k))
        if v and v not in ('None',):
            print(f"  {k}: {v[:160]}")
    print(f"  输出长度: {len(out)} 字符")
    if out:
        print("  输出头部:", repr(out[:400]))
        print("  输出尾部:", repr(out[-400:]))
