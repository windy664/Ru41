#!/usr/bin/env python3
"""校园跑 brush 脚本的判据测试。

为什么要有这个文件（项目既有教训：**判据自己会错**）：
2026-12-04 发现 brush 脚本把「账号有历史违规」当成了「今天提交会被服务端拒绝」
⇒ 从 11-27 起天天跳过、一条没跑，还天天通知用户一个**假的**原因。
⇒ 这次的判据（历史违规 ≠ 拦提交）必须有测试守着，否则下次改回去没人知道。

跑法：python3 tools/test_campusrun_brush.py
"""

import importlib.util
import pathlib
import sys

SCRIPT = pathlib.Path(__file__).resolve().parent.parent / "deploy" / "campusrun-brush.py"


def load():
    """把 brush 脚本当模块加载（它有 main() 守卫，不会自动跑）。"""
    spec = importlib.util.spec_from_file_location("campusrun_brush", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main() -> int:
    brush = load()
    failures: list[str] = []

    def check(name: str, condition: bool, detail: str = "") -> None:
        if condition:
            print(f"  ok   {name}")
        else:
            print(f"  FAIL {name} {detail}")
            failures.append(name)

    print("=== 1. 历史违规不再拦提交（2026-12-04 的核心修复）===")
    blocked, why = brush.cheat_gate("flagged", 3)
    check("flagged 不拦今天的提交", not blocked, why)
    check("flagged 时给出理由（说明要写进日志/通知）", bool(why), why)
    blocked, why = brush.cheat_gate("no_record", 0)
    check("no_record 不拦", not blocked, why)
    blocked, why = brush.cheat_gate(None, None)
    check("读不到状态也不拦（未知≠有罪）", not blocked, why)
    # 旧行为不能再出现：脚本里不该再有那句已被证伪的断言。
    source = SCRIPT.read_text(encoding="utf-8")
    check(
        "源码里不再断言「提交会被服务端直接拒绝」",
        "提交会被服务端直接拒绝" not in source,
        "那个前提已被证伪（生产开了 ignore_cheat_flag）",
    )
    check(
        "不再发「需要你在 App 里处理」的假通知",
        "需要你在运动世界校园 App 里处理" not in source,
        "那条通知的前提已经被证伪",
    )
    # main() 里必须真的用上 cheat_gate（不能留一个没人调的函数）。
    main_body = source.split("def main()", 1)[1]
    check("main() 真的调用了 cheat_gate", "cheat_gate(" in main_body)

    print("\n=== 2. 失败归因按真实错误说话 ===")
    check(
        "失败分支带违规闸门提示",
        "标记为违规" in source and "别继续提交" in source,
        "真撞上违规闸门时没提示",
    )

    print("\n=== 3. 成功通知必须说清「提交成功 ≠ 没被标记」===")
    sample = brush.format_success(
        {"totalDis": 2960, "totalTime": 1098, "avgStepFreq": 162, "statusInfo": "已完成"},
        21.0,
        23.96,
        6,
        {},
    )
    check("通知里提了回扫窗口", "回扫" in sample, sample)
    check("通知里提了第 4~7 天", "4~7" in sample, sample)

    print("\n=== 4. 步幅自检仍然是硬闸（不能因为放开违规闸门就放松质量门）===")
    # 预演输出片段：步幅越界必须被拦
    bad_plan = (
        "- 实际里程：1.22 km · 轨迹点 212 · 步数 1148 · 平均步频 170.5 步/分\n"
        "- 打卡点：5/5 全过\n"
        "- 工具自检：0 致命 / 0 警告 / 1 提示（过了）\n"
        "- 参数：1.20 km / 7.8 分钟（配速 6'28\"/km）\n"
    )
    reason = brush.quality_gate(bad_plan, None)
    check("步幅 1.06 m（被判违规那种形态）必须被拦", reason is not None, "没拦住！")
    check("拦下时给出的是步幅原因", reason is not None and "步幅" in reason, str(reason))

    # 步幅合格的必须放行
    good_plan = (
        "- 实际里程：2.95 km · 轨迹点 531 · 步数 2979 · 平均步频 161.6 步/分\n"
        "- 打卡点：5/5 全过\n"
        "- 工具自检：0 致命 / 0 警告 / 1 提示（过了）\n"
        "- 参数：3.00 km / 18.4 分钟（配速 6'09\"/km）\n"
    )
    check("步幅 0.99 m（11-30 那条干净样本的形态）必须放行", brush.quality_gate(good_plan, None) is None)

    print("\n=== 5. 间隔判定仍然生效（别为了多跑就放松连续性）===")
    import datetime

    today = datetime.date(2026, 12, 4)
    # ⚠️ 用**服务端真实值** 20.996（不是 21.00）：ceil((36-20.996)/3)=6 次 ⇒
    # 间隔 27//6=4 天 ⇒ 距上次 4 天刚好该跑。
    # 用 21.00 会算出 need=5、间隔 5 天 ⇒ 判成「今天不跑」——那是四舍五入
    # 造成的假象，不是脚本的行为。
    should_run, why = brush.decide(20.996, "2026-11-30", today)
    check("距上次 4 天（间隔需 4 天）→ 今天该跑", should_run, why)
    should_run, why = brush.decide(20.996, "2026-12-02", today)
    check("距上次 2 天 → 不该跑", not should_run, why)
    should_run, why = brush.decide(40.0, None, today)
    check("已超 36 km → 不再跑", not should_run, why)

    print("\n=== 6. 判据的参数边界（自己会错的第一类）===")
    check("步幅下限 0.85 / 上限 1.03", brush.MIN_STRIDE_M == 0.85 and brush.MAX_STRIDE_M == 1.03)
    # 边界上：0.85 和 1.03 都算通过（闭区间 MIN <= stride <= MAX）。
    at_low = "- 实际里程：0.85 km · 步数 1000 · 工具自检：0 致命 / 0 警告 · 打卡点：5/5 全过"
    at_high = "- 实际里程：1.03 km · 步数 1000 · 工具自检：0 致命 / 0 警告 · 打卡点：5/5 全过"
    # 真正越界的两个样本（步幅 0.70 / 1.06）。
    below_low = "- 实际里程：0.70 km · 步数 1000 · 工具自检：0 致命 / 0 警告 · 打卡点：5/5 全过"
    above_high = "- 实际里程：1.06 km · 步数 1000 · 工具自检：0 致命 / 0 警告 · 打卡点：5/5 全过"
    check("步幅 0.85（正好在下限）放行", brush.quality_gate(at_low, None) is None)
    check("步幅 1.03（正好在上限）放行", brush.quality_gate(at_high, None) is None)
    check("步幅 0.70（低于下限）被拦", brush.quality_gate(below_low, None) is not None)
    check("步幅 1.06（高于上限）被拦", brush.quality_gate(above_high, None) is not None)

    print("\n=== 7. 负向测试：把判据自己改坏，测试必须红 ===")
    # 项目纪律：**守卫自己也会错** ⇒ 守卫必须有负向测试。
    # 这里的负向测试不是「造一个坏输入给守卫」（那已在第 4 组做了），
    # 而是「**把守卫的实现改坏** ⇒ 本测试文件必须能发现」。
    # 形式：把 brush 模块的步幅门限改坏 → 越界样本会被**错误地放行**
    #       → 断言「它居然被放行了」这个事实 ⇒ 测试红。
    #
    # 换句话说：这段验证的是**测试本身有没有鉴别力**，
    # 而不是「有没有第二道门兜底」（步幅门就是唯一那道门）。
    bad_plan = (
        "- 实际里程：1.22 km · 轨迹点 212 · 步数 1148 · 平均步频 170.5 步/分\n"
        "- 打卡点：5/5 全过\n"
        "- 工具自检：0 致命 / 0 警告 / 1 提示（过了）\n"
        "- 参数：1.20 km / 7.8 分钟（配速 6'28\"/km）\n"
    )

    def accepts_when_broken(limit: float) -> bool:
        """把上限改坏后，越界样本是不是被错误地放行了。"""
        original = brush.MAX_STRIDE_M
        try:
            brush.MAX_STRIDE_M = limit
            return brush.quality_gate(bad_plan, None) is None
        finally:
            brush.MAX_STRIDE_M = original

    check("上限被改坏 ⇒ 越界样本被错误放行（说明这道门真的有鉴别力）",
          accepts_when_broken(10.0),
          "上限改成 10 之后越界样本仍被拦住 ⇒ 拦住它的其实是别的条件，"
          "这道步幅门形同虚设")
    check("上限正常时越界样本必须被拦（与上一条互为对照）",
          brush.quality_gate(bad_plan, None) is not None)

    def accepts_low_when_broken(floor: float) -> bool:
        original = brush.MIN_STRIDE_M
        try:
            brush.MIN_STRIDE_M = floor
            return brush.quality_gate(below_low, None) is None
        finally:
            brush.MIN_STRIDE_M = original

    check("下限被改坏 ⇒ 越界样本被错误放行（说明这道门真的有鉴别力）",
          accepts_low_when_broken(0.0),
          "下限改成 0 之后越界样本仍被拦住 ⇒ 拦住它的其实是别的条件")
    check("下限正常时越界样本必须被拦（与上一条互为对照）",
          brush.quality_gate(below_low, None) is not None)

    print("\n=== 8. 反向对照：放开违规闸门没有放松质量门 ===")
    # 本次修复放开了「历史违规」这道闸，但**步幅自检那道必须还在**。
    # 用源码断言：quality_gate 里仍有步幅区间判定。
    gate_src = brush.quality_gate.__doc__ or ""
    check("quality_gate 文档仍在讲步幅判据", "步幅" in gate_src, gate_src[:80])
    check("quality_gate 仍引用两个门限常量",
          "MIN_STRIDE_M" in (brush.quality_gate.__code__.co_names or ())
          and "MAX_STRIDE_M" in (brush.quality_gate.__code__.co_names or ()))

    print()
    if failures:
        print(f"❌ {len(failures)} 条没过：{failures}")
        return 1
    print("✅ 全部通过")
    return 0


if __name__ == "__main__":
    sys.exit(main())
