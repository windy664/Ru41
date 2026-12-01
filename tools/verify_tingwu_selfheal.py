#!/usr/bin/env python3
"""生产端到端验证：听悟云端残留自愈（trans_id 泄漏的自愈修复）。

验证口径（对着「判据自己会错」的教训设计）：
  ① **必须先能造出残留**（转写中途 kill ⇒ 上传成功、清理没走到）——
     造不出来就判失败、不往下走（上一轮用纯正弦波就踩过这个坑：
     无语音音频听悟秒回空文本 ⇒ 转写瞬间完成 ⇒ kill 赶不上 ⇒ 验证无效）。
  ② **前后对照**：造完残留后立刻复查它**还在**（证明没有别的机制偷偷清掉），
     再跑一次完整转写 ⇒ 断言它**没了** ⇒ 这就是自愈干的。
  ③ **安全断言**：用户的资料（`aliyun-drive-` / `meeting#`）一个不少。

⚠️ 三个坑（都踩过）：
  - `pkill -f "tingwu transcribe"` 会**匹配到自己那条命令行**
    （`sh -c` 的 argv 里就写着这句话）⇒ 把脚本用 stdin 喂进 `sh -s`。
  - 宿主 223 **没有 ffmpeg** ⇒ 音频素材要在容器里造（`ru41-lecture` 有 ffmpeg）。
  - kill 的时机不能写死 ⇒ 改成「**云端一出现新上传就立刻 kill**」
    （写死延迟会跟平台快慢赛跑：实测 90 秒音频转写只要 18 秒，15 秒才勉强赶上）。

断言逻辑抽成了 `check()`，配套负向测试见 `tools/test_verify_tingwu_selfheal.py`
（造坏输入 ⇒ 必须报红 ⇒ 证明这套判据不是摆设）。
"""

import json
import subprocess
import sys
import time

WORKER = "ru41-mimo-worker"
LECTURE = "ru41-lecture"
PROBE_DIR = "/data/lecture/selfhealprobe"
PROBE = f"{PROBE_DIR}/real90s.mp3"
PROBE_SECONDS = 90
UPLOAD_TIMEOUT = 40       # 等「云端出现新上传」的上限（秒）


def docker(*args, stdin=None):
    return subprocess.run(
        ["docker", *args], capture_output=True, text=True, input=stdin
    )


def sh(script, container=WORKER):
    """把脚本喂给容器里的 `sh -s`（argv 不含关键字 ⇒ pkill 不会误伤自己）。"""
    return docker("exec", "-i", container, "sh", "-s", stdin=script)


def cloud():
    """返回 (rc-upload- 集合, 用户资料集合)。"""
    result = docker("exec", WORKER, "ru41", "tingwu", "list", "200")
    raw = result.stdout
    if "{" not in raw:
        return set(), set()
    data = json.loads(raw[raw.index("{"):])
    uploads, user_data = set(), set()
    for task in data.get("tasks", []):
        task_id = str(task.get("task_id", ""))
        if task_id.startswith("rc-upload-"):
            uploads.add(task_id)
        else:
            user_data.add(task_id)
    return uploads, user_data


def check(uploads0, leaked, uploads2, user0, user2):
    """判据本体：返回**失败原因列表**（空列表 = 通过）。

    拆成独立函数是为了能写负向测试（造坏输入 ⇒ 必须报红）。
    """
    problems = []
    if leaked & uploads2:
        problems.append(f"自愈没生效：造出来的残留还在 {sorted(leaked & uploads2)}")
    if uploads0 & uploads2:
        problems.append(f"基线残留没被清掉：{sorted(uploads0 & uploads2)}")
    if user0 - user2:
        problems.append(f"用户的资料被删了：{sorted(user0 - user2)}")
    return problems


def make_probe():
    return docker(
        "exec", LECTURE, "sh", "-c",
        f"mkdir -p {PROBE_DIR} && "
        # 动态找一份**真实课堂录音**，不硬编码 ID（ID 会变、也会记错）
        "SRC=$(find /data/lecture -maxdepth 3 -name '*.m4a' -size +2M | head -1) && "
        "echo \"SRC=$SRC\" && "
        f"ffmpeg -y -hide_banner -loglevel error -i \"$SRC\" -t {PROBE_SECONDS} -vn "
        f"-ac 1 -ar 16000 -c:a libmp3lame -b:a 64k {PROBE} && ls -l {PROBE}",
    )


def kill_when_uploaded(uploads0):
    """起转写，云端一出现新上传就立刻 kill ⇒ 稳稳落在「已上传、未清理」的窗口里。

    ⚠️ 本脚本是**在生产机 223 上跑的**（docker 在本机），不要再套 ssh。
    ⚠️ 杀进程的那句 `pkill -f "tingwu transcribe"` 必须走 stdin（`sh -s`），
       否则 `sh -c` 的 argv 里就含着这句话 ⇒ pkill 会把**自己**也杀掉。
    """
    # 后台起转写：脚本经 stdin 喂给容器里的 `sh -s`（argv 干净）
    proc = subprocess.Popen(
        ["docker", "exec", "-i", WORKER, "sh", "-s"],
        stdin=subprocess.PIPE, stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL, text=True,
    )
    proc.stdin.write(
        f"ru41 tingwu transcribe {PROBE} --text-out /tmp/sh1.txt > /tmp/sh1.out 2>&1\n"
    )
    proc.stdin.close()

    deadline = time.time() + UPLOAD_TIMEOUT
    new_ids = set()
    while time.time() < deadline:
        uploads, _ = cloud()
        new_ids = uploads - uploads0
        if new_ids:
            break
        time.sleep(2)
    # 给上传留 2 秒落定，再 kill
    time.sleep(2)
    sh('pkill -9 -f "tingwu transcribe" || true\nsleep 1\n')
    try:
        proc.wait(timeout=30)
    except subprocess.TimeoutExpired:
        proc.kill()
    time.sleep(3)
    return new_ids


def main():
    print("① 造探针：真实课堂录音截前 90 秒 → mp3")
    result = make_probe()
    print("   ", (result.stdout + result.stderr).strip().splitlines()[-2:])
    if result.returncode != 0:
        print("❌ 探针没造出来")
        return 1

    uploads0, user0 = cloud()
    print(f"② 基线：rc-upload- 残留 {len(uploads0)} 个 {sorted(uploads0)}；"
          f"用户资料 {len(user0)} 份")

    print("③ 起转写，云端一出现新上传就 kill（此时清理还没走到 ⇒ 必然留下残留）…")
    leaked = kill_when_uploaded(uploads0)
    uploads1, _ = cloud()
    print(f"   kill 之后 rc-upload- 残留 {len(uploads1)} 个；本次新造出 {len(leaked)} 个 {sorted(leaked)}")
    if not leaked:
        print("❌ 没造出残留 ⇒ 这轮验证无效（转写太快 / kill 没打中）")
        return 1
    print("   ✅ 残留已复现")

    print("④ 再跑一次完整转写 ⇒ 自愈应当把残留清掉（本次自己的任务也会被正常删除）")
    started = time.time()
    result = docker("exec", WORKER, "ru41", "tingwu", "transcribe",
                    PROBE, "--text-out", "/tmp/sh2.txt", "--no-fallback")
    elapsed = time.time() - started
    out = result.stdout
    if "{" in out:
        out = out[out.index("{"):]
    print("   ", " ".join(out.split())[:300])
    print(f"    本次转写耗时 {elapsed:.1f}s")
    time.sleep(5)
    uploads2, user2 = cloud()
    print(f"   转写之后 rc-upload- 残留 {len(uploads2)} 个 {sorted(uploads2)}")

    docker("exec", LECTURE, "sh", "-c", f"rm -rf {PROBE_DIR}")
    docker("exec", WORKER, "sh", "-c", "rm -f /tmp/sh1.txt /tmp/sh1.out /tmp/sh2.txt")

    problems = check(uploads0, leaked, uploads2, user0, user2)
    if problems:
        for problem in problems:
            print(f"❌ {problem}")
        return 1
    print(f"✅ 自愈生效：残留清空（{len(uploads2)} 个），用户资料 {len(user2)} 份一个没少")
    return 0


if __name__ == "__main__":
    sys.exit(main())
