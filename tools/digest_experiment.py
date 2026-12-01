#!/usr/bin/env python3
"""对照实验：同一份晚报 prompt，只变 maxTokens / thinking 档，看哪组能真正写完。

三组：
  A  maxTokens=16384  thinking=medium  ← 现状（Pi 默认值）
  B  maxTokens=32768  thinking=low     ← 候选修法
  C  maxTokens=65536  thinking=medium  ← 候选修法

跑法完全照 Ru41 的真实调用（同样的 --tools / --system-prompt / 同样的模型），
只改 models.json 里的 maxTokens 和 --thinking 参数。
"""

import json
import os
import subprocess
import sys
import time

CONTAINER = "ru41-mimo-worker"
PROMPT = "/tmp/digest_prompt.txt"
WORK = "/tmp/digest_exp"

# Ru41 真实调用里的系统提示（src/adapters/agent/pi/rpc.rs）
SYSTEM = (
    "Carry out the task in the request using the available tools. "
    "Look up anything factual with the tools: schedules, balances, "
    "deadlines, file contents and notes must be read, never recalled from "
    "memory or guessed. The request context is a hint, not the "
    "source of truth — if it does not contain the answer, use a tool "
    "(read/bash, or a CLI such as 'ru41 event list --days 1' for today's "
    "schedule) before answering. "
    "Use the minimum number of tool calls that directly answers the "
    "user's exact request. Do not inspect directories, run general "
    "--help commands, or gather adjacent/background data unless the "
    "user asked for it or the selected skill explicitly requires it. "
    "Stop once you have enough evidence for the requested scope. "
    "When finished, your last message must be a JSON object with one "
    "nonempty string field named summary. The summary field must "
    "contain the COMPLETE deliverable (the full report or full answer, "
    "in Markdown) — do not answer in a message first and then compress "
    "it into a one-paragraph summary. If the tools cannot find it, "
    "say so in the summary. "
    "If you produced files the user should SEE (a screenshot, a chart, "
    "a generated document), also include a media array in that JSON: "
    "items are either a path relative to your working directory, or "
    "objects {kind, source, filename} where kind is image|video|voice|file. "
    "Only list files you actually created in this run; paths outside the "
    "working directory are dropped."
)

MODELS_TMPL = """{
  "providers": {
    "intern": {
      "baseUrl": "https://discovery-api.intern-ai.org.cn",
      "api": "anthropic-messages",
      "apiKey": "$INTERN_API_KEY",
      "models": [
        {"id": "Sage-S2.1-Flash", "input": ["text", "image"], "maxTokens": %d, "reasoning": true}
      ]
    }
  }
}
"""

CASES = [
    ("A", 16384, "medium"),
    ("B", 32768, "low"),
    ("C", 65536, "medium"),
]


def run_case(tag, max_tokens, thinking):
    d = f"{WORK}/{tag}"
    subprocess.run(["docker", "exec", "-i", CONTAINER, "sh", "-s"],
                   input=f"mkdir -p {d}/.pi-agent\n", text=True)
    # 写 models.json
    subprocess.run(["docker", "exec", "-i", CONTAINER, "sh", "-c",
                    f"cat > {d}/.pi-agent/models.json"],
                   input=MODELS_TMPL % max_tokens, text=True)
    # 写 prompt 文件
    subprocess.run(["docker", "cp", PROMPT, f"{CONTAINER}:{d}/prompt.txt"],
                   capture_output=True, text=True)
    cmd = [
        "docker", "exec", "-i", CONTAINER, "sh", "-c",
        "cd {d} && PI_CODING_AGENT_DIR={d}/.pi-agent pi --print --mode json --no-session --no-extensions --no-mcp "
        "--no-skills --no-prompt-templates --no-themes --no-context-files --no-approve "
        "--tools read,write,edit,bash,browser_execute "
        "--system-prompt {sysq} --model intern/Sage-S2.1-Flash --provider intern "
        "--thinking {thinking} \"$(cat prompt.txt)\"".format(
            d=d, sysq="'" + SYSTEM.replace("'", "'\\''") + "'", thinking=thinking),
    ]
    started = time.time()
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=1800)
    elapsed = time.time() - started
    out = res.stdout
    with open(f"/tmp/digest_exp_{tag}.json", "w", encoding="utf-8") as fh:
        fh.write(out)
    # 统计
    stop, usage, text_len = None, {}, 0
    for line in out.splitlines():
        line = line.strip()
        if not line or not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        m = ev.get("message")
        if isinstance(m, dict):
            if m.get("stopReason"):
                stop = m["stopReason"]
            if m.get("usage"):
                usage = m["usage"]
            c = m.get("content")
            if isinstance(c, list):
                for x in c:
                    if isinstance(x, dict) and x.get("type") == "text":
                        text_len += len(x.get("text", ""))
    return {
        "case": tag, "maxTokens": max_tokens, "thinking": thinking,
        "elapsed": round(elapsed, 1), "stopReason": stop,
        "output_tokens": usage.get("output"), "reasoning_tokens": usage.get("reasoning"),
        "text_len": text_len, "exit": res.returncode,
        "stderr_tail": res.stderr[-300:],
    }


def main():
    tag = sys.argv[1]
    if tag == "all":
        import concurrent.futures as cf
        with cf.ThreadPoolExecutor(max_workers=3) as pool:
            futs = {pool.submit(run_case, t, mt, th): t for t, mt, th in CASES}
            for fut in cf.as_completed(futs):
                print(json.dumps(fut.result(), ensure_ascii=False), flush=True)
        return 0
    for t, mt, th in CASES:
        if t == tag:
            print(json.dumps(run_case(t, mt, th), ensure_ascii=False, indent=2))
            return 0
    print("用法: digest_experiment.py A|B|C")
    return 1


if __name__ == "__main__":
    sys.exit(main())
