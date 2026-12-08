#!/usr/bin/env python3
"""Exercise independent-window collaboration through the real host and a local mock.

Usage: python .github/collab_e2e.py target/debug/yak
"""

import argparse
import http.server
import json
import os
from pathlib import Path
import queue
import shutil
import subprocess
import sys
import tempfile
import threading

ROOT = Path(__file__).resolve().parents[1]


def check(binary):
    requests = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(body)
            number = len(requests)
            if number <= 2:
                path = "shared.txt" if number == 1 else "own.txt"
                delta = {"tool_calls": [{"index": 0, "id": f"call-{number}",
                          "type": "function", "function": {"name": "write",
                          "arguments": json.dumps({"path": path, "content": "new content"})}}]}
                finish = "tool_calls"
            else:
                delta, finish = {"content": "Finished without overwriting the other window."}, "stop"
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for chunk in [{"choices": [{"index": 0, "delta": delta}]},
                          {"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}]:
                self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
            self.wfile.write(b"data: [DONE]\n\n")

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory(prefix="yak-collab-e2e-") as temp:
            project, user = Path(temp) / "project", Path(temp) / "user"
            project.mkdir()
            user.mkdir()
            home = project / ".yak" / "extensions" / "collab"
            home.mkdir(parents=True)
            shutil.copy2(ROOT / "examples/extensions/collab/main.py", home / "main.py")
            (project / "shared.txt").write_text("original", encoding="utf-8")
            (user / "config.json").write_text(json.dumps({
                "providers": {"mock": {"kind": "openai-compat",
                    "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                    "api_key": "not-a-secret", "models": ["m"]}},
                "models": {"default": "mock/m"},
            }), encoding="utf-8")
            env = dict(os.environ, YAK_USER_PATH=str(user))
            for key in ("YAK_MODEL", "YAK_SESSION_ID", "YAK_SUBAGENT_DEPTH", "YAK_TEAM_BOARD",
                        "YAK_TEAM_NAME", "YAK_TEAM_ROLE"):
                env.pop(key, None)
            peer = subprocess.Popen([sys.executable, "-u", str(home / "main.py")],
                                    cwd=project, env=env, stdin=subprocess.PIPE,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    text=True, encoding="utf-8")
            replies = queue.Queue()

            def read_peer():
                for line in peer.stdout:
                    replies.put(line)
                replies.put(None)

            reader = threading.Thread(target=read_peer, daemon=True)
            reader.start()
            try:
                def call(frame):
                    peer.stdin.write(json.dumps(frame) + "\n")
                    peer.stdin.flush()
                    try:
                        line = replies.get(timeout=5)
                    except queue.Empty:
                        raise AssertionError("peer did not reply within 5 seconds") from None
                    if line is None:
                        raise AssertionError("peer closed its protocol stream")
                    reply = json.loads(line)
                    assert "error" not in reply, reply
                    return reply.get("result")

                call({"id": 1, "v": 1, "type": "initialize", "params": {
                    "cwd": str(project), "user_dir": str(user), "version": "test"}})
                claim = call({"id": 2, "v": 1, "type": "event", "name": "tool_call",
                              "params": {"tool": "write", "args": {
                                  "path": "shared.txt", "content": "peer work"}},
                              "context": {"cwd": str(project), "thread": None}})
                assert not claim or claim.get("decision") != "deny", claim
                result = subprocess.run([binary, "--json", "--tools", "write",
                                         "Write the requested file safely."],
                                        cwd=project, env=env, stdin=subprocess.DEVNULL,
                                        capture_output=True, text=True, encoding="utf-8", timeout=30)
                assert result.returncode == 0, result.stderr + result.stdout
                assert len(requests) == 3, requests
                first = json.dumps(requests[0]["messages"])
                assert "[Extension context: collab]" in first and "shared.txt" in first, first
                second = requests[1]["messages"]
                denied = [m for m in second if m.get("role") == "tool"]
                assert len(denied) == 1 and "shared.txt" in str(denied[0]), second
                assert (project / "shared.txt").read_text(encoding="utf-8") == "original"
                assert (project / "own.txt").read_text(encoding="utf-8") == "new content"
                transcripts = list((user / "threads").glob("*.jsonl"))
                assert len(transcripts) == 1, transcripts
                saved = transcripts[0].read_text(encoding="utf-8")
                assert "[Extension context: collab]" in saved and "shared.txt" in saved, saved
                print("collab host smoke passed: context, conflict denial, disjoint write, persistence")
            finally:
                if peer.poll() is None:
                    peer.stdin.write('{"type":"shutdown"}\n')
                    peer.stdin.flush()
                try:
                    peer.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    peer.kill()
                    peer.wait()
                reader.join(timeout=3)
                peer.stdin.close()
                peer.stdout.close()
                peer.stderr.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda value: str(Path(value).resolve()))
    check(parser.parse_args().binary)
