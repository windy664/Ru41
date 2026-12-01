#!/usr/bin/env python3
"""`verify_tingwu_selfheal.py` 的判据负向测试。

为什么要有这个：判据自己也会错（项目里反复踩过）。所以判据必须能红 ——
**造一个坏输入，它必须报错**；否则「全绿」证明不了任何事。

跑法：python3 tools/test_verify_tingwu_selfheal.py
"""

import importlib.util
import pathlib
import sys

SCRIPT = pathlib.Path(__file__).with_name("verify_tingwu_selfheal.py")
spec = importlib.util.spec_from_file_location("verify_tingwu_selfheal", SCRIPT)
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
check = mod.check

FAILS = []


def case(name, uploads0, leaked, uploads2, user0, user2, expect_substr):
    problems = check(uploads0, leaked, uploads2, user0, user2)
    if not problems:
        FAILS.append(f"{name}: 期望报红（{expect_substr}），实际全绿")
        return
    if not any(expect_substr in p for p in problems):
        FAILS.append(f"{name}: 报了红但不是期望的原因：{problems}")
    else:
        print(f"  ✅ {name} → 报红：{problems[0][:70]}")


def main():
    print("① 正常路径必须全绿")
    uploads0 = {"rc-upload-old"}
    leaked = {"rc-upload-new"}
    uploads2 = set()                      # 自愈后云端归零
    user0 = {"aliyun-drive-a", "meeting#1"}
    user2 = {"aliyun-drive-a", "meeting#1"}
    problems = check(uploads0, leaked, uploads2, user0, user2)
    if problems:
        FAILS.append(f"正常路径不该报红：{problems}")
    else:
        print("  ✅ 正常路径 → 全绿")

    print("② 负向：造出来的残留还在 ⇒ 必须报「自愈没生效」")
    case("残留还在", uploads0, leaked, {"rc-upload-new"}, user0, user2, "自愈没生效")

    print("③ 负向：基线残留没被清掉 ⇒ 必须报「基线残留没被清掉」")
    case("基线残留还在", uploads0, leaked, {"rc-upload-old"}, user0, user2, "基线残留没被清掉")

    print("④ 负向：用户资料被删 ⇒ 必须报「用户的资料被删了」")
    case("用户资料被删", uploads0, leaked, uploads2, user0, {"meeting#1"}, "用户的资料被删了")

    print("⑤ 负向：两个错同时犯 ⇒ 必须报两条")
    problems = check(uploads0, leaked, {"rc-upload-new", "rc-upload-old"}, user0, {"meeting#1"})
    if len(problems) != 3:
        FAILS.append(f"期望报 3 条，实际 {len(problems)} 条：{problems}")
    else:
        print(f"  ✅ 同时犯三个错 → 报了 {len(problems)} 条")

    print("⑥ 边界：基线为空（本来就干净）⇒ 仍必须全绿")
    problems = check(set(), set(), set(), user0, user2)
    if problems:
        FAILS.append(f"基线为空时不该报红：{problems}")
    else:
        print("  ✅ 基线为空 → 全绿")

    print("⑦ 边界：集合类型（frozenset / set 混用）⇒ 不该崩")
    try:
        check(frozenset(), frozenset({"x"}), frozenset(), frozenset(), frozenset())
        print("  ✅ frozenset 也能判")
    except Exception as exc:  # noqa: BLE001
        FAILS.append(f"frozenset 崩了：{exc!r}")

    if FAILS:
        print()
        for fail in FAILS:
            print(f"❌ {fail}")
        return 1
    print()
    print(f"✅ 全部 {7} 组判据负向测试通过（判据能红 ⇒ 之前的全绿有意义）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
