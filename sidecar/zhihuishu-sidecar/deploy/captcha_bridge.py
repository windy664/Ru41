"""验证码求解桥：把 sidecar 浏览器截到的验证码交给 Ru41 求解（宿主上运行）。

为什么需要：智慧树的 SSO 回调必须由浏览器完成（登录中心那侧的 SESSION 是 JS 写的），
但算术验证码这一步 Ru41 已经内置了模板求解器 —— 用它，人就不用再做题。

协议：POST /solve  JSON {"png_b64": "..."}  头 X-Token: <token>
      响应 {"ok": true, "answer": "8"}
"""
from __future__ import annotations
import base64, hmac, json, pathlib, subprocess
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DATA = pathlib.Path.home() / 'Projects/zhihuishu-sidecar/data'
TOKEN_FILE = DATA / 'cap_token'
SHARED_PNG = DATA / '_cap_solve.png'
INNER_PATH = '/data/zhihuishu/_cap_solve.png'
CONTAINER = 'ru41-zhihuishu'


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        print('[bridge] ' + (fmt % args), flush=True)

    def _json(self, code, obj):
        body = json.dumps(obj, ensure_ascii=False).encode()
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        if self.path != '/solve':
            return self._json(404, {"error": "not found"})
        try:
            want = TOKEN_FILE.read_text().strip()
        except OSError:
            return self._json(503, {"error": "no token"})
        if not hmac.compare_digest(self.headers.get('X-Token', ''), want):
            return self._json(403, {"error": "bad token"})
        try:
            n = int(self.headers.get('Content-Length') or 0)
            payload = json.loads(self.rfile.read(n) or b"{}")
            png = base64.b64decode(payload.get('png_b64', ''))
        except Exception as exc:
            return self._json(400, {"error": str(exc)[:100]})
        if not png:
            return self._json(400, {"error": "empty png"})
        SHARED_PNG.write_bytes(png)
        try:
            r = subprocess.run(
                ['docker', 'exec', CONTAINER, 'ru41', 'jwxt', 'solve-captcha', INNER_PATH],
                capture_output=True, text=True, timeout=120,
            )
        except Exception as exc:
            return self._json(500, {"error": str(exc)[:100]})
        out = r.stdout
        start = out.find('{')
        resp = {}
        if start >= 0:
            try:
                resp = json.loads(out[start:])
            except Exception:
                resp = {}
        if not resp:
            return self._json(502, {"error": "solve failed", "raw": out[:120]})
        return self._json(200, {"ok": bool(resp.get("ok")), "answer": resp.get("answer")})


if __name__ == "__main__":
    ThreadingHTTPServer(('0.0.0.0', 18399), Handler).serve_forever()
