#!/usr/bin/env python3
"""清掉 2026-12-01 验证留下的**空**测试目录（data/lecture/verifyA20261201）。

⚠️ 只删**空**目录：里面有任何文件就拒绝退出 ⇒ 不会误删真实录音。
"""

import pathlib
import sys

TARGET = pathlib.Path("/home/windy2/ru41-mimo-smoke/data/lecture/verifyA20261201")


def main():
    if not TARGET.exists():
        print(f"目录不存在，无需清理：{TARGET}")
        return 0
    leftovers = [p for p in TARGET.rglob("*") if p.is_file() or p.is_symlink()]
    if leftovers:
        print(f"❌ 目录非空，拒绝删除。里面的文件：")
        for p in leftovers[:20]:
            print("   ", p)
        return 1
    # 逐层删空目录（自底向上）
    dirs = sorted((p for p in TARGET.rglob("*") if p.is_dir()),
                  key=lambda p: len(p.parts), reverse=True)
    for d in dirs:
        d.rmdir()
    TARGET.rmdir()
    print(f"✅ 已删除空测试目录：{TARGET}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
