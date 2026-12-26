"""把 Autovisor 的浏览器启动替换成连接 ru41-browserd 的共享 Chromium（CDP）。

2026-12-26 浏览器合并：sidecar 不再自带 chromium / Xvfb，Playwright 只做 CDP 客户端。
- 默认连 headed 实例（保持原来 headless=False + Xvfb 的行为/风控特征）；
- 每次 create_browser_session 新建独立 context（cookie 隔离）；
- session.close() 只关闭自己的 context，不关共享浏览器。
"""
from __future__ import annotations

import os
import sys

DEFAULT_CDP_URL = "ws://ru41-browser:3000/chromium?headed=1"


class MergedSession:
    """和 modules.browser.BrowserSession 同形，但 close 只释放自己的 context。"""

    def __init__(self, browser, context, page):
        self.browser = browser
        self.context = context
        self.page = page
        self.attached = True

    async def close(self) -> None:
        try:
            await self.context.close()
        except Exception:  # noqa: BLE001 - 关闭失败不影响退出
            pass


async def create_browser_session(playwright, config, cookies, logger):
    sys.path.insert(0, "/app")
    import modules.browser as mod

    url = os.environ.get("RU41_BROWSER_CDP_URL", DEFAULT_CDP_URL)
    logger.info(f"[ru41] 合并模式：连接共享浏览器 {url}")
    browser = await playwright.chromium.connect_over_cdp(url)
    context = await browser.new_context(viewport={"width": 1600, "height": 900})
    if cookies:
        await context.add_cookies(cookies)
        logger.info("已加载 Cookies!")
    else:
        logger.info("未找到 Cookies,将跳转至登录页.")
    page = await context.new_page()
    await mod._prepare_page(page, logger)
    return MergedSession(browser, context, page)


def patch() -> None:
    """在目标脚本 import modules.browser 之前替换 create_browser_session。"""
    sys.path.insert(0, "/app")
    import modules.browser as mod

    mod.create_browser_session = create_browser_session
