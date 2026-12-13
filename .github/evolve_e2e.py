#!/usr/bin/env python3
"""Run the real automatic learning loop against a local SSE mock.

Usage: python .github/evolve_e2e.py target/debug/yak
"""

import argparse
import http.server
import json
import os
from pathlib import Path
import queue
import shutil
import subprocess
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[1]
SKILL = "---\nname: project-summaries\ndescription: Write concise project summaries.\n---\nWrite concise project summaries after checking the result.\n"


def check(binary):
    requests = []
    failures = []

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(body)
            messages = body.get("messages", [])
            review_start = next((i for i, message in enumerate(messages)
                                 if message.get("role") == "user" and
                                 "You are the background review pass" in str(message.get("content"))), None)
            calls = []
            text = "Task complete."
            if review_start is not None:
                names = {tool["function"]["name"] for tool in body.get("tools", [])}
                if names != {"read", "memory", "skill_manage"}:
                    failures.append("review tools were not restricted: " + repr(names))
                results = [message for message in messages[review_start:] if message.get("role") == "tool"]
                if not results:
                    calls = [("memory", {"text":"Prefer concise project summaries", "project":True}),
                             ("skill_manage", {"action":"list"})]
                elif len(results) == 2:
                    calls = [("skill_manage", {"action":"write", "name":"project-summaries", "content":SKILL})]
                else:
                    text = "Saved project preference and project-summaries skill."
            if calls:
                delta = {"tool_calls":[{"index":i, "id":"call-%d-%d" % (len(requests), i), "type":"function",
                                         "function":{"name":name, "arguments":json.dumps(args)}}
                                        for i, (name, args) in enumerate(calls)]}
                finish = "tool_calls"
            else:
                delta, finish = {"content":text}, "stop"
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            for chunk in [{"choices":[{"index":0,"delta":delta}]},
                          {"choices":[{"index":0,"delta":{},"finish_reason":finish}]}]:
                self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
            self.wfile.write(b"data: [DONE]\n\n")

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(prefix="yak-evolve-e2e-") as temp:
            user, project = Path(temp) / "user", Path(temp) / "project"
            user.mkdir()
            project.mkdir()
            (project / ".git").mkdir()
            extensions = user / "extensions"
            extensions.mkdir()
            for name, source in (("memory", ROOT / "extensions/memory"),
                                 ("skills", ROOT / "extensions/skills/main.py")):
                dest = extensions / name
                dest.mkdir()
                shutil.copy2(source, dest / "main.py")
            shutil.copytree(ROOT / "extensions/_learning", extensions / "_learning")
            shutil.copytree(ROOT / "extensions/evolve", extensions / "evolve", ignore=shutil.ignore_patterns("__pycache__"))
            (user / "config.json").write_text(json.dumps({
                "providers":{"mock":{"kind":"openai-compat", "base_url":"http://127.0.0.1:%d/v1" % server.server_port,
                                     "api_key":"not-a-secret", "models":["m"]}},
                "models":{"default":"mock/m"},
            }), encoding="utf-8")
            env = dict(os.environ, YAK_USER_PATH=str(user))
            env.pop("YAK_EVOLVE_REVIEW", None)
            env.pop("YAK_SUBAGENT_DEPTH", None)
            env.pop("YAK_MODEL", None)
            # the mock task makes a single tool call; the default gate would
            # skip it, so the e2e pins the override the docs describe
            env["YAK_EVOLVE_MIN_TOOL_CALLS"] = "0"
            proc = subprocess.Popen([binary, "--rpc"], cwd=project, env=env,
                                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    text=True, encoding="utf-8")
            output, errors = queue.Queue(), []
            def read_stdout():
                for line in proc.stdout:
                    output.put(json.loads(line))
            def read_stderr():
                errors.extend(proc.stderr)
            readers = [threading.Thread(target=read_stdout, daemon=True), threading.Thread(target=read_stderr, daemon=True)]
            for reader in readers:
                reader.start()
            def expect(predicate):
                deadline = time.monotonic() + 20
                while time.monotonic() < deadline:
                    try:
                        event = output.get(timeout=0.1)
                    except queue.Empty:
                        if proc.poll() is not None:
                            break
                        continue
                    if predicate(event):
                        return event
                raise AssertionError("RPC event missing; stderr: " + "".join(errors))
            try:
                expect(lambda event: event.get("type") == "session")
                proc.stdin.write(json.dumps({"id":"task", "type":"prompt", "message":"Always prefer concise project summaries for this project."}) + "\n")
                proc.stdin.flush()
                parent = expect(lambda event: event.get("type") == "result")["thread"]
                state_path = extensions / "evolve/state.json"
                deadline = time.monotonic() + 20
                entry = None
                while time.monotonic() < deadline:
                    if state_path.exists():
                        state = json.loads(state_path.read_text(encoding="utf-8"))
                        entry = state["threads"].get(parent)
                        if entry and entry["status"] not in ("running",):
                            break
                    time.sleep(0.05)
                assert entry and entry["status"] == "ok", (entry, "".join(errors))
                assert not failures, failures
                assert "Prefer concise project summaries" in (project / ".yak/YAK.md").read_text(encoding="utf-8")
                assert (project / ".yak/extensions/skills/project-summaries/SKILL.md").read_text(encoding="utf-8") == SKILL
                parent_path = user / "threads" / (parent + ".jsonl")
                assert len(parent_path.read_text(encoding="utf-8").splitlines()) == 1
                # bounded reviews run --no-session: no child thread, and the
                # transcript is removed once the review ends
                assert entry["child_thread"] is None
                assert [p.name for p in (user / "threads").glob("*.jsonl")] == [parent + ".jsonl"]
                assert not list((user / "tmp").glob("evolve-*"))
            finally:
                proc.stdin.close()
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                for reader in readers:
                    reader.join(timeout=2)
                proc.stdout.close()
                proc.stderr.close()
            # A fresh session discovers the skill; the live parent's prompt was
            # deliberately not rebuilt while the review was running.
            result = subprocess.run([binary, "--json", "--no-session", "confirm"], cwd=project, env=env,
                                    stdin=subprocess.DEVNULL, capture_output=True, text=True, encoding="utf-8", timeout=20)
            assert result.returncode == 0, result.stderr
            assert "Write concise project summaries." in json.dumps(requests[-1])
            assert "Prefer concise project summaries" in json.dumps(requests[-1])
    finally:
        server.shutdown()
        server.server_close()
    print("evolve e2e passed (automatic review, restricted tools, bounded transcript, project memory + skill, next-session loading)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", help="path to the freshly built yak executable")
    check(str(Path(parser.parse_args().binary).resolve()))
