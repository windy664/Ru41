#!/usr/bin/env python3
"""修复生产 ru41.toml：把书生提为主力模型。

⚠️ 上一轮用 ssh + 双引号 heredoc 改配置时，TOML 字符串的引号被 shell 吃掉
⇒ base_url = https://... 少了引号 ⇒ TOML 解析失败 ⇒ 28 个容器全部起不来。
本脚本走 scp，不经过 shell 引号地狱。
"""

import pathlib
import re
import shutil

CONFIG = pathlib.Path("/home/windy2/ru41-mimo-smoke/ru41.toml")
BACKUP = pathlib.Path("/home/windy2/ru41-mimo-smoke/ru41.toml.bak-20261201-modelswap")

text = CONFIG.read_text()

# ① 先把坏掉的引号补回来（幂等：已带引号则不动）。
for key, value in (
    ("base_url", "https://api.minimax.io/anthropic"),
    ("api", "anthropic-messages"),
    ("api_key_env", "MINIMAX_API_KEY"),
):
    bad = f"{key} = {value}"
    good = f'{key} = "{value}"'
    if bad in text:
        text = text.replace(bad, good)

# ② 顶层 [agent.pi] 段改成「书生是主力」。
lines = text.splitlines()
start = next(i for i, l in enumerate(lines) if l.strip() == "[agent.pi]")
end = next(
    i for i in range(start + 1, len(lines))
    if lines[i].startswith("[") and not lines[i].startswith("[agent.pi.")
)
seg = lines[start:end]


def set_key(seg, key, value):
    for i, line in enumerate(seg):
        if re.match(rf"^{re.escape(key)}\s*=", line):
            seg[i] = f'{key} = "{value}"'
            return True
    return False


assert set_key(seg, "model", "intern/Sage-S2.1-Flash")
assert set_key(seg, "provider", "intern")
assert set_key(seg, "api_key_env", "INTERN_API_KEY")
assert set_key(seg, "base_url", "https://discovery-api.intern-ai.org.cn")
assert set_key(seg, "api", "anthropic-messages")
assert set_key(seg, "fallback_models", "")
# fallback_models = [] （空链：Pi 的 retry 路由仍会选链上唯一那个模型）
for i, line in enumerate(seg):
    if line.startswith("fallback_models"):
        seg[i] = "fallback_models = []"
        break

lines[start:end] = seg
text = "\n".join(lines)

# ③ 末尾补 [agent.pi.providers.minimax]（保留配置，额度恢复后可加回链里）。
if "[agent.pi.providers.minimax]" not in text:
    text += (
        "\n\n[agent.pi.providers.minimax]\n"
        "# MiniMax 额度用尽（402 insufficient_balance 1008），暂时只留配置、不挂进模型链。\n"
        'base_url = "https://api.minimax.io/anthropic"\n'
        'api = "anthropic-messages"\n'
        'api_key_env = "MINIMAX_API_KEY"\n'
    )

# ④ 解析校验：TOML 必须能读出来（这是上一轮翻车的那个点）。
import tomllib

parsed = tomllib.loads(text)
pi = parsed["agent"]["pi"]
assert pi["model"] == "intern/Sage-S2.1-Flash", pi["model"]
assert pi["provider"] == "intern", pi["provider"]
assert pi["api_key_env"] == "INTERN_API_KEY", pi["api_key_env"]
assert pi["base_url"] == "https://discovery-api.intern-ai.org.cn", pi["base_url"]
assert pi["fallback_models"] == [], pi["fallback_models"]
assert parsed["agent"]["pi"]["providers"]["minimax"]["api_key_env"] == "MINIMAX_API_KEY"

shutil.copy2(CONFIG, CONFIG.with_suffix(".toml.bak-fix"))
CONFIG.write_text(text)
print("OK：配置已修好并通过 TOML 解析校验")
print("  model       =", pi["model"])
print("  provider    =", pi["provider"])
print("  base_url    =", pi["base_url"])
print("  fallback    =", pi["fallback_models"])
