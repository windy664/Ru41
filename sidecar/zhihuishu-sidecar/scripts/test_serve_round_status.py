"""serve.py 的「轮次视图」与「今天该不该刷」判定(2026-11-30)。

两件事一起验, 因为它们是同一条链上的两端:

1. **/status 要说得清这一轮干了什么**(outcome / round_date / reason / browsed):
   插件靠这些字段决定「本轮」还是「上一轮（11-28）」、以及**该不该通知**。
   以前 /status 只给 generated_at + results ⇒ 插件无从分辨新旧
   ⇒ 把 11-28 的旧数据渲染成「本轮」, 并且每小时通知一次(当天连发 3 条)。

2. **due 判定要按「这一轮干了什么」来**:
   * nothing_to_do(今天没什么可刷) ⇒ **占今天的窗口** ⇒ 不会每小时重跑重通知;
     但**目标清单变了**就该再刷一轮;
   * failed(这一轮没跑成) ⇒ **不占窗口** ⇒ 下一轮重试(故障不该让一整天不刷);
   * brushed ⇒ 占窗口(一天一轮)。

跑法(纯 stdlib, 宿主上即可):
    python3 -u sidecar/zhihuishu-sidecar/scripts/test_serve_round_status.py
"""
from __future__ import annotations

import json
import os
import sys
import tempfile
from datetime import datetime, timedelta, timezone

# ⚠️ serve.py 在 import 时按 SIDECAR_DATA 算路径 ⇒ 必须先设好再 import。
_TMP = tempfile.mkdtemp(prefix="serve-round-")
os.environ["SIDECAR_DATA"] = _TMP
# ⚠️ due_decision 有「每天 X 点前不开工」的闸门(默认 19 点)。本用例要验的是
#    「陈旧轮次 ⇒ 该刷」，与几点跑无关 ⇒ 把开工点设成 0 点，否则 19:00 前跑 CI 必挂
#    （2026-12-11 实测：18:12 跑 sidecar-image 就 red 在这一条上）。
os.environ["SIDECAR_DAILY_HOUR"] = "0"

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import serve  # noqa: E402

CST = timezone(timedelta(hours=8))


def now_cst() -> datetime:
    return datetime.now(CST)


def utc_stamp(moment_cst: datetime) -> str:
    """CST 时刻 → brush_log.generated_at 的格式(UTC naive 串)。"""
    return moment_cst.astimezone(timezone.utc).strftime("%Y-%m-%d %H:%M:%S")


def write_json(name: str, data: dict) -> None:
    with open(os.path.join(_TMP, name), "w", encoding="utf-8") as fh:
        json.dump(data, fh, ensure_ascii=False)


def write_round(outcome: str, *, reason: str | None = None, when: datetime | None = None,
                targets_generated_at: str | None = None, results: list | None = None) -> None:
    write_json(
        "brush_log.json",
        {
            "generated_at": utc_stamp(when or now_cst()),
            "outcome": outcome,
            "reason": reason,
            "targets_generated_at": targets_generated_at,
            "results": results or [],
        },
    )


# ── 1. /status 的轮次视图 ───────────────────────────────────────────────
write_round(
    "nothing_to_do",
    reason="没有要刷的课(targets.json 里没有带引擎的条目)",
    targets_generated_at="2026-11-30 04:34:21",
)
write_json("targets.json", {"generated_at": "2026-11-30 04:34:21", "courses": []})
write_json(
    "report.json",
    {
        "generated_at": "2026-11-30 19:20:11",
        "login_ok": True,
        "courses": [],
        "tasks": [],
    },
)
payload = serve.status_payload()
round_view = payload["last_round"]
assert round_view["outcome"] == "nothing_to_do", round_view
assert round_view["skipped"] is True, round_view
assert round_view["round_date"] == now_cst().strftime("%Y-%m-%d"), round_view
assert round_view["reason"], round_view
assert round_view["targets_generated_at"] == "2026-11-30 04:34:21", round_view
assert payload["due"] is False, payload
assert "没有要刷的课" in payload["due_reason"], payload
print(f"  ok  /status 说清这一轮: outcome={round_view['outcome']} date={round_view['round_date']}")

# 2. 目标清单变了 ⇒ 该再刷一轮(老师新放了内容)。
write_json("targets.json", {"generated_at": "2026-11-30 19:20:11", "courses": []})
due, reason = serve.due_decision(
    serve.read_json(serve.BRUSH_LOG_PATH, {}) or {},
    serve.read_json(serve.TARGETS_PATH, {}) or {},
)
assert due is True, (due, reason)
assert "目标清单有更新" in reason, reason
print(f"  ok  清单变了 ⇒ 该再刷: {reason}")

# 3. 失败的轮次**不占**今天的窗口 ⇒ 下一轮重试。
write_round("failed", reason="刷课异常: cookies 失效")
due, reason = serve.due_decision(
    serve.read_json(serve.BRUSH_LOG_PATH, {}) or {},
    serve.read_json(serve.TARGETS_PATH, {}) or {},
)
assert due is True, (due, reason)
assert "没跑成" in reason, reason
print(f"  ok  失败不占窗口 ⇒ 该重试: {reason}")

# 4. 真刷过的轮次占窗口 ⇒ 一天一轮。
write_round("brushed", results=[{"title": "程序设计基础", "watched": ["a"], "browsed": ["b", "c"]}])
payload = serve.status_payload()
assert payload["due"] is False, payload
assert "今天已经刷过一轮" in payload["due_reason"], payload
# 浏览过的文档数必须暴露出来(以前根本没这个字段 ⇒ 「浏览了 2 份」被说成「看了 0 项」)
assert payload["last_round"]["results"][0]["browsed"] == 2, payload
assert payload["last_round"]["results"][0]["watched"] == 1, payload
print("  ok  真刷过 ⇒ 占窗口; browsed 数也暴露出来了")

# 5. 陈旧的轮次(11-28)⇒ 该刷, 而且 round_date 是那天(插件据此说「上一轮（11-28）」)。
write_round("brushed", when=now_cst() - timedelta(days=2), results=[{"title": "程序设计基础"}])
payload = serve.status_payload()
assert payload["due"] is True, payload
assert payload["last_round"]["round_date"] == (now_cst() - timedelta(days=2)).strftime("%Y-%m-%d"), payload
print(f"  ok  陈旧轮次 ⇒ 该刷, round_date={payload['last_round']['round_date']}")

# 6. 平台侧每门课的状态要暴露出来(用户问「全看完了吗」时要靠它回答)。
write_json(
    "report.json",
    {
        "generated_at": "2026-11-30 19:20:11",
        "login_ok": True,
        "tasks": [],
        "courses": [
            {"title": "程序设计基础", "platform": "polymas", "progress": 100,
             "content_published": True},
            {"title": "军事理论", "platform": "wenda", "progress": None,
             "content_published": None},
        ],
    },
)
payload = serve.status_payload()
states = payload["report"]["course_states"]
assert len(states) == 2, states
assert states[0]["progress"] == 100 and states[0]["content_published"] is True, states
assert states[1]["progress"] is None, states
print("  ok  平台侧每门课的状态都暴露出来了")

print("全部通过")
