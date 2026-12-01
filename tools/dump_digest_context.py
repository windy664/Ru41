#!/usr/bin/env python3
"""1) attempts 全表（只看 digest 类）；2) 生产 ru41.toml 的 agent/pi 配置（隐去密钥）。"""
import sqlite3, json, datetime, tomllib, os

con = sqlite3.connect('/home/windy2/ru41-mimo-smoke/data/state.db')
cols = [r[1] for r in con.execute('PRAGMA table_info(attempts)')]
print("=== attempts 766~779 ===")
for r in con.execute("select * from attempts where id >= 766 order by id"):
    a = dict(zip(cols, r))
    t = a.get('task_id')
    row = list(con.execute("select request_key from tasks where id=?", (t,)))
    rk = row[0][0] if row else ""
    tm = datetime.datetime.fromtimestamp(a.get('started_at') or 0).strftime('%m-%d %H:%M')
    print(f"{a['id']:>5} task={t:<4} {str(a.get('model')):<24} {str(a.get('status')):<10} "
          f"in={a.get('input_tokens') or 0:<6} out={a.get('output_tokens') or 0:<6} {tm} "
          f"{str(a.get('error'))[:52]}  [{rk}]")

print("\n=== 生产 ru41.toml: agent/pi ===")
d = tomllib.load(open('/home/windy2/ru41-mimo-smoke/ru41.toml', 'rb'))
agent = d.get('agent', {})
for k, v in agent.items():
    if k != 'pi':
        print(f"  {k} = {v}")
pi = agent.get('pi', {})
for k, v in pi.items():
    if k == 'providers':
        print("  providers:")
        for name, cfg in v.items():
            safe = {}
            for ck, cv in cfg.items():
                if isinstance(cv, str) and len(cv) > 24:
                    safe[ck] = f"<hidden {len(cv)} chars>"
                elif isinstance(cv, dict):
                    safe[ck] = {ck2: (f"<hidden {len(cv2)} chars>" if isinstance(cv2, str) and len(cv2) > 24 else cv2)
                                for ck2, cv2 in cv.items()}
                else:
                    safe[ck] = cv
            print(f"    {name}: {json.dumps(safe, ensure_ascii=False)}")
    else:
        print(f"  {k} = {v}")
