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
        def log_message(self, fmt, *a):  # silence default stderr logging
            pass

        def do_POST(self):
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
            reply = replies[min(count, len(replies) - 1)]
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
