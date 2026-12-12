"""智慧树会话工具：polymas 验活 + 只读注入（collector / signin_watch 共用）。

登录（机构 SSO）由 Ru41 的 Rust 侧负责（ru41 zhihuishu login）；这里只读 cookies.json，
失效就如实返回 False，绝不自己登录 —— 账号密码那条路已经删除。
"""
from __future__ import annotations

import json
import urllib.parse
import urllib.request

from modules.utils import load_cookies


POLYMAS_API = "https://cloudapi.polymas.com/user/user/v2/get-current-user-detail"


def polymas_session_valid(cookies) -> bool:
    """服务端验活 ai-poly 是否仍有效（纯 urllib：无浏览器、无登录动作）。

    登录（机构 SSO）由 Ru41 的 Rust 侧统一负责：ru41 zhihuishu login 每 30 分钟
    验一次活，失效即用 CAS 服务端 API 换发并写回 data/cookies.json。
    这里只做「读 + 判」，绝不自行登录（账号密码登录已弃用）。
    """
    jar: dict = {}
    for item in cookies or []:
        name = item.get("name") if isinstance(item, dict) else None
        if name and name not in jar:
            jar[name] = item.get("value") or ""
    if not jar.get("ai-poly"):
        return False
    cookie = "; ".join(k + "=" + v for k, v in jar.items() if k != "AI-POLY-UINFO")
    uid = ""
    try:
        uid = json.loads(urllib.parse.unquote(jar.get("AI-POLY-UINFO", ""))).get("userNid", "")
    except Exception:
        pass
    try:
        req = urllib.request.Request(
            POLYMAS_API,
            data=b"{}",
            method="POST",
            headers={
                "Cookie": cookie,
                "Authorization": jar.get("ai-poly", ""),
                "Zhsuid": uid,
                "Content-Type": "application/json;charset=UTF-8",
                "Origin": "https://hike-teaching-center.polymas.com",
            },
        )
        with urllib.request.urlopen(req, timeout=20) as resp:
            code = json.loads(resp.read().decode("utf-8", "replace")).get("code")
        print("[login] polymas 验活 code=%s" % code, flush=True)
        return code == 200
    except Exception as exc:  # noqa: BLE001
        print("[login] polymas 验活异常: %s" % str(exc)[:120], flush=True)
        return False


async def ensure_login(session, config, cookie_path: str, login_mod) -> bool:
    """只读登录态：cookies.json 有效就注入浏览器并复检门户；失效如实返回 False。

    ⚠️ 这里不登录。机构 SSO 由 Ru41（Rust，纯 HTTP CAS）续期并写回 cookies.json，
    所以「登录失败」在 sidecar 只有一个含义：Ru41 那边还没把 cookie 换新。
    """
    try:
        fresh = load_cookies(cookie_path)
    except Exception as exc:  # noqa: BLE001
        print("[login] 读取 cookies.json 失败: %s" % str(exc)[:120], flush=True)
        return False
    if not polymas_session_valid(fresh):
        print(
            "[login] polymas 会话已失效：等 Ru41 续期（ru41 zhihuishu login），本轮按未登录处理",
            flush=True,
        )
        return False
    context = session.context
    page = session.page
    try:
        await context.clear_cookies()
        await context.add_cookies(fresh)
    except Exception as exc:
        print(f"[login] 载入 cookies 失败: {str(exc)[:120]}", flush=True)
        return False
    try:
        await page.goto(config.login_url, wait_until="domcontentloaded", timeout=60_000)
    except Exception as exc:
        print(f"[login] 打开登录页失败: {exc}", flush=True)
        return False
    try:
        await login_mod.wait_for_login_complete(page, timeout=10_000)
    except Exception:
        pass
    ok = not login_mod.is_login_page(page.url)
    print("[login] 登录态: %s" % ("有效" if ok else "无效(仍停在登录域)"), flush=True)
    return ok
