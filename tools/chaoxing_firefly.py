#!/usr/bin/env python3
"""超星萤火虫（cxfirefly.com）最小客户端：登录、聊天 SSE、技能、压测。

为什么单独放一个工具：
- 学习通已升级为「萤火虫」，Web 端是 `cxfirefly.com`，API 是同源 `/api/*`；
- 登录与学习通同一套账号，但 Cookie 域是 `.cxfirefly.com`，不能和学习通
  `.chaoxing.com` 的会话混用；
- 聊天走 SSE，压测要测 TTFT / 总耗时 / 并发成功率，不适合塞进业务代码。

凭证只从环境变量读取：
    RU41_XXT_PHONE
    RU41_XXT_PASSWORD
可选：
    RU41_FF_COOKIE   覆盖 Cookie 缓存路径（默认 ~/.cache/ru41-chaoxing/ff-cookies.json）

用法：
    python3 tools/chaoxing_firefly.py login
    python3 tools/chaoxing_firefly.py me
    python3 tools/chaoxing_firefly.py models
    python3 tools/chaoxing_firefly.py skills
    python3 tools/chaoxing_firefly.py chat "用一句话介绍你自己"
    python3 tools/chaoxing_firefly.py chat "润色这句话：I very like study." --skill 英语作文润色
    python3 tools/chaoxing_firefly.py chat "继续" --session <session_id>
    python3 tools/chaoxing_firefly.py sessions
    python3 tools/chaoxing_firefly.py delete-session <session_id>
    python3 tools/chaoxing_firefly.py clear-history --yes
    python3 tools/chaoxing_firefly.py stress --requests 10 --concurrency 5

依赖：requests、pycryptodome。
"""

from __future__ import annotations

import argparse
import base64
import concurrent.futures
import json
import os
import pathlib
import statistics
import sys
import time

import requests
from Crypto.Cipher import AES
from Crypto.Util.Padding import pad

BASE = "https://cxfirefly.com"
PASSPORT = "https://passport2.cxfirefly.com"
AES_KEY = AES_IV = b"u2oh6Vu^HWe4_AES"

DEFAULT_COOKIE = pathlib.Path.home() / ".cache" / "ru41-chaoxing" / "ff-cookies.json"


def _enc(value: str) -> str:
    cipher = AES.new(AES_KEY, AES.MODE_CBC, AES_IV)
    return base64.b64encode(cipher.encrypt(pad(value.encode(), 16))).decode()


def _cookie_path() -> pathlib.Path:
    return pathlib.Path(os.environ.get("RU41_FF_COOKIE", DEFAULT_COOKIE)).expanduser()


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
            "refer": "https%3A%2F%2Fcxfirefly.com%2F",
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


def session(reuse: bool = True) -> requests.Session:
    s = requests.Session()
    s.headers.update({"User-Agent": "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/120"})
    if reuse and _load_cookies(s):
        if me(s) is not None:
            return s
    return login()


def me(s: requests.Session):
    r = s.get(BASE + "/api/auth/me", timeout=20)
    data = r.json().get("data")
    return data or None


def models(s: requests.Session) -> dict[str, str]:
    rows = s.get(BASE + "/api/model/list", timeout=20).json()["data"]
    return {row["name"]: row["id"] for row in rows}


def skills(s: requests.Session) -> dict[str, str]:
    rows = s.get(BASE + "/api/skill/bound", timeout=20).json()["data"]["list"]
    return {row["name"]: row["id"] for row in rows}


def new_session(s: requests.Session, mode: str = "chat") -> str:
    r = s.post(BASE + "/api/sessions", json={"title": "ru41-cli", "mode": mode}, timeout=20)
    return r.json()["data"]["id"]


def history_titles(s: requests.Session, page_size: int = 100) -> list[dict]:
    rows: list[dict] = []
    page = 1
    while True:
        data = s.get(
            BASE + "/api/chat/history/titles", params={"page": page, "pageSize": page_size}, timeout=20
        ).json().get("data") or {}
        batch = data.get("records") or []
        rows.extend(batch)
        if not batch or len(rows) >= int(data.get("total", 0)):
            return rows
        page += 1


def delete_session(s: requests.Session, session_id: str) -> bool:
    r = s.delete(BASE + f"/api/sessions/chat/{session_id}", timeout=20)
    try:
        return r.json().get("code") == 0
    except Exception:
        return False


def chat(
    s: requests.Session,
    content: str,
    *,
    session_id: str | None = None,
    model: str | None = None,
    mode: str = "chat",
    thinking: bool = False,
    skill_ids: list[str] | None = None,
) -> dict:
    body = {
        "sessionId": session_id or new_session(s, mode),
        "content": content,
        "mode": mode,
        "thinking": thinking,
        "files": [],
        "skillIds": skill_ids or [],
        "knowledgeBaseIds": [],
        "knowledgeBaseNames": [],
    }
    if model:
        body["model"] = model
    t0 = time.monotonic()
    ttft = None
    text = ""
    events: dict[str, int] = {}
    error = None
    try:
        r = s.post(
            BASE + "/api/chat/stream",
            json=body,
            stream=True,
            timeout=180,
            headers={"Accept-Language": "zh-CN", "Content-Type": "application/json"},
        )
        if r.status_code != 200:
            return {"ok": False, "status": r.status_code, "error": r.text[:200], "total": time.monotonic() - t0}
        for raw in r.iter_lines(chunk_size=1024):
            if not raw:
                continue
            line = raw.decode("utf-8", "replace")
            if not line.startswith("data:"):
                continue
            try:
                event = json.loads(line[5:].strip())
            except Exception:
                continue
            kind = event.get("type")
            events[kind] = events.get(kind, 0) + 1
            if kind == "delta":
                if ttft is None:
                    ttft = time.monotonic() - t0
                text += event.get("content", "")
            elif kind == "done":
                if not text:
                    text = event.get("content", "")
                break
            elif kind in ("error", "failed"):
                error = event
    except Exception as exc:  # noqa: BLE001 - 工具脚本，错误要原样回报
        error = str(exc)
    return {
        "ok": error is None and bool(text),
        "ttft": ttft,
        "total": time.monotonic() - t0,
        "chars": len(text),
        "events": events,
        "error": error,
        "text": text,
    }


def _pct(values: list[float], p: float):
    if not values:
        return None
    values = sorted(values)
    idx = max(0, min(len(values) - 1, int(round((p / 100) * (len(values) - 1)))))
    return values[idx]


def summarize(name: str, rows: list[dict], wall: float | None = None) -> None:
    ok = [row for row in rows if row.get("ok")]
    ttft = [row["ttft"] for row in ok if row.get("ttft")]
    total = [row["total"] for row in ok]
    print(f"\n### {name}")
    if wall is not None:
        print(f"wall={wall:.2f}s")
    print(f"requests={len(rows)} ok={len(ok)} fail={len(rows) - len(ok)}")
    if ttft:
        print(f"TTFT  p50={_pct(ttft, 50):.2f}s p95={_pct(ttft, 95):.2f}s")
    if total:
        print(f"total p50={_pct(total, 50):.2f}s p95={_pct(total, 95):.2f}s max={max(total):.2f}s")
    for row in rows:
        if not row.get("ok"):
            print("  FAIL", row.get("status"), str(row.get("error"))[:160])


def cmd_stress(args: argparse.Namespace) -> None:
    s = session()
    model_map = models(s)
    model_id = model_map.get(args.model) or next(iter(model_map.values()))
    prompt = args.prompt

    seq = []
    for _ in range(args.requests):
        seq.append(chat(s, prompt, model=model_id))
    summarize(f"sequential {args.requests}x", seq)

    for conc in args.concurrency:
        def one(_i: int) -> dict:
            ss = session()
            return chat(ss, prompt, model=model_id)

        t0 = time.monotonic()
        with concurrent.futures.ThreadPoolExecutor(max_workers=conc) as pool:
            rows = list(pool.map(one, range(conc)))
        summarize(f"concurrent {conc}x", rows, time.monotonic() - t0)


def main() -> None:
    parser = argparse.ArgumentParser(description="超星萤火虫最小客户端")
    sub = parser.add_subparsers(dest="cmd", required=True)

    sub.add_parser("login", help="用 RU41_XXT_PHONE / RU41_XXT_PASSWORD 登录并缓存 Cookie")
    sub.add_parser("me", help="显示当前登录用户")
    sub.add_parser("models", help="列出可用模型")
    sub.add_parser("skills", help="列出已绑定技能")

    p_chat = sub.add_parser("chat", help="发一轮对话（SSE）")
    p_chat.add_argument("prompt")
    p_chat.add_argument("--session", help="沿用已有会话 id（多轮上下文）")
    p_chat.add_argument("--model", help="模型名，如 DeepSeek V4.1-Flash")
    p_chat.add_argument("--mode", default="chat", choices=["chat", "task"])
    p_chat.add_argument("--thinking", action="store_true")
    p_chat.add_argument("--skill", action="append", default=[], help="技能名，可重复")

    sub.add_parser("sessions", help="列出聊天历史（会话 id / 标题 / 时间）")
    p_del = sub.add_parser("delete-session", help="删除一个聊天会话")
    p_del.add_argument("session_id")
    p_clear = sub.add_parser("clear-history", help="清空全部聊天历史（需 --yes）")
    p_clear.add_argument("--yes", action="store_true", help="确认删除；缺省只列出")

    p_stress = sub.add_parser("stress", help="压测聊天接口")
    p_stress.add_argument("--requests", type=int, default=5, help="顺序请求数（默认 5）")
    p_stress.add_argument("--concurrency", type=int, nargs="+", default=[2, 5], help="并发档位")
    p_stress.add_argument("--model", help="模型名")
    p_stress.add_argument("--prompt", default="只回复两个字：收到")

    args = parser.parse_args()
    if args.cmd == "login":
        user = me(login())
        print(json.dumps(user, ensure_ascii=False, indent=2))
        return

    s = session()
    if args.cmd == "me":
        print(json.dumps(me(s), ensure_ascii=False, indent=2))
    elif args.cmd == "models":
        print(json.dumps(models(s), ensure_ascii=False, indent=2))
    elif args.cmd == "skills":
        print(json.dumps(skills(s), ensure_ascii=False, indent=2))
    elif args.cmd == "chat":
        model_map = models(s)
        skill_map = skills(s)
        missing = [name for name in args.skill if name not in skill_map]
        if missing:
            sys.exit(f"未找到技能：{missing}")
        result = chat(
            s,
            args.prompt,
            session_id=args.session,
            model=model_map.get(args.model),
            mode=args.mode,
            thinking=args.thinking,
            skill_ids=[skill_map[name] for name in args.skill],
        )
        print(result.get("text") or "")
        print(
            f"\n[ok={result['ok']} total={result['total']:.2f}s chars={result['chars']} events={result['events']}]",
            file=sys.stderr,
        )
    elif args.cmd == "sessions":
        for row in history_titles(s):
            print(row.get("session_id"), row.get("title"), row.get("created_at"))
    elif args.cmd == "delete-session":
        print("deleted" if delete_session(s, args.session_id) else "delete failed")
    elif args.cmd == "clear-history":
        rows = history_titles(s)
        print(f"历史会话：{len(rows)} 条")
        for row in rows[:20]:
            print(" ", row.get("session_id"), row.get("title"))
        if len(rows) > 20:
            print(f"  ... 其余 {len(rows) - 20} 条")
        if not args.yes:
            print("（预演，未删除；加 --yes 真删）")
            return
        deleted = sum(1 for row in rows if delete_session(s, row.get("session_id") or ""))
        print(f"已删除 {deleted}/{len(rows)}")
    elif args.cmd == "stress":
        cmd_stress(args)


if __name__ == "__main__":
    main()
