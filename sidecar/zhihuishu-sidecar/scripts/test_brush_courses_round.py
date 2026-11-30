"""刷课入口的自测: 「没课可刷」也必须落一轮日志(2026-11-30 的根因)。

背景 —— 用户当天收到的通知:
    智慧树刷课 · 2026-11-30 21:12:22
    • 结果：✅ 跑完一轮（耗时 0 分 0 秒）
    • 本轮：程序设计基础：看了/浏览了 0 项
    • 平台侧内容就绪：程序设计基础、…（5 门）
三个数字全是假的：
  * 「耗时 0 秒」: 什么也没刷（目标清单是空的）；
  * 「本轮」: 其实是 **11-28 的旧数据** —— brush_courses 遇到「没有要刷的课」
    直接 return 0、**不写 brush_log.json** ⇒ /status 只能返回上一轮
    ⇒ 插件把它当「本轮」渲染出来;
  * 「内容就绪」: 服务端的 content_published（内容已发布、现在可以刷），
    **不是「已学完」** —— 用户以为看到了「都学完了」。

而且因为日志不更新, 「今天该不该刷」的判定一直说「今天该刷」
⇒ 每小时重跑一次、每次都通知一次 ⇒ 当天连发 3 条一模一样的通知
(21:07 / 21:12 / 22:12), 全是噪音。

⭐ 这条判据直接驱动 brush_courses.main_async 的**真实路径**(不手搓依赖):
   把「提前 return 不写日志」改回去 ⇒ 它必须变红。

跑法(纯 stdlib, 宿主上即可):
    python3 -u sidecar/zhihuishu-sidecar/scripts/test_brush_courses_round.py
"""
from __future__ import annotations

import asyncio
import json
import os
import sys
import tempfile
from datetime import datetime, timedelta, timezone

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import brush_courses  # noqa: E402
import brush_log  # noqa: E402

CST = timezone(timedelta(hours=8))


def run_round(tmp: str, targets: dict | None) -> tuple[int, dict]:
    """跑一轮 brush_courses(真实入口), 返回 (退出码, 落盘的轮次日志)。"""
    data_dir = os.path.join(tmp, "data")
    os.makedirs(data_dir, exist_ok=True)
    brush_courses.DATA_DIR = data_dir
    brush_courses.BRUSH_LOG_PATH = os.path.join(data_dir, brush_log.LOG_NAME)
    brush_courses.TARGETS_PATH = os.path.join(data_dir, "targets.json")
    if targets is not None:
        with open(brush_courses.TARGETS_PATH, "w", encoding="utf-8") as fh:
            json.dump(targets, fh, ensure_ascii=False)
    code = asyncio.run(
        brush_courses.main_async(["--targets", brush_courses.TARGETS_PATH])
    )
    return code, brush_log.read_round(brush_courses.BRUSH_LOG_PATH)


# 1) targets.json 里有课, 但**没有带引擎的**(wenda 那种作业型课程)
#    ⇒ 没什么可刷 ⇒ 但**必须落一轮 nothing_to_do 的日志**。
with tempfile.TemporaryDirectory() as tmp:
    code, log = run_round(
        tmp,
        {
            "generated_at": "2026-11-30 04:34:21",
            "courses": [
                {"title": "军事理论", "url": "https://example.invalid/wenda/1", "engine": None},
            ],
        },
    )
    assert code == 0, f"没什么可刷不是故障, 退出码应为 0, 实得 {code}"
    assert log, "❌ 没落日志 —— 这就是 2026-11-30 的根因(旧数据被当本轮)"
    assert log["outcome"] == brush_log.OUTCOME_NOTHING, log
    assert log["results"] == [], log
    assert log["reason"], log
    assert log["targets_generated_at"] == "2026-11-30 04:34:21", log
    # generated_at 必须是 **UTC**(老日志就是 UTC, serve.py 按 UTC 解析再换算 CST)
    stamp = datetime.strptime(log["generated_at"], "%Y-%m-%d %H:%M:%S")
    delta = abs((datetime.now(timezone.utc) - stamp.replace(tzinfo=timezone.utc)).total_seconds())
    assert delta < 60, f"generated_at 应当是 UTC 的当前时刻, 实得 {log['generated_at']}"
    print(f"  ok  没课可刷 ⇒ 落 nothing_to_do 轮次: {log['generated_at']} {log['reason']}")

# 2) targets.json **读不到** ⇒ 这是故障(不是「没什么可刷」):
#    退出码非 0、结论 failed ⇒ 判定层不会把窗口吃掉(下一轮会重试)、并且要通知用户。
with tempfile.TemporaryDirectory() as tmp:
    code, log = run_round(tmp, None)  # 不写 targets.json ⇒ 文件不存在
    assert code != 0, f"读不到清单是故障, 退出码不该是 0, 实得 {code}"
    assert log, "❌ 故障也得落日志(否则 /status 还拿着上一轮)"
    assert log["outcome"] == brush_log.OUTCOME_FAILED, log
    assert "读不到" in (log["reason"] or ""), log
    print(f"  ok  读不到清单 ⇒ 落 failed 轮次: {log['reason']}")

# 3) 连着跑两轮 ⇒ 日志要跟着更新(不能停在第一轮)。
with tempfile.TemporaryDirectory() as tmp:
    code, first = run_round(tmp, {"courses": []})
    assert code == 0 and first["outcome"] == brush_log.OUTCOME_NOTHING
    stamp_first = first["generated_at"]
    code, second = run_round(tmp, {"courses": []})
    assert code == 0 and second["outcome"] == brush_log.OUTCOME_NOTHING
    assert second["generated_at"] >= stamp_first, (stamp_first, second["generated_at"])
    print("  ok  连续两轮 ⇒ 日志跟着更新")

print("全部通过")
