#!/usr/bin/env python3
"""复跑对照实验：验证 maxTokens=65536 的稳定性和更大上限的余量。

第一轮三组同窗（A/B/C）的结论：
  A 16384/medium → length（复现生产故障）
  B 32768/low    → length（thinking low 没救回来）
  C 65536/medium → stop ✅

但 n=1/组，上游有随机性 ⇒ 这一轮复跑：
  C1/C2/C3  65536/medium  ×3   —— 稳定性（同窗）
  D         131072/medium      —— 更大上限是否也被接受、余量更大

跑法与第一轮完全一致：同一份 prompt、同样的 --tools / --system-prompt、
只改 models.json 的 maxTokens。臂顺序无关（判据是二元成败），但仍并发跑。
"""

import concurrent.futures as cf
import json
import os
import subprocess
import sys
import time

CONTAINER = "ru41-mimo-worker"
PROMPT = "/tmp/digest_prompt.txt"
WORK = "/tmp/digest_exp2"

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
        {"id": "Sage-S2.1-Flash", "input": ["text", "image"], "maxTokens": %d}
      ]
    }
  }
}
"""

CASES = [
    ("C1", 65536, "medium"),
    ("C2", 65536, "medium"),
    ("C3", 65536, "medium"),
    ("D", 131072, "medium"),
]


def run_case(tag, max_tokens, thinking):
    d = f"{WORK}/{tag}"
    subprocess.run(
        ["docker", "exec", "-i", CONTAINER, "sh", "-s"],
        input=f"mkdir -p {d}/.pi-agent\n",
        text=True,
    )
    subprocess.run(
        ["docker", "exec", "-i", CONTAINER, "sh", "-c", f"cat > {d}/.pi-agent/models.json"],
        input=MODELS_TMPL % max_tokens,
        text=True,
    )
    subprocess.run(
        ["docker", "cp", PROMPT, f"{CONTAINER}:{d}/prompt.txt"],
        capture_output=True,
        text=True,
    )
    cmd = [
        "docker", "exec", "-i", CONTAINER, "sh", "-c",
        "cd {d} && PI_CODING_AGENT_DIR={d}/.pi-agent pi --print --mode json --no-session --no-extensions --no-mcp "
        "--no-skills --no-prompt-templates --no-themes --no-context-files --no-approve "
        "--tools read,write,edit,bash,browser_execute "
        "--system-prompt {sysq} --model intern/Sage-S2.1-Flash --provider intern "
        "--thinking {thinking} \"$(cat prompt.txt)\"".format(
            d=d,
            sysq="'" + SYSTEM.replace("'", "'\\''") + "'",
            thinking=thinking,
        ),
    ]
    started = time.time()
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=2400)
    elapsed = time.time() - started
    out = res.stdout
    with open(f"/tmp/digest_exp2_{tag}.json", "w", encoding="utf-8") as fh:
        fh.write(out)

    stop = None
    usage = {}
    text_len = 0
    thinking_len = 0
    tool_calls = 0
    for line in out.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        msg = ev.get("message")
        if not isinstance(msg, dict):
            continue
        if msg.get("stopReason"):
            stop = msg["stopReason"]
        if msg.get("usage"):
            usage = msg["usage"]
        content = msg.get("content")
        if isinstance(content, list):
            for blk in content:
                if not isinstance(blk, dict):
                    continue
                kind = blk.get("type")
                if kind == "text":
                    text_len += len(blk.get("text", ""))
                elif kind == "thinking":
                    thinking_len += len(blk.get("thinking", ""))
                elif kind in ("toolCall", "tool_use"):
                    tool_calls += 1
    return {
        "case": tag,
        "maxTokens": max_tokens,
        "thinking": thinking,
        "elapsed": round(elapsed, 1),
        "stopReason": stop,
        "output_tokens": usage.get("output"),
        "reasoning_tokens": usage.get("reasoning"),
        "text_len": text_len,
        "thinking_len": thinking_len,
        "tool_calls": tool_calls,
        "exit": res.returncode,
        "stderr_tail": res.stderr[-200:],
    }


def main():
    with cf.ThreadPoolExecutor(max_workers=len(CASES)) as pool:
        futs = [pool.submit(run_case, *case) for case in CASES]
        for fut in cf.as_completed(futs):
            print(json.dumps(fut.result(), ensure_ascii=False), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
