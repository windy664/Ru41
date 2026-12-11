"""广州软件学院机构单点登录（智慧树 机构登录 → CAS），供 polymas 凭证续期用。

分工（2026-12-11 用户定调）：
  · 算术验证码 → 交给局域网服务器上的 Ru41 求解（/solve 桥），人不做题；
  · 智慧树那跳 → 必须浏览器（登录中心的 SESSION 是 JS 写的，纯 HTTP 拿不到）。

⚠️ cas.gzus.edu.cn 在容器里解析不到（宿主 DNS 不认该校域名）⇒ 用 DoH 取 IP，
   再通过 chromium --host-resolver-rules 钉住，不依赖宿主 DNS。
"""
from __future__ import annotations

import base64
import json
import pathlib
import urllib.request

ENTRY = ("https://login.zhihuishu.com/?origin=zhs&service="
         "https://onlineservice-api.zhihuishu.com/gateway/f/v1/login/gologin")
SCHOOL = "广州软件学院"
BRIDGE = "http://192.168.1.223:18399/solve"
TOKEN_PATH = pathlib.Path('/app/data/cap_token')
# 学校 CAS 用的是**学号**，不是智慧树手机号账号 ⇒ 单独一份 0600 凭据（宿主写入，容器只读）
CREDS_PATH = pathlib.Path('/app/data/cas_creds.json')
POLYMAS_HOME = ("https://hike-teaching-center.polymas.com/stu-hike/"
                "agent-course-hike/ai-course-center")
CAPTCHA_TRIES = 6


IP_CACHE = pathlib.Path('/app/data/cas_ip.txt')
DOH = (
    "https://dns.alidns.com/resolve?name=%s&type=A",
    "https://doh.pub/dns-query?name=%s&type=A",
    "https://cloudflare-dns.com/dns-query?name=%s&type=A",
)


def _doh_ip(host: str) -> str:
    """取 CAS 的 A 记录：多 DoH 服务商 + 重试；全挂就用上次成功缓存的 IP。"""
    last = ""
    for provider in DOH:
        for _ in range(2):
            try:
                req = urllib.request.Request(
                    provider % host, headers={"Accept": "application/dns-json"})
                with urllib.request.urlopen(req, timeout=12) as r:
                    d = json.loads(r.read().decode())
                ans = d.get("Answer") or []
                for a in ans:
                    if a.get("type") == 1 and a.get("data"):
                        IP_CACHE.write_text(a["data"])
                        return a["data"]
            except Exception as exc:  # noqa: BLE001
                last = str(exc)[:60]
    try:
        cached = IP_CACHE.read_text().strip()
        if cached:
            print("[sso] DoH 全失败，用缓存 IP " + cached, flush=True)
            return cached
    except OSError:
        pass
    raise RuntimeError("拿不到 CAS IP（DoH 全失败）：" + last)


def _solve(png: bytes) -> str | None:
    tok = TOKEN_PATH.read_text().strip()
    body = json.dumps({"png_b64": base64.b64encode(png).decode()}).encode()
    req = urllib.request.Request(BRIDGE, data=body, method="POST",
                                 headers={"Content-Type": "application/json",
                                          "X-Token": tok})
    try:
        with urllib.request.urlopen(req, timeout=90) as r:
            d = json.loads(r.read().decode())
        return d.get("answer")
    except Exception as exc:  # noqa: BLE001
        print("[sso] 求解桥失败: %s" % str(exc)[:100], flush=True)
        return None


async def _captcha_png(page) -> bytes | None:
    try:
        src = await page.locator("img[src^='data:image']").first.evaluate("e => e.src")
        return base64.b64decode(src.split(",", 1)[1])
    except Exception:
        return None


def _creds(_fallback_user: str = "", _fallback_pass: str = "") -> tuple[str, str]:
    """只认学校统一身份认证（学号）——智慧树账密在这里没有意义：
    实测拿智慧树手机号去 CAS 登录必回 NOUSER（2026-12-11 抓包）。
    缺凭据就明确报错，不再偷偷回退到别的账号。"""
    try:
        d = json.loads(CREDS_PATH.read_text())
        u, p = d.get("username", ""), d.get("password", "")
        if u and p:
            return u, p
    except Exception as exc:  # noqa: BLE001
        print("[sso] 读不到 %s: %s" % (CREDS_PATH, str(exc)[:80]), flush=True)
    return "", ""


async def login(playwright, username: str, password: str) -> dict[str, str]:
    """走机构 SSO；成功返回浏览器上下文里的全部 cookie（name → value）。"""
    username, password = _creds()
    if not (username and password):
        print("[sso] 缺学校统一身份认证（学号/密码）：请检查 data/cas_creds.json", flush=True)
        return {}
    ip = _doh_ip("cas.gzus.edu.cn")
    print("[sso] CAS 解析 %s" % ip, flush=True)
    browser = await playwright.chromium.launch(headless=False, args=[
        "--no-sandbox",
        "--host-resolver-rules=MAP cas.gzus.edu.cn " + ip,
    ])
    ctx = await browser.new_context()
    page = await ctx.new_page()
    try:
        await page.goto(ENTRY, wait_until="domcontentloaded", timeout=60_000)
        await page.wait_for_timeout(4_000)
        await page.locator("text=通过机构登录").first.click(timeout=8_000)
        await page.wait_for_timeout(2_500)
        await page.locator("input[placeholder*='搜索']").first.fill(SCHOOL)
        await page.wait_for_timeout(2_200)
        item = page.locator(".group-item", has_text=SCHOOL).first
        if not await item.count():
            print("[sso] 学校列表里没找到 " + SCHOOL, flush=True)
            return {}
        await item.hover()
        await page.wait_for_timeout(500)
        try:
            await item.locator(".go-login").first.click(timeout=4_000)
        except Exception:
            await item.locator(".go-login").first.evaluate("e => e.click()")
        for _ in range(12):
            await page.wait_for_timeout(1_500)
            if "cas.gzus.edu.cn" in page.url:
                break
        if "cas.gzus.edu.cn" not in page.url:
            print("[sso] 没到 CAS 页: " + page.url[:80], flush=True)
            return {}
        u = page.locator("#userName").first
        if not await u.count():
            print("[sso] CAS 页结构变了（没有 #userName）", flush=True)
            return {}
        for attempt in range(1, CAPTCHA_TRIES + 1):
            # ⚠️ 顺序很重要：先把账号密码填好，**最后**再取验证码图并立刻提交。
            #    先取图再填字段时，页面可能在这中间刷新验证码 ⇒ 提交的答案对不上，
            #    表现就是「连续多次失败但仍停在 CAS 页」（2026-12-11 实测踩过）。
            await u.fill(username)
            await page.locator("#password").first.fill(password)
            png = await _captcha_png(page)
            if png is None:
                print("[sso] 取不到验证码", flush=True)
                return {}
            ans = _solve(png)
            print("[sso] 第 %d 次验证码答案: %s" % (attempt, ans), flush=True)
            if not ans:
                await page.locator("img[src^='data:image']").first.click()
                await page.wait_for_timeout(600)
                continue
            await page.locator("#captcha").first.fill(str(ans))
            clicked = False
            for sel in ["button[type='submit']", "input[type='submit']", "text=登 录", "text=登录"]:
                try:
                    b = page.locator(sel).first
                    if await b.count() and await b.is_visible():
                        await b.click(timeout=5_000)
                        clicked = True
                        break
                except Exception:
                    pass
            if not clicked:
                await page.locator("#captcha").first.press("Enter")
            for _ in range(10):
                await page.wait_for_timeout(1_500)
                if "cas.gzus.edu.cn" not in page.url:
                    break
            if "cas.gzus.edu.cn" in page.url:
                try:
                    await page.locator("img[src^='data:image']").first.click()
                    await page.wait_for_timeout(700)
                except Exception:
                    pass
                continue
            # ⚠️ CAS 放行后还要经过智慧树的 wxTransit 中转页（JS 跳），
            #    必须等 ai-poly 真的落地，否则立刻跳走会拿不到会话（2026-12-11 实测）。
            for _ in range(25):
                await page.wait_for_timeout(1_200)
                ck = {c["name"]: c.get("value", "") for c in await ctx.cookies() if c.get("name")}
                if ck.get("ai-poly"):
                    print("[sso] 登录成功，落到 " + page.url[:90], flush=True)
                    return ck
            print("[sso] 已离开 CAS 但没等到 ai-poly，当前 " + page.url[:80], flush=True)
            return {}
        print("[sso] 连续 %d 次验证码都没过" % CAPTCHA_TRIES, flush=True)
        return {}
    finally:
        await browser.close()
