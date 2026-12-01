#!/usr/bin/env python3
"""抓 Pi 实际发给端点的 Anthropic 请求体。

目的：看清 Pi 到底在请求里带不带 `thinking`（Anthropic 的 budget_tokens）、
`max_tokens` 传的是多少。

做法：在容器里起一个最小的 HTTP 服务冒充端点，把请求头/请求体打印出来，
再让 pi --print 打过来一次。

判据（生产侧）：请求体里的 max_tokens 必须等于我们在 models.json 里写的值。
如果服务端仍然无视 thinking.budget_tokens（书生端点实测如此），那
「调低思考档位」就不是有效的缓解手段，只有抬 max_tokens 有效。
"""

import http.server
import json
import os
import socketserver
import sys
import threading

OUT = "/tmp/pi_request_capture.json"
MODEL_MAX_TOKENS = int(os.environ.get("CAP_MAX_TOKENS", "65536"))
THINKING = os.environ.get("CAP_THINKING", "medium")
PORT = int(os.environ.get("CAP_PORT", "18081"))

BODY = {
    "id": "msg_capture",
    "type": "message",
    "role": "assistant",
    "model": "Sage-S2.1-Flash",
    "content": [{"type": "text", "text": '{"summary":"captured"}'}],
    "stop_reason": "end_turn",
    "stop_sequence": None,
    "usage": {"input_tokens": 11, "output_tokens": 5},
}


class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):  # noqa: N802
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw)
        except Exception:
            payload = {"_raw": raw[:4000].decode("utf-8", "replace")}
        record = {
            "path": self.path,
            "headers": {k: v for k, v in self.headers.items()},
            "payload": payload,
        }
        with open(OUT, "w", encoding="utf-8") as fh:
            json.dump(record, fh, ensure_ascii=False, indent=2)
        body = json.dumps(BODY).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def main():
    socketserver.TCPServer.allow_reuse_address = True
    with socketserver.TCPServer(("0.0.0.0", PORT), Handler) as httpd:
        thread = threading.Thread(target=httpd.serve_forever, daemon=True)
        thread.start()
        print(f"capture server on :{PORT}", flush=True)
        # 等 pi 打过来（最多 120 秒）。
        for _ in range(1200):
            if os.path.exists(OUT) and os.path.getsize(OUT) > 0:
                break
            threading.Event().wait(0.1)
        httpd.shutdown()
    if not os.path.exists(OUT):
        print("没抓到请求")
        return 1
    with open(OUT, encoding="utf-8") as fh:
        rec = json.load(fh)
    payload = rec["payload"]
    print("=== 请求体关键字段")
    print("model:", payload.get("model"))
    print("max_tokens:", payload.get("max_tokens"))
    print("thinking:", json.dumps(payload.get("thinking"), ensure_ascii=False))
    print("keys:", sorted(payload.keys()))
    return 0


if __name__ == "__main__":
    sys.exit(main())
