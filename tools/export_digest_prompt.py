#!/usr/bin/env python3
"""把 task 549 的 prompt 导出到文件，供对照实验用。"""
import sqlite3, sys

con = sqlite3.connect('/home/windy2/ru41-mimo-smoke/data/state.db')
row = list(con.execute('select prompt from tasks where id=549'))
if not row:
    print("没有 task 549")
    sys.exit(1)
p = row[0][0]
open('/tmp/digest_prompt.txt', 'w', encoding='utf-8').write(p)
print(f"prompt 长度 {len(p)} 字符")
print("---- 头 600 ----")
print(p[:600])
print("---- 尾 400 ----")
print(p[-400:])
