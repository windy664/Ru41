"""polymas 会话保活（容器内跑）。

目的：polymas 的 ai-poly 会话空闲一段时间会被服务端判失效（实测 2026-12-10 23:56 停用、
2026-12-11 08:57 就已 401）。定时打一次最轻的鉴权接口，让会话保持活跃，
用户就不必反复走「机构登录 + 算术验证码」。

行为：
  1. 用 data/cookies.json 里的 ai-poly 打 /user/user/v2/get-current-user-detail。
  2. code == 200 ⇒ 打印 ok，退出 0。
  3. 否则先跑 refresh_polymas_session.py（sidecar 自带：静默换发，失败会走机构 SSO），
     再验一次；成功退出 0，仍失败退出 2（systemd 记 failed，journal 里能看到）。
"""
from __future__ import annotations

import json
import pathlib
import subprocess
import sys
import urllib.parse
import urllib.request

COOKIE_PATH = 'data/cookies.json'
API = 'https://cloudapi.polymas.com/user/user/v2/get-current-user-detail'
REFRESH = '/scripts/refresh_polymas_session.py'


def load() -> dict[str, str]:
    jar = json.loads(pathlib.Path(COOKIE_PATH).read_text())
    m: dict[str, str] = {}
    for c in jar:
        n = c.get('name')
        if n and n not in m:
            m[n] = c.get('value', '')
    return m


def check(ck: dict[str, str]) -> int:
    cookie = '; '.join(k + '=' + v for k, v in ck.items() if k != 'AI-POLY-UINFO')
    uid = ''
    try:
        uid = json.loads(urllib.parse.unquote(ck.get('AI-POLY-UINFO', ''))).get('userNid', '')
    except Exception:
        pass
    try:
        req = urllib.request.Request(API, data=b'{}', method='POST', headers={
            'Cookie': cookie,
            'Authorization': ck.get('ai-poly', ''),
            'Zhsuid': uid,
            'Content-Type': 'application/json;charset=UTF-8',
            'Origin': 'https://hike-teaching-center.polymas.com',
        })
        with urllib.request.urlopen(req, timeout=20) as r:
            return int(json.loads(r.read().decode('utf-8', 'replace')).get('code') or 0)
    except Exception as exc:  # noqa: BLE001
        print('[keepalive] 请求异常: %s' % str(exc)[:120], flush=True)
        return -1


def main() -> int:
    ck = load()
    code = check(ck)
    print('[keepalive] 验活 code=%s' % code, flush=True)
    if code == 200:
        print('[keepalive] ok（会话仍有效）', flush=True)
        return 0
    print('[keepalive] 会话失效 ⇒ 触发续期', flush=True)
    try:
        subprocess.run(['xvfb-run', '-a', 'python3', '-u', REFRESH], timeout=300, check=False)
    except Exception as exc:  # noqa: BLE001
        print('[keepalive] 续期脚本异常: %s' % str(exc)[:120], flush=True)
    code2 = check(load())
    print('[keepalive] 续期后验活 code=%s' % code2, flush=True)
    return 0 if code2 == 200 else 2


if __name__ == '__main__':
    sys.exit(main())
