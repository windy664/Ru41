"""刷新 polymas 会话 cookie（ai-poly / jt-cas …）。

2026-12-11 重写：
  1. 先验活（服务端 get-current-user-detail code==200）；有效直接退出，绝不再报假成功。
  2. 失效 ⇒ 走机构 SSO（polymas_sso_login）；验证码由局域网服务器上的 Ru41 求解。
  3. 只有真验活通过才写回 data/cookies.json 并打印 [refresh] 已写回。
"""
from __future__ import annotations

import asyncio
import json
import pathlib
import sys
import urllib.parse
import urllib.request

sys.path.insert(0, '/app')
sys.path.insert(0, '/scripts')

from modules.configs import Config  # noqa: E402
from playwright.async_api import async_playwright  # noqa: E402

import polymas_sso_login  # noqa: E402

COOKIE_PATH = 'data/cookies.json'
API = "https://cloudapi.polymas.com/user/user/v2/get-current-user-detail"
WANT = ("ai-poly", "polymas-token", "zhs-jt-cas", "jt-cas", "AI-POLY-UINFO",
        "CASLOGC", "aic-zhs-u", "polymas_locale", "hike-polymas-identity")


def load() -> dict[str, str]:
    data = json.loads(pathlib.Path(COOKIE_PATH).read_text())
    m: dict[str, str] = {}
    for c in data:
        n = c.get("name")
        if n and n not in m:
            m[n] = c.get("value", "")
    return m


def valid(m: dict[str, str]) -> bool:
    if not m.get("ai-poly"):
        return False
    cookie = "; ".join(k + "=" + v for k, v in m.items() if k != "AI-POLY-UINFO")
    uid = ""
    try:
        uid = json.loads(urllib.parse.unquote(m.get("AI-POLY-UINFO", ""))).get("userNid", "")
    except Exception:
        pass
    try:
        req = urllib.request.Request(API, data=b"{}", method="POST", headers={
            "Cookie": cookie,
            "Authorization": m.get("ai-poly", ""),
            "Zhsuid": uid,
            "Content-Type": "application/json;charset=UTF-8",
            "Origin": "https://hike-teaching-center.polymas.com",
        })
        with urllib.request.urlopen(req, timeout=20) as r:
            code = json.loads(r.read().decode("utf-8", "replace")).get("code")
        print("[refresh] 验活 code=%s" % code, flush=True)
        return code == 200
    except Exception as exc:  # noqa: BLE001
        print("[refresh] 验活异常: %s" % str(exc)[:100], flush=True)
        return False


def write(m: dict[str, str]) -> list[str]:
    path = pathlib.Path(COOKIE_PATH)
    data = json.loads(path.read_text())
    have = {c.get("name") for c in data}
    changed: list[str] = []
    for c in data:
        n = c.get("name")
        if n in m and m[n] and c.get("value") != m[n]:
            c["value"] = m[n]
            changed.append(n)
    for n in WANT:
        v = m.get(n)
        if n not in have and v:
            data.append({"name": n, "value": v,
                         "domain": ".polymas.com" if "poly" in n else ".zhihuishu.com",
                         "path": "/"})
            changed.append(n + "(new)")
    tmp = path.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(data, ensure_ascii=False, indent=1))
    tmp.chmod(0o600)
    tmp.replace(path)
    return changed


async def main() -> int:
    cfg = Config(config_path="config.ini")
    cur = load()
    if valid(cur):
        print("[refresh] jar 仍有效，跳过", flush=True)
        return 0
    print("[refresh] jar 失效 ⇒ 机构 SSO（验证码交 Ru41 求解）", flush=True)
    async with async_playwright() as pw:
        ck = await polymas_sso_login.login(pw, cfg.username, cfg.password)
    if not ck:
        print("[refresh] SSO 登录失败", flush=True)
        return 1
    merged = dict(cur)
    merged.update({k: v for k, v in ck.items() if v})
    if not valid(merged):
        print("[refresh] SSO 后验活仍失败", flush=True)
        return 1
    changed = write(merged)
    print("[refresh] 已写回 %s（变化 %s）" % (COOKIE_PATH, changed or "（无变化）"), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(asyncio.run(main()))
