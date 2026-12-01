#!/usr/bin/env python3
"""从 Vault 的课堂笔记里删掉**测试遗留**的章节（2026-12-01 那节验证遗留物）。

取证：那一节的正文里写着听悟任务 `3kprqlxbpm8zqxgd`，与 2026-12-01
验证 A 时在云端留下的垃圾任务 ID **完全一致**；录音只有 10 秒、文件名是
合成的 `20261201_112000`；当天队列里没有真实录音；工作区还留着
`data/lecture/verifyA20261201/` 测试目录。⇒ 确定是测试污染，不是真实课堂。

⚠️ 只删**指定标题**的那一节，别碰别的章节；删前先备份，删后打印 diff 摘要。
"""

import pathlib
import re
import shutil
import sys

TARGET = "## 2026-12-01 20261201_112000"
PATH = pathlib.Path(
    "/home/windy2/obsidian-vault/01-Courses-课程/2026-Fall-大一上/高等数学I(理)/课堂笔记.md"
)


def main():
    if not PATH.exists():
        print(f"❌ 文件不存在：{PATH}")
        return 1
    text = PATH.read_text(encoding="utf-8")
    if TARGET not in text:
        print(f"❌ 目标章节不在文件里：{TARGET}")
        return 1

    backup = PATH.with_suffix(".md.bak-remove-test-section")
    shutil.copy2(PATH, backup)

    # 定位目标章节：标题所在行 → 下一个同级标题（或文件末尾）
    lines = text.splitlines(keepends=True)
    start = next(i for i, l in enumerate(lines) if l.startswith(TARGET))
    end = len(lines)
    for i in range(start + 1, len(lines)):
        if lines[i].startswith("## "):
            end = i
            break
    removed = lines[start:end]
    # 连同它前面那行空行一起去掉（避免留下双空行）
    cut = start
    if start > 0 and lines[start - 1].strip() == "":
        cut = start - 1

    new_lines = lines[:cut] + lines[end:]
    new_text = "".join(new_lines)

    # 校验：目标章节没了，其余章节数只减一
    assert TARGET not in new_text, "目标章节还在"
    before_n = len(re.findall(r"(?m)^## ", text))
    after_n = len(re.findall(r"(?m)^## ", new_text))
    assert after_n == before_n - 1, f"章节数不对：{before_n} → {after_n}"
    assert new_text.count("## 2026-11-26") == text.count("## 2026-11-26"), "别的章节被动到了"

    PATH.write_text(new_text, encoding="utf-8")
    print(f"✅ 已删除章节：{TARGET}")
    print(f"   删掉 {len(removed)} 行；章节数 {before_n} → {after_n}")
    print(f"   备份：{backup}")
    print("   剩余章节：")
    for m in re.findall(r"(?m)^## .*$", new_text):
        print("     ", m)
    return 0


if __name__ == "__main__":
    sys.exit(main())
