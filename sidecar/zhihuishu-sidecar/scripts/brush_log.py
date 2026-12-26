"""刷课轮次日志: brush_log.json 的读写与「这一轮干了什么」的结论(纯 stdlib).

为什么单独成文件(2026-11-30):
旧 Python brush 脚本顶层 import playwright + /app/modules, 在宿主上根本 import 不了（2026-12-27 已删除）
⇒ 里面的纯逻辑就只能靠「上生产机手动跑」验证。于是出了「没课可刷就直接 return、
**不写日志**」这个 bug:

  * /status 只能返回上一轮(11-28)的旧结果, 插件把它当「本轮」渲染出来
    ⇒ 用户看到「本轮: 程序设计基础 看了 0 项」—— 那其实是两天前的旧数据;
  * 而且由于日志不更新, 「今天该不该刷」的判定一直说「今天该刷」
    ⇒ 每小时重跑一次、每次都通知一次
    ⇒ 2026-11-30 当天连发 3 条一模一样的通知(21:07 / 21:12 / 22:12), 全是噪音。

字段约定(serve.py 与 ru41 的 course-brush 插件都依赖):
- generated_at: **UTC** 的 naive 字符串 "YYYY-MM-DD HH:MM:SS"。
  容器 TZ 是 UTC, 但这里**显式按 UTC 算** —— 不依赖容器的 TZ 有没有被设过。
  serve.py 的 parse_generated_at 按 UTC 解析再换算到 CST(见 serve.py)。
- outcome:      这一轮的结论, 三选一:
    "brushed"       —— 真刷了(看了视频 / 浏览了文档)
    "nothing_to_do" —— 跑了但没东西可刷(**正常状态**, 不是失败)
    "failed"        —— 这一轮没跑成(读不到清单 / 浏览器起不来 / 全刷失败)
- reason:       结论的一句话说明(没有就 None)。
- targets_generated_at: 这一轮开跑时 targets.json 的 generated_at
  (用来判断「清单变了没有」⇒ 变了就该再刷一轮)。
- results:      实际刷到的课程结果; nothing_to_do 时是空数组。

⚠️ 别把 generated_at 写成 CST: 老日志(11-28)存的是 UTC, serve.py 也按 UTC 解析,
   换算只在 serve.py 一处做就够了(两处各算一遍必错)。
"""
from __future__ import annotations

import json
import os
from datetime import datetime, timezone

LOG_NAME = "brush_log.json"

#: 真刷了: 看了视频 / 浏览了文档。
OUTCOME_BRUSHED = "brushed"
#: 跑了但没东西可刷 —— 日常状态, **不是失败**, 不该发通知。
OUTCOME_NOTHING = "nothing_to_do"
#: 这一轮没跑成。
OUTCOME_FAILED = "failed"

OUTCOMES = (OUTCOME_BRUSHED, OUTCOME_NOTHING, OUTCOME_FAILED)


def utc_stamp(now: datetime | None = None) -> str:
    """当前时刻的 UTC naive 字符串(与老日志同格式, 老日志靠它换算 CST)。"""
    moment = now or datetime.now(timezone.utc)
    return moment.strftime("%Y-%m-%d %H:%M:%S")


def write_round(
    path: str,
    results: list | None = None,
    *,
    outcome: str = OUTCOME_BRUSHED,
    reason: str | None = None,
    targets_generated_at: str | None = None,
    now: datetime | None = None,
) -> dict:
    """写一轮刷课日志。返回落盘的内容(调用方可自查, 测试也拿它断言)。

    **每一轮都要写** —— 包括「没课可刷」那一轮:
    不写 ⇒ brush_log 停在上一轮 ⇒ /status 把旧结果当最新一轮返回 ⇒ 用户看到
    上周的进度被当成「本轮」(2026-11-30 实测踩到)。

    原子写: 先写 .tmp 再 os.replace —— 直接覆盖的话, 写到一半崩了会留下半截 JSON,
    之后 read_round 只能当空(于是 /status 装成「从没刷过」, 又会当成今天该刷)。
    """
    if outcome not in OUTCOMES:
        raise ValueError(f"未知的 outcome: {outcome!r}(只能是 {OUTCOMES})")
    payload = {
        "generated_at": utc_stamp(now),
        "outcome": outcome,
        "reason": reason,
        "targets_generated_at": targets_generated_at,
        "results": list(results or []),
    }
    tmp = f"{path}.tmp"
    with open(tmp, "w", encoding="utf-8") as fh:
        json.dump(payload, fh, ensure_ascii=False, indent=1)
    os.replace(tmp, path)
    return payload


def read_round(path: str) -> dict:
    """读一轮日志; 文件不存在/坏了都当空(别让脏文件把刷课链路带崩)。"""
    try:
        with open(path, encoding="utf-8") as fh:
            data = json.load(fh)
    except Exception:
        return {}
    return data if isinstance(data, dict) else {}


def round_outcome(log: dict | None) -> str:
    """这一轮的结论。**老日志没有 outcome 字段** ⇒ 按 results 推断。

    老日志(11-28 及以前)只有 generated_at + results: 有课程记录就算「刷过」,
    空的就当「没什么可刷」。
    """
    log = log or {}
    outcome = (log.get("outcome") or "").strip()
    if outcome in OUTCOMES:
        return outcome
    return OUTCOME_BRUSHED if (log.get("results") or []) else OUTCOME_NOTHING


def classify_results(results: list | None) -> tuple[str, str | None]:
    """按本轮的结果判定 (outcome, reason) —— 纯函数, 好测。

    判定顺序(有活干 > 出错 > 没事干):
      * 看了视频 / 浏览了文档 ⇒ brushed(哪怕同时有失败项, 失败数会写进结果里);
      * 一件没干成但有失败/报错 ⇒ failed;
      * 一件没干成也没失败   ⇒ nothing_to_do(正常状态)。
    """
    items = [r for r in (results or []) if isinstance(r, dict)]
    watched = sum(len(r.get("watched") or []) for r in items)
    browsed = sum(len(r.get("browsed") or []) for r in items)
    failed = sum(len(r.get("failed") or []) for r in items)
    errors = [r for r in items if r.get("error")]
    if watched or browsed:
        return OUTCOME_BRUSHED, None
    if failed or errors:
        detail = []
        for item in errors[:3]:
            detail.append(f"{item.get('title') or '未命名'}: {str(item.get('error'))[:80]}")
        if failed:
            detail.append(f"{failed} 个资源没刷成")
        return OUTCOME_FAILED, "，".join(detail) or "这一轮没刷成"
    return OUTCOME_NOTHING, "没有需要刷的视频/文档(都已完成)"
