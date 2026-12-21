#!/usr/bin/env python3
"""把 Ru41 的教务课表写进学习通「日程」（office.chaoxing.com）。

数据源：`.ru41/state.db`
    records.kind = 'jwxt_timetable'   # 课程/教室/星期/周次/节次
    records.kind = 'jwxt_meta'        # semester_start / section_times / class_duration_mins

目标接口（2026-12 实测）：
    GET  /data/apps/schedule/load?year=&month=&load=0
    GET  /data/apps/schedule/details?scheduleId=
    POST /data/apps/schedule/save              # JSON
    POST /data/apps/schedule/details/delete    # form scheduleId=

鉴权：只需要 office.chaoxing.com 的会话 Cookie（oa_uid/oa_enc/oa_deptid），
没有待办那套 todo_acount/todo_enc/todo_time。

默认**不写**，只打印将要创建/删除的内容；确认后加 `--apply`。

凭证：
    RU41_XXT_PHONE / RU41_XXT_PASSWORD
可选：
    RU41_CX_COOKIE   Cookie 缓存路径（默认 ~/.cache/ru41-chaoxing/cx-cookies.json）

用法：
    # 预演：整学期
    python3 tools/chaoxing_schedule_upload.py --weeks all
    # 真写：整学期，不加前缀
    python3 tools/chaoxing_schedule_upload.py --weeks all --apply
    # 只写第 17-19 周，加 [ru41] 前缀
    python3 tools/chaoxing_schedule_upload.py --weeks 17-19 --prefix "[ru41] " --apply
    # 清掉带某个前缀的日程（预演）
    python3 tools/chaoxing_schedule_upload.py --delete-prefix "[ru41] "
    # 真删
    python3 tools/chaoxing_schedule_upload.py --delete-prefix "[ru41] " --apply

依赖：requests、pycryptodome。
"""

from __future__ import annotations

import argparse
import base64
import datetime
import json
import os
import pathlib
import sqlite3
import sys
import time

import requests
from Crypto.Cipher import AES
from Crypto.Util.Padding import pad

AES_KEY = AES_IV = b"u2oh6Vu^HWe4_AES"
PASSPORT = "https://passport2.chaoxing.com"
OFFICE = "https://office.chaoxing.com"
DEFAULT_COOKIE = pathlib.Path.home() / ".cache" / "ru41-chaoxing" / "cx-cookies.json"


def _enc(value: str) -> str:
    return base64.b64encode(AES.new(AES_KEY, AES.MODE_CBC, AES_IV).encrypt(pad(value.encode(), 16))).decode()


def _cookie_path() -> pathlib.Path:
    return pathlib.Path(os.environ.get("RU41_CX_COOKIE", DEFAULT_COOKIE)).expanduser()


def _save_cookies(session: requests.Session) -> None:
    path = _cookie_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    rows = [{"domain": c.domain, "name": c.name, "value": c.value} for c in session.cookies]
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(rows, ensure_ascii=False))
    os.chmod(tmp, 0o600)
    tmp.replace(path)


def _load_cookies(session: requests.Session) -> bool:
    path = _cookie_path()
    if not path.exists():
        return False
    try:
        rows = json.loads(path.read_text())
    except Exception:
        return False
    for row in rows:
        session.cookies.set(row["name"], row["value"], domain=row["domain"])
    return bool(rows)


def _office_ok(session: requests.Session) -> bool:
    try:
        r = session.get(OFFICE + "/front/apps/schedule/index", timeout=20)
        return r.status_code == 200 and "我的日程" in r.text
    except Exception:
        return False


def login() -> requests.Session:
    phone = os.environ.get("RU41_XXT_PHONE")
    password = os.environ.get("RU41_XXT_PASSWORD")
    if not phone or not password:
        sys.exit("缺少 RU41_XXT_PHONE / RU41_XXT_PASSWORD")
    s = requests.Session()
    s.headers.update({"User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/120"})
    r = s.post(
        PASSPORT + "/fanyalogin",
        data={
            "fid": "-1",
            "uname": _enc(phone),
            "password": _enc(password),
            "refer": "https%3A%2F%2Fi.chaoxing.com",
            "t": "true",
            "forbidotherlogin": "0",
            "validate": "",
            "doubleFactorLogin": "0",
            "independentId": "0",
        },
        timeout=25,
    )
    try:
        data = r.json()
    except Exception:
        sys.exit(f"登录响应不是 JSON（HTTP {r.status_code}）")
    if data.get("status") is not True:
        sys.exit(f"登录失败：{data.get('msg2') or data}")
    _save_cookies(s)
    return s


def session() -> requests.Session:
    s = requests.Session()
    s.headers.update({"User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/120"})
    if _load_cookies(s) and _office_ok(s):
        return s
    s = login()
    if not _office_ok(s):
        sys.exit("登录成功但打不开 office 日程页，可能单位未开通 OA")
    _save_cookies(s)
    return s


def parse_weeks(text: str) -> set[int] | None:
    if not text or text == "all":
        return None
    out: set[int] = set()
    for part in text.split(","):
        part = part.strip()
        if "-" in part:
            a, b = part.split("-", 1)
            out.update(range(int(a), int(b) + 1))
        elif part:
            out.add(int(part))
    return out


def load_db(path: pathlib.Path):
    if not path.exists():
        sys.exit(f"数据库不存在：{path}")
    db = sqlite3.connect(path)
    tt_row = db.execute("select body from records where kind='jwxt_timetable'").fetchone()
    meta_row = db.execute("select body from records where kind='jwxt_meta'").fetchone()
    if not tt_row or not meta_row:
        sys.exit("数据库里缺少 jwxt_timetable / jwxt_meta")
    return json.loads(tt_row[0]), json.loads(meta_row[0])


def build_events(tt: dict, meta: dict, weeks: set[int] | None, prefix: str) -> list[dict]:
    start = datetime.date.fromisoformat(meta["semester_start"])
    times = meta["section_times"]
    duration = int(meta["class_duration_mins"])
    rows: dict[tuple[str, str], dict] = {}
    for meeting in tt["meetings"]:
        for week in meeting["weeks"]:
            if weeks is not None and week not in weeks:
                continue
            day = start + datetime.timedelta(days=(week - 1) * 7 + meeting["weekday"] - 1)
            start_time = times[meeting["start_section"] - 1]
            end_dt = datetime.datetime.strptime(times[meeting["end_section"] - 1], "%H:%M") + datetime.timedelta(
                minutes=duration
            )
            title = f"{prefix}{meeting['course']}"
            if meeting.get("classroom"):
                title += f" @{meeting['classroom']}"
            row = {
                "week": week,
                "day": day,
                "title": title,
                "start": f"{day.isoformat()} {start_time}:00",
                "end": f"{day.isoformat()} {end_dt.strftime('%H:%M')}:00",
            }
            rows[(row["title"], row["start"])] = row
    return sorted(rows.values(), key=lambda r: (r["start"], r["title"]))


def _load_month(s: requests.Session, year: int, month: int) -> list[dict]:
    """load 的窗口行为不稳定：同一个月换 load 值可能才有数据，逐个试。"""
    for load in ("0", "-1", "1"):
        try:
            r = s.get(
                OFFICE + "/data/apps/schedule/load",
                params={"year": str(year), "month": f"{month:02d}", "load": load},
                headers={"Referer": OFFICE + "/front/apps/schedule/index"},
                timeout=20,
            )
            data = (r.json().get("data") or {}).get("scheduleListMonth") or []
        except Exception:
            continue
        rows: list[dict] = []
        for block in data:
            for _day, items in block.items():
                rows.extend(items)
        if rows:
            return rows
    return []


def _months_between(first: datetime.date, last: datetime.date):
    year, month = first.year, first.month
    while (year, month) <= (last.year, last.month):
        yield year, month
        month += 1
        if month == 13:
            year, month = year + 1, 1


def delete_prefix(s: requests.Session, prefix: str, apply: bool) -> None:
    # 扫描 2026-2028 足够覆盖当前学期；可按需改宽
    seen: dict[int, dict] = {}
    for year in (2026, 2027):
        for month in range(1, 13):
            for item in _load_month(s, year, month):
                if item.get("id") and str(item.get("title", "")).startswith(prefix):
                    seen[int(item["id"])] = item
    print(f"匹配前缀 {prefix!r} 的日程：{len(seen)} 条")
    for item in sorted(seen.values(), key=lambda x: x.get("startTime", "")):
        print(" ", item.get("startTime"), item.get("title"), item.get("id"))
    if not apply:
        print("（预演，未删除；加 --apply 真删）")
        return
    deleted = 0
    for sid in seen:
        r = s.post(
            OFFICE + "/data/apps/schedule/details/delete",
            data={"scheduleId": str(sid)},
            headers={"Referer": OFFICE + "/front/apps/schedule/index"},
            timeout=20,
        )
        if r.json().get("success") is True:
            deleted += 1
    print(f"已删除 {deleted}/{len(seen)}")


def upload(s: requests.Session, events: list[dict], apply: bool) -> None:
    print(f"待写入 {len(events)} 条；{'写入' if apply else '预演，不写入'}")
    if not events:
        return
    cache: dict[tuple[int, int], set[tuple[str, str]]] = {}

    def existing(day: datetime.date) -> set[tuple[str, str]]:
        key = (day.year, day.month)
        if key not in cache:
            cache[key] = {
                (item.get("title"), item.get("startTime"))
                for item in _load_month(s, day.year, day.month)
                if item.get("title") and item.get("startTime")
            }
        return cache[key]

    created = skipped = failed = 0
    for event in events:
        key = (event["title"], event["start"])
        if key in existing(event["day"]):
            skipped += 1
            continue
        if not apply:
            print(" ", event["start"], "->", event["end"], event["title"])
            created += 1
            continue
        body = {
            "schedule": {
                "id": "",
                "title": event["title"],
                "quickTimeType": 0,
                "startTime": event["start"],
                "endTime": event["end"],
            },
            "scheduleUsers": [],
            "scheduleDepts": [],
            "scheduleDeleteDepts": [],
            "scheduleDeleteUsers": [],
        }
        r = s.post(
            OFFICE + "/data/apps/schedule/save",
            data=json.dumps(body),
            headers={"Referer": OFFICE + "/front/apps/schedule/index", "Content-Type": "application/json"},
            timeout=20,
        )
        if r.json().get("success") is True:
            created += 1
            existing(event["day"]).add(key)
        else:
            failed += 1
            print("  FAIL", event["start"], event["title"], r.text[:160])
        time.sleep(0.12)
    if apply:
        print(f"created={created} skipped={skipped} failed={failed}")
    else:
        print(f"dry-run: would_create={created} skipped={skipped}")


def main() -> None:
    ap = argparse.ArgumentParser(description="把 Ru41 课表写入学习通日程")
    ap.add_argument("--db", default=".ru41/state.db", help="state.db 路径（默认 .ru41/state.db）")
    ap.add_argument("--weeks", default="all", help="周次：all / 17-19 / 17,18,19")
    ap.add_argument("--prefix", default="", help="标题前缀，例如 '[ru41] '")
    ap.add_argument("--apply", action="store_true", help="真写；缺省只预演")
    ap.add_argument("--delete-prefix", help="删除标题以该前缀开头的日程（需配合 --apply 真删）")
    args = ap.parse_args()

    s = session()
    if args.delete_prefix is not None:
        delete_prefix(s, args.delete_prefix, args.apply)
        return

    tt, meta = load_db(pathlib.Path(args.db))
    events = build_events(tt, meta, parse_weeks(args.weeks), args.prefix)
    upload(s, events, args.apply)


if __name__ == "__main__":
    main()
