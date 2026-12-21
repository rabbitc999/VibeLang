#!/usr/bin/env python
"""Minimal OpenAI-compatible mock server for testing the vibe harness.

POST /v1/chat/completions or /chat/completions responds with a scripted list of
assistant replies (one per call, the last reply repeats). Every request body is
appended to the log file so tests can inspect the repair conversation.

Usage:
  python tests/mock_openai_server.py --port 18080 \
      --replies tests/mock_replies_repair.json --log build/mock_requests.jsonl
"""

import argparse
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def main() -> int:
    """启动 mock 服务：解析命令行参数、载入预设回复列表并注册请求处理器。

    --replies 指向一个助手回复文本数组，--log 为请求体追加写入的 JSONL 文件，
    --state 记录已服务次数（用于按序返回回复，最后一次回复会重复）。
    返回进程退出码；Ctrl-C 中断时正常返回 0。
    """
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", type=int, default=18080)
    ap.add_argument("--replies", required=True, help="JSON file: list of assistant text replies")
    ap.add_argument("--log", required=True, help="JSONL file to append request bodies to")
    ap.add_argument("--state", default=None, help="file holding the number of calls so far")
    args = ap.parse_args()

    with open(args.replies, "r", encoding="utf-8") as f:
        replies = json.load(f)
    state_file = args.state or (args.log + ".count")

    class Handler(BaseHTTPRequestHandler):
        """处理聊天补全 POST 请求：记录请求体并按序返回预设的助手回复。"""

        def log_message(self, fmt, *a):  # silence default stderr logging
            """屏蔽默认访问日志，避免测试输出被每条请求刷屏。"""
            pass

        def do_POST(self):
            """处理一次补全请求：校验路径、记录请求体、按调用次数取回复并返回 OpenAI 风格 JSON。

            非 `/chat/completions` 路径返回 404；请求体无法解析为 JSON 时以 `{"_raw": ...}` 记录。
            副作用：追加请求日志、更新状态计数文件（记录已调用次数）。
            """
            if not self.path.rstrip("/").endswith("/chat/completions"):
                self.send_response(404)
                self.end_headers()
                return
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length).decode("utf-8")
            try:
                body = json.loads(raw)
            except Exception:
                body = {"_raw": raw}
            os.makedirs(os.path.dirname(os.path.abspath(args.log)), exist_ok=True)
            with open(args.log, "a", encoding="utf-8") as lf:
                lf.write(json.dumps(body, ensure_ascii=False) + "\n")

            count = 0
            try:
                with open(state_file, "r", encoding="utf-8") as sf:
                    count = int(sf.read().strip() or "0")
            except Exception:
                count = 0
            # 按调用次数依次取回复；用 min 钳制，使最后一条回复在后续调用中重复。
            reply = replies[min(count, len(replies) - 1)]
            # 计数递增并落盘，保证多次请求间能延续回复序列（模拟多轮修复）。
            with open(state_file, "w", encoding="utf-8") as sf:
                sf.write(str(count + 1))

            payload = {
                "id": f"mock-{count}",
                "object": "chat.completion",
                "created": int(time.time()),
                "model": body.get("model", "mock"),
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": reply},
                        "finish_reason": "stop",
                    }
                ],
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 20,
                    "total_tokens": 120,
                },
            }
            data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    print(f"mock server on http://127.0.0.1:{args.port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
