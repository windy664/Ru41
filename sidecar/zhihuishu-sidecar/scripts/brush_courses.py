"""刷课入口：按课程 URL / 引擎分发到对应平台的挂机实现。

两个平台的结构完全不同(2026-11-22 生产机实测):
    polymas(南京大学 AI教学中心 hike-teaching-center.polymas.com)
        「我的学习 → 学习资源」→ 点资源 → **跳页** → 资源详情页 → **iframe** 里的 <video>
        资源条目: .file-name;  完成标记: .agent-course-form-item-checkbox success
    aismart(智慧树新版 AI 课 ai-smart-course-student-pro.zhihuishu.com)
        「课程视频」→ 章节列表 → 点「视频」→ **同页**出现 video.js 的 <video>
        条目: .row > .name + .info .tag(视频);  已学标记: 平台不给, 用本地状态文件记

上游 Autovisor 两个平台都刷不了(认课靠 DOM 选择器, 全不命中; 而且它
「一门失败就 break 整轮」), 所以走自研这两条线。

⭐ **每一轮都要落日志**(2026-11-30 修): 「没课可刷」也写 brush_log.json
(outcome=nothing_to_do)。以前这里是直接 return 0 不写日志 ⇒ brush_log 停在
上一轮 ⇒ /status 把两天前的旧结果当「本轮」返回 ⇒ 插件渲染出「本轮: 程序设计
基础 看了 0 项」(其实是 11-28 的旧数据), 而且每小时重跑一次、每次都通知一次
⇒ 当天连发 3 条一模一样的噪音通知。判据见 scripts/test_brush_courses_round.py。

用法(容器内, 复用 cookies):
    python3 -u /scripts/brush_courses.py                 # 按 data/targets.json 刷
    python3 -u /scripts/brush_courses.py --dry-run       # 只列, 不播
    python3 -u /scripts/brush_courses.py --url <课程URL>  # 直接刷某门
"""
from __future__ import annotations

import argparse
import asyncio
import json
import os
import sys
import time
from urllib.parse import urlparse

sys.path.insert(0, "/app")
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import brush_log  # noqa: E402  —— 纯 stdlib, 宿主上就能 import(自测要用)

# ⚠️ playwright / 上游 modules / 两个刷课引擎**全部延迟 import**:
#   它们在宿主上 import 不了(缺 playwright), 而「没课可刷也写日志」这条恰恰是
#   宿主上要能验的 ⇒ 模块顶层只留纯 stdlib。
#   (brush_log / json / os 这些不依赖浏览器, 放顶层没问题。)

logger = None


def get_logger():
    """上游 Autovisor 的 logger(依赖 modules 包, 延迟创建)。"""
    global logger
    if logger is None:
        from modules.logger import Logger

        logger = Logger()
    return logger


DATA_DIR = os.environ.get("SIDECAR_DATA", "/app/data")
TARGETS_PATH = os.path.join(DATA_DIR, "targets.json")
COOKIES_PATH = os.path.join(DATA_DIR, "cookies.json")
BRUSH_LOG_PATH = os.path.join(DATA_DIR, brush_log.LOG_NAME)
DEFAULT_MAX_MINUTES = 30

ENGINE_POLYMAS = "polymas"
ENGINE_AISMART = "aismart"

AISMART_HOST_MARKERS = ("ai-smart-course",)


def log(msg: str) -> None:
    print(f"[brush] {msg}", flush=True)


def engine_for(url: str, declared: str | None = None) -> str | None:
    """这门课该由哪个引擎刷。URL 判定优先(声明的 engine 只作参考)。"""
    host = ""
    try:
        host = urlparse(url).netloc.lower()
    except ValueError:
        host = ""
    if any(marker in host for marker in AISMART_HOST_MARKERS):
        return ENGINE_AISMART
    if declared:
        return declared
    return None


def load_targets(path: str) -> tuple[list[dict], str | None]:
    """读 targets.json: 取所有带引擎的课程(不是只取 polymas)。

    返回 (课程列表, 读文件出错的原因)。
    ⚠️ **「读不到文件」与「文件里没有可刷的课」必须分开**:
    前者是故障(要报错、要重试、该通知用户), 后者是正常状态(没什么可刷, 不该通知)。
    """
    try:
        with open(path, encoding="utf-8") as fh:
            data = json.load(fh)
    except FileNotFoundError:
        return [], f"读不到 {path}: 文件不存在"
    except Exception as exc:
        return [], f"读不到 {path}: {exc}"
    out = []
    for c in data.get("courses") or []:
        if not isinstance(c, dict):
            continue
        url = (c.get("url") or "").strip()
        if not url:
            continue
        engine = engine_for(url, c.get("engine"))
        if not engine:
            continue
        out.append(
            {
                "title": c.get("title") or url.rsplit("/", 1)[-1],
                "url": url,
                "engine": engine,
                "progress": c.get("progress"),
            }
        )
    return out, None


def targets_stamp(path: str) -> str | None:
    """targets.json 的 generated_at —— 用来判断「清单在这轮之后变了没有」。"""
    try:
        with open(path, encoding="utf-8") as fh:
            data = json.load(fh)
        stamp = data.get("generated_at")
        return stamp if isinstance(stamp, str) else None
    except Exception:
        return None


def record_round(
    results: list,
    *,
    outcome: str,
    reason: str | None = None,
    targets_path: str | None = None,
) -> dict | None:
    """落一轮刷课日志(原子写)。

    写失败只记日志不抛: 落盘失败不该把「刷课本身」判成失败(刷课器已经干完了)。
    """
    try:
        payload = brush_log.write_round(
            BRUSH_LOG_PATH,
            results,
            outcome=outcome,
            reason=reason,
            targets_generated_at=targets_stamp(targets_path or TARGETS_PATH),
        )
        log(f"轮次日志已写: outcome={outcome} reason={reason or '-'}")
        return payload
    except Exception as exc:
        log(f"写日志失败: {exc}")
        return None


async def main_async(argv: list[str] | None = None) -> int:
    # argv 可传: 服务模式(serve.py)要带参数调它, 不走 sys.argv。
    parser = argparse.ArgumentParser(description="智慧树视频挂机(多平台)")
    parser.add_argument("--targets", default=TARGETS_PATH)
    parser.add_argument("--url", action="append", default=[], help="直接刷这门课(可多次)")
    parser.add_argument("--max-courses", type=int, default=3, help="每个引擎最多刷几门")
    parser.add_argument("--max-minutes", type=int, default=0, help="每门课时限(0=读 config.ini)")
    parser.add_argument("--total-minutes", type=int, default=0,
                        help="整轮时限(0=不限) —— systemd 的 TimeoutStartSec 只有 4 小时, "
                             "不设上限会被杀在半路")
    parser.add_argument("--speed", type=float, default=0.0, help="倍速(0=读 config.ini)")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)

    courses: list[dict] = []
    for url in args.url:
        courses.append(
            {
                "title": url.rstrip("/").rsplit("/", 1)[-1] or url,
                "url": url,
                "engine": engine_for(url),
            }
        )
    targets_error: str | None = None
    if not courses:
        courses, targets_error = load_targets(args.targets)

    if not courses:
        # ⭐ **没课可刷也要落一轮日志**(2026-11-30 修):
        #   不写 ⇒ brush_log 停在上一轮 ⇒ /status 把旧结果当最新一轮 ⇒
        #   插件把两天前的进度渲染成「本轮」, 而且每小时重跑、每次都通知 ⇒ 噪音。
        outcome = brush_log.OUTCOME_FAILED if targets_error else brush_log.OUTCOME_NOTHING
        reason = targets_error or "没有要刷的课(targets.json 里没有带引擎的条目)"
        log(reason)
        record_round([], outcome=outcome, reason=reason, targets_path=args.targets)
        # 退出码: 这一轮**跑没跑成**。读不到清单 = 没跑成(1); 没什么可刷 = 跑成了(0)。
        return 1 if targets_error else 0

    # ---- 下面要真开浏览器了 —— 重依赖在这里才 import(见文件头的说明) ----
    import brush_aismart
    import brush_polymas
    from modules.browser import create_browser_session
    from modules.configs import Config
    from modules.utils import load_cookies
    from playwright.async_api import async_playwright

    config = Config(config_path="config.ini")
    max_minutes = args.max_minutes or int(
        getattr(config, "limitMaxTime", 0) or DEFAULT_MAX_MINUTES
    )
    speed = args.speed or float(getattr(config, "limitSpeed", 1.0) or 1.0)
    speed = max(1.0, min(speed, 1.5))
    log(f"每门课时限={max_minutes} 分钟, 倍速={speed}")

    per_engine: dict[str, list[dict]] = {}
    for c in courses:
        per_engine.setdefault(c["engine"] or "unknown", []).append(c)
    log(
        "今晚刷: "
        + "; ".join(
            f"{e} → {[x['title'][:16] for x in v[: args.max_courses]]}"
            for e, v in per_engine.items()
        )
    )

    cookies = load_cookies(COOKIES_PATH)
    results = []
    # 整轮预算: 每门课各有时限, 但**整轮**必须有上限 —— systemd 的
    # TimeoutStartSec 只有 4 小时, 5 门 × 90 分钟会被杀在半路(进度只涨一半)。
    deadline = time.monotonic() + args.total_minutes * 60 if args.total_minutes else None
    try:
        async with async_playwright() as pw:
            session = await create_browser_session(pw, config, cookies, get_logger())
            page = await session.context.new_page()
            try:
                for engine, items in per_engine.items():
                    for c in items[: args.max_courses]:
                        # 这门课能用多少分钟: 每门上限与整轮剩余取小
                        course_minutes = max_minutes
                        if deadline is not None:
                            left = (deadline - time.monotonic()) / 60
                            if left <= 1:
                                log(f"[整轮预算] 只剩 {left:.0f} 分钟, 收工(剩下的留到明晚)")
                                break
                            course_minutes = int(min(max_minutes, left))
                        log(f"===== {c['title']}（{engine}）=====")
                        try:
                            if engine == ENGINE_AISMART:
                                res = await brush_aismart.brush_course(
                                    page, c["title"], c["url"], course_minutes, args.dry_run
                                )
                            elif engine == ENGINE_POLYMAS:
                                res = await brush_polymas.brush_course(
                                    page, c["title"], c["url"], course_minutes, speed, args.dry_run
                                )
                            else:
                                res = {"title": c["title"], "error": f"没有 {engine} 引擎"}
                        except Exception as exc:
                            log(f"{c['title']} 异常: {str(exc)[:150]}")
                            res = {"title": c["title"], "error": str(exc)[:200]}
                        results.append(res)
                    if deadline is not None and time.monotonic() >= deadline:
                        log("[整轮预算] 用完, 收工(剩下的留到明晚)")
                        break
            finally:
                await session.context.browser.close()
    except Exception as exc:  # noqa: BLE001
        # 浏览器起不来 / cookies 失效 —— 这一轮**没跑成**: 落 failed 轮次,
        # 「今天该不该刷」的判定会因此继续说「该刷」(下一轮重试), 并且通知用户。
        log(f"刷课异常: {str(exc)[:200]}")
        record_round(
            [],
            outcome=brush_log.OUTCOME_FAILED,
            reason=f"刷课异常: {str(exc)[:200]}",
            targets_path=args.targets,
        )
        return 1

    outcome, reason = brush_log.classify_results(results)
    record_round(results, outcome=outcome, reason=reason, targets_path=args.targets)
    watched = sum(len(r.get("watched") or []) for r in results)
    browsed = sum(len(r.get("browsed") or []) for r in results)
    log(f"===== 本轮播完 {watched} 个视频、浏览 {browsed} 份文档 =====")
    return 0


def main() -> int:
    return asyncio.run(main_async())


if __name__ == "__main__":
    sys.exit(main())
