#!/usr/bin/env python3
"""算校园跑记录的**真实步幅**（距离 ÷ 步数），对比「被判违规」与「判干净」两组。

为什么算步幅：Ru41 的 brush 脚本用步幅做提交前自检门限
（MIN_STRIDE_M=0.85 / MAX_STRIDE_M=1.03），统计依据是：
被判违规的 3 条步幅 1.085/1.077/1.064 m，判干净的 8 条 0.911~1.007 m，中间是空的。

本脚本独立复核这个判据（判据自己会错 ⇒ 要有独立实现来对账）：
直接从 pace-forge 控制台拿记录详情，算 distance/steps。

跑法（生产机 / worker 容器内）：
    python3 /tmp/campusrun_stride.py
"""

import json
import os
import re
import subprocess
import sys
import urllib.request

CONSOLE = os.environ.get("PACE_CONSOLE", "http://172.20.0.1:9999")
CONTAINER = "ru41-mimo-worker"


def console_token():
    """拿控制台口令：优先容器 env，其次宿主 9999 端口的 /api/accounts/login-all。"""
    env = os.environ.get("PACE_FORGE_TOKEN")
    if env:
        return env
    try:
        out = subprocess.run(
            ["docker", "exec", CONTAINER, "sh", "-c", "printenv PACE_FORGE_TOKEN"],
            capture_output=True,
            text=True,
            timeout=30,
        )
        token = out.stdout.strip()
        if token:
            return token
    except Exception:
        pass
    return ""


def api(path, token):
    req = urllib.request.Request(f"{CONSOLE}{path}", headers={"X-Pace-Token": token})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode("utf-8"))


def records(token):
    data = api("/api/records", token)
    items = data.get("data") if isinstance(data, dict) else data
    if isinstance(items, dict):
        items = items.get("list") or items.get("records") or []
    return items or []


def detail(rrid, token):
    try:
        return api(f"/api/record/{rrid}", token)
    except Exception:
        return {}


def find_steps(payload):
    """在记录详情里找步数字段（不同版本字段名不一样，挨个试）。"""
    blob = json.dumps(payload, ensure_ascii=False)
    for key in ("stepCount", "steps", "stepNum", "totalSteps", "runSteps"):
        m = re.search(rf'"{key}"\s*:\s*(\d+)', blob)
        if m:
            return int(m.group(1)), key
    return None, None


def find_distance(payload):
    for key in ("distance", "distanceKm", "totalDistance", "realDistance", "mileage"):
        m = re.search(rf'"{key}"\s*:\s*([0-9.]+)', json.dumps(payload, ensure_ascii=False))
        if m:
            return float(m.group(1))
    return None


def main() -> int:
    token = console_token()
    if not token:
        print("拿不到控制台口令", file=sys.stderr)
        return 1
    recs = records(token)
    print(f"共 {len(recs)} 条记录")
    rows = []
    for r in recs[:20]:
        rrid = str(r.get("id") or r.get("rrid") or "")
        if not rrid:
            continue
        d = detail(rrid, token)
        steps, skey = find_steps(d)
        dist = find_distance(d)
        if not steps or not dist:
            continue
        # distance 单位：米（>1000 明显是米）；小于 1000 时按米处理（3km 跑不会 <1km）
        meters = dist if dist > 100 else dist * 1000
        stride = meters / steps
        start = r.get("startTime") or r.get("start_time") or r.get("gpsStartTime") or ""
        rows.append((rrid, str(start)[:16], meters, steps, stride, r.get("status")))
    print(f"\n{'rrid':<14}{'开始时间':<18}{'距离m':>9}{'步数':>8}{'步幅m':>9}  状态")
    for rrid, start, meters, steps, stride, st in rows:
        mark = ""
        if stride > 1.03:
            mark = "  ⚠️ 越界(>1.03)"
        elif stride < 0.85:
            mark = "  ⚠️ 越界(<0.85)"
        print(f"{rrid:<14}{start:<18}{meters:>9.1f}{steps:>8}{stride:>9.4f}  {st}{mark}")
    if rows:
        ss = [r[4] for r in rows]
        print(f"\n步幅范围 {min(ss):.4f} ~ {max(ss):.4f}（判干净的区间是 0.911~1.007）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
