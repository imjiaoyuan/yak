"""Workflow extension e2e without a terminal: an SSE mock answers real
`yak --json` agent nodes while the workflow extension is driven over its
own stdio protocol — `/workflow graphs`, a full two-model run, list and
inspect, the event log, and the human gate park + answer. Runs on every
platform (the pty REPL harness `wf_e2e.py` covers the Unix interactive
path); exit code is nonzero on any assertion failure."""

import http.server
import json
import os
import queue
import re
import shutil
import subprocess
import sys
import tempfile
import threading

REPO = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
EXT = os.path.join(REPO, "extensions", "workflow", "main.py")
GRAPHS = os.path.join(REPO, "extensions", "workflow", "graphs")
seen = {"models": [], "tools": []}


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
        model = body.get("model")
        seen["models"].append(model)
        seen["tools"].append([t["function"]["name"] for t in body.get("tools", [])])
        prompt = ""
        for message in reversed(body.get("messages", [])):
            if message.get("role") == "user" and isinstance(message.get("content"), str):
                prompt = message["content"]
                break
        if model == "smart":
            if "Draft a short implementation plan" in prompt:
                text = '```json\n{"plan": "step one then step two"}\n```'
            elif "closing sentence" in prompt:
                text = '```json\n{"result": "declined without executing"}\n```'
            else:
                text = '```json\n{"review": {"ok": true, "issues": []}}\n```'
        elif "Execute the plan" in prompt:
            text = '```json\n{"result": "executed the plan"}\n```'
        else:
            text = '```json\n{"summary": "all good"}\n```'
        chunks = [
            {"choices": [{"index": 0, "delta": {"content": text}}]},
            {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
        ]
        payload = "".join("data: " + json.dumps(c) + "\n\n" for c in chunks).encode()
        payload += b"data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


class Plugin:
    """The workflow extension process, driven over its own protocol."""

    def __init__(self, script, cwd, env):
        self.proc = subprocess.Popen(
            [sys.executable, script], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, bufsize=1, cwd=cwd, env=env)
        self.frames = queue.Queue()
        self.stderr = []
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()
        self.next_id = 0

    def _read_stdout(self):
        for line in self.proc.stdout:
            try:
                self.frames.put(json.loads(line))
            except json.JSONDecodeError:
                self.frames.put({"raw": line.rstrip()})
        self.frames.put(None)

    def _read_stderr(self):
        for line in self.proc.stderr:
            self.stderr.append(line.rstrip())

    def request(self, kind, **fields):
        self.next_id += 1
        frame = {"id": self.next_id, "type": kind, **fields}
        self.proc.stdin.write(json.dumps(frame) + "\n")
        self.proc.stdin.flush()
        while True:
            try:
                reply = self.frames.get(timeout=600)
            except queue.Empty:
                raise AssertionError("timed out waiting for a reply; stderr: %s"
                                     % "\n".join(self.stderr[-20:]))
            if reply is None:
                raise AssertionError("extension closed stdout; stderr: %s"
                                     % "\n".join(self.stderr[-20:]))
            if reply.get("id") == self.next_id:
                return reply

    def command(self, args):
        reply = self.request("run_command", name="workflow", args=args)
        return reply.get("result") or ""

    def close(self):
        try:
            self.proc.stdin.write('{"type": "shutdown"}\n')
            self.proc.stdin.flush()
        except (OSError, ValueError):
            pass
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=5)


def check(cond, msg, extra=""):
    if not cond:
        print("FAIL:", msg, str(extra)[-800:])
        sys.exit(1)
    print("ok:", msg)


def main():
    binary = os.path.abspath(sys.argv[1])
    server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    tmp = tempfile.mkdtemp(prefix="wf-proto-")
    user, work = os.path.join(tmp, "user"), os.path.join(tmp, "work")
    os.makedirs(os.path.join(user, "extensions"))
    os.makedirs(work)
    plugin = os.path.join(user, "extensions", "workflow")
    graphs = os.path.join(plugin, "graphs")
    os.makedirs(graphs)
    shutil.copyfile(EXT, os.path.join(plugin, "main.py"))
    for name in os.listdir(GRAPHS):
        if name.endswith(".json"):
            shutil.copyfile(os.path.join(GRAPHS, name), os.path.join(graphs, name))
    with open(os.path.join(user, "config.json"), "w", encoding="utf-8") as f:
        json.dump({
            "providers": {"mock": {
                "kind": "openai-compat",
                "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                "api_key": "sk-wf", "models": ["smart", "fast"],
            }},
            "models": {"default": "mock/fast"},
            "aliases": {"smart": "mock/smart", "fast": "mock/fast"},
        }, f)
    env = {**os.environ, "YAK_USER_PATH": user, "YAK_BIN": binary}
    ext = Plugin(os.path.join(plugin, "main.py"), work, env)
    try:
        init = ext.request("initialize", params={"user_dir": user, "cwd": work})
        check(init["result"]["commands"] == ["workflow"], "initialize mounts /workflow", init)

        listing = ext.command("graphs")
        check("review v1" in listing and "gate" in listing and "pipeline" in listing,
              "graphs lists the sample graphs", listing)

        seen["models"].clear()
        run = ext.command('run review {"task": "check the login fix"}')
        check("completed" in run, "the review graph run completed", run)
        check(seen["models"][:2] == ["smart", "fast"],
              "nodes used their role models in order", seen["models"])
        check(seen["tools"][0] == ["read", "bash"],
              "agent node mounted its tool subset", seen["tools"])
        run_id = re.search(r"run (\S+) completed", run).group(1)
        path = os.path.join(user, "extensions", "workflow", "runs", run_id + ".jsonl")
        check(os.path.exists(path), "the run file exists under the plugin home", path)
        with open(path, encoding="utf-8") as f:
            events = [json.loads(line) for line in f]
        check(events[0]["type"] == "graph_start"
              and events[0]["models"]["review"]["model"] == "mock/smart",
              "graph_start froze the model snapshot", events[0])
        listed = ext.command("list")
        check("completed" in listed and "review" in listed, "list shows the run", listed)
        inspected = ext.command("inspect %s" % run_id)
        check("status: completed" in inspected and "input tokens" in inspected,
              "inspect reports the finished run", inspected)

        parked = ext.command('run gate {"task": "ship"}')
        check("waits on node approve" in parked, "the human gate parked the run", parked)
        gate_id = re.search(r"run (\S+) waits", parked).group(1)
        listed = ext.command("list")
        check("waiting" in listed and "gate" in listed, "list shows the waiting run", listed)
        answered = ext.command("answer %s approve" % gate_id)
        check("completed" in answered and "executed the plan" in answered,
              "the answered gate ran to completion", answered)
        print("workflow protocol e2e passed")
    finally:
        ext.close()
        server.shutdown()
        server.server_close()
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    main()
