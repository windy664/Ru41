"""sidecar 服务模式: 给 ru41 调用的 HTTP 接口。

为什么要有这一层(2026-11-24, 2026-12-27 更新):
    2026-12-27 起刷课由纯 Rust 的 scripts/ru41-zhs-brush 执行（协议直连，
    不再开浏览器/Playwright）。本文件只保留 HTTP 调度与状态：
    ru41 插件通过内网调它触发刷课，serve.py 再调 Rust CLI 并读写 brush_log/targets。
    分工 —— **ru41 负责「什么时候刷 / 汇报 / 通知」, 本服务负责「调度 + 状态」,
    Rust CLI 负责「真的刷」**。

端点:
    GET  /health           -> {"ok": true, "busy": bool}
    GET  /status           -> 目标清单 + 上一轮结果 + 报告摘要
    POST /brush            -> 跑一轮刷课(同步, 返回摘要); 正在刷时返回 409
    POST /targets/refresh  -> 重算目标清单(跑 plan_targets.py)

红线:
    - 一次只跑一轮(进程内锁): 两轮叠着开会同时开浏览器, 把 cookies 踩坏
      (挂机中途续期、采集读到半张表, 2026-11-21 踩过)。
    - 只刷「目标清单」里的课, 不自己挑 —— 挑课是 plan_targets.py 的事。
    - 不碰小测/作业/辩论(那是刷课脚本自己的事, 这里只是调度)。

跑法(容器内, 常驻):
    DISPLAY=:99 python -u /scripts/serve.py --port 9100
"""
from __future__ import annotations

import argparse
import asyncio
import json
import os
import subprocess
import sys
import threading
import time
from datetime import datetime, timedelta, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, "/app")
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import brush_log  # noqa: E402  —— 纯 stdlib, 轮次结论与「该不该刷」判定都靠它

DATA_DIR = Path(os.environ.get("SIDECAR_DATA", "/app/data"))
TARGETS_PATH = DATA_DIR / "targets.json"
BRUSH_LOG_PATH = DATA_DIR / "brush_log.json"
REPORT_PATH = DATA_DIR / "report.json"
STATE_PATH = DATA_DIR / "serve_state.json"

# 判定「今天该不该刷」统一在 sidecar 侧做, ru41 那边不自己算日期 ——
# 容器时区是 UTC, 宿主/ru41 是 CST, 两边各算各的必然错开一天。
# 旧 Python brush_courses 写 brush_log.generated_at 用的是容器本地时间(UTC),
# 这里解析成 UTC 再换算到 CST 比较。
try:
    from zoneinfo import ZoneInfo

    LOCAL_TZ = ZoneInfo(os.environ.get("SIDECAR_TZ", "Asia/Shanghai"))
except Exception:  # noqa: BLE001
    LOCAL_TZ = timezone(timedelta(hours=8))

# 每天几点开始刷(CST 本地时间)。之前 sidecar 的 systemd timer 是 19:00。
DEFAULT_DAILY_HOUR = int(os.environ.get("SIDECAR_DAILY_HOUR", "19"))
# 凌晨几点之前的那一轮算「昨天深夜的」，不占用当天的刷课窗口（见 due_decision）。
LATE_NIGHT_CUTOFF_HOUR = int(os.environ.get("SIDECAR_LATE_NIGHT_CUTOFF_HOUR", "6"))

# 进程内锁: 一次只跑一轮
BRUSH_LOCK = threading.Lock()


def log(message: str) -> None:
    print(f"[serve] {datetime.now():%F %T} {message}", flush=True)


def read_json(path: Path, default=None):
    try:
        with path.open(encoding="utf-8") as handle:
            return json.load(handle)
    except Exception:
        return default


def write_json(path: Path, data) -> None:
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("w", encoding="utf-8") as handle:
            json.dump(data, handle, ensure_ascii=False, indent=1)
    except Exception as exc:  # noqa: BLE001
        log(f"写 {path} 失败: {exc}")


def course_summary() -> list[dict]:
    """目标清单里的课(挑课的逻辑在 plan_targets.py, 这里只读)。"""
    data = read_json(TARGETS_PATH, {}) or {}
    out = []
    for course in data.get("courses", []) or []:
        out.append(
            {
                "title": course.get("title"),
                "engine": course.get("engine"),
                "progress": course.get("progress"),
                "url": course.get("url"),
            }
        )
    return out


def local_now() -> datetime:
    """本地时间(CST)。容器时区是 UTC, 判断「今天」必须换算。"""
    return datetime.now(LOCAL_TZ)


def parse_generated_at(raw: str | None) -> datetime | None:
    """brush_log.generated_at → 带时区的本地时间。

    brush_courses 用 time.strftime 写, 是容器本地时间(UTC)且不带时区标记,
    所以按 UTC 解析再换算到本地。
    """
    if not raw:
        return None
    try:
        naive = datetime.strptime(raw.strip()[:19], "%Y-%m-%d %H:%M:%S")
    except Exception:
        return None
    return naive.replace(tzinfo=timezone.utc).astimezone(LOCAL_TZ)


def cst_stamp(raw: str | None) -> str | None:
    """容器本地(UTC)时间串 → 本地时间(CST)串，给 /status 暴露用。

    brush_log.generated_at 由 旧 Python brush_courses 用 time.strftime 写(容器本地=UTC),
    原样透出去会被读成北京时间, 差 8 小时(2026-11-27 实测: 实际 20:49 跑完的
    那轮, /status 显示成 12:49)。

    只用于 brush_log 派生的字段; report.generated_at / targets.generated_at
    来自 collector, 已经是北京时间(见 collector.now_ts), 不能再转一次。
    """
    parsed = parse_generated_at(raw)
    return parsed.strftime("%Y-%m-%d %H:%M:%S") if parsed else raw


def round_view(round_log: dict) -> dict:
    """最近一次刷课尝试的对外视图(插件渲染用)。

    ⭐ 这一层是「通知不失真」的关键(2026-11-30):
    以前只暴露 generated_at + results, 插件无从判断这轮是**今天跑的**还是
    **上一轮的旧数据** ⇒ 把 11-28 的结果渲染成「本轮」。
    现在把结论(outcome)、日期(round_date)、原因(reason)都带上,
    插件自己就能说清「本轮干了什么 / 上一轮是哪天」。
    """
    outcome = brush_log.round_outcome(round_log)
    parsed = parse_generated_at(round_log.get("generated_at"))
    return {
        "generated_at": cst_stamp(round_log.get("generated_at")),
        "round_date": parsed.strftime("%Y-%m-%d") if parsed else None,
        "outcome": outcome,
        "skipped": outcome == brush_log.OUTCOME_NOTHING,
        "reason": round_log.get("reason"),
        "targets_generated_at": round_log.get("targets_generated_at"),
        "results": [
            {
                "title": r.get("title"),
                "watched": len(r.get("watched") or []),
                # 浏览(PDF/PPT 等文档)的个数 —— 以前这个字段**根本没暴露**,
                # 于是「浏览了 7 份文档」被渲染成「看了 0 项」。
                "browsed": len(r.get("browsed") or []),
                "failed": len(r.get("failed") or []),
                "error": r.get("error"),
                "progress_after": r.get("progress_after"),
            }
            for r in (round_log.get("results") or [])
        ],
    }


def report_courses(report: dict) -> list[dict]:
    """平台侧采集到的每门课的状态(标题 / 进度 / 内容有没有发布)。

    插件拿它回答用户真正关心的问题「**全看完了吗**」——
    content_published 只是「内容已发布、现在可以刷」, **不是「已学完」**。
    """
    out = []
    for course in report.get("courses") or []:
        if not isinstance(course, dict):
            continue
        out.append(
            {
                "title": course.get("title"),
                "platform": course.get("platform"),
                "progress": course.get("progress"),
                "content_published": course.get("content_published"),
            }
        )
    return out


def due_decision(round_log: dict, targets: dict | None = None) -> tuple[bool, str]:
    """今天该不该刷一轮。返回 (该刷, 理由)。

    判据:
      1. 正在刷 → 不该(上轮还没结束);
      2. 最后一轮就是今天(CST)→ 不该(一天一轮, 够了);
      3. 现在还没到每天的开工点 → 不该;
      4. 其余 → 该刷。
    ⚠️ 「凌晨那一轮」不算今天刷过(2026-11-26 实测踩到):
    上一轮跑在 23:52→00:52 跨了零点, generated_at 落在 00:52,
    于是「今天已经刷过一轮」成立 → 当天 19:00 的窗口被吃掉, 整天不再刷。判据收紧成:
    最后一轮的**时刻**落在凌晨(默认 06:00 前)时, 视作「昨天深夜那轮」, 不占用今天的窗口。

    ⭐ 2026-11-30 加: 「今天这一轮干了什么」也参与判定:
      * brushed       → 占了今天的窗口, 不再刷(一天一轮);
      * nothing_to_do → 也占窗口(没什么可刷就是今天的结论), **但清单变了就再刷**;
      * failed        → **不占**窗口 ⇒ 下一轮重试(故障不该让一整天不刷)。
    """
    if BRUSH_LOCK.locked():
        return False, "上一轮还没跑完"
    now = local_now()
    last = parse_generated_at(round_log.get("generated_at"))
    outcome = brush_log.round_outcome(round_log)
    last_targets = round_log.get("targets_generated_at")
    current_targets = (targets or {}).get("generated_at")

    if last is not None and last.date() == now.date() and last.hour >= LATE_NIGHT_CUTOFF_HOUR:
        if outcome == brush_log.OUTCOME_FAILED:
            return True, f"上一轮没跑成（{last:%m-%d %H:%M}），该重试"
        if outcome == brush_log.OUTCOME_NOTHING:
            if current_targets and last_targets and current_targets != last_targets:
                return True, f"目标清单有更新（{current_targets}），该刷"
            return False, f"今天已经查过：没有要刷的课（{last:%m-%d %H:%M}）"
        return False, f"今天已经刷过一轮（{last:%m-%d %H:%M}）"
    if now.hour < DEFAULT_DAILY_HOUR:
        return False, f"还没到开工点（{DEFAULT_DAILY_HOUR} 点，现在 {now:%H:%M}）"
    if last is not None:
        if last.date() == now.date():
            return True, f"凌晨 {last:%m-%d %H:%M} 那轮不算今天，今天该刷"
        return True, f"上次是 {last:%m-%d %H:%M}，今天该刷"
    return True, "还没刷过，今天该刷"


def status_payload() -> dict:
    targets = read_json(TARGETS_PATH, {}) or {}
    brush_log_data = read_json(BRUSH_LOG_PATH, {}) or {}
    report = read_json(REPORT_PATH, {}) or {}
    courses = report.get("courses") or []
    ready = [c.get("title") for c in courses if c.get("content_published") is True]
    due, due_reason = due_decision(brush_log_data, targets)
    now = local_now()
    return {
        "ok": True,
        "busy": BRUSH_LOCK.locked(),
        "now_local": now.strftime("%Y-%m-%d %H:%M:%S"),
        "timezone": str(LOCAL_TZ),
        "due": due,
        "due_reason": due_reason,
        "daily_hour": DEFAULT_DAILY_HOUR,
        "generated_at": cst_stamp(brush_log_data.get("generated_at")),
        "targets_generated_at": targets.get("generated_at"),
        "courses": course_summary(),
        "last_round": round_view(brush_log_data),
        "report": {
            "generated_at": report.get("generated_at"),
            "login_ok": report.get("login_ok"),
            "courses": len(courses),
            "tasks": len(report.get("tasks") or []),
            "content_ready": ready,
            # 每门课的状态(进度/内容是否发布) —— 用来回答「全看完了吗」。
            "course_states": report_courses(report),
        },
    }


def run_brush(total_minutes: int, max_courses: int) -> dict:
    """跑一轮刷课。返回摘要。"""
    if not BRUSH_LOCK.acquire(blocking=False):
        return {"ok": False, "error": "上一轮还没跑完"}
    started = time.time()
    try:
        # 2026-12-27: 刷课已换成 Rust（crates/ru41-zhs-brush），不再 import
        # Python brush / Playwright（相关脚本已于 2026-12-27 删除）。serve.py 只负责调度与状态。
        bin_path = os.environ.get("RU41_ZHS_BRUSH_BIN", "/scripts/ru41-zhs-brush")
        per_course = int(os.environ.get("SIDECAR_PER_COURSE_MINUTES", "30"))
        cmd = [
            bin_path,
            "--cookies", str(DATA_DIR / "cookies.json"),
            "brush-targets",
            "--targets", str(TARGETS_PATH),
            "--log", str(BRUSH_LOG_PATH),
            "--total-minutes", str(total_minutes),
            "--max-courses", str(max_courses or 0),
            "--limit-min", str(per_course),
        ]
        log(f"开始刷课(Rust): {cmd}")
        timeout = max(900, total_minutes * 60 + 900)
        result = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, cwd="/app")
        elapsed = int(time.time() - started)
        tail = ((result.stdout or "") + (result.stderr or ""))[-1200:]
        log(f"刷课结束, 退出码 {result.returncode}, 用时 {elapsed} 秒; {tail}")
        return {
            "ok": result.returncode == 0,
            "exit_code": result.returncode,
            "elapsed_secs": elapsed,
            **({} if result.returncode == 0 else {"error": tail[:300]}),
        }
    except Exception as exc:  # noqa: BLE001
        log(f"刷课异常: {exc}")
        return {"ok": False, "error": str(exc)[:300]}
    finally:
        BRUSH_LOCK.release()


def refresh_targets() -> dict:
    """重算目标清单(跑 plan_targets.py)。"""
    try:
        result = subprocess.run(
            [sys.executable, "-u", "/scripts/plan_targets.py"],
            capture_output=True,
            text=True,
            timeout=600,
            cwd="/app",
        )
        log(f"plan_targets 退出码 {result.returncode}")
        tail = (result.stdout or "")[-800:]
        return {"ok": result.returncode == 0, "output": tail}
    except Exception as exc:  # noqa: BLE001
        log(f"plan_targets 异常: {exc}")
        return {"ok": False, "error": str(exc)[:300]}


class Handler(BaseHTTPRequestHandler):
    server_version = "ru41-sidecar/1"

    def _send(self, code: int, payload: dict) -> None:
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self) -> None:  # noqa: N802
        path = self.path.split("?")[0].rstrip("/") or "/"
        if path in ("/", "/health"):
            self._send(200, {"ok": True, "busy": BRUSH_LOCK.locked()})
        elif path == "/status":
            self._send(200, status_payload())
        else:
            self._send(404, {"ok": False, "error": f"未知路径 {path}"})

    def do_POST(self) -> None:  # noqa: N802
        path = self.path.split("?")[0].rstrip("/") or "/"
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b"{}"
        try:
            body = json.loads(raw or b"{}")
        except Exception:
            body = {}

        if path == "/brush":
            if BRUSH_LOCK.locked():
                self._send(409, {"ok": False, "error": "上一轮还没跑完"})
                return
            total_minutes = int(body.get("total_minutes") or 120)
            max_courses = int(body.get("max_courses") or 0)
            result = run_brush(total_minutes, max_courses)
            result["status"] = status_payload()
            self._send(200 if result.get("ok") else 500, result)
        elif path == "/targets/refresh":
            result = refresh_targets()
            result["status"] = status_payload()
            self._send(200 if result.get("ok") else 500, result)
        else:
            self._send(404, {"ok": False, "error": f"未知路径 {path}"})

    def log_message(self, fmt: str, *args) -> None:  # noqa: ANN002
        log("http " + (fmt % args))


def main() -> int:
    parser = argparse.ArgumentParser(description="sidecar HTTP 服务(给 ru41 调用)")
    parser.add_argument("--port", type=int, default=9100)
    parser.add_argument("--host", default="0.0.0.0")
    args = parser.parse_args()

    server = ThreadingHTTPServer((args.host, args.port), Handler)
    log(f"sidecar 服务启动: http://{args.host}:{args.port}")
    log(f"数据目录: {DATA_DIR}")
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        log("收到中断, 退出")
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
