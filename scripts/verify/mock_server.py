#!/usr/bin/env python3
"""Dev-only mock provider for end-to-end checks of the rpi client.

Speaks both wire formats rpi implements:

    POST /v1/chat/completions   OpenAI Chat Completions (SSE)
    POST /v1/messages           Anthropic Messages (SSE)

Turn 1 asks for a `read` tool call; every later turn answers with prose, so a
single run exercises streaming, tool dispatch, the tool-result round-trip and
session persistence without any network access or API key.

Usage:
    python3 scripts/verify/mock_server.py --port 8931 [--log /tmp/requests.jsonl]

Then:
    RPI_BASE_URL=http://127.0.0.1:8931/v1 RPI_MODEL=mock ./target/debug/rpi -p "hi"
"""

from __future__ import annotations

import argparse
import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from socketserver import TCPServer

ANSWER = "The fixture file says hello from the mock provider."


class MockServer(ThreadingHTTPServer):
    def server_bind(self) -> None:
        # HTTPServer normally resolves a hostname here. The mock only uses loopback.
        TCPServer.server_bind(self)
        self.server_name, self.server_port = self.server_address[:2]


def has_tool_result(payload: dict) -> bool:
    for message in payload.get("messages", []):
        if message.get("role") == "tool":
            return True
        content = message.get("content")
        if isinstance(content, list) and any(
            isinstance(block, dict) and block.get("type") == "tool_result"
            for block in content
        ):
            return True
    return False


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    log_path: str | None = None
    delay: float = 0.0
    lock = threading.Lock()

    def _record(self, path: str, payload: dict, headers) -> None:
        if not Handler.log_path:
            return
        entry = {"path": path, "payload": payload, "headers": dict(headers)}
        with Handler.lock, open(Handler.log_path, "a", encoding="utf-8") as handle:
            handle.write(json.dumps(entry) + "\n")

    def _send_sse(self, chunks: list[str]) -> None:
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.send_header("cache-control", "no-cache")
        self.send_header("connection", "close")
        self.end_headers()
        for chunk in chunks:
            if Handler.delay:
                time.sleep(Handler.delay)
            self.wfile.write(chunk.encode())
            self.wfile.flush()
        self.close_connection = True

    def _json(self, status: int, payload: dict) -> None:
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        self.close_connection = True

    def do_POST(self) -> None:  # noqa: N802 - http.server API
        length = int(self.headers.get("content-length", "0"))
        raw = self.rfile.read(length)
        try:
            payload = json.loads(raw)
        except json.JSONDecodeError:
            self._json(400, {"error": {"message": "invalid json"}})
            return
        self._record(self.path, payload, self.headers)

        if self.path.endswith("/chat/completions"):
            self._openai(payload)
        elif self.path.endswith("/messages"):
            self._anthropic(payload)
        else:
            self._json(404, {"error": {"message": f"unknown path {self.path}"}})

    def _openai(self, payload: dict) -> None:
        if not self.headers.get("authorization", "").startswith("Bearer "):
            self._json(401, {"error": {"message": "missing bearer token"}})
            return
        if not payload.get("tools"):
            self._json(400, {"error": {"message": "client sent no tools"}})
            return

        chunks = []
        last = (payload.get("messages") or [{}])[-1]
        prompt = last.get("content") if last.get("role") == "user" else None
        write_paths = {
            "write hello.txt": "hello.txt",
            "write outside": "../outside.txt",
        }
        write_path = write_paths.get(prompt) if isinstance(prompt, str) else None
        if has_tool_result(payload) and write_path is None:
            for piece in ("The fixture file says ", "hello from the mock provider."):
                chunks.append(
                    f"data: {json.dumps({'choices': [{'delta': {'content': piece}}]})}\n\n"
                )
            chunks.append('data: {"choices":[{"delta":{},"finish_reason":"stop"}]}\n\n')
            chunks.append(
                'data: {"choices":[],"usage":{"prompt_tokens":21,"completion_tokens":9}}\n\n'
            )
        else:
            chunks.append(
                "data: "
                + json.dumps(
                    {
                        "choices": [
                            {
                                "delta": {
                                    "tool_calls": [
                                        {
                                            "index": 0,
                                            "id": "call_mock_1",
                                            "type": "function",
                                            "function": {
                                                "name": "write" if write_path else "read",
                                                "arguments": json.dumps(
                                                    {"path": write_path, "content": "approved"}
                                                    if write_path
                                                    else {"path": "hello.txt"}
                                                ),
                                            },
                                        }
                                    ]
                                }
                            }
                        ]
                    }
                )
                + "\n\n"
            )
            chunks.append(
                'data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}\n\n'
            )
        chunks.append("data: [DONE]\n\n")
        self._send_sse(chunks)

    def _anthropic(self, payload: dict) -> None:
        if not self.headers.get("x-api-key"):
            self._json(401, {"error": {"message": "missing x-api-key"}})
            return
        if not self.headers.get("anthropic-version"):
            self._json(400, {"error": {"message": "missing anthropic-version"}})
            return

        events = [
            {
                "type": "message_start",
                "message": {"id": "msg_mock", "usage": {"input_tokens": 21}},
            }
        ]
        if has_tool_result(payload):
            events.append(
                {
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "text", "text": ""},
                }
            )
            for piece in ("The fixture file says ", "hello from the mock provider."):
                events.append(
                    {
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": {"type": "text_delta", "text": piece},
                    }
                )
            events.append({"type": "content_block_stop", "index": 0})
        else:
            events.append(
                {
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_mock_1",
                        "name": "read",
                        "input": {},
                    },
                }
            )
            events.append(
                {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {
                        "type": "input_json_delta",
                        "partial_json": '{"path": "hello.txt"}',
                    },
                }
            )
            events.append({"type": "content_block_stop", "index": 0})
        events.append(
            {
                "type": "message_delta",
                "delta": {
                    "stop_reason": "end_turn" if has_tool_result(payload) else "tool_use"
                },
                "usage": {"output_tokens": 9},
            }
        )
        events.append({"type": "message_stop"})

        chunks = [f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events]
        self._send_sse(chunks)

    def log_message(self, fmt: str, *args) -> None:  # quieter output
        sys.stderr.write("mock: " + (fmt % args) + "\n")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--log", default=None)
    parser.add_argument(
        "--delay", type=float, default=0.0, help="seconds to stall before each SSE chunk"
    )
    args = parser.parse_args()

    Handler.log_path = args.log
    Handler.delay = args.delay
    server = MockServer(("127.0.0.1", args.port), Handler)
    print(f"listening on http://127.0.0.1:{server.server_port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
