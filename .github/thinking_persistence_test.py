#!/usr/bin/env python3
"""Conversation-scoped thinking effort: resume must restore the thread's own
level instead of asking the user to set it again or falling back to whatever
global default another conversation changed.

Drives the built binary over --rpc with a local mock provider and an isolated
YAK_USER_PATH. Usage: python .github/thinking_persistence_test.py <yak>
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers.get("Content-Length", "0")))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        chunk = {
            "choices": [{"index": 0, "delta": {"content": "ok\n"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 1},
        }
        self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()


def run_rpc(binary: str, user: Path, work: Path, args: list[str], commands: list[dict]) -> list[dict]:
    env = dict(os.environ)
    env["YAK_USER_PATH"] = str(user)
    env["TERM"] = "xterm-256color"
    env["PATH"] = os.path.dirname(sys.executable) + os.pathsep + env.get("PATH", "")
    payload = "".join(json.dumps(cmd) + "\n" for cmd in commands)
    proc = subprocess.run(
        [binary, "--approval", "allow", "--rpc", *args],
        input=payload,
        text=True,
        capture_output=True,
        cwd=str(work),
        env=env,
        timeout=120,
    )
    if proc.returncode != 0:
        raise AssertionError((proc.returncode, proc.stderr[-1200:]))
    return [json.loads(line) for line in proc.stdout.splitlines() if line.startswith("{")]


def response_for(events: list[dict], command: str) -> dict:
    for event in events:
        if event.get("type") == "response" and event.get("command") == command:
            return event
    raise AssertionError((command, events))


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    binary = str(Path(sys.argv[1]).resolve())
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(prefix="yak-thinking-persist-") as tmp:
            root = Path(tmp)
            user, work = root / "user", root / "work"
            user.mkdir()
            work.mkdir()
            config = user / "config.json"
            config.write_text(
                json.dumps(
                    {
                        "providers": {
                            "mock": {
                                "kind": "openai-compat",
                                "api_key": "test",
                                "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                                "models": ["m"],
                            }
                        },
                        # global default deliberately differs from the thread level
                        "models": {
                            "default": "mock/m",
                            "thinking": "low",
                            "options": {"mock/m": {"thinking_levels": '["low","high"]'}},
                        },
                    }
                ),
                encoding="utf-8",
            )

            # 1. Start a thread with an explicit high effort and persist a turn.
            events = run_rpc(
                binary, user, work, ["--thinking", "high"],
                [
                    {"id": "p1", "type": "prompt", "message": "remember high"},
                    {"id": "q1", "type": "quit"},
                ],
            )
            prompt = response_for(events, "prompt")
            assert prompt.get("success"), prompt
            # find the thread id from the transcript/result event
            thread = None
            for event in events:
                data = event.get("data") or {}
                if isinstance(data, dict) and data.get("thread"):
                    thread = data["thread"]
                if event.get("thread"):
                    thread = event["thread"]
            if not thread:
                # ask the store for the only thread
                threads = sorted((user / "threads").glob("*.jsonl"))
                assert len(threads) == 1, threads
                thread = threads[0].stem

            # 2. Resume without --thinking: the thread level must win over
            #    the global default (low).
            events = run_rpc(
                binary, user, work, ["--session", thread],
                [{"id": "s1", "type": "get_state"}, {"type": "quit"}],
            )
            resumed = response_for(events, "get_state")["data"]
            assert resumed.get("thinking") == "high", resumed

            # 3. An idle /thinking change recorded in the per-thread sidecar
            #    overrides the turn record on the next resume.
            prefs = user / "threads" / "thread-prefs.json"
            prefs.write_text(json.dumps({thread: {"thinking": "low"}}), encoding="utf-8")
            events = run_rpc(
                binary, user, work, ["--session", thread],
                [{"id": "s2", "type": "get_state"}, {"type": "quit"}],
            )
            assert response_for(events, "get_state")["data"].get("thinking") == "low"

            # 4. Explicit model default (empty sidecar value) overrides both
            #    the turn record and the global default.
            prefs.write_text(json.dumps({thread: {"thinking": ""}}), encoding="utf-8")
            events = run_rpc(
                binary, user, work, ["--session", thread],
                [{"id": "s3", "type": "get_state"}, {"type": "quit"}],
            )
            assert response_for(events, "get_state")["data"].get("thinking") is None

            # 5. A fresh conversation still uses the configured global default.
            events = run_rpc(
                binary, user, work, ["--no-session"],
                [{"id": "s4", "type": "get_state"}, {"type": "quit"}],
            )
            data = response_for(events, "get_state")["data"]
            assert data.get("thinking") == "low", data
            print("conversation thinking persistence passed")
    finally:
        server.shutdown()
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
