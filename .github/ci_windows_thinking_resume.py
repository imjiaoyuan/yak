#!/usr/bin/env python3
"""End-to-end REPL regression: a conversation keeps its own thinking effort
across exit/resume even after the global default changed.

Run: python .github/ci_windows_thinking_resume.py target/release/yak.exe
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

if os.name != "nt":
    print("Native Windows console thinking resume test skipped on this platform")
    sys.exit(0)

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / ".github"))
import ci_windows_live_terminal as wt  # noqa: E402


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        chunk = {
            "choices": [{"index": 0, "delta": {"content": "answer\n"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1},
        }
        self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def find_footer(rows):
    words = ("Ready", "Thinking", "Running", "Waiting", "Interrupted", "Error")
    for i in range(len(rows) - 2, -1, -1):
        if "Thinking:" in rows[i] and any(w in rows[i] for w in words):
            if rows[i + 1].startswith(">"):
                return i, i + 1
    return None


def spawn(binary: str, env: dict, work: Path, args: list[str]):
    startup = subprocess.STARTUPINFO()
    startup.dwFlags |= subprocess.STARTF_USESHOWWINDOW
    startup.wShowWindow = 0
    proc = subprocess.Popen(
        [binary, "--approval", "allow", *args],
        cwd=work,
        env=env,
        creationflags=subprocess.CREATE_NEW_CONSOLE,
        startupinfo=startup,
    )
    return proc, wt.Console(proc)


def main(binary: str) -> int:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(
            prefix="yak-thinking-resume-", ignore_cleanup_errors=True
        ) as tmp:
            root = Path(tmp)
            user, work = root / "user", root / "work"
            user.mkdir()
            work.mkdir()
            config = user / "config.json"
            config_data = {
                "providers": {
                    "mock": {
                        "kind": "openai-compat",
                        "api_key": "test",
                        "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                        "models": ["m"],
                    }
                },
                "models": {
                    "default": "mock/m",
                    "thinking": "low",
                    "options": {"mock/m": {"thinking_levels": '["low","high"]'}},
                },
            }
            config.write_text(json.dumps(config_data), encoding="utf-8")
            env = {**os.environ, "YAK_USER_PATH": str(user), "TERM": "xterm-256color"}
            env.pop("NO_COLOR", None)

            proc, console = spawn(binary, env, work, [])
            try:
                console.check(lambda r: find_footer(r) is not None, "startup prompt")
                console.write("make a thread\r")
                console.check(
                    lambda r: any("answer" in x for x in r)
                    and find_footer(r) is not None
                    and "Ready" in r[find_footer(r)[0]]
                    and "Thinking: Low" in r[find_footer(r)[0]],
                    "first task done with global low",
                )
                console.write("/thinking high\r")
                console.check(
                    lambda r: find_footer(r) is not None
                    and "Thinking: High" in r[find_footer(r)[0]],
                    "thread effort set high",
                )
                threads = sorted((user / "threads").glob("*.jsonl"))
                assert threads, "task did not persist a thread"
                thread_id = threads[0].stem
                prefs = user / "threads" / "thread-prefs.json"
                deadline = time.monotonic() + 5
                saved = None
                while time.monotonic() < deadline:
                    if prefs.is_file():
                        saved = json.loads(prefs.read_text(encoding="utf-8"))
                        if saved.get(thread_id, {}).get("thinking") == "high":
                            break
                    time.sleep(0.05)
                assert saved and saved.get(thread_id, {}).get("thinking") == "high", saved
                console.write("/exit\r")
                assert proc.wait(timeout=10) == 0
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=10)
                console.close()

            # Another conversation leaves the global default at low; resuming
            # the stored thread must still restore its own high effort.
            config_data["models"]["thinking"] = "low"
            config.write_text(json.dumps(config_data), encoding="utf-8")
            proc2, console2 = spawn(binary, env, work, ["--session", thread_id])
            try:
                console2.check(
                    lambda r: find_footer(r) is not None
                    and "Ready" in r[find_footer(r)[0]]
                    and "Thinking: High" in r[find_footer(r)[0]],
                    "resumed thread restores high",
                )
                console2.write("/exit\r")
                assert proc2.wait(timeout=10) == 0
            finally:
                if proc2.poll() is None:
                    proc2.terminate()
                    proc2.wait(timeout=10)
                console2.close()

            # A fresh conversation still follows the configured global default.
            proc3, console3 = spawn(binary, env, work, [])
            try:
                console3.check(
                    lambda r: find_footer(r) is not None
                    and "Thinking: Low" in r[find_footer(r)[0]],
                    "fresh conversation uses global low",
                )
                console3.write("/exit\r")
                assert proc3.wait(timeout=10) == 0
            finally:
                if proc3.poll() is None:
                    proc3.terminate()
                    proc3.wait(timeout=10)
                console3.close()
            print("Native console thinking resume passed", flush=True)
    finally:
        server.shutdown()
        server.server_close()
    return 0


if __name__ == "__main__":
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        sys.exit(2)
    raise SystemExit(main(str(Path(sys.argv[1]).resolve())))
