#!/usr/bin/env python3
"""给生产 ru41.toml 的某个段设置键值。

为什么要这个脚本而不是手改：
  - 生产配置改坏 = 30 个容器全挂（2026-11-30 教训：ssh 双引号 heredoc 把引号吃掉）。
  - 所以：**scp 过去 → 跑脚本 → 脚本自己用 tomllib 校验 → 校验不过就不写盘**。

只改指定段；段内已有的键一律不碰。已有同名键则替换其值。

用法：python3 set_pi_budget.py <toml 路径> <段名> [key=value ...]
     key=value 里的 value 是 TOML 标量字面量（整数/布尔/字符串）。
     例：set_pi_budget.py ru41.toml agent.pi max_tokens=65536
         set_pi_budget.py ru41.toml worker timeout_secs=1800
"""

import re
import sys
import tomllib
from pathlib import Path



def set_in_section(text: str, section: str, pairs: dict[str, str]) -> str:
    """在 [section] 段里设置 key=value；键已存在就替换其值行。"""
    lines = text.splitlines()
    # 找段头
    head = re.compile(rf"^\[{re.escape(section)}\]$")
    start = None
    for i, line in enumerate(lines):
        if head.match(line.strip()):
            start = i
            break
    if start is None:
        raise SystemExit(f"配置里没有 [{section}] 段")

    # 找段尾（下一个段头）
    end = len(lines)
    for i in range(start + 1, len(lines)):
        if re.match(r"^\[[^\]]+\]\s*$", lines[i].strip()):
            end = i
            break

    body = lines[start + 1 : end]
    for key, value in pairs.items():
        pattern = re.compile(rf"^\s*{re.escape(key)}\s*=")
        replaced = False
        for i, line in enumerate(body):
            if pattern.match(line):
                body[i] = f"{key} = {value}"
                replaced = True
                break
        if not replaced:
            body.append(f"{key} = {value}")

    # 段末留一个空行，别把新键和后面的段头挤在一起（能解析，但读着别扭）。
    while body and not body[-1].strip():
        body.pop()
    body.append("")

    return "\n".join(lines[: start + 1] + body + lines[end:]) + "\n"


def main() -> int:
    if len(sys.argv) < 3:
        print("用法：set_pi_budget.py <toml> <段名> [key=value ...]", file=sys.stderr)
        return 2
    path = Path(sys.argv[1])
    section = sys.argv[2]
    pairs = {}
    for arg in sys.argv[3:]:
        if "=" not in arg:
            print(f"参数格式应为 key=value：{arg}", file=sys.stderr)
            return 2
        key, value = arg.split("=", 1)
        pairs[key.strip()] = value.strip()

    original = path.read_text(encoding="utf-8")
    # 先确认原文件能解析（别拿一个本来就坏的配置去改）。
    try:
        tomllib.loads(original)
    except Exception as error:
        print(f"原配置本来就解析不了，中止：{error}", file=sys.stderr)
        return 1

    updated = set_in_section(original, section, pairs)
    # 改完必须能解析，且新键确实落到 agent.pi 段里。
    parsed = tomllib.loads(updated)
    # 段名 "agent.pi" ⇒ 顶层键 agent 的子键 pi；"worker" ⇒ 顶层键 worker。
    parts = section.split(".")
    got = parsed
    for part in parts:
        if not isinstance(got, dict) or part not in got:
            got = None
            break
        got = got[part]
    if got is None:
        print(f"段 [{section}] 解析后不存在，中止", file=sys.stderr)
        return 1
    for key, value in pairs.items():
        if key not in got:
            print(f"键 {key} 没落到 [{section}] 段，中止", file=sys.stderr)
            return 1
        print(f"{section}.{key} = {got[key]!r}（期望 {value}）")

    # 落盘前再解析一次（同一份文本，保证写下去的就是解析过的）。
    tomllib.loads(updated)
    path.write_text(updated, encoding="utf-8")
    print(f"已写入 {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
