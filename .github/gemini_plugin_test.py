"""Behavior tests for the Gemini backend in extensions/providers with local mocks."""

import http.server
import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PLUGIN = ROOT / "extensions/providers/main.py"


class MockServer:
    def __init__(self):
        self.requests = []
        self.get_requests = []
        self.post_script = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def respond(self, status, body, headers=None, content_type="application/json"):
                data = body if isinstance(body, bytes) else json.dumps(body).encode()
                self.send_response(status)
                self.send_header("Content-Type", content_type)
                self.send_header("Content-Length", str(len(data)))
                for name, value in (headers or {}).items():
                    self.send_header(name, value)
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                outer.get_requests.append(
                    (self.path, self.headers.get("x-goog-api-key"))
                )
                if "pageToken=" in self.path:
                    body = {
                        "models": [
                            {
                                "name": "models/gemini-local-2",
                                "supportedGenerationMethods": ["generateContent"],
                                "inputTokenLimit": 77777,
                            },
                            {
                                "name": "models/embed",
                                "supportedGenerationMethods": ["embedContent"],
                            },
                        ]
                    }
                else:
                    body = {
                        "models": [
                            {
                                "name": "models/gemini-local",
                                "supportedGenerationMethods": ["generateContent"],
                                "inputTokenLimit": 55555,
                                "outputTokenLimit": 1111,
                            }
                        ],
                        "nextPageToken": "a+/=",
                    }
                self.respond(200, body)

            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                raw = self.rfile.read(length).decode("utf-8")
                body = json.loads(raw) if raw else {}
                outer.requests.append((self.path, dict(self.headers), body))
                action = outer.post_script.pop(0)
                status = action.get("status", 200)
                headers = action.get("headers")
                if "partial" in action:
                    self.send_response(status)
                    self.send_header("Content-Type", "text/event-stream")
                    for name, value in (headers or {}).items():
                        self.send_header(name, value)
                    self.end_headers()
                    self.wfile.write(action["partial"])
                    self.wfile.flush()
                    self.close_connection = True
                    return
                if "sse" in action:
                    payload = "".join(
                        "data: " + json.dumps(frame) + "\n\n"
                        for frame in action["sse"]
                    ).encode()
                    self.respond(
                        status, payload, headers, "text/event-stream; charset=utf-8"
                    )
                    return
                self.respond(
                    status, action.get("json", {}), headers, "application/json"
                )

        self.server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_port
        self.thread = threading.Thread(
            target=self.server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True
        )
        self.thread.start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)


class PluginProcess:
    def __init__(self, user_dir):
        env = dict(os.environ)
        env["YAK_USER_PATH"] = user_dir
        self.proc = subprocess.Popen(
            [sys.executable, "-u", str(PLUGIN)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            bufsize=1,
            env=env,
        )
        self.next_id = 0
        self.lines = queue.Queue()
        self.stderr_lines = []
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self):
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                self.lines.put(json.loads(line))
            except json.JSONDecodeError:
                self.lines.put({"_raw": line})
        self.lines.put(None)

    def _read_stderr(self):
        for line in self.proc.stderr:
            self.stderr_lines.append(line.rstrip("\n"))

    def request(self, frame, timeout=15.0):
        self.next_id += 1
        rid = self.next_id
        message = dict(frame)
        message["id"] = rid
        self.proc.stdin.write(json.dumps(message) + "\n")
        self.proc.stdin.flush()
        events = []
        deadline = time.time() + timeout
        while True:
            remaining = deadline - time.time()
            if remaining <= 0:
                raise AssertionError(
                    f"plugin timed out for id {rid}; stderr={self.stderr_lines!r}"
                )
            try:
                item = self.lines.get(timeout=remaining)
            except queue.Empty:
                raise AssertionError(
                    f"plugin timed out for id {rid}; stderr={self.stderr_lines!r}"
                )
            if item is None:
                raise AssertionError(
                    f"plugin exited early; stderr={self.stderr_lines!r}"
                )
            if item.get("id") != rid:
                continue
            if item.get("type") == "provider_event":
                events.append(item)
                continue
            return item, events

    def initialize(self, user_dir):
        reply, _ = self.request(
            {
                "type": "initialize",
                "v": 1,
                "params": {"version": "test", "cwd": user_dir, "user_dir": user_dir},
            }
        )
        if "error" in reply:
            raise AssertionError(f"initialize failed: {reply}")
        return reply["result"]

    def provider(self, action, params, timeout=15.0):
        return self.request(
            {"type": "provider", "v": 1, "action": action, "params": params},
            timeout=timeout,
        )

    def close(self):
        if self.proc.poll() is None:
            try:
                self.proc.stdin.write(json.dumps({"type": "shutdown"}) + "\n")
                self.proc.stdin.flush()
                self.proc.stdin.close()
            except Exception:
                pass
            try:
                self.proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        for stream in (self.proc.stdout, self.proc.stderr):
            try:
                stream.close()
            except Exception:
                pass


SUCCESS_FRAMES = [
    {"candidates": [{"content": {"parts": [{"text": "hello"}]}}]},
    {
        "candidates": [{"finishReason": "STOP"}],
        "usageMetadata": {"promptTokenCount": 2, "candidatesTokenCount": 1},
    },
]


class GeminiPluginTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="yak-gemini-plugin-")
        self.user = os.path.join(self.tmp.name, "user")
        os.makedirs(self.user)
        self.server = MockServer()
        self.plugin = PluginProcess(self.user)
        self.capabilities = self.plugin.initialize(self.user)

    def tearDown(self):
        self.plugin.close()
        self.server.close()
        self.tmp.cleanup()

    def provider_payload(self, model_id="gemini-local"):
        return {
            "name": "mock",
            "kind": "gemini",
            "base_url": f"http://127.0.0.1:{self.server.port}/v1beta",
            "api_key": "local-key",
            "model_id": model_id,
            "headers": {},
            "options": {},
            "supports_images": True,
        }

    def request_payload(self):
        return {
            "system": None,
            "history": [],
            "prompt": "hi",
            "attachments": [],
            "tools": [],
            "reasoning": None,
            "cache_anchor": None,
            "cache_key": None,
            "cache_ttl": None,
            "max_request_bytes": 0,
        }

    def stream(self, stream=True):
        return self.plugin.provider(
            "stream",
            {
                "provider": self.provider_payload(),
                "request": self.request_payload(),
                "stream": stream,
            },
        )

    def test_initialize_declares_native_gemini_alongside_chatgpt_commands(self):
        providers = self.capabilities["providers"]
        self.assertEqual(len(providers), 2)
        native = next(p for p in providers if p["kind"] == "gemini")
        self.assertEqual(native["wire"], "native")
        self.assertNotIn("auth", native)
        commands = self.capabilities.get("commands", [])
        self.assertIn("login", commands)
        self.assertIn("logout", commands)

    def test_stream_503_then_200_retries_and_succeeds(self):
        self.server.post_script = [
            {"status": 503, "json": {"error": {"message": "busy"}}},
            {"status": 200, "sse": SUCCESS_FRAMES},
        ]
        reply, events = self.stream()
        self.assertNotIn("error", reply, reply)
        self.assertEqual(len(self.server.requests), 2)
        texts = [e["event"] for e in events if e.get("event", {}).get("type") == "text"]
        self.assertEqual(texts, [{"type": "text", "text": "hello"}])
        done = [e["event"] for e in events if e.get("event", {}).get("type") == "done"]
        self.assertEqual(done[0]["stop"], "stop")

    def test_stream_429_honors_retry_after_header(self):
        self.server.post_script = [
            {
                "status": 429,
                "json": {"error": {"message": "slow down"}},
                "headers": {"Retry-After": "0"},
            },
            {"status": 200, "sse": SUCCESS_FRAMES},
        ]
        started = time.monotonic()
        reply, events = self.stream()
        elapsed = time.monotonic() - started
        self.assertNotIn("error", reply, reply)
        self.assertEqual(len(self.server.requests), 2)
        # Retry-After: 0 overrides the ~1s base backoff for HTTP failures
        self.assertLess(elapsed, 0.8)
        self.assertTrue(
            any(e.get("event", {}).get("type") == "done" for e in events)
        )

    def test_stream_408_is_retried_like_a_server_error(self):
        self.server.post_script = [
            {
                "status": 408,
                "json": {"error": {"message": "request timeout"}},
                "headers": {"Retry-After": "0"},
            },
            {"status": 200, "sse": SUCCESS_FRAMES},
        ]
        reply, events = self.stream()
        self.assertNotIn("error", reply, reply)
        self.assertEqual(len(self.server.requests), 2)
        self.assertTrue(
            any(e.get("event", {}).get("type") == "done" for e in events)
        )

    def test_no_retry_after_first_body_byte(self):
        partial = b'data: {"candidates":[{"content":{"parts":[{"text":"partial"}]}}]}\n\n'
        self.server.post_script = [{"status": 200, "partial": partial}]
        reply, events = self.stream()
        self.assertIn("error", reply)
        self.assertEqual(len(self.server.requests), 1)
        self.assertTrue(
            any(
                e.get("event", {}).get("type") == "text"
                and e["event"].get("text") == "partial"
                for e in events
            )
        )

    def test_400_is_not_retried(self):
        self.server.post_script = [
            {"status": 400, "json": {"error": {"message": "bad request"}}}
        ]
        reply, _ = self.stream()
        self.assertIn("error", reply)
        self.assertIn("HTTP 400", reply["error"])
        self.assertEqual(len(self.server.requests), 1)

    def test_models_paginates_and_caches_metadata(self):
        reply, _ = self.plugin.provider(
            "models",
            {
                "provider": {
                    "name": "mock",
                    "kind": "gemini",
                    "base_url": f"http://127.0.0.1:{self.server.port}/v1beta",
                    "api_key": "local-key",
                    "headers": {},
                }
            },
        )
        self.assertNotIn("error", reply, reply)
        models = reply["result"]["models"]
        self.assertEqual(
            [m["id"] for m in models], ["gemini-local", "gemini-local-2"]
        )
        self.assertEqual(models[0]["context_window"], 55555)
        self.assertEqual(models[1]["context_window"], 77777)
        self.assertEqual(
            self.server.get_requests,
            [
                ("/v1beta/models", "local-key"),
                ("/v1beta/models?pageToken=a%2B%2F%3D", "local-key"),
            ],
        )
        cache_path = os.path.join(
            self.user, "extensions", "providers", "gemini_metadata.json"
        )
        self.assertTrue(os.path.isfile(cache_path))
        with open(cache_path, "r", encoding="utf-8") as f:
            cache = json.load(f)
        self.assertEqual(
            cache,
            {
                "gemini": {
                    "gemini-local": {
                        "context_window": 55555,
                        "max_output_tokens": 1111,
                    },
                    "gemini-local-2": {"context_window": 77777},
                }
            },
        )
        info, _ = self.plugin.provider(
            "model_info",
            {"provider": {"kind": "gemini", "model_id": "gemini-local"}},
        )
        self.assertEqual(info["result"]["context_window"], 55555)
        fallback, _ = self.plugin.provider(
            "model_info",
            {"provider": {"kind": "gemini", "model_id": "gemini-2.5-pro"}},
        )
        self.assertEqual(fallback["result"]["context_window"], 1048576)


if __name__ == "__main__":
    unittest.main()
