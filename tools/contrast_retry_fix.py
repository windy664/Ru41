#!/usr/bin/env python3
"""对照实验：把每处修复改回去，确认对应判据真的变红。

纪律（AGENTS.md）：判据必须自己验过——「造一个坏输入 ⇒ 它必须红」。
每个实验都独立改一处 → 跑那一条判据 → 必须失败 → 还原。
"""

import subprocess
import pathlib
import sys

ROOT = pathlib.Path("/home/torin/Projects/Ru41")

# (名字, 文件, 原文, 改坏后的文本, 测试命令)
EXPERIMENTS = [
    (
        "B1-超时/配额不再归延后类",
        "src/domain/error.rs",
        "Self::Timeout | Self::QuotaExhausted(_) => FailureKind::Deferred,",
        "Self::Timeout | Self::QuotaExhausted(_) => FailureKind::Transient,",
        ["cargo", "test", "--locked", "--lib", "domain::error"],
    ),
    (
        "B2-Pi 不再认出配额耗尽",
        "src/adapters/agent/pi/rpc.rs",
        "PATTERNS.iter().any(|pattern| lower.contains(pattern))",
        "let _ = (PATTERNS, &lower);\n    false",
        ["cargo", "test", "--locked", "--lib", "adapters::agent::pi::rpc"],
    ),
    (
        "B3-延后类照烧瞬态预算",
        "src/adapters/database/sqlite.rs",
        "attempt_count=attempt_count-CASE WHEN ?8 THEN 1 ELSE 0 END, deferred_attempts=",
        "deferred_attempts=",
        ["cargo", "test", "--locked", "--test", "deferred_retry", "deferred_failure_does_not_burn"],
    ),
    (
        "B3-延后预算没有上限",
        "src/adapters/database/sqlite.rs",
        "OR (?8 AND deferred_attempts<?9)",
        "OR (?8)",
        ["cargo", "test", "--locked", "--test", "deferred_retry", "deferred_budget_is_bounded"],
    ),
    (
        "B3-认领不放行延后类",
        "src/adapters/database/sqlite.rs",
        "AND (attempt_count<max_attempts OR (status='retry_scheduled' AND deferred_attempts<?4))",
        "AND attempt_count<max_attempts",
        ["cargo", "test", "--locked", "--test", "deferred_retry", "deferred_retries_survive"],
    ),
    (
        "B3-延后通知不去重",
        "src/runtime/worker.rs",
        'format!("task-{}-deferred", claim.task.id)',
        'format!("{run_id}-deferred")',
        ["cargo", "test", "--locked", "--test", "worker", "deferred_failures_notify_only_once"],
    ),
    (
        "A-入队前不再解析课程目录",
        "plugins/lecture/src/service.rs",
        """    let resolved = crate::vault::resolve_course_dir(
        &Path::new(vault_root).join(config.vault_dir.trim_end_matches('/')),
        course,
    );""",
        "    let resolved: Option<std::path::PathBuf> = None;",
        [
            "cargo", "test", "--manifest-path", "plugins/lecture/Cargo.toml",
            "--features", "plugin-entry", "--test", "lecture", "plan_resolves",
        ],
    ),
]


def run(cmd):
    proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
    return proc.returncode, proc.stdout + proc.stderr


def main():
    failures = []
    for name, rel, old, new, cmd in EXPERIMENTS:
        path = ROOT / rel
        original = path.read_text()
        if old not in original:
            print(f"⚠️  {name}: 锚点没找到，跳过（代码已变？）")
            failures.append(f"{name}: 锚点未找到")
            continue
        try:
            path.write_text(original.replace(old, new, 1))
            code, out = run(cmd)
            if code == 0:
                print(f"❌ {name}: 判据**没变红**（测试通过）——判据是摆设")
                failures.append(f"{name}: 判据未变红")
            else:
                failed_line = next(
                    (l for l in out.splitlines() if l.startswith("test result:")), "?"
                )
                print(f"✅ {name}: 判据变红 ✔  ({failed_line.strip()})")
        finally:
            path.write_text(original)
    print()
    if failures:
        print("对照实验未通过：")
        for item in failures:
            print(f"  - {item}")
        return 1
    print("全部对照实验通过：每条判据都能抓住对应的回归。")
    return 0


if __name__ == "__main__":
    sys.exit(main())
