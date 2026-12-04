#!/usr/bin/env python3
"""对照实验：新旧两版 brush 脚本在**生产真实数据**上的行为差多少。

为什么要对照实验（项目既有纪律）：
单看代码说「旧版会跳过、新版会跑」不算证据 ⇒ 必须拿同一份真实输入跑两遍，
看结论一致。

输入全部来自生产（2026-12-04 的真实值）：
  - 服务端有效里程 20.996 km（= 20996 米，不是四舍五入后的 21.00）
  - 服务端最近一次起跑日 2026-11-30
  - 违规状态 flagged / 3 次
  - 今天的预演：2.95 km / 2979 步 ⇒ 步幅 0.9909 m

输出：新旧两版各自「今天跑不跑 + 说什么」。

跑法：python3 tools/contrast_campusrun_brush.py
"""

import datetime
import importlib.util
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "deploy" / "campusrun-brush.py"

# 生产实测值（2026-12-04）
REAL_KM = 20.996
REAL_LAST_RUN = "2026-11-30"
REAL_TODAY = datetime.date(2026, 12, 4)
REAL_CHEAT = ("flagged", 3)
REAL_PLAN = (
    "## 校园跑预演（未提交）\n"
    "- 参数：3.00 km / 18.4 分钟（配速 6'09\"/km）\n"
    "- 实际里程：2.95 km · 轨迹点 531 · 步数 2979 · 平均步频 161.6 步/分\n"
    "- 打卡点：5/5 全过\n"
    "- 工具自检：0 致命 / 0 警告 / 1 提示（过了）\n"
)


def load():
    spec = importlib.util.spec_from_file_location("campusrun_brush", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main() -> int:
    brush = load()
    source = SCRIPT.read_text(encoding="utf-8")
    main_body = source.split("def main()", 1)[1]

    print("=== 生产真实输入 ===")
    print(f"服务端有效里程   : {REAL_KM} km")
    print(f"服务端最近起跑日 : {REAL_LAST_RUN}")
    print(f"今天             : {REAL_TODAY}")
    print(f"违规状态         : {REAL_CHEAT[0]}（{REAL_CHEAT[1]} 次）")
    print(f"今天的预演步幅   : {REAL_PLAN.split('步数 ')[1].split(' ')[0]} 步 / 2.95 km"
          f" ⇒ {2950 / 2979:.4f} m")

    print("\n=== 共同前提（两版都一样）===")
    should_run, why = brush.decide(REAL_KM, REAL_LAST_RUN, REAL_TODAY)
    print(f"间隔判定          : {'该跑' if should_run else '不该跑'} —— {why}")
    quality = brush.quality_gate(REAL_PLAN, 18.0)
    print(f"质量自检          : {'通过' if quality is None else '不通过：' + quality}")

    print("\n=== 旧版行为（2026-12-04 之前）===")
    # 旧逻辑（2026-11-27 加）：看到 flagged 就 return 0，理由是
    # 「提交会被 pace-forge 的提交前检查直接拒绝」。
    # 这段是**从 git 历史取出来的**（HEAD~ 之前的版本），
    # 不是照着现在的源码猜的 —— 否则就是「拿新版比新版」。
    old_behavior = None
    try:
        import subprocess

        old_src = subprocess.run(
            ["git", "show", "HEAD:deploy/campusrun-brush.py"],
            cwd=str(ROOT),
            capture_output=True,
            text=True,
            check=True,
        ).stdout
        old_block = old_src.split("status, count = cheat_status(token)", 1)[1]
        old_block = old_block.split("# 当前任务的最短时长", 1)[0]
        old_behavior = "return 0" in old_block
        old_notify_fake = "提交会被服务端直接拒绝" in old_src
    except Exception as error:  # noqa: BLE001
        print(f"  （取 git 历史失败：{error}）")
        old_behavior = None
        old_notify_fake = True

    if old_behavior is None:
        print("  取不到旧版本 ⇒ 对照不成立")
        return 1
    print(f"看到 flagged 就跳过 : {old_behavior}")
    print(f"通知里断言「提交会被直接拒绝」: {old_notify_fake}")
    if old_behavior:
        print("  ⇒ 旧版今天的结果：**一条都没跑**，并通知用户")
        print("     「账号被服务端标记违规（3 次），提交会被直接拒绝」")
        print("     「需要你在运动世界校园 App 里处理（申诉通道可能已关）」")
        print("  ⇒ 这两句话在生产上都不成立：")
        print("     · 生产 pace-forge 已开 run.ignore_cheat_flag = true ⇒ 闸门放行")
        print("     · 账号 11-21 被标记后，11-22~11-30 仍有 6 条提交成功且复查干净")

    print("\n=== 新版行为（2026-12-04 起）===")
    blocked, why = brush.cheat_gate(REAL_CHEAT[0], REAL_CHEAT[1])
    print(f"看到 flagged 就跳过 : {blocked}")
    print(f"理由               : {why}")
    print(f"  ⇒ 新版今天的结果：照跑（间隔该跑 ✓、质量自检 {'通过' if quality is None else '不通过'}）")
    print("     历史违规只进日志/通知，不再拦提交")

    print("\n=== 结论 ===")
    ok = (
        not blocked
        and should_run
        and quality is None
        and old_behavior is True
    )
    if ok:
        print("✅ 对照成立：旧版在生产真实输入上跳过（且通知里说的是假原因），新版会真的跑")
        return 0
    print("❌ 对照不成立 ⇒ 别部署")
    return 1


if __name__ == "__main__":
    sys.exit(main())
