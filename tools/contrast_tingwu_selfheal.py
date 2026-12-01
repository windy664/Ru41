#!/usr/bin/env python3
"""对照实验：把听悟「自愈清理」的各种改坏方式逐个试一遍，确认判据会变红。

纪律（AGENTS.md）：判据必须自己验过——「造一个坏输入 ⇒ 它必须红」。
"""

import pathlib
import subprocess
import sys

ROOT = pathlib.Path("/home/torin/Projects/Ru41")
CLIENT = "plugins/tingwu/src/client.rs"

EXPERIMENTS = [
    (
        "自愈整个不做（回到修复前）",
        CLIENT,
        """        if cleanup {
            match self.cleanup_stale_uploads(permanent).await {""",
        """        if false {
            match self.cleanup_stale_uploads(permanent).await {""",
        "stale_uploads_are_cleaned_before_the_next_transcription",
    ),
    (
        "自愈不按时间戳判新旧（会误删正在转写的）",
        CLIENT,
        """    pub fn is_stale_upload(&self, before_millis: i64) -> bool {
        self.is_local_upload()
            && self
                .uploaded_at_millis()
                .is_some_and(|at| at < before_millis)
    }""",
        """    pub fn is_stale_upload(&self, before_millis: i64) -> bool {
        let _ = before_millis;
        self.is_local_upload()
    }""",
        "uploads_newer_than_this_run_are_not_deleted",
    ),
    (
        "自愈只看前缀不看时间戳（会误删正在转写的）",
        CLIENT,
        """        self.is_local_upload()
            && self
                .uploaded_at_millis()
                .is_some_and(|at| at < before_millis)""",
        """        self.is_local_upload()""",
        "uploads_newer_than_this_run_are_not_deleted",
    ),
    (
        "自愈判据整体放水（什么残留都当残留）",
        CLIENT,
        """    pub fn is_stale_upload(&self, before_millis: i64) -> bool {
        self.is_local_upload()
            && self
                .uploaded_at_millis()
                .is_some_and(|at| at < before_millis)
    }""",
        """    pub fn is_stale_upload(&self, before_millis: i64) -> bool {
        let _ = before_millis;
        true
    }""",
        "self_heal_never_touches_user_materials",
    ),
    (
        "自愈失败让整个转写失败",
        CLIENT,
        """                Err(error) => {
                    eprintln!("[tingwu] 清理上一轮残留失败（不影响本次转写）：{error:#}");
                }""",
        """                Err(error) => {
                    return Err(error).context("清理上一轮残留失败");
                }""",
        "self_heal_failure_does_not_fail_the_transcription",
    ),
]


def run(cmd):
    proc = subprocess.run(cmd, cwd=ROOT, capture_output=True, text=True)
    return proc.returncode, proc.stdout + proc.stderr


def main():
    failures = []
    for name, rel, old, new, test_name in EXPERIMENTS:
        path = ROOT / rel
        original = path.read_text()
        if old not in original:
            print(f"⚠️  {name}: 锚点没找到，跳过")
            failures.append(f"{name}: 锚点未找到")
            continue
        try:
            path.write_text(original.replace(old, new, 1))
            code, out = run([
                "cargo", "test", "--manifest-path", "plugins/tingwu/Cargo.toml",
                "--features", "plugin-entry", "--test", "cloud_cleanup", test_name,
            ])
            if code == 0:
                print(f"❌ {name}: 判据**没变红**（测试通过）——判据是摆设")
                failures.append(f"{name}: 判据未变红")
            else:
                line = next((l for l in out.splitlines() if l.startswith("test result:")), "?")
                print(f"✅ {name}: 判据变红 ✔  ({line.strip()})")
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
