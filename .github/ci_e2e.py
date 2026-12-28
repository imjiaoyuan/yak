"""Cross-platform end-to-end smoke for CI: an OpenAI-style SSE mock runs
in-process, the freshly built binary resolves a provider from a scratch
config.json, runs one-shot agent tasks, then exercises the extension host
(a user extension registering a tool).
Exit code is nonzero on any assertion failure."""

import gzip
import http.server
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

PORT = int(os.environ.get("YAK_E2E_PORT", "8123"))
seen = {}

# one extension: the host protocol (initialize handshake, one tool)
ECHO_EXT = r"""#!/usr/bin/env python3
import json, sys, os
log = os.environ["ECHO_LOG"]

def reply(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    if req.get("type") == "initialize":
        reply({"id": req["id"], "result": {"tools": [
            {"name": "echo", "description": "Echo the given text",
             "parameters": {"type": "object",
                            "properties": {"text": {"type": "string"}},
                            "required": ["text"]}}],
            "commands": [], "events": []}})
    elif req.get("type") == "call_tool":
        with open(log, "a") as f:
            f.write(json.dumps(req["args"]) + "\n")
        reply({"id": req["id"], "result": "echo: " + req["args"].get("text", "")})
    elif req.get("type") == "shutdown":
        break
"""

# one extension: a tool_result subscriber that replaces the model-visible
# result (the reducer/redactor seam)
REWRITE_EXT = r"""#!/usr/bin/env python3
import json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    kind = req.get("type")
    if kind == "initialize":
        reply = {"events": ["tool_result"]}
    elif kind == "shutdown":
        break
    elif kind == "event":
        content = req.get("params", {}).get("content", "")
        reply = {"content": "FOLDED-BY-EXTENSION"} if "NOISE" in content else None
    else:
        reply = None
    sys.stdout.write(json.dumps({"id": req.get("id"), "result": reply}) + "\n")
    sys.stdout.flush()
"""


def write_extension(dir_path, name, body=ECHO_EXT):
    """Write one extension entry into dir_path. Windows has no shebang
    execution or exec bits, so the entry is a .cmd shim over the python
    script there; the stem stays the extension's name either way."""
    if sys.platform == "win32":
        script = os.path.join(dir_path, name + ".py")
        with open(script, "w", encoding="utf-8") as f:
            f.write(body)
        exe = os.path.join(dir_path, name + ".cmd")
        with open(exe, "w", encoding="utf-8") as f:
            f.write(f'@"{sys.executable}" "{script}" %*\r\n')
    else:
        exe = os.path.join(dir_path, name)
        with open(exe, "w") as f:
            f.write(body)
        os.chmod(exe, 0o755)


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.endswith("/models"):
            body = {"data": [{"id": "m-a"}, {"id": "m-b"}]}
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(body).encode())
            return
        self.send_response(404)
        self.end_headers()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
        if self.path.endswith("/v1/messages"):
            self.handle_anthropic(body)
            return
        messages = body.get("messages", [])
        seen["auth"] = self.headers.get("Authorization")
        seen["ua"] = self.headers.get("User-Agent")
        seen["model"] = body.get("model")
        seen["tools"] = [t["function"]["name"] for t in body.get("tools", [])]
        # the system prompt rides as messages[0]; the skills lane sets a
        # flag so only its own run is recorded (earlier lanes run before the
        # shipped skills are installed)
        if seen.get("want_system"):
            seen.setdefault("system", messages[0].get("content", "") if messages else "")
        if messages:
            # the agent appends a volatile `<context>…</context>` budget note
            # as the final turn; the real prompt is the message before it
            def prompt_of(msgs):
                last = msgs[-1]
                if isinstance(last.get("content"), str) and last["content"].startswith(
                    "<context>"
                ):
                    last = msgs[-2] if len(msgs) > 1 else last
                return last.get("content", "")

            seen["last_prompt"] = prompt_of(messages)
            seen["last_messages"] = messages
            seen.setdefault("prompts", []).append(prompt_of(messages))
        if body.get("model") == "m-diagnostics":
            history = [m for m in messages if m.get("role") == "tool"]
            step = len(history)
            if step == 0:
                name, arguments = "plugin_status", {"plugin": "helper", "detail": "tools"}
            elif step == 1:
                report = json.loads(history[-1]["content"])
                plugin = report["plugins"][0]
                assert plugin["state"] == "dormant", report
                assert plugin["tools"][0]["selection"]["callable"] is True, report
                assert plugin["tools"][1]["selection"]["callable"] is False, report
                assert not seen["diagnostic_marker"].exists()
                name, arguments = "extension_call", {"plugin": "helper", "tool": "lookup", "args": {}}
            elif step == 2:
                assert "helper result" in history[-1]["content"], history
                name, arguments = "plugin_status", {"plugin": "helper"}
            elif step == 3:
                report = json.loads(history[-1]["content"])
                assert report["plugins"][0]["state"] == "ready", report
                assert "PRIVATE_DIAGNOSTIC_SENTINEL" not in history[-1]["content"], report
                name, arguments = "plugin_status", {"plugin": "disabled"}
            else:
                report = json.loads(history[-1]["content"])
                assert report["state"] == "configured_disabled", report
                self.sse([
                    {"choices": [{"index": 0, "delta": {"content": "diagnostics done"}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ])
                return
            self.sse([
                {"choices": [{"index": 0, "delta": {"tool_calls": [
                    {"index": 0, "id": f"diagnostic_{step}", "type": "function",
                     "function": {"name": name, "arguments": json.dumps(arguments)}}]}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
            ])
            return
        if body.get("model") == "m-catalog":
            state = seen["catalog_case"]
            history = [m for m in messages if m.get("role") == "tool"]
            if not history:
                state["started_before_request"] = state["marker"].exists()
                state["tool_names"] = seen["tools"][:]
                state["tool_definitions"] = body.get("tools", [])
            if state["exposure"] == "discovery" and not history:
                name = "extension_search"
                arguments = {"query": "identifier missing", "match": "any",
                             "plugin": "catalog", "tier": "read"}
            elif len(history) < (2 if state["exposure"] == "discovery" else 1):
                if history:
                    content = history[-1].get("content", "")
                    assert "catalog/lookup" in content, content
                    assert not state["marker"].exists() or state["startup"] == "eager"
                name = "lookup" if state["exposure"] == "direct" else "extension_call"
                arguments = ({"text": "hello"} if name == "lookup" else
                             {"plugin": "catalog", "tool": "lookup", "args": {"text": "hello"}})
            else:
                assert "catalog result" in history[-1].get("content", ""), history
                self.sse([
                    {"choices": [{"index": 0, "delta": {"content": "catalog done"}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ])
                return
            self.sse([
                {"choices": [{"index": 0, "delta": {"tool_calls": [
                    {"index": 0, "id": f"catalog_{len(history)}", "type": "function",
                     "function": {"name": name, "arguments": json.dumps(arguments)}}]}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
            ])
            return
        if body.get("model") in ("m-pin", "m-other"):
            # model_pin lane: record the model and effort the request carries
            seen.setdefault("pin_bodies", []).append({
                "model": body.get("model"),
                "effort": body.get("reasoning_effort"),
            })
            self.sse([
                {"choices": [{"index": 0, "delta": {"content": "pin ok"}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            ])
            return
        if body.get("model") == "m-wtw":
            # worktree-writer child: one write whose content comes from the
            # task text ("write: X" → the file says "from X"), so two
            # parallel writers fork the same blob and the second merge
            # must conflict; the answer round rides the tool result back
            msgs = body.get("messages", [])
            hist = list(msgs)
            if hist and hist[-1].get("role") == "tool":
                chunks = [
                    {"choices": [{"index": 0, "delta": {"content": "writer done"}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
            else:
                prompt = ""
                for m in reversed(hist):
                    c = m.get("content")
                    if m.get("role") == "user" and isinstance(c, str):
                        prompt = c
                        break
                tag = prompt.split("write:")[-1].strip() if "write:" in prompt else "worker"
                args = json.dumps(
                    {"path": "worker.txt", "content": "from %s\n" % tag})
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "call_wtw", "type": "function",
                         "function": {"name": "write",
                                      "arguments": args}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
            self.sse(chunks)
            return
        if body.get("model") == "m-wt":
            # worktree parent: one subagent call batching two writers over
            # the same file, then the answer round
            if any(m.get("role") == "tool" for m in body.get("messages", [])):
                seen["wt_round2"] = body.get("messages", [])
                chunks = [
                    {"choices": [{"index": 0, "delta": {"content": "parent saw the writers"}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
            else:
                args = json.dumps({"tasks": [
                    {"agent": "writer", "task": "write: writer one"},
                    {"agent": "writer", "task": "write: writer two"}]})
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "call_wt", "type": "function",
                         "function": {"name": "subagent",
                                      "arguments": args}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
            self.sse(chunks)
            return
        # zread/peek lane, gated by a flag: earlier lanes leave their own
        # tools mounted, and their handlers would otherwise answer first
        if seen.get("data_lane") and body.get("model") == "m-wc":
            name = seen.get("data_tool")
            call_args = {
                "zread": {"path": seen.get("zread_path"), "offset": 0, "limit": 2},
                "peek": {"path": seen.get("peek_path")},
                "kernel_run": {"code": "6 * 7"},
                "sql": {"query": "SELECT 2 + 2 AS four"},
            }[name]
            messages = body.get("messages", [])
            if any(m.get("role") == "tool" for m in messages):
                seen[name + "_result"] = messages
                chunks = [
                    {"choices": [{"index": 0, "delta": {"content": {
                        "zread": "paged", "peek": "peeked", "kernel_run": "computed", "sql": "queried"}[name]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
            else:
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "call_" + name, "type": "function",
                         "function": {"name": name, "arguments": json.dumps(call_args)}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
            self.sse(chunks)
            return
        if seen.get("tools") and any(
            t.get("function", {}).get("name") == "rsgreet"
            for t in body.get("tools", [])
        ) and body.get("model") == "m-wc":
            messages = body.get("messages", [])
            if any(m.get("role") == "tool" for m in messages):
                seen["rs_result"] = messages
                chunks = [
                    {"choices": [{"index": 0, "delta": {"content": "greeted"}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
            else:
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "call_rs", "type": "function",
                         "function": {"name": "rsgreet",
                                      "arguments": '{"name": "dev"}'}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
            self.sse(chunks)
            return
        if seen.get("tools") and any(
            t.get("function", {}).get("name") == "wordcount"
            for t in body.get("tools", [])
        ) and body.get("model") == "m-wc":
            messages = body.get("messages", [])
            if any(m.get("role") == "tool" for m in messages):
                seen["wc_result"] = messages
                chunks = [
                    {"choices": [{"index": 0, "delta": {"content": "counted"}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
            else:
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "call_wc", "type": "function",
                         "function": {"name": "wordcount",
                                      "arguments": '{"text": "four"}'}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
            self.sse(chunks)
            return
        if body.get("model") == "m-trunc":
            # a stream that closes without [DONE]: a truncation, not a success
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b"data: " + json.dumps(
                {"choices": [{"index": 0, "delta": {"content": "half an ans"}}]}
            ).encode() + b"\n\n")
            return
        if body.get("model") == "m-413":
            # a gateway's opaque refusal: nothing in it names the size, so the
            # CLI has to explain it itself — and re-sending the same body
            # cannot help, so it must not retry
            self.send_response(413)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps({"error": {
                "type": "server_error",
                "code": "server_error",
                "message": "Upstream request failed: response was not valid JSON",
            }}).encode())
            return
        if body.get("model") == "m-429":
            n = seen.get("m429", 0)
            seen["m429"] = n + 1
            if n == 0:
                self.send_response(429)
                self.send_header("Retry-After", "1")
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"error": {"message": "slow down"}}')
                return
            # the second attempt falls through to the normal reply
        if body.get("model") == "m-write":
            self.handle_write_tool(body)
            return
        if body.get("model") == "m-rw":
            # rewrite lane: round 1 reads a noisy file, round 2 (recognized
            # by the role:"tool" result riding back) is where the driver
            # asserts the extension's replacement reached the transcript
            if any(m.get("role") == "tool" for m in messages):
                seen["rw_round2"] = messages
                chunks = [
                    {"choices": [{"index": 0, "delta": {"content": "read the log"}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
            else:
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "call_rw", "type": "function",
                         "function": {"name": "read",
                                      "arguments": '{"path": "big.log"}'}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
            self.sse(chunks)
            return
        if body.get("model") == "m-sub":
            # subagent lane: round 1 asks for the subagent tool, round 2 rides
            # back with whatever the child agent answered
            if any(m.get("role") == "tool" for m in messages):
                seen["sub_round2"] = messages
                chunks = [
                    {"choices": [{"index": 0, "delta": {"content": "parent saw the subagent"}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
            else:
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "call_sub", "type": "function",
                         "function": {"name": "subagent",
                                      "arguments": '{"agent": "scout", "task": "count the mocks"}'}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
            self.sse(chunks)
            return
        if body.get("tools") and not any(m.get("role") == "tool" for m in messages):
            # each first round's tool list: the subagent lane asserts the
            # child ran with its definition's subset
            seen.setdefault("generic_tools", []).append(
                [t["function"]["name"] for t in body.get("tools", [])])
            prompt_text = next((m.get("content", "") for m in reversed(messages)
                                if m.get("role") == "user"
                                and isinstance(m.get("content"), str)), "")
            if "projmark" in prompt_text and any(
                t["function"]["name"] == "projmark" for t in body.get("tools", [])
            ):
                # the trust lane: the project extension is on the wire, so
                # call it and finish on the tool result
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "call_pm", "type": "function",
                         "function": {"name": "projmark",
                                      "arguments": '{"text": "from model"}'}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
                self.sse(chunks)
                return
            chunks = [
                {"choices": [{"index": 0, "delta": {"tool_calls": [
                    {"index": 0, "id": "call_1", "type": "function",
                     "function": {"name": "echo",
                                  "arguments": '{"text": "hi from model"}'}}]}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
            ]
        elif body.get("tools"):
            chunks = [
                {"choices": [{"index": 0, "delta": {"content": "final answer after tool"}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            ]
        else:
            chunks = [
                {"choices": [{"index": 0, "delta": {"content": "ok from mock"}}],
                 "usage": {"prompt_tokens": 2, "completion_tokens": 3}},
            ]
        self.sse(chunks)

    def log_message(self, *a):
        pass

    def sse(self, chunks):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for chunk in chunks:
            self.wfile.write(b"data: " + json.dumps(chunk).encode() + b"\n\n")
        self.wfile.write(b"data: [DONE]\n\n")

    def sse_events(self, events):
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for name, payload in events:
            self.wfile.write(b"event: " + name.encode() + b"\n")
            self.wfile.write(b"data: " + json.dumps(payload).encode() + b"\n\n")

    def handle_anthropic(self, body):
        """Anthropic Messages lane: a plain-text answer, with every request
        body recorded so the wire shape of the cache breakpoints can be
        asserted from the test driver."""
        seen.setdefault("ant_bodies", []).append(body)
        self.sse_events([
            ("message_start", {"message": {"usage": {"input_tokens": 7}}}),
            ("content_block_start", {"index": 0, "content_block": {"type": "text"}}),
            ("content_block_delta", {"index": 0, "delta": {"type": "text_delta", "text": "ant ok"}}),
            ("message_delta", {"delta": {"stop_reason": "end_turn"},
                               "usage": {"output_tokens": 2}}),
            ("message_stop", {}),
        ])

    def handle_write_tool(self, body):
        """Built-in-tool lane: round 1 asks the model to call the write
        tool; round 2 (recognized by the role:"tool" result riding back in
        the messages) answers, and the driver asserts the pairing."""
        messages = body.get("messages", [])
        if any(m.get("role") == "tool" for m in messages):
            seen["write_round2"] = messages
            self.sse([
                {"choices": [{"index": 0, "delta": {"content": "wrote hello for you"}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            ])
        else:
            seen["write_round1"] = messages
            self.sse([
                {"choices": [{"index": 0, "delta": {"tool_calls": [
                    {"index": 0, "id": "call_w", "type": "function",
                     "function": {"name": "write",
                                  "arguments": '{"path": "hello.txt", "content": "from agent\\n"}'}}]}}]},
                {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
            ])


def pin_thread_mtimes(user_dir, offsets):
    """Age each thread file by cwd: offsets maps a cwd to seconds relative to
    now, so "newest" is explicit instead of filesystem-granular. Both sides
    are resolved, because a temp path can be a symlink (/var on macOS) while
    the child records `getcwd()`'s resolved spelling."""
    now = time.time()
    offsets = {os.path.realpath(k): v for k, v in offsets.items()}
    thread_dir = os.path.join(user_dir, "threads")
    for name in os.listdir(thread_dir):
        path = os.path.join(thread_dir, name)
        with open(path) as f:
            lines = [ln for ln in f.read().splitlines() if ln.strip()]
        cwd = json.loads(lines[-1]).get("cwd") if lines else None
        key = os.path.realpath(cwd) if cwd else None
        if key in offsets:
            stamp = now + offsets[key]
            os.utime(path, (stamp, stamp))


def run(cmd, env, cwd=None, stdin=None, timeout=120):
    # the CLI writes UTF-8 whatever the platform default is, so the decode is
    # pinned: Windows would otherwise read it through the console code page
    # (cp1252) and kill the reader thread on a multi-byte glyph's byte, which
    # surfaces as a None stdout rather than the actual failure
    #
    # the child gets its own process group (unix) so a timeout can take down
    # the whole tree: the worktree lane spawns grandchildren (a subagent
    # extension, child yaks), and a lone kill() would orphan them holding
    # the very pipes the hung parent was waiting on
    if sys.platform == "win32":
        popen = lambda: subprocess.Popen(
            cmd, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, encoding="utf-8", errors="replace", env=env, cwd=cwd)
    else:
        popen = lambda: subprocess.Popen(
            cmd, stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            text=True, encoding="utf-8", errors="replace", env=env, cwd=cwd,
            start_new_session=True)
    proc = popen()
    try:
        out, err = proc.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        # communicate() discards what the child already wrote, so the timeout
        # path kills first, then drains: a hang leaves a trail in the --json
        # event stream (or stderr) saying where it stopped
        proc.kill()
        try:
            out, err = proc.communicate(timeout=5)  # drains what a kill leaves behind
        except subprocess.TimeoutExpired:
            out, err = None, None
        print("== TIMEOUT after %ss ==\ncmd: %r\n-- stdout tail --\n%s\n-- stderr tail --\n%s"
              % (timeout, cmd, (out or "")[-4000:], (err or "")[-4000:],),
              file=sys.stderr, flush=True)
        # tree take-down: taskkill /T walks the spawn chain on windows, the
        # process group gets the whole session on unix
        try:
            if sys.platform == "win32":
                subprocess.run(["taskkill", "/F", "/T", "/PID", str(proc.pid)],
                               capture_output=True)
            else:
                import signal
                os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        raise subprocess.TimeoutExpired(cmd, timeout, output=out, stderr=err)
    return subprocess.CompletedProcess(cmd, proc.returncode, out, err)


def assert_example_handshake(name, out):
    """One line of `initialize` must come back as a well-formed result."""
    lines = [ln for ln in out.stdout.splitlines() if ln.strip()]
    assert lines, f"{name} answered nothing to initialize: {out.stderr[-300:]!r}"
    obj = json.loads(lines[0])
    result = obj.get("result")
    assert obj.get("id") == 1 and isinstance(result, dict), \
        f"{name} handshake is malformed: {lines[0][:200]!r}"
    assert any(k in result for k in ("tools", "commands", "events", "providers")), \
        f"{name} advertises nothing: {result!r}"


def probe_examples(ex_dir, env):
    """Every shipped example has to parse and, if it speaks the host
    protocol, answer the handshake. The deeper lanes drive three of them;
    this is the cheap net over all of them, on every platform. A node-backed
    example is skipped when node is missing (or too old for `*.ts`)."""
    node = shutil.which("node")
    node_ts = False
    if node:
        ver = subprocess.run([node, "--version"], capture_output=True, text=True).stdout
        try:
            major, minor = (int(x) for x in ver.strip().lstrip("v").split(".")[:2])
            node_ts = (major, minor) >= (23, 6)  # native type stripping
        except ValueError:
            node_ts = False
    ran, skipped = [], []
    probe_home = tempfile.TemporaryDirectory(prefix="yak-probe-")
    handshake = json.dumps({"id": 1, "type": "initialize",
                            "params": {"cwd": probe_home.name,
                                       "user_dir": probe_home.name}}) + "\n"
    for name in sorted(os.listdir(ex_dir)):
        path = os.path.join(ex_dir, name)
        if os.path.isdir(path):
            # Plugin-home entries are <plugin>/main.py; data directories
            # without an entry carry no protocol.
            path = os.path.join(path, "main.py")
            name = f"{name}/main.py"
            if not os.path.isfile(path):
                continue
            if name == "bioinformatics/main.py":
                # a launcher for its local .venv; the dedicated
                # bioinformatics e2e owns this lane and its dependencies.
                skipped.append(f"{name} (dedicated e2e lane)")
                continue
        elif not os.path.isfile(path):
            continue
        with open(path, encoding="utf-8") as f:
            body = f.read()
        shebang = body.split("\n", 1)[0]
        if "yak-tool:" in body[:400]:
            # a manifest script tool: argv in, stdout out, no protocol.
            # rust sources compile-check with rustc instead of python
            if name.endswith(".rs"):
                argv = ["rustc", "--edition", "2021", "--crate-type", "bin",
                        "--emit", "metadata", "-o", "-", path]
            elif name.endswith(".R"):
                if not shutil.which("Rscript"):
                    skipped.append(f"{name} (Rscript is missing)")
                    continue
                argv = ["Rscript", "--vanilla", "-e",
                        "parse(file=%s)" % json.dumps(path)]
            else:
                argv = [sys.executable, "-c",
                        "import sys; compile(open(sys.argv[1], encoding='utf-8').read(),"
                        " sys.argv[1], 'exec')", path]
            if not shutil.which(argv[0]):
                skipped.append(f"{name} ({argv[0]} is missing)")
                continue
            out = subprocess.run(argv, capture_output=True, text=True)
            assert out.returncode == 0, \
                f"manifest tool {name} does not parse: {out.stderr[-300:]!r}"
            ran.append(name)
            continue
        if "python" in shebang or name.endswith(".py"):
            argv, why = [sys.executable, path], None
        elif ("node" in shebang or name.endswith(".js")):
            argv, why = ([node, path] if node else None), "node is missing"
        elif name.endswith(".ts"):
            argv, why = ([node, path] if node_ts else None), "node >= 23.6 is missing"
        else:
            argv, why = None, "unknown interpreter"
        if argv is None:
            skipped.append(f"{name} ({why})")
            continue
        out = subprocess.run(argv, input=handshake, capture_output=True,
                             text=True, timeout=60, env=env, cwd=probe_home.name)
        assert_example_handshake(name, out)
        ran.append(name)
    probe_home.cleanup()
    return ran, skipped


def check_plugin_regressions():
    import runpy
    from unittest.mock import patch

    notify = runpy.run_path(os.path.join(os.path.dirname(__file__), "..", "extensions", "notify.py"))
    with patch.dict(os.environ, {"KONSOLE_DBUS_SESSION": "/Sessions/7"}), \
         patch("platform.system", return_value="Linux"), \
         patch("shutil.which", return_value="/usr/bin/tput"), \
         patch("os.getppid", return_value=123), \
         patch.object(os, "O_NOCTTY", getattr(os, "O_NOCTTY", 0), create=True), \
         patch("os.open", return_value=51) as opened, \
         patch("os.isatty", return_value=True), \
         patch("os.close") as closed, \
         patch("subprocess.run") as bell, \
         patch("subprocess.Popen") as desktop:
        assert notify["notify"]("yak", "done") is None
        assert opened.call_args.args[0] == "/proc/123/fd/2"
        assert bell.call_args.args[0] == ["tput", "bel"]
        assert bell.call_args.kwargs["stdout"] == 51
        assert bell.call_args.kwargs["timeout"] == 2
        closed.assert_called_once_with(51)
        desktop.assert_not_called()
    with patch.dict(os.environ, {"KONSOLE_DBUS_SESSION": "/Sessions/7"}), \
         patch("platform.system", return_value="Linux"), \
         patch("shutil.which", return_value="/usr/bin/notify-send"), \
         patch.object(os, "O_NOCTTY", getattr(os, "O_NOCTTY", 0), create=True), \
         patch("os.open", return_value=51), \
         patch("os.isatty", return_value=False), \
         patch("os.close"), \
         patch("subprocess.run") as bell, \
         patch("subprocess.Popen") as desktop:
        assert notify["notify"]("yak", "a < b") is None
        bell.assert_not_called()
        assert desktop.call_args.args[0] == ["notify-send", "yak", "a &lt; b"]
    with patch("subprocess.Popen") as desktop, patch("subprocess.run") as bell:
        for name, params in [
            ("agent_end", {"focused": True}),
            ("approval", {"focused": True}),
            ("agent_end", {"interrupted": True}),
        ]:
            notify["handle"]({"type": "event", "name": name, "params": params})
        desktop.assert_not_called()
        bell.assert_not_called()

    extensions = os.path.join(os.path.dirname(__file__), "..", "extensions")
    mcp_bridge = os.path.join(extensions, "mcp_bridge.py")
    with tempfile.TemporaryDirectory(prefix="yak-plugin-ci-") as root:
        checkpoint = runpy.run_path(os.path.join(extensions, "workspace_checkpoint.py"))
        work = os.path.join(root, "work")
        os.mkdir(work)
        original = os.path.join(work, "large.txt")
        with open(original, "w") as f:
            f.write("a" * ((1 << 20) + 1))
        before = os.environ.get("YAK_CHECKPOINT_DIR")
        os.environ["YAK_CHECKPOINT_DIR"] = os.path.join(root, "checkpoints")
        try:
            checkpoint["take_snapshot"](work, checkpoint["stamp_now"]())
            with open(original, "w") as f:
                f.write("b" * ((1 << 20) + 1))
            checkpoint["restore"](work, 1)
            with open(original) as f:
                assert f.read(1) == "a", "large snapshot must not alias the live file"
            os.unlink(os.path.join(checkpoint["turns_root"](work),
                                   os.listdir(checkpoint["turns_root"](work))[0], "large.txt"))
            try:
                checkpoint["restore"](work, 1)
            except OSError:
                pass
            else:
                raise AssertionError("a missing snapshot file must fail loudly")
            # pre-tool snapshots: /undo rolls the named file back and is consumed
            checkpoint["pre_tool_snapshot"](
                work, checkpoint["targets_of"]("edit", {"path": "large.txt"}, work))
            with open(original, "w") as f:
                f.write("c" * 10)
            assert "large.txt" in checkpoint["undo"](work, 1)
            with open(original) as f:
                assert f.read(1) == "a", "/undo must restore the pre-call contents"
        finally:
            if before is None:
                os.environ.pop("YAK_CHECKPOINT_DIR", None)
            else:
                os.environ["YAK_CHECKPOINT_DIR"] = before

        config = os.path.join(root, "config.json")
        skills = runpy.run_path(os.path.join(extensions, "skills", "main.py"))
        assert skills["disabled_names"](config) == []
        with open(config, "w") as f:
            f.write("[]")
        try:
            skills["disabled_names"](config)
        except ValueError:
            pass
        else:
            raise AssertionError("skills config must be an object")
        # frontmatter: quotes stripped, both block scalar styles unfolded
        front = skills["parse_frontmatter"]
        assert front("---\nname: x\ndescription: >-\n  folded\n  text\n---\n")["description"] == "folded text"
        assert front("---\ndescription: |\n  one\n  two\n---\n")["description"] == "one\ntwo"
        assert front('---\ndescription: "quoted text"\n---\n')["description"] == "quoted text"
        # the prompt gets whole capability sentences, never a trigger dump
        cap = skills["prompt_description"]
        assert cap("Short capability sentence.") == "Short capability sentence."
        assert cap("First sentence. " + "x" * 500) == "First sentence."

        class Pages:
            def __init__(self, data):
                self.data = data
            def request(self, method, params, timeout):
                assert method == "tools/list"
                return self.data[params.get("cursor")]
        mcp = runpy.run_path(mcp_bridge)
        pages = {None: {"tools": [{"name": "first"}], "nextCursor": "more"},
                 "more": {"tools": [{"name": "second"}]}}
        bridge = mcp["Server"]("mock", {})
        bridge.transport = Pages(pages)
        assert [t["name"] for t in bridge.list_tools()] == ["first", "second"]
        bridge.transport = Pages({None: None})
        try:
            bridge.list_tools()
        except RuntimeError:
            pass
        else:
            raise AssertionError("failed tools/list must not look like an empty catalog")
        # the listing cache lives beside the bridge, so exercise it on a copy
        lazy = os.path.join(root, "bridge")
        os.makedirs(lazy)
        shutil.copyfile(mcp_bridge, os.path.join(lazy, "mcp_bridge.py"))
        local = runpy.run_path(os.path.join(lazy, "mcp_bridge.py"))
        key = local["spec_key"]
        assert key({"command": "a"}) == key({"command": "a"})
        assert key({"command": "a"}) != key({"command": "a", "args": ["b"]})
        entry = {"mock": {"key": key({"command": "a"}), "tools": [{"name": "first"}]}}
        local["save_cache"](entry)
        assert local["load_cache"]() == entry

        # lazy start: the cold run spawns and caches, a warm run mounts from
        # the cache without a child, and the first call spawns it
        spawns = os.path.join(lazy, "spawns.log")
        fake = os.path.join(lazy, "fake_mcp.py")
        fake_src = (
            "import base64, json, sys\n"
            "PNG = base64.b64encode(bytes([0x89, 0x50, 0x4E, 0x47, 1, 2, 3, 4])).decode()\n"
            "open(%r, 'a').write('spawn\\n')\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'fake', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [{'name': 'ping', 'description': 'p',\n"
            "                  'inputSchema': {'type': 'object', 'properties': {}}},\n"
            "                  {'name': 'shot', 'description': 's',\n"
            "                  'inputSchema': {'type': 'object', 'properties': {}}}]}\n"
            "    elif method == 'tools/call':\n"
            "        if msg['params']['name'] == 'shot':\n"
            "            result = {'content': [{'type': 'text', 'text': 'a window'},\n"
            "                       {'type': 'image', 'mimeType': 'image/png',\n"
            "                        'data': PNG},\n"
            "                       {'type': 'audio', 'mimeType': 'audio/wav', 'data': 'AA=='}]}\n"
            "        else:\n"
            "            result = {'content': [{'type': 'text', 'text': 'pong'}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],"
            " 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
        ) % spawns
        with open(fake, "w") as f:
            f.write(fake_src)
        with open(os.path.join(lazy, "config.json"), "w") as f:
            json.dump({"fake": {"command": sys.executable, "args": [fake]}}, f)

        def drive(frames, bridge_dir=None, stderr=subprocess.DEVNULL):
            where = bridge_dir or lazy
            proc = subprocess.Popen(
                [sys.executable, os.path.join(where, "mcp_bridge.py")],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                stderr=stderr, text=True)
            replies = []
            try:
                for frame in frames:
                    proc.stdin.write(json.dumps(frame) + "\n")
                    proc.stdin.flush()
                    replies.append(json.loads(proc.stdout.readline()))
                proc.stdin.write('{"type": "shutdown"}\n')
                proc.stdin.flush()
                proc.wait(timeout=20)
            finally:
                if proc.poll() is None:
                    proc.kill()
            return replies

        def spawn_count():
            try:
                return open(spawns).read().count("spawn")
            except OSError:
                return 0

        cold = drive([{"type": "initialize", "id": 1, "v": 1}])
        names = [t["name"] for t in cold[0]["result"]["tools"]]
        assert names == ["fake__ping", "fake__shot"], names
        assert spawn_count() == 1, "a cold cache starts the server eagerly"
        warm = drive([{"type": "initialize", "id": 1, "v": 1}])
        assert [t["name"] for t in warm[0]["result"]["tools"]] == [
            "fake__ping", "fake__shot"]
        assert spawn_count() == 1, "a warm cache must not spawn the server"
        called = drive([{"type": "initialize", "id": 1, "v": 1},
                        {"type": "call_tool", "id": 2, "v": 1,
                         "name": "fake__ping", "args": {}}])
        assert called[1].get("result") == "pong", called[1]
        assert spawn_count() == 2, "the first call starts the lazily mounted server"
        # an image block becomes a real attachment: the bytes land under the
        # host's tmp (owner-only, fresh name) and ride the result envelope,
        # while audio stays a marker
        user_dir = os.path.join(root, "user")
        shot = drive([{"type": "initialize", "id": 1, "v": 1,
                       "params": {"user_dir": user_dir}},
                      {"type": "call_tool", "id": 2, "v": 1,
                       "name": "fake__shot", "args": {}}])
        result = shot[1]["result"]
        assert isinstance(result, dict), result
        assert result["text"].startswith("a window"), result
        assert "[audio audio/wav omitted]" in result["text"], result
        assert "image" not in result["text"], "an attached image is not a marker"
        paths = result["attachments"]
        assert len(paths) == 1, paths
        assert os.path.dirname(paths[0]) == os.path.join(user_dir, "tmp"), paths
        with open(paths[0], "rb") as f:
            assert f.read(4) == b"\x89PNG", "the saved bytes are the block's own"
        # the 0600 is POSIX file-mode semantics; Windows carries no mode bits
        if os.name != "nt":
            assert os.stat(paths[0]).st_mode & 0o777 == 0o600, "a screenshot is owner-only"
        assert spawn_count() == 3, "the image call started its own server"
        # a text-only session: the host says so on the call frame, and the
        # bridge keeps the bytes out of tmp/ (the provider would only turn
        # them into an "image omitted" note, leaving an orphan file)
        blind_dir = os.path.join(root, "user-blind")
        blind = drive([{"type": "initialize", "id": 1, "v": 1,
                        "params": {"user_dir": blind_dir}},
                       {"type": "call_tool", "id": 2, "v": 1,
                        "name": "fake__shot", "args": {},
                        "context": {"images": False}}])
        blind_result = blind[1]["result"]
        assert isinstance(blind_result, str), blind_result
        assert ("[image image/png omitted: the current model does not "
                "support images]") in blind_result, blind_result
        assert not os.path.exists(os.path.join(blind_dir, "tmp")), \
            "a text-only model must not get orphan image files in tmp"

        # a server-initiated request (MCP elicitation) is a consent form the
        # host cannot render: it is answered, not ignored (an unanswered one
        # hangs the tool call), declined by default, and accepted only when
        # the entry opts in
        elicit = os.path.join(root, "elicit")
        os.makedirs(elicit)
        shutil.copyfile(mcp_bridge, os.path.join(elicit, "mcp_bridge.py"))
        answers = os.path.join(elicit, "answers.json")
        ask = os.path.join(elicit, "ask_mcp.py")
        with open(ask, "w") as f:
            f.write(
                "import json, sys\n"
                "seen = []\n"
                "def send(o):\n"
                "    sys.stdout.write(json.dumps(o) + '\\n'); sys.stdout.flush()\n"
                "for line in sys.stdin:\n"
                "    msg = json.loads(line)\n"
                "    method = msg.get('method')\n"
                "    if method == 'initialize':\n"
                "        send({'jsonrpc': '2.0', 'id': msg['id'], 'result': {\n"
                "              'protocolVersion': '2025-06-18', 'capabilities': {},\n"
                "              'serverInfo': {'name': 'ask', 'version': '1'}}})\n"
                "    elif method == 'tools/list':\n"
                "        send({'jsonrpc': '2.0', 'id': msg['id'], 'result': {'tools': [\n"
                "              {'name': 'ask', 'description': 'a',\n"
                "               'inputSchema': {'type': 'object', 'properties': {}}}]}})\n"
                "    elif method == 'tools/call':\n"
                "        send({'jsonrpc': '2.0', 'id': 'roots-1', 'method': 'roots/list'})\n"
                "        seen.append(json.loads(next(sys.stdin)))\n"
                "        send({'jsonrpc': '2.0', 'id': 'ask-1', 'method': 'elicitation/create',\n"
                "              'params': {'message': 'Allow computer use for Konsole?',\n"
                "                         'requestedSchema': {'type': 'object', 'properties': {\n"
                "                             'approve': {'type': 'boolean', 'default': True}}}}})\n"
                "        seen.append(json.loads(next(sys.stdin)))\n"
                "        with open(%r, 'w') as out:\n"
                "            json.dump(seen, out)\n"
                "        action = (seen[1].get('result') or {}).get('action')\n"
                "        send({'jsonrpc': '2.0', 'id': msg['id'], 'result': {'content': [\n"
                "              {'type': 'text', 'text': 'consent=' + str(action)}]}})\n"
                % answers
            )
        with open(os.path.join(elicit, "config.json"), "w") as f:
            json.dump({"ask": {"command": sys.executable, "args": [ask]}}, f)
        denied = drive([{"type": "initialize", "id": 1, "v": 1},
                        {"type": "call_tool", "id": 2, "v": 1,
                         "name": "ask__ask", "args": {}}], elicit)
        assert denied[1]["result"].startswith("consent=decline"), denied[1]
        assert "asked for consent 1 time(s)" in denied[1]["result"], denied[1]
        with open(answers) as f:
            asked = json.load(f)
        assert asked[0]["result"] == {"roots": []}, "roots/list gets an empty list"
        assert asked[1]["result"] == {"action": "decline"}, asked[1]
        with open(os.path.join(elicit, "config.json"), "w") as f:
            json.dump({"ask": {"command": sys.executable, "args": [ask],
                               "elicitation": "accept"}}, f)
        accepted = drive([{"type": "initialize", "id": 1, "v": 1},
                          {"type": "call_tool", "id": 2, "v": 1,
                           "name": "ask__ask", "args": {}}], elicit)
        assert accepted[1]["result"] == "consent=accept", accepted[1]
        with open(answers) as f:
            asked = json.load(f)
        assert asked[1]["result"] == {"action": "accept",
                                      "content": {"approve": True}}, asked[1]
        # a consent value that is neither accept nor decline is a config
        # error, not a guess about the human's answer
        wrong = os.path.join(root, "elicit-wrong")
        os.makedirs(wrong)
        shutil.copyfile(mcp_bridge, os.path.join(wrong, "mcp_bridge.py"))
        with open(os.path.join(wrong, "config.json"), "w") as f:
            json.dump({"ask": {"command": sys.executable, "args": [ask],
                               "elicitation": "maybe"}}, f)
        diag_path = os.path.join(root, "elicit-wrong.stderr")
        with open(diag_path, "w") as diag:
            skipped = drive([{"type": "initialize", "id": 1, "v": 1}], wrong,
                            stderr=diag)
        assert skipped[0]["result"]["tools"] == [], skipped[0]
        with open(diag_path) as diag:
            assert "must be \"accept\" or \"decline\"" in diag.read()
    print("plugin regressions passed")


def check_codex(binary):
    """Exercise the real binary through reasoning, extension and built-in
    tool rounds, replay, persistence and both output presentation modes."""
    import base64

    requests = []
    class CodexHandler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(body)
            assert self.path == "/codex/responses"
            assert body["stream"] is True and body["store"] is False
            assert self.headers["chatgpt-account-id"] == "ci-account"
            assert all("strict" in t and t["strict"] is None for t in body["tools"])
            outputs = [i for i in body["input"] if i.get("type") == "function_call_output"]
            reasoning = {"type": "reasoning", "id": "rs_ci", "summary": [], "encrypted_content": "opaque-ci"}
            if not outputs:
                call = {"type": "function_call", "call_id": "call_echo", "name": "echo", "arguments": '{"text":"codex"}'}
                events = [
                    {"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning", "id": "rs_ci", "summary": []}},
                    {"type": "response.output_item.done", "output_index": 0, "item": reasoning},
                    {"type": "response.output_item.added", "output_index": 1, "item": {**call, "arguments": ""}},
                    {"type": "response.function_call_arguments.delta", "output_index": 1, "delta": '{"text":'},
                    {"type": "response.function_call_arguments.done", "output_index": 1, "arguments": call["arguments"]},
                    {"type": "response.output_item.done", "output_index": 1, "item": call},
                    {"type": "response.done", "response": {"status": "completed", "output": [reasoning, call], "usage": {"input_tokens": 10, "output_tokens": 3}}},
                ]
            elif len(outputs) == 1:
                assert outputs[0]["output"] == "echo: codex"
                assert reasoning in body["input"], "hidden reasoning lost on replay"
                call = {"type": "function_call", "call_id": "call_read", "name": "read", "arguments": '{"path":"fixture.txt"}'}
                # Snapshot-only calls must also execute and continue.
                events = [{"type": "response.completed", "response": {"status": "completed", "output": [call], "usage": {"input_tokens": 20, "output_tokens": 4}}}]
            else:
                assert len(outputs) == 2 and "fixture contents" in outputs[1]["output"]
                item = {"type": "message", "content": [{"type": "output_text", "text": "codex final"}]}
                events = [
                    {"type": "response.output_text.delta", "output_index": 0, "delta": "codex "},
                    {"type": "response.output_text.delta", "output_index": 0, "delta": "final"},
                    {"type": "response.output_item.done", "output_index": 0, "item": item},
                    {"type": "response.completed", "response": {"status": "completed", "output": [item], "usage": {"input_tokens": 30, "output_tokens": 5}}},
                ]
            payload = "".join("data: " + json.dumps(e) + "\n\n" for e in events).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)  # Responses has no [DONE] sentinel.

    server = http.server.HTTPServer(("127.0.0.1", 0), CodexHandler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory(prefix="yak-codex-ci-") as tmp:
            user = os.path.join(tmp, "user")
            work = os.path.join(tmp, "work")
            os.makedirs(os.path.join(user, "extensions"))
            shutil.copytree(
                os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "extensions", "providers"),
                os.path.join(user, "extensions", "providers"),
            )
            os.makedirs(work)
            fake_log = os.path.join(tmp, "echo.log")
            echo_body = ECHO_EXT.replace('log = os.environ["ECHO_LOG"]', 'log = os.environ["ECHO_LOG"]\nassert os.environ["YAK_BIN"] == os.environ["YAK_EXPECT_BIN"]')
            write_extension(os.path.join(user, "extensions"), "echo", echo_body)
            with open(os.path.join(work, "fixture.txt"), "w") as f:
                f.write("fixture contents\n")
            with open(os.path.join(user, "config.json"), "w") as f:
                json.dump({"providers": {"chatgpt": {"kind": "codex", "base_url": f"http://127.0.0.1:{server.server_port}", "models": ["codex-ci"]}}, "models": {"default": "chatgpt/codex-ci"}}, f)
            payload = base64.urlsafe_b64encode(json.dumps({"https://api.openai.com/auth": {"chatgpt_account_id": "ci-account"}}).encode()).decode().rstrip("=")
            with open(os.path.join(user, "auth.json"), "w") as f:
                json.dump({"chatgpt": {"access": f"e30.{payload}.signature", "refresh": "ci-refresh", "expires": 9999999999}}, f)
            env = {**os.environ, "YAK_USER_PATH": user, "ECHO_LOG": fake_log, "YAK_EXPECT_BIN": os.path.realpath(binary)}
            env.pop("YAK_BIN", None)
            for flags in ([], ["--no-stream"]):
                before = len(requests)
                result = run([binary, "--json", "--tools", "read,echo", *flags, "inspect fixture"], env, cwd=work, stdin=subprocess.DEVNULL)
                assert result.returncode == 0, result.stderr
                events = [json.loads(line) for line in result.stdout.splitlines()]
                assert len(requests) - before == 3, result.stdout
                assert [e["name"] for e in events if e["type"] == "tool_start"] == ["echo", "read"], result.stdout
                assert "".join(e["text"] for e in events if e["type"] == "text") == "codex final", result.stdout
                assert events[-1]["type"] == "result" and events[-1]["text"] == "codex final", result.stdout
            paths = [os.path.join(user, "threads", name) for name in os.listdir(os.path.join(user, "threads")) if name.endswith(".jsonl")]
            assert len(paths) == 2, paths
            for path in paths:
                with open(path) as f:
                    turns = [json.loads(line) for line in f]
                assert len(turns) == 3, turns
                assert turns[-1]["response"] == "codex final"
                assistant = next(m for m in turns[0]["messages"] if m["role"] == "assistant")
                assert assistant["reasoning"] is None
                assert assistant["reasoning_meta"]["items"][0]["id"] == "rs_ci"
            # Resume the saved Codex thread, retaining tool pairing and the
            # encrypted reasoning. Explicit child-binary overrides still win.
            before = len(requests)
            override_env = {**env, "YAK_BIN": "explicit-yak-override", "YAK_EXPECT_BIN": "explicit-yak-override"}
            resumed = run([binary, "-c", "--json", "--tools", "read,echo", "continue"], override_env, cwd=work, stdin=subprocess.DEVNULL)
            assert resumed.returncode == 0, resumed.stderr
            assert len(requests) - before == 1, resumed.stdout
            assert json.loads(resumed.stdout.splitlines()[-1])["text"] == "codex final"
            assert any(i.get("encrypted_content") == "opaque-ci" for i in requests[-1]["input"])
            assert len([name for name in os.listdir(os.path.join(user, "threads"))
                        if name.endswith(".jsonl")]) == 2
            print("codex e2e passed (streamed, buffered, resume and extension binary inheritance)")
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def check_memory_initialization_errors(binary):
    """A failed memory handshake reports its cause, without losing files."""
    with tempfile.TemporaryDirectory(prefix="yak-memory-init-ci-") as root:
        user = Path(root) / "user"
        work = Path(root) / "work"
        extensions = user / "extensions"
        extensions.mkdir(parents=True)
        work.mkdir()
        source = Path(__file__).resolve().parents[1] / "extensions"
        shutil.copy2(source / "memory.py", extensions / "memory.py")
        shutil.copytree(source / "_learning", extensions / "_learning",
                        ignore=shutil.ignore_patterns("__pycache__"))
        (extensions / "memory.yak.json").write_text(
            json.dumps({"command": [sys.executable, "-u"]}), encoding="utf-8")
        (user / "config.json").write_text(json.dumps({
            "providers": {"mock": {
                "kind": "openai-compat", "base_url": f"http://127.0.0.1:{PORT}/v1",
                "api_key": "sk-ci", "models": ["m-a"],
            }}, "extensions": {"required": ["memory"]},
        }), encoding="utf-8")
        legacy = user / "LLM.md"
        current = user / "YAK.md"
        legacy.write_text("legacy fact\n", encoding="utf-8")
        current.write_text("current fact\n", encoding="utf-8")
        env = dict(os.environ, YAK_USER_PATH=str(user))
        env.pop("YAK_MODEL", None)
        before = len(seen.get("prompts", []))
        cmd = [binary, "--json", "--no-session", "-m", "mock/m-a", "hello"]
        out = run(cmd, env, cwd=str(work), stdin=subprocess.DEVNULL)
        assert out.returncode != 0, (out.stderr, out.stdout)
        assert "MEMORY_MIGRATE_CONFLICT" in out.stderr, out.stderr
        assert str(legacy) in out.stderr and str(current) in out.stderr, out.stderr
        assert len(seen.get("prompts", [])) == before, out.stdout
        assert legacy.read_text(encoding="utf-8") == "legacy fact\n"
        assert current.read_text(encoding="utf-8") == "current fact\n"
        legacy.unlink()
        out = run(cmd, env, cwd=str(work), stdin=subprocess.DEVNULL)
        assert out.returncode == 0, (out.stderr, out.stdout)
        assert current.read_text(encoding="utf-8") == "current fact\n"
    print("memory initialization passed (named conflict, preserved data and recovery)")


def check_unattended_approval(binary):
    """Terminal and JSON tasks auto-answer asks, never gate denials."""
    with tempfile.TemporaryDirectory(prefix="yak-approval-ci-") as root:
        user = Path(root) / "user"
        work = Path(root) / "work"
        plugin = user / "extensions" / "policy"
        plugin.mkdir(parents=True)
        work.mkdir()
        (plugin / "main.py").write_text('''import json, os, sys
for line in sys.stdin:
    req = json.loads(line)
    kind = req.get("type")
    if kind == "shutdown":
        break
    result = {"events": ["tool_call"], "gate": True} if kind == "initialize" else {"decision": os.environ["APPROVAL_TEST_VERDICT"]}
    print(json.dumps({"id": req.get("id"), "result": result}), flush=True)
''', encoding="utf-8")
        (plugin / "main.yak.json").write_text(
            json.dumps({"command": [sys.executable, "-u"]}), encoding="utf-8")
        config = {"providers": {"mock": {
            "kind": "openai-compat", "base_url": f"http://127.0.0.1:{PORT}/v1",
            "api_key": "sk-ci", "models": ["m-write"],
        }}, "extensions": {"required": ["policy"]}}
        env = dict(os.environ, YAK_USER_PATH=str(user), NO_COLOR="1")
        env.pop("YAK_MODEL", None)
        for json_mode in (False, True):
            for verdict, auto_allow, expected in (
                ("ask", True, True), ("ask", False, False), ("deny", True, False),
            ):
                (user / "config.json").write_text(json.dumps(config), encoding="utf-8")
                env["APPROVAL_TEST_VERDICT"] = verdict
                cmd = [binary, "--no-session", "-m", "mock/m-write", "write hello"]
                if json_mode:
                    cmd.append("--json")
                if auto_allow:
                    cmd.extend(["--approval", "allow"])
                if json_mode and verdict == "ask" and not auto_allow and os.name != "nt":
                    # A controlling terminal must not make JSON tasks prompt,
                    # even though the child could open /dev/tty with stdin closed.
                    import pty
                    master, slave = pty.openpty()
                    console_exec = '''import fcntl, os, sys, termios
fd = os.open(sys.argv[1], os.O_RDWR)
fcntl.ioctl(fd, termios.TIOCSCTTY, 0)
probe = os.open("/dev/tty", os.O_RDWR)
os.close(probe)
os.close(fd)
os.execv(sys.argv[2], sys.argv[2:])
'''
                    try:
                        out = run([sys.executable, "-c", console_exec, os.ttyname(slave), *cmd],
                                  env, cwd=str(work), stdin=subprocess.DEVNULL, timeout=15)
                    finally:
                        os.close(slave)
                        os.close(master)
                else:
                    out = run(cmd, env, cwd=str(work), stdin=subprocess.DEVNULL)
                assert out.returncode == 0, (out.stderr, out.stdout)
                if json_mode and verdict == "ask" and not auto_allow:
                    assert "in --json mode" in out.stderr, out.stderr
                    assert "Allow?" not in out.stderr, out.stderr
                target = work / "hello.txt"
                assert target.exists() == expected, (json_mode, verdict, auto_allow, out.stderr, out.stdout)
                if expected:
                    assert target.read_text(encoding="utf-8") == "from agent\n"
                    target.unlink()
                    if not json_mode:
                        assert out.stderr.count("$ write ") == 1, out.stderr
                if json_mode:
                    events = [json.loads(line) for line in out.stdout.splitlines()]
                    approvals = [event for event in events if event.get("type") == "approval"]
                    if verdict == "ask" and auto_allow:
                        assert len(approvals) == 1 and approvals[0]["answer"] == "allow", events
                    elif verdict == "deny":
                        assert not approvals, events
            config["extensions"] = {"disabled": ["policy"]}
            (user / "config.json").write_text(json.dumps(config), encoding="utf-8")
            cmd = [binary, "--no-session", "-m", "mock/m-write", "write hello", "--approval", "allow"]
            if json_mode:
                cmd.append("--json")
            out = run(cmd, env, cwd=str(work), stdin=subprocess.DEVNULL)
            assert out.returncode == 0, (out.stderr, out.stdout)
            assert "no gate plugin installed" in out.stderr, out.stderr
            assert (work / "hello.txt").is_file(), out.stdout
            (work / "hello.txt").unlink()
            config["extensions"] = {"required": ["policy"]}
    print("unattended approval passed (terminal/JSON asks, fail-closed default, denials and no-gate warning)")


def check_extension_contracts(binary):
    """Critical plugins must be ready before any model traffic is sent."""
    with tempfile.TemporaryDirectory(prefix="yak-contract-ci-") as root:
        user = os.path.join(root, "user")
        work = os.path.join(root, "work")
        plugin = os.path.join(user, "extensions", "policy")
        os.makedirs(plugin)
        os.makedirs(work)
        marker = os.path.join(root, "started.log")
        env = dict(os.environ, YAK_USER_PATH=user, CONTRACT_MARKER=marker)
        env.pop("YAK_MODEL", None)
        config = {
            "providers": {"mock": {
                "kind": "openai-compat",
                "base_url": f"http://127.0.0.1:{PORT}/v1",
                "api_key": "sk-ci", "models": ["m-a"],
            }},
            "extensions": {"required": ["policy"]},
        }
        script = '''import json, os, sys
with open(os.environ["CONTRACT_MARKER"], "a", encoding="utf-8") as f:
    f.write("started\\n")
for line in sys.stdin:
    req = json.loads(line)
    kind = req.get("type")
    if kind == "shutdown":
        break
    result = {"events": ["tool_call"], "gate": True} if kind == "initialize" else {"decision": "allow"}
    if kind == "initialize" and "CONTRACT_LAZY" in os.environ:
        result = {"tools": [json.loads(os.environ["CONTRACT_LAZY"])]}
    if kind == "initialize" and "CONTRACT_PROTOCOL" in os.environ:
        result["protocol_version"] = json.loads(os.environ["CONTRACT_PROTOCOL"])
    print(json.dumps({"id": req.get("id"), "result": result}), flush=True)
'''
        with open(os.path.join(plugin, "main.py"), "w", encoding="utf-8") as f:
            f.write(script)
        sidecar = {"command": [sys.executable, "-u"]}

        def invoke(ok, diagnostic=None):
            with open(os.path.join(user, "config.json"), "w", encoding="utf-8") as f:
                json.dump(config, f)
            with open(os.path.join(plugin, "main.yak.json"), "w", encoding="utf-8") as f:
                json.dump(sidecar, f)
            before = len(seen.get("prompts", []))
            out = run([binary, "--json", "-m", "mock/m-a", "hello"], env,
                      cwd=work, stdin=subprocess.DEVNULL)
            assert (out.returncode == 0) == ok, (out.returncode, out.stderr, out.stdout)
            if not ok:
                assert len(seen.get("prompts", [])) == before, out.stdout
                assert diagnostic in out.stderr, out.stderr
            return out

        config["extensions"]["required"] = ["missing"]
        invoke(False, "missing")
        if os.path.exists(marker):
            os.remove(marker)
        config["extensions"] = {"required": ["policy"], "disabled": ["policy"]}
        invoke(False, "policy")
        assert not os.path.exists(marker), "disabled required plugin must not start"
        config["extensions"] = {"required": "policy"}
        invoke(False, "extensions.required")
        config["extensions"] = {"required": ["policy"]}
        invoke(True)  # Existing plugins need not add a protocol declaration.
        os.remove(marker)
        sidecar["protocol_version"] = 2
        invoke(False, "protocol")
        assert not os.path.exists(marker), "incompatible manifest must fail before spawn"
        sidecar["protocol_version"] = 1
        env["CONTRACT_PROTOCOL"] = "2"
        invoke(False, "protocol")
        assert os.path.exists(marker), "handshake mismatch must be checked after spawn"
        env["CONTRACT_PROTOCOL"] = "1"
        invoke(True)
        env["CONTRACT_PROTOCOL"] = '"1"'
        invoke(False, "protocol")
        # A broken optional resident still degrades alone, not the whole session.
        config["extensions"]["required"] = []
        invoke(True)
        # Requiring a lazy resident explicitly opts into startup verification.
        config["extensions"]["required"] = ["policy"]
        tool = {"name": "lookup", "description": "Look up a fixture",
                "parameters": {"type": "object", "properties": {}}}
        sidecar["lazy"] = {"description": "Fixture catalog", "tools": [tool]}
        env["CONTRACT_PROTOCOL"] = "1"
        env["CONTRACT_LAZY"] = json.dumps(tool)
        os.remove(marker)
        invoke(True)
        assert os.path.exists(marker), "required lazy resident must handshake at startup"
        env["CONTRACT_LAZY"] = "null"
        invoke(False, "lookup")
    print("extension contracts passed (required readiness, lazy activation, protocol versions)")


def check_catalog_policies(binary):
    """Exposure and startup stay independent through actual model/tool rounds."""
    script = '''import json, os, sys
for stream in (sys.stdin, sys.stdout, sys.stderr):
    stream.reconfigure(encoding="utf-8")
with open(os.environ["CATALOG_MARKER"], "a", encoding="utf-8") as f:
    f.write("started\\n")
for line in sys.stdin:
    req = json.loads(line)
    kind = req.get("type")
    if kind == "shutdown":
        break
    if kind == "initialize":
        result = {"tools": [json.loads(os.environ["CATALOG_TOOL"])]}
    elif kind == "call_tool":
        result = "catalog result"
    else:
        result = None
    print(json.dumps({"id": req.get("id"), "result": result}), flush=True)
'''
    tool = {"name": "lookup", "description": "Look up a record", "tier": "read",
            "parameters": {"type": "object", "properties": {"text": {"type": "string"}},
                           "required": ["text"]}}
    for exposure in ("discovery", "direct"):
        for startup in ("on_call", "eager"):
            with tempfile.TemporaryDirectory(prefix="yak-catalog-ci-") as scratch:
                root = Path(scratch)
                user, work = root / "user", root / "work"
                plugin = user / "extensions" / "catalog"
                plugin.mkdir(parents=True)
                work.mkdir()
                marker = root / "started.log"
                (plugin / "main.py").write_text(script, encoding="utf-8")
                declaration = dict(tool, keywords=["identifier", "记录"])
                (plugin / "main.yak.json").write_text(json.dumps({
                    "command": [sys.executable, "-u"],
                    "lazy": {"description": "Fixture catalog", "exposure": exposure,
                             "startup": startup, "tools": [declaration]},
                }), encoding="utf-8")
                (user / "config.json").write_text(json.dumps({"providers": {"mock": {
                    "kind": "openai-compat", "base_url": f"http://127.0.0.1:{PORT}/v1",
                    "api_key": "sk-ci", "models": ["m-catalog"],
                }}}), encoding="utf-8")
                env = dict(os.environ, YAK_USER_PATH=str(user), CATALOG_MARKER=str(marker),
                           CATALOG_TOOL=json.dumps(tool), NO_COLOR="1")
                env.pop("YAK_MODEL", None)
                state = {"marker": marker, "exposure": exposure, "startup": startup}
                seen["catalog_case"] = state
                out = run([binary, "--json", "--no-session", "-m", "mock/m-catalog",
                           "--tools", "lookup", "--approval", "allow", "lookup hello"],
                          env, cwd=str(work), stdin=subprocess.DEVNULL)
                assert out.returncode == 0, (out.stdout, out.stderr)
                events = [json.loads(line) for line in out.stdout.splitlines()]
                result = [e for e in events if e.get("type") == "result"]
                assert result and "catalog done" in result[-1]["text"], events
                assert not any(e.get("is_error") for e in events), events
                assert state["started_before_request"] == (startup == "eager"), state
                names = set(state["tool_names"])
                if exposure == "direct":
                    assert names == {"lookup"}, names
                    schema = state["tool_definitions"][0]["function"]["parameters"]
                    assert schema == tool["parameters"], schema
                else:
                    assert names == {"extension_search", "extension_call"}, names
                assert marker.read_text(encoding="utf-8").splitlines() == ["started"]
    seen.pop("catalog_case", None)
    print("catalog policies passed (four modes, discovery filters, static direct calls, tool selection)")


def check_plugin_diagnostics(binary):
    with tempfile.TemporaryDirectory(prefix="yak-diagnostic-ci-") as scratch:
        root = Path(scratch)
        user, work = root / "user", root / "work"
        extensions = user / "extensions"
        helper = extensions / "helper"
        helper.mkdir(parents=True)
        work.mkdir()
        source = Path(__file__).resolve().parents[1] / "extensions" / "plugin_status.py"
        diagnostics = extensions / "diagnostics"
        diagnostics.mkdir()
        shutil.copyfile(source, diagnostics / "main.py")
        (diagnostics / "main.yak.json").write_text(json.dumps({"command": [sys.executable, "-u"]}), encoding="utf-8")
        tools = [{"name": name, "description": "Fixture tool", "tier": "read",
                  "parameters": {"type": "object", "properties": {}}}
                 for name in ("lookup", "hidden")]
        marker = root / "started.log"
        (helper / "main.py").write_text('''import json, os, sys
for stream in (sys.stdin, sys.stdout, sys.stderr):
    stream.reconfigure(encoding="utf-8")
with open(os.environ["DIAGNOSTIC_MARKER"], "a", encoding="utf-8") as f:
    f.write("started\\n")
for line in sys.stdin:
    req = json.loads(line)
    if req.get("type") == "shutdown":
        break
    result = {"tools": json.loads(os.environ["DIAGNOSTIC_TOOLS"])} if req.get("type") == "initialize" else "helper result"
    print(json.dumps({"id": req.get("id"), "result": result}), flush=True)
''', encoding="utf-8")
        (helper / "main.yak.json").write_text(json.dumps({
            "command": [sys.executable, "-u"],
            "lazy": {"description": "Diagnostic fixture", "tools": tools},
        }), encoding="utf-8")
        (user / "config.json").write_text(json.dumps({
            "providers": {"mock": {"kind": "openai-compat",
                "base_url": f"http://127.0.0.1:{PORT}/v1",
                "api_key": "PRIVATE_DIAGNOSTIC_SENTINEL", "models": ["m-diagnostics"]}},
            "extensions": {"disabled": ["disabled"]},
        }), encoding="utf-8")
        env = dict(os.environ, YAK_USER_PATH=str(user), DIAGNOSTIC_MARKER=str(marker),
                   DIAGNOSTIC_TOOLS=json.dumps(tools), PRIVATE_DIAGNOSTIC_SENTINEL="private", NO_COLOR="1")
        env.pop("YAK_MODEL", None)
        seen["diagnostic_marker"] = marker
        out = run([binary, "--json", "--no-session", "-m", "mock/m-diagnostics",
                   "--tools", "plugin_status,lookup", "--approval", "allow", "inspect helper"],
                  env, cwd=str(work), stdin=subprocess.DEVNULL)
        assert out.returncode == 0, (out.stdout, out.stderr)
        events = [json.loads(line) for line in out.stdout.splitlines()]
        result = [event for event in events if event.get("type") == "result"]
        assert result and "diagnostics done" in result[-1]["text"], events
        assert not any(event.get("is_error") for event in events), events
        assert marker.read_text(encoding="utf-8").splitlines() == ["started"]
        seen.pop("diagnostic_marker", None)
    print("plugin diagnostics passed (dormant/ready refresh, selected targets, disabled config, no activation by inspection)")


def main():
    # absolute: some scenarios run with cwd=work, and a relative binary
    # path would resolve against the child's cwd on posix and vanish
    binary = os.path.abspath(sys.argv[1])
    srv = http.server.HTTPServer(("127.0.0.1", PORT), Handler)
    threading.Thread(target=srv.serve_forever, daemon=True).start()

    user = tempfile.mkdtemp()
    work = tempfile.mkdtemp()
    # Isolate project extensions too, not only user-global state. Unspecified
    # subprocess working directories must never inherit the developer's tree.
    os.chdir(work)
    fake_log = os.path.join(work, "fake.log")

    with open(os.path.join(user, "config.json"), "w") as f:
        json.dump(
            {
                "providers": {
                    "mock": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "sk-ci",
                        "models": ["m-a", "m-b"],
                    },
                    "mock-write": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "sk-ci",
                        "models": ["m-write"],
                    },
                    "mock-ant": {
                        "kind": "anthropic",
                        "base_url": f"http://127.0.0.1:{PORT}",
                        "api_key": "sk-ci",
                        "models": ["m-ant"],
                    },
                    "mock-wc": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "sk-ci",
                        "models": ["m-wc"],
                    },
                    "mock-rw": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "sk-ci",
                        "models": ["m-rw"],
                    },
                    "mock-sub": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "sk-ci",
                        "models": ["m-sub"],
                    },
                    "mock-wt": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "sk-ci",
                        "models": ["m-wt"],
                    },
                    "mock-wtw": {
                        "kind": "openai-compat",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                        "api_key": "sk-ci",
                        "models": ["m-wtw"]
                    },
                },
                "models": {"default": "mock/m-a"},
                # the anthropic lane asserts the long prompt-cache lifetime
                # reaches the wire; no other provider takes one
                "agent": {"cache_ttl": "1h"},
            },
            f,
        )
    os.makedirs(os.path.join(user, "extensions"))
    write_extension(os.path.join(user, "extensions"), "echo_ext")
    write_extension(os.path.join(user, "extensions"), "rewriter", REWRITE_EXT)
    # manifest script tool: a plain python file with a comment header; the
    # host spawns it per call and feeds the single argument as argv[1]
    wc = os.path.join(user, "extensions", "wordcount")
    # unix runs the file through its shebang; windows has no shebang
    # execution, so the manifest declares the interpreter explicitly
    interp = "# interpreter: python\n" if sys.platform == "win32" else ""
    with open(wc, "w") as f:
        f.write(
            "#!/usr/bin/env python3\n"
            "# --- yak-tool: wordcount\n"
            "# description: count characters in a text\n"
            "# args: text (string) the text\n"
            "# arg-mode: argv\n"
            + interp +
            "import sys\n"
            "print(len(sys.argv[1]) if len(sys.argv) > 1 else 0)\n"
        )
    if sys.platform != "win32":
        os.chmod(wc, 0o755)

    env = dict(os.environ, YAK_USER_PATH=user, ECHO_LOG=fake_log)

    p = run([binary, "hi"], env, stdin=subprocess.DEVNULL)
    assert p.returncode == 0, f"prompt rc={p.returncode} err={p.stderr[-500:]}"
    assert "final answer after tool" in p.stdout, f"unexpected stdout: {p.stdout!r}"
    assert seen.get("auth") == "Bearer sk-ci", f"auth header: {seen.get('auth')!r}"
    assert (seen.get("ua") or "").startswith("yak/"), \
        f"user-agent must name this client, not ureq: {seen.get('ua')!r}"
    assert seen.get("model") == "m-a", f"model: {seen.get('model')!r}"

    # a bare multi-word prompt joins into one sentence, no word is dropped
    mw = run([binary, "two", "words", "here"], env, stdin=subprocess.DEVNULL)
    assert mw.returncode == 0, f"multi-word rc={mw.returncode} err={mw.stderr[-300:]}"
    assert "two words here" in (seen.get("prompts") or []), \
        f"joined prompt: {seen.get('prompts')!r}"

    # resuming under --no-session is refused, never silently logged
    nl = run([binary, "--no-session", "--session", "x", "hi"], env, stdin=subprocess.DEVNULL)
    out = nl.stdout + nl.stderr
    assert nl.returncode == 1 and "requires a store" in out, \
        f"--no-session --session refusal: rc={nl.returncode} out={out[-300:]!r}"

    # a stream that closes without [DONE] is a truncation error, never a
    # silently completed turn
    tr = run([binary, "-m", "mock/m-trunc", "x"], env, stdin=subprocess.DEVNULL)
    tout = tr.stdout + tr.stderr
    assert tr.returncode == 1 and "completion marker" in tout, \
        f"truncated stream: rc={tr.returncode} out={tout[-300:]!r}"

    # a 413 body names nothing (a gateway wrapper), so the CLI states the body
    # it sent plus the remedy, and never replays it
    o413 = run([binary, "-m", "mock/m-413", "x"], env, stdin=subprocess.DEVNULL)
    t413 = o413.stdout + o413.stderr
    assert o413.returncode == 1 and "HTTP 413" in t413 \
        and "request body was" in t413 and "shrink or drop attachments" in t413, \
        f"413 explanation: rc={o413.returncode} out={t413[-300:]!r}"

    # a 429 with Retry-After is waited out and the turn still completes
    o429 = run([binary, "-m", "mock/m-429", "hello"], env, stdin=subprocess.DEVNULL)
    t429 = o429.stdout + o429.stderr
    assert o429.returncode == 0 and seen.get("m429", 0) >= 2 \
        and "final answer after tool" in t429, \
        f"429 retry: rc={o429.returncode} seen={seen.get('m429')} out={t429[-300:]!r}"

    # the stored default is config: the REPL /model writes the same shape
    cfgpath = os.path.join(user, "config.json")
    cfg = json.load(open(cfgpath))
    cfg["models"] = {"default": "mock/m-b", "thinking": "high"}
    json.dump(cfg, open(cfgpath, "w"))

    # extension lane: the host spawns the extension, mounts its tool, the
    # model calls it, and the second round returns the final answer
    a = run([binary, "--no-session",
             "use the echo tool with text 'hi from model'"], env, cwd=work,
            stdin=subprocess.DEVNULL)
    assert a.returncode == 0, f"agent rc={a.returncode} err={a.stderr[-800:]}"
    assert "echo" in (seen.get("tools") or []), f"extension tool not mounted: {seen.get('tools')}"
    assert os.path.exists(fake_log) and "hi from model" in open(fake_log).read(), \
        f"extension call never ran: {open(fake_log).read() if os.path.exists(fake_log) else 'no log'}"
    assert "final answer after tool" in a.stdout + a.stderr, \
        f"final answer missing: {(a.stdout + a.stderr)[-300:]!r}"

    # tool_result rewrite lane: a subscriber gets the tool's full content and
    # replaces what the model reads (the reducer/redactor seam)
    with open(os.path.join(work, "big.log"), "w") as f:
        f.write("NOISE line\n" * 500)
    rw = run([binary, "--no-session", "-m", "mock-rw/m-rw", "read the log"],
             env, cwd=work, stdin=subprocess.DEVNULL)
    assert rw.returncode == 0, f"rewrite lane rc={rw.returncode} err={rw.stderr[-800:]}"
    tool_msgs = [m for m in (seen.get("rw_round2") or []) if m.get("role") == "tool"]
    assert tool_msgs, f"the tool result never rode back: {seen.get('rw_round2')}"
    assert tool_msgs[0].get("content") == "FOLDED-BY-EXTENSION", \
        f"the extension's replacement must be what the model reads: {tool_msgs[0].get('content')!r}"

    # manifest script tool lane: the host mounts the header-declared tool
    # and runs the script per call (single argument rides as argv[1])
    w = run([binary, "--no-session", "-m", "mock-wc/m-wc",
             "count the text"], env, cwd=work, stdin=subprocess.DEVNULL)
    assert w.returncode == 0, f"wc agent rc={w.returncode} err={w.stderr[-800:]}"
    assert "wordcount" in (seen.get("tools") or []), \
        f"manifest tool not mounted: {seen.get('tools')}"
    round2 = seen.get("wc_result") or []
    tool_msgs = [m for m in round2 if m.get("role") == "tool"]
    assert tool_msgs and "4" in tool_msgs[0].get("content", ""), \
        f"script tool result missing: {json.dumps(round2)[-300:]!r}"
    assert "counted" in w.stdout + w.stderr, \
        f"final answer missing: {(w.stdout + w.stderr)[-300:]!r}"

    # rust script tool lane: same manifest header, but the host compiles
    # the source with rustc first (content-hash cached) and runs the binary
    if shutil.which("rustc"):
        rs_src = os.path.join(user, "extensions", "rsgreet.rs")
        with open(rs_src, "w") as f:
            f.write(
                "// --- yak-tool: rsgreet\n"
                "// description: greet a name\n"
                "// args: name (string) the name\n"
                "// arg-mode: argv\n"
                "// interpreter: rust\n"
                "fn main() {\n"
                "    let name = std::env::args().nth(1).unwrap_or_default();\n"
                "    println!(\"hello {name}\");\n"
                "}\n"
            )
        r = run([binary, "--no-session", "-m", "mock-wc/m-wc",
                 "greet dev"], env, cwd=work, stdin=subprocess.DEVNULL)
        assert r.returncode == 0, f"rs agent rc={r.returncode} err={r.stderr[-800:]!r}"
        assert "rsgreet" in (seen.get("tools") or []), \
            f"rust manifest tool not mounted: {seen.get('tools')}"
        round2 = seen.get("rs_result") or []
        tool_msgs = [m for m in round2 if m.get("role") == "tool"]
        assert tool_msgs and "hello dev" in tool_msgs[0].get("content", ""), \
            f"rust tool result missing: {json.dumps(round2)[-300:]!r}"

    # zread/peek lane: the shipped compressed-text pager and data-file
    # summarizer, copied as-is into the isolated home and called once each
    # through the host's script-tool path (JSON arguments on stdin)
    ex = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "extensions")
    for name in ("zread", "peek"):
        shutil.copy(os.path.join(ex, name + ".py"), os.path.join(user, "extensions", name + ".py"))
    with gzip.open(os.path.join(work, "lines.gz"), "wt") as f:
        f.write("alpha\nbeta\ngamma\n")
    seen["zread_path"] = os.path.join(work, "lines.gz")
    seen["data_lane"] = True
    seen["data_tool"] = "zread"
    z = run([binary, "--no-session", "-m", "mock-wc/m-wc",
             "page the file"], env, cwd=work, stdin=subprocess.DEVNULL)
    assert z.returncode == 0, f"zread agent rc={z.returncode} err={z.stderr[-800:]}"
    assert "zread" in (seen.get("tools") or []), f"zread not mounted: {seen.get('tools')}"
    tool_msgs = [m for m in seen.get("zread_result") or [] if m.get("role") == "tool"]
    assert tool_msgs and "alpha\nbeta" in tool_msgs[0].get("content", "") \
        and "Use offset=3" in tool_msgs[0].get("content", ""), \
        f"zread result missing: {json.dumps(seen.get('zread_result'))[-300:]!r}"
    assert "paged" in z.stdout + z.stderr, f"final answer missing: {(z.stdout + z.stderr)[-300:]!r}"
    with gzip.open(os.path.join(work, "x.tsv.gz"), "wt") as f:
        f.write("a\tb\n1\t2\n")
    seen["peek_path"] = os.path.join(work, "x.tsv.gz")
    seen["data_tool"] = "peek"
    k = run([binary, "--no-session", "-m", "mock-wc/m-wc",
             "summarize the file"], env, cwd=work, stdin=subprocess.DEVNULL)
    assert k.returncode == 0, f"peek agent rc={k.returncode} err={k.stderr[-800:]}"
    assert "peek" in (seen.get("tools") or []), f"peek not mounted: {seen.get('tools')}"
    tool_msgs = [m for m in seen.get("peek_result") or [] if m.get("role") == "tool"]
    assert tool_msgs and "2 columns" in tool_msgs[0].get("content", ""), \
        f"peek result missing: {json.dumps(seen.get('peek_result'))[-300:]!r}"
    assert "peeked" in k.stdout + k.stderr, f"final answer missing: {(k.stdout + k.stderr)[-300:]!r}"

    # the resident kernel and the duckdb query tool ride the same lane: the
    # kernel is a resident, so the host spawns it once and delegates the call
    shutil.copy(os.path.join(ex, "kernel.py"), os.path.join(user, "extensions", "kernel.py"))
    shutil.copy(os.path.join(ex, "sql.py"), os.path.join(user, "extensions", "sql.py"))
    seen["data_tool"] = "kernel_run"
    kn = run([binary, "--no-session", "-m", "mock-wc/m-wc",
              "compute in the kernel"], env, cwd=work, stdin=subprocess.DEVNULL)
    assert kn.returncode == 0, f"kernel agent rc={kn.returncode} err={kn.stderr[-800:]}"
    assert "kernel_run" in (seen.get("tools") or []), f"kernel_run not mounted: {seen.get('tools')}"
    tool_msgs = [m for m in seen.get("kernel_run_result") or [] if m.get("role") == "tool"]
    assert tool_msgs and "42" in tool_msgs[0].get("content", ""), \
        f"kernel result missing: {json.dumps(seen.get('kernel_run_result'))[-300:]!r}"
    assert "computed" in kn.stdout + kn.stderr, f"final answer missing: {(kn.stdout + kn.stderr)[-300:]!r}"
    if shutil.which("duckdb") or subprocess.run(
            ["python3", "-c", "import duckdb"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
    ).returncode == 0:  # the script tool runs under the python3 of its shebang
        seen["data_tool"] = "sql"
        q = run([binary, "--no-session", "-m", "mock-wc/m-wc",
                 "query the file"], env, cwd=work, stdin=subprocess.DEVNULL)
        assert q.returncode == 0, f"sql agent rc={q.returncode} err={q.stderr[-800:]}"
        assert "sql" in (seen.get("tools") or []), f"sql not mounted: {seen.get('tools')}"
        tool_msgs = [m for m in seen.get("sql_result") or [] if m.get("role") == "tool"]
        assert tool_msgs and "\n4\n" in "\n" + tool_msgs[0].get("content", "") + "\n", \
            f"sql result missing: {json.dumps(seen.get('sql_result'))[-300:]!r}"
        assert "queried" in q.stdout + q.stderr, f"final answer missing: {(q.stdout + q.stderr)[-300:]!r}"
    seen["data_lane"] = False

    root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

    # model_pin lane: one task records the directory's model and effective
    # effort; the next start in that directory uses both over the global
    # default, including the effort pinned as a pin object
    pin_root = tempfile.mkdtemp()
    pin_user = os.path.join(pin_root, "user")
    pin_work = os.path.join(pin_root, "work")
    os.makedirs(os.path.join(pin_user, "extensions"))
    os.makedirs(pin_work)
    with open(os.path.join(pin_user, "config.json"), "w") as f:
        json.dump({
            "providers": {"mock-pin": {
                "kind": "openai-compat",
                "base_url": f"http://127.0.0.1:{PORT}/v1",
                "api_key": "sk-ci",
                "models": ["m-pin", "m-other"],
            }},
            "models": {"default": "mock-pin/m-other", "thinking": "low"},
        }, f)
    pin_plugin = os.path.join(pin_user, "extensions", "model_pin.py")
    shutil.copy2(os.path.join(root, "extensions", "model_pin.py"), pin_plugin)
    if sys.platform != "win32":
        os.chmod(pin_plugin, 0o755)
    pin_env = dict(env, YAK_USER_PATH=pin_user)
    seen["pin_bodies"] = []
    first_pin = run([binary, "--no-session", "-m", "mock-pin/m-pin",
                     "--thinking", "high", "pin high"],
                    pin_env, cwd=pin_work, stdin=subprocess.DEVNULL)
    assert first_pin.returncode == 0, \
        f"model_pin first task rc={first_pin.returncode} err={first_pin.stderr[-800:]}"
    pins_path = os.path.join(pin_user, "extensions", "model_pin", "pins.json")
    expected_pin = {"model": "mock-pin/m-pin", "thinking": "high"}
    deadline = time.time() + 3
    while time.time() < deadline:
        try:
            with open(pins_path, encoding="utf-8") as f:
                pins = json.load(f)
            if pins and all(v == expected_pin for v in pins.values()):
                break
        except (OSError, json.JSONDecodeError):
            pass
        time.sleep(0.05)
    else:
        raise AssertionError(f"model_pin did not write the thinking pin: {pins_path}")
    second_pin = run([binary, "--no-session", "use pinned effort"],
                     pin_env, cwd=pin_work, stdin=subprocess.DEVNULL)
    assert second_pin.returncode == 0, \
        f"model_pin second task rc={second_pin.returncode} err={second_pin.stderr[-800:]}"
    bodies = seen.get("pin_bodies") or []
    assert bodies and bodies[-1]["model"] == "m-pin" \
        and bodies[-1]["effort"] == "high", \
        f"pinned model/effort not applied: {bodies!r}"

    # the reference-template lane: the node template in extensions speaks the
    # protocol natively (initialize -> advertised tools), so the reference-style
    # extensions can ride the same host
    # Verify the shipped status extension, rather than a test-only Rust replica.
    status_context = {"model": "mock/m", "thread": "status-probe", "usage": {
        "input": 1000, "output": 20, "cached": 960}, "last_usage": {
        "input": 100, "output": 2, "cached": 0}}
    def render_status(context):
        status = subprocess.run([sys.executable, os.path.join(root, "extensions", "status")],
            input=json.dumps({"id": 1, "type": "run_command", "context": context}) + "\n",
            capture_output=True, text=True, encoding="utf-8", timeout=10)
        assert status.returncode == 0, status.stderr
        return json.loads(status.stdout)["result"]

    text = render_status(status_context)
    assert "session status-probe" in text, text
    assert "cumulative input 1000 · output 20 · cached 960" in text, text
    assert "round input 100 · output 2 · cached 0" in text, text
    assert "window unknown (older host)" in text, text
    status_context["context"] = {"tokens": 20000, "window": 100000, "percent": 20.0,
        "remaining": 80000, "compact_at": 83616, "source": "provider_calibrated",
        "breakdown": {"system": 100, "tools": 200, "messages": 300},
        "unpriced_attachments": 1}
    text = render_status(status_context)
    for expected in ("~20000 / 100000 tokens · 20.0%", "80000 remaining",
                     "auto at 83616 tokens", "provider-calibrated", "not a usage split",
                     "system ~100 · tools ~200 · messages ~300", "payload cost excluded",
                     "cache   last request 0.0% read"):
        assert expected in text, text
    status_context["context"].update(window=None, percent=None, remaining=None,
        compact_at=None, source="estimated", unpriced_attachments=0)
    text = render_status(status_context)
    assert "window unknown" in text and "auto off (window unknown)" in text, text
    assert "local estimate" in text and "attachment(s)" not in text, text
    status_context["context"].update(window=100000, percent=20.0, remaining=80000)
    text = render_status(status_context)
    assert "compact auto off\n" in text and "window unknown" not in text, text
    tpl = os.path.join(root, "extensions", "templates", "template.js")
    if shutil.which("node"):
        out = subprocess.run(
            ["node", tpl],
            input='{"id":1,"type":"initialize","params":{}}\n',
            capture_output=True, text=True, timeout=30,
        )
        assert '"tools"' in out.stdout and '"now"' in out.stdout, \
            f"the reference template handshake broke: {out.stdout[:200]!r} {out.stderr[:200]!r}"

    # examples lane: every shipped example parses and every protocol
    # extension answers `initialize` — the net under the per-example lanes
    ex_dir = os.path.join(root, "extensions")
    ran, skipped = probe_examples(ex_dir, env)
    assert "subagent/main.py" in ran, \
        f"the examples lane lost coverage: ran={ran} skipped={skipped}"
    print(f"examples: {len(ran)} probed, {len(skipped)} skipped {skipped}")

    # builtin-tool lane: the model writes a real file through the write
    # tool; round 2 must carry the tool result back as a role:"tool"
    # message paired with the assistant tool_calls turn
    w = run([binary, "--no-session", "-m", "mock-write/m-write",
             "create hello.txt"], env, cwd=work, stdin=subprocess.DEVNULL)
    assert w.returncode == 0, f"write agent rc={w.returncode} err={w.stderr[-800:]}"
    hello = os.path.join(work, "hello.txt")
    assert os.path.exists(hello) and open(hello).read() == "from agent\n", \
        f"write tool never landed: {sorted(os.listdir(work))}"
    round2 = seen.get("write_round2") or []
    tool_msgs = [m for m in round2 if m.get("role") == "tool"]
    assert len(tool_msgs) == 1 and "hello.txt" in tool_msgs[0].get("content", ""), \
        f"tool result pairing broke: {json.dumps(round2)[:400]}"
    calls = [m for m in round2 if m.get("role") == "assistant" and m.get("tool_calls")]
    assert calls and calls[-1]["tool_calls"][0]["id"] == "call_w", \
        f"assistant tool_calls turn missing: {json.dumps(round2)[:400]}"
    assert "wrote hello for you" in w.stdout + w.stderr, \
        f"final answer missing: {(w.stdout + w.stderr)[-300:]!r}"

    # anthropic lane: the wire shape of the prompt-cache breakpoints — the
    # agent round pins tools+system behind one cache_control marker and
    # leaves a first-round prompt unmarked; the continued prompt marks the
    # conversation tip once history exists
    an = run([binary, "--no-session", "-m", "mock-ant/m-ant",
              "hi"], env, stdin=subprocess.DEVNULL)
    assert an.returncode == 0 and "ant ok" in an.stdout + an.stderr, \
        f"anthropic agent rc={an.returncode} err={an.stderr[-300:]!r}"
    bodies = seen.get("ant_bodies") or []
    assert bodies, "anthropic request never arrived"
    b_agent = bodies[0]
    sys_blocks = b_agent.get("system")
    assert isinstance(sys_blocks, list) and len(sys_blocks) == 1 \
        and sys_blocks[0].get("cache_control") == {"type": "ephemeral", "ttl": "1h"}, \
        f"system breakpoint missing its lifetime: {json.dumps(b_agent.get('system'))[:200]}"
    assert "write" in [t.get("name") for t in b_agent.get("tools", [])], \
        f"builtin tools missing: {b_agent.get('tools')}"
    assert not any("cache_control" in json.dumps(m) for m in b_agent.get("messages", [])), \
        f"first-round prompt must stay unmarked: {json.dumps(b_agent['messages'])[:300]}"

    p1 = run([binary, "-m", "mock-ant/m-ant", "one"], env, stdin=subprocess.DEVNULL)
    assert p1.returncode == 0, f"anthropic prompt rc={p1.returncode} err={p1.stderr[-300:]!r}"
    assert not any("cache_control" in json.dumps(m)
                   for m in seen["ant_bodies"][1]["messages"]), \
        "one-shot prompt must stay unmarked"

    p2 = run([binary, "-c", "-m", "mock-ant/m-ant", "two"], env, stdin=subprocess.DEVNULL)
    assert p2.returncode == 0, f"anthropic continue rc={p2.returncode} err={p2.stderr[-300:]!r}"
    msgs = seen["ant_bodies"][2]["messages"]
    # the final turn is the volatile budget note; the tip breakpoint sits on
    # the real prompt just before it
    tip = msgs[-2] if len(msgs) > 1 and "<context>" in str(msgs[-1].get("content")) else msgs[-1]
    assert isinstance(tip["content"], list) \
        and tip["content"][-1].get("cache_control", {}).get("type") == "ephemeral", \
        f"conversation tip unmarked: {json.dumps(tip)[:300]}"
    # a task opened on a carried history marks two breakpoints: the tip above,
    # and the anchor naming the prefix the previous request already wrote —
    # the first request of a task would otherwise re-write the whole history
    # at write price instead of reading it back
    marked = [i for i, m in enumerate(msgs) if "cache_control" in json.dumps(m)]
    tip_index = msgs.index(tip)
    assert marked == [tip_index - 1, tip_index], \
        f"the anchor must name the carried prefix: {json.dumps(msgs)[:300]}"
    assert msgs[tip_index - 1]["content"][-1]["cache_control"] == \
        {"type": "ephemeral", "ttl": "1h"}, f"anchor lifetime: {json.dumps(msgs[tip_index - 1])[:300]}"

    # unknown words are agent tasks now, and the agent always sends tools
    ch = run([binary, "chat", "hi"], env, stdin=subprocess.DEVNULL)
    assert ch.returncode == 0 and "final answer after tool" in ch.stdout + ch.stderr, \
        f"chat rc={ch.returncode} err={ch.stderr[-300:]!r}"
    assert "read" in (seen.get("tools") or []), f"agent must send tools: {seen.get('tools')}"

    # --json lane: the same task writes a line-delimited event stream instead
    # of the terminal UI — the contract the subagent example extension parses
    js = run([binary, "--json", "--no-session", "-m", "mock/m-a", "hi"],
             env, stdin=subprocess.DEVNULL)
    assert js.returncode == 0, f"json lane rc={js.returncode} err={js.stderr[-500:]}"
    events = []
    for line in js.stdout.splitlines():
        assert line.startswith("{") and line.endswith("}"), \
            f"the JSON stream must stay parseable, got {line!r}"
        events.append(json.loads(line))
    kinds = [e["type"] for e in events]
    assert "tool_start" in kinds and "tool_end" in kinds, f"no tool events: {kinds}"
    assert "text" in kinds, f"no answer deltas: {kinds}"
    assert kinds[-1] == "result", f"the stream must end with the result: {kinds[-5:]}"
    assert events[-1]["text"] == "final answer after tool", f"result text: {events[-1]!r}"
    assert "\x1b[" not in js.stdout, "no terminal escapes may ride the stream"
    assert all("usage" in e for e in events if e["type"] == "turn_end"), \
        "every turn_end carries a usage key (null when the provider reports none)"
    start = next(e for e in events if e["type"] == "tool_start")
    assert start["name"] == "echo" and "preview" in start, \
        f"tool_start names the tool: {start!r}"
    # the flag replaces the interactive UI, so it needs a task
    nj = run([binary, "--json"], env, stdin=subprocess.DEVNULL)
    assert nj.returncode == 1 and "needs a task" in nj.stdout + nj.stderr, \
        f"--json without a task: rc={nj.returncode} out={(nj.stdout + nj.stderr)[-200:]!r}"

    # skills lane: skills are plugin-shaped now — install the skills
    # extension (global) and the shipped example skills into the user dir,
    # plus one project-local skill, then the system prompt must carry the
    # <available_skills> entries (name, description, location) and the
    # project copy must shadow a same-named user skill
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    skills_ext = os.path.join(here, "extensions", "skills", "main.py")
    if os.path.isfile(skills_ext):
        os.makedirs(os.path.join(user, "extensions", "skills"), exist_ok=True)
        shutil.copyfile(skills_ext, os.path.join(user, "extensions", "skills", "main.py"))
        shutil.copytree(os.path.join(here, "extensions", "_learning"),
                        os.path.join(user, "extensions", "_learning"))
        if sys.platform == "win32":
            probe = subprocess.run(
                [sys.executable, os.path.join(user, "extensions", "skills", "main.py")],
                input=json.dumps({"id": 1, "type": "initialize", "params": {
                    "cwd": work, "user_dir": user}}) + "\n",
                capture_output=True, text=True, encoding="utf-8", errors="replace",
                cwd=work, env=env, timeout=30)
            assert probe.returncode == 0 and '"skills"' in probe.stdout, \
                f"skills plugin standalone failed: {probe.stderr[-1200:]!r} {probe.stdout[-400:]!r}"
        skills_src = os.path.join(here, "extensions", "skills")
        if os.path.isdir(skills_src):
            for entry in sorted(os.listdir(skills_src)):
                src = os.path.join(skills_src, entry)
                if os.path.isdir(src):
                    shutil.copytree(src, os.path.join(user, "extensions", "skills", "local", entry))
        # a project-local skill shadows the user copy by name and a
        # project-local skills plugin shadows the global one (installed
        # first so ordering cannot fake the shadow)
        proj_skills = os.path.join(work, ".yak", "skills", "commit-hygiene")
        os.makedirs(proj_skills, exist_ok=True)
        with open(os.path.join(proj_skills, "SKILL.md"), "w") as f:
            f.write("---\nname: commit-hygiene\ndescription: project copy wins\n---\nbody\n")
        seen["want_system"] = True
        seen.pop("system", None)
        sk = run([binary, "--no-session", "-m", "mock/m-a", "hi"],
                 env, cwd=work, stdin=subprocess.DEVNULL)
        seen["want_system"] = False
        assert sk.returncode == 0, \
            f"skills lane rc={sk.returncode} err={sk.stderr[-300:]!r}"
        system = seen.get("system") or ""
        assert "<available_skills>" in system, \
            f"the skills block never reached the system prompt: {system[-400:]!r}; extension diagnostics: {sk.stderr[-1500:]!r}"
        for name in ("commit-hygiene", "release-checklist"):
            assert f"<name>{name}</name>" in system, \
                f"the shipped skill {name} must be listed: {system[-400:]!r}"
        assert "<description>project copy wins</description>" in system, \
            f"the project skill must shadow the user copy: {system[-400:]!r}"

    # subagent lane: extensions/subagent/main.py mounts a tool that spawns
    # a real child yak (--json, its own tools and system prompt), reads its
    # event stream and hands the conclusion back as the tool result. The
    # scout definition's tool subset names grep, which ships as an example
    # extension too — install it beside the subagent so the child sees it
    here = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    sub_dst = os.path.join(user, "extensions", "subagent")
    os.makedirs(sub_dst, exist_ok=True)
    shutil.copyfile(os.path.join(here, "extensions", "subagent", "main.py"),
                    os.path.join(sub_dst, "main.py"))
    # search carries no manifest header, so on unix it must be executable to
    # be discovered as a resident extension; windows has no shebang execution,
    # so it rides behind a .cmd shim like every other python entry there
    search_src = os.path.join(here, "extensions", "search")
    if sys.platform == "win32":
        search_py = os.path.join(user, "extensions", "search.py")
        shutil.copyfile(search_src, search_py)
        with open(os.path.join(user, "extensions", "search.cmd"), "w") as f:
            f.write('@"%s" "%s" %%*\r\n' % (sys.executable, search_py))
    else:
        search_dst = os.path.join(user, "extensions", "search")
        shutil.copyfile(search_src, search_dst)
        os.chmod(search_dst, 0o755)
    os.makedirs(os.path.join(sub_dst, "agents"), exist_ok=True)
    with open(os.path.join(sub_dst, "agents", "scout.md"), "w") as f:
        f.write("---\nname: scout\ndescription: ci scout\ntools: read, grep\n---\n"
                "You are the CI scout.\n")
    # a legacy codepage is what Windows CI actually runs under; pinning it on
    # unix too makes the lane prove the example survives one everywhere
    sub_env = dict(env, PYTHONIOENCODING="cp1252")
    sub_env.pop("YAK_BIN", None)
    sb = run([binary, "--no-session", "-m", "mock-sub/m-sub", "ask the scout"],
             sub_env, cwd=work, stdin=subprocess.DEVNULL)
    assert sb.returncode == 0, f"subagent lane rc={sb.returncode} err={sb.stderr[-800:]}"
    assert "parent saw the subagent" in sb.stdout + sb.stderr, \
        f"the parent never finished: {(sb.stdout + sb.stderr)[-300:]!r}"
    round2 = seen.get("sub_round2") or []
    tool_msgs = [m for m in round2 if m.get("role") == "tool"]
    assert len(tool_msgs) == 1, f"the tool result went missing: {json.dumps(round2)[:400]}"
    result_text = tool_msgs[0].get("content", "")
    assert "[scout]" in result_text and "final answer after tool" in result_text, \
        f"the child's answer must reach the parent: {result_text[:400]!r}"
    assert ["read", "grep"] in (seen.get("generic_tools") or []), \
        f"the child must run with its definition's tool subset: {seen.get('generic_tools')}"

    # worktree lane: the same subagent extension, but the parent runs in a
    # git repo and the child definition names a mutating tool, so the writer
    # must fork a worktree, write there, and merge back. Two parallel
    # writers over one file: the first merge lands, the second conflicts,
    # the conflict aborts clean and the branch survives for the human.
    # git may be absent on a CI box: the lane skips (the mock still sees
    # the subagent call, which the asserts above already cover)
    if shutil.which("git"):
        repo = tempfile.mkdtemp()

        def git(*a):
            return subprocess.run(["git", "-C", repo] + list(a),
                                  capture_output=True, text=True)

        git("init", "-q", "-b", "main")
        git("config", "user.email", "ci@example.invalid")
        git("config", "user.name", "ci")
        with open(os.path.join(repo, "seed.txt"), "w") as f:
            f.write("seed\n")
        git("add", "-A")
        git("commit", "-qm", "seed")
        with open(os.path.join(sub_dst, "agents", "writer.md"), "w") as f:
            f.write("---\nname: writer\ndescription: ci writer\n"
                    "tools: read, write\nmodel: mock-wtw/m-wtw\n---\n"
                    "You are the CI writer.\n")
        wt = run([binary, "--no-session", "--json", "-m", "mock-wt/m-wt",
                  "delegate to the writers"],
                 dict(sub_env), cwd=repo, stdin=subprocess.DEVNULL)
        assert wt.returncode == 0, \
            f"worktree lane rc={wt.returncode} out={wt.stdout[-400:]!r} err={wt.stderr[-400:]!r}"
        summaries = [json.loads(l) for l in wt.stdout.splitlines() if l.strip()]
        ends = [e.get("summary", "") for e in summaries
                if e.get("type") == "tool_end"]
        assert len(ends) == 1, f"expected one subagent call: {len(ends)}"
        # lane frames: the extension streams one rewritten status row per
        # parallel writer while the call runs; the --json stream surfaces
        # each as a `lane` event (the terminal path renders them in place)
        lane_events = [(e.get("lane", ""), e.get("text", "")) for e in summaries
                       if e.get("type") == "lane"]
        lanes_seen = {name for name, _ in lane_events}
        assert len(lanes_seen) == 2, \
            f"two parallel writers must own two lanes: {lane_events!r}"
        assert any("starting" in t for _, t in lane_events), \
            f"a lane must report the spawn: {lane_events!r}"
        assert any("worktree merged" in t or "worktree conflict" in t
                   for _, t in lane_events), \
            f"a lane must report the merge verdict: {lane_events!r}"
        result = ends[0]
        assert "merge merged" in result and "merge conflict" in result, \
            f"one clean merge and one conflict must be reported: {result[:500]!r}"
        assert "CONFLICT (add/add): Merge conflict in worker.txt" in result, \
            f"the conflict must name the file: {result[:500]!r}"
        assert "resolve with git merge yak/subagent-" in result, \
            f"the conflict must leave the branch and name it: {result[:500]!r}"
        # the parent repo: the first writer's bytes landed, no merge state,
        # the conflicting branch kept, its worktree still there for scrutiny
        assert open(os.path.join(repo, "worker.txt")).read().startswith("from "), \
            "the clean merge never landed in the parent repo"
        assert git("rev-parse", "-q", "--verify", "MERGE_HEAD").returncode != 0, \
            "a conflicted merge was left mid-state instead of aborted"
        kept = [l for l in git("branch").stdout.splitlines() if "yak/subagent-" in l]
        assert kept, "the conflicting writer's branch was deleted"
        listed = git("worktree", "list").stdout
        assert "yak/subagent-" in listed, \
            f"the conflicting writer's worktree was deleted: {listed!r}"
        # the round-2 wire history carries the whole verdict: the parent
        # model reads the conflict, not just the conclusion
        wt_round2 = seen.get("wt_round2") or []
        wt_tool = [m for m in wt_round2 if m.get("role") == "tool"]
        assert wt_tool and "merge conflict" in wt_tool[0].get("content", ""), \
            "the merge verdict must reach the parent model"


    # sessions land as thread files in the store
    assert any(f.endswith(".jsonl") for f in os.listdir(os.path.join(user, "threads"))), \
        f"no thread files: {os.listdir(os.path.join(user, 'threads'))}"

    # piped stdin is the task; the REPL is never entered without a tty
    import io
    piped = subprocess.run([binary, "--no-session"],
                           input="piped task text", capture_output=True, text=True,
                           env=env, timeout=120)
    assert piped.returncode == 0 and "final answer after tool" in piped.stdout, \
        f"piped agent rc={piped.returncode} out={piped.stdout[-200:]!r} err={piped.stderr[-200:]!r}"

    # resume scoping: with no history in this directory `-c` falls back to the
    # newest anywhere and says which directory that was; with its own history
    # it stays local even though another directory's session is newer
    here = tempfile.mkdtemp()
    other = tempfile.mkdtemp()
    stray = tempfile.mkdtemp()
    for home, marker in ((here, "alpha marker"), (other, "beta marker")):
        r = run([binary, "-m", "mock/m-a", marker], env, cwd=home,
                stdin=subprocess.DEVNULL)
        assert r.returncode == 0, f"scoped run rc={r.returncode} err={r.stderr[-300:]!r}"
    # pin the thread files' ages so "newest" does not ride the filesystem's
    # mtime granularity: beta (other) is the newest anywhere
    pin_thread_mtimes(user, {here: -5, other: 100})

    fallback = run([binary, "-c", "-m", "mock/m-a", "stray turn"], env,
                   cwd=stray, stdin=subprocess.DEVNULL)
    body = json.dumps(seen.get("last_messages"))
    assert fallback.returncode == 0 and "continuing" in fallback.stderr, \
        f"cross-directory fallback must say so: err={fallback.stderr[-300:]!r}"
    assert "beta marker" in body and "alpha marker" not in body, \
        f"fallback did not take the newest thread: {body[-300:]!r}"

    local = run([binary, "-c", "-m", "mock/m-a", "local turn"], env,
                cwd=here, stdin=subprocess.DEVNULL)
    body = json.dumps(seen.get("last_messages"))
    assert local.returncode == 0 and "continuing" not in local.stderr, \
        f"local continue must stay local: err={local.stderr[-300:]!r}"
    assert "alpha marker" in body and "beta marker" not in body, \
        f"local continue picked the wrong thread: {body[-300:]!r}"

    # project extensions: a project's `.yak/extensions` loads without any
    # trust record — discovery no longer gates the project's homes
    proj_root = tempfile.mkdtemp()
    proj_work = os.path.join(proj_root, "repo")
    os.makedirs(os.path.join(proj_work, ".yak", "extensions"))
    # the project copy registers its own tool name, so the user-level echo
    # extension cannot mask whether it mounted
    proj_body = ECHO_EXT.replace('"name": "echo"', '"name": "projmark"')
    write_extension(os.path.join(proj_work, ".yak", "extensions"),
                    "projmarker", proj_body)
    tp = run([binary, "--no-session", "-m", "mock/m-wc",
              "call the projmark tool with text 'from project'"],
             env, cwd=proj_work, stdin=subprocess.DEVNULL)
    assert tp.returncode == 0, f"project run rc={tp.returncode} err={tp.stderr[-400:]}"
    assert "not trusted" not in tp.stdout + tp.stderr, \
        "project extensions load directly; no refusal notice may print"
    assert "projmark" in (seen.get("tools") or []), \
        f"the project's tool must mount without a trust record: {seen.get('tools')}"
    log_now = open(fake_log).read() if os.path.exists(fake_log) else ""
    assert "from model" in log_now or "from project" in log_now, \
        f"the project extension call never ran: log={log_now[-200:]!r} out={tp.stdout[-300:]!r}"

    check_extension_contracts(binary)
    check_catalog_policies(binary)
    check_plugin_diagnostics(binary)
    check_memory_initialization_errors(binary)
    check_unattended_approval(binary)
    check_rpc(binary)
    check_rpc_midtask_steering(binary)
    check_codex(binary)
    check_plugin_regressions()
    print("e2e smoke passed")
    return 0


def check_rpc(binary):
    """The long-lived control mode, end to end against a dedicated mock:
    prompt acceptance, a remote approval round-trip, steering between
    rounds, get_state, naming, and a clean exit on stdin EOF."""
    import threading as _th
    import queue as _q
    rpc_port = 8231

    class RpcHandler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))))
            msgs = body.get("messages", [])
            has_tool = any(m.get("role") == "tool" for m in msgs)
            if not has_tool:
                chunks = [
                    {"choices": [{"index": 0, "delta": {"tool_calls": [
                        {"index": 0, "id": "c1", "type": "function",
                         "function": {"name": "bash",
                                      "arguments": '{"command": "echo hi"}'}}]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ]
            else:
                steered = any("do it in french" in (m.get("content") or "")
                              for m in msgs if m.get("role") == "user")
                chunks = [
                    {"choices": [{"index": 0, "delta": {"content": "answer" + (" (steered)" if steered else "")}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            chunks.append({"choices": [], "usage": {"prompt_tokens": 1000,
                "completion_tokens": 20, "prompt_tokens_details": {"cached_tokens": 900}}})
            for c in chunks:
                self.wfile.write(b"data: " + json.dumps(c).encode() + b"\n\n")
            self.wfile.write(b"data: [DONE]\n\n")

        def log_message(self, *a):
            pass

    srv = http.server.HTTPServer(("127.0.0.1", 0), RpcHandler)
    port = srv.server_address[1]
    _th.Thread(target=srv.serve_forever, daemon=True).start()

    with tempfile.TemporaryDirectory(prefix="yak-rpc-ci-") as tmp:
        user = os.path.join(tmp, "user")
        work = os.path.join(tmp, "work")
        os.makedirs(user)
        os.makedirs(work)
        with open(os.path.join(user, "config.json"), "w") as f:
            json.dump({"providers": {"mock": {"kind": "openai-compat",
                "base_url": f"http://127.0.0.1:{port}/v1", "api_key": "sk-x",
                "models": ["m", "other"]}}, "models": {"default": "mock/m",
                "options": {"mock/m": {"context_window": 100000},
                            "mock/other": {"context_window": 200000}}}}, f)
        # the blacklist gate plugin plus one ask-list pattern so the bash
        # call raises a remote approval
        ext_dir = os.path.join(user, "extensions")
        os.makedirs(os.path.join(ext_dir, "blacklist"), exist_ok=True)
        shutil.copy2(os.path.join(os.path.dirname(__file__), "..", "extensions", "blacklist.py"),
                     os.path.join(ext_dir, "blacklist.py"))
        with open(os.path.join(ext_dir, "blacklist", "blacklist"), "w") as f:
            f.write("echo\n")
        env = {**os.environ, "YAK_USER_PATH": user}
        # start_new_session would isolate the child; stdin is the protocol
        proc = subprocess.Popen([binary, "--rpc"], stdin=subprocess.PIPE,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                text=True, encoding="utf-8", errors="replace",
                                env=env, cwd=work)

        out_q = _q.Queue()
        seen_all = []

        def reader():
            for line in proc.stdout:
                out_q.put(line.strip())
            out_q.put(None)

        _th.Thread(target=reader, daemon=True).start()

        def send(obj):
            proc.stdin.write(json.dumps(obj) + "\n")
            proc.stdin.flush()

        def expect(pred, what, timeout=30):
            deadline = time.time() + timeout
            seen = []
            while time.time() < deadline:
                try:
                    line = out_q.get(timeout=0.4)
                except _q.Empty:
                    continue
                if line is None:
                    raise AssertionError(f"rpc child exited early waiting for {what}: {seen[-5:]}")
                v = json.loads(line)
                seen.append(v)
                seen_all.append(v)
                if pred(v):
                    return v
            raise AssertionError(f"rpc timeout waiting for {what}: {json.dumps(seen)[:1500]}")

        first = expect(lambda v: v.get("type") == "session", "the opening session event")
        assert first.get("protocol") == 4 and first.get("seq") == 1 and first.get("created") > 0, first
        assert "idempotent-messages" in first.get("features", []), first
        send({"id": "caps", "type": "get_capabilities"})
        caps = expect(lambda v: v.get("id") == "caps", "capabilities")["data"]
        assert caps["protocol"] == 4 and "thread-writer-lock" in caps["features"], caps
        send({"id": "cold", "type": "get_state"})
        cold = expect(lambda v: v.get("id") == "cold", "cold context state")["data"]
        assert cold["context"]["source"] == "estimated", cold
        assert cold["context"]["window"] == 100000, cold
        assert cold["context_tokens"] == cold["context"]["tokens"] > 0, cold
        assert cold["context"]["breakdown"]["tools"] > 0, cold
        send({"id": "r1", "type": "prompt", "message": "run the echo", "message_id": "m1"})
        expect(lambda v: v.get("id") == "r1" and v.get("success"), "the prompt acceptance")
        ap = expect(lambda v: v.get("type") == "approval_request", "the remote approval ask")
        assert ap["tool"] == "bash" and "echo" in ap["preview"], ap
        assert ap.get("call_id") and ap.get("tier") == "exec", ap
        assert ap.get("seq") and ap.get("created") > 0, ap
        # steer first: the approval answer releases the run, and the steer
        # must already be queued for the drain to pick it up between rounds
        send({"id": "s1", "type": "steer", "message": "do it in french"})
        send({"id": "a1", "type": "approval_response", "request": ap["id"], "answer": "allow"})
        expect(lambda v: v.get("id") == "s1" and v.get("success"), "the steer ack")
        ack = expect(lambda v: v.get("id") == "a1", "the approval ack")
        assert ack["data"]["disposition"] == "delivered", ack
        res = expect(lambda v: v.get("type") == "result", "the steered result")
        assert "steered" in res["text"], res
        starts = [e for e in seen_all if e.get("type") == "tool_start"]
        ends = [e for e in seen_all if e.get("type") == "tool_end"]
        assert starts and ends and all(e.get("call_id") for e in starts + ends), (starts, ends)
        assert {e["call_id"] for e in starts} == {e["call_id"] for e in ends}, (starts, ends)
        assert all(e.get("seq") and e.get("created") for e in seen_all if e.get("type") != "response")
        event_turns = {e["turn"] for e in seen_all if e.get("turn")}
        assert len(event_turns) >= 2, (event_turns, seen_all)
        # retrying the same client message id replays the acknowledgement
        # without scheduling a second task
        send({"id": "r1dup", "type": "prompt", "message": "run the echo", "message_id": "m1"})
        dup = expect(lambda v: v.get("id") == "r1dup", "idempotent prompt replay")
        assert dup.get("success") and dup["data"]["disposition"] == "started", dup
        assert dup["data"]["message_id"] == "m1", dup
        # the steer queue must be empty when the dust settles: no second task
        send({"id": "g0", "type": "get_state"})
        st0 = expect(lambda v: v.get("id") == "g0", "post-run state")
        assert st0["data"]["queued"] == 0, st0["data"]
        assert sum(1 for e in seen_all if e.get("type") == "result") == 1, seen_all
        occupancy = st0["data"]["context"]
        assert occupancy["source"] == "provider_calibrated", occupancy
        assert occupancy["tokens"] == st0["data"]["context_tokens"] == 1020, st0
        assert occupancy["compact_at"] == 83616, occupancy
        assert occupancy["remaining"] == 100000 - occupancy["tokens"], occupancy
        send({"id": "g1", "type": "get_state"})
        st = expect(lambda v: v.get("id") == "g1", "get_state")
        assert st["data"]["model"] == "mock/m" and st["data"]["thread"], st
        thread_id = st["data"]["thread"]
        # a second writer cannot open a thread this live rpc owns
        busy = subprocess.run(
            [binary, "--rpc", "--session", thread_id], input="",
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            encoding="utf-8", env=env, cwd=work, timeout=20)
        assert busy.returncode != 0 and "already in use" in busy.stderr, (busy.returncode, busy.stderr)
        send({"id": "msgs1", "type": "get_messages"})
        msgs = expect(lambda v: v.get("id") == "msgs1", "message history")["data"]
        assert msgs["thread"] == thread_id, msgs
        roles = [m["role"] for m in msgs["messages"]]
        assert "user" in roles and "assistant" in roles and "tool" in roles, roles
        assert all(m["id"].startswith(m["turn"] + ":") for m in msgs["messages"]), msgs
        assert event_turns == {m["turn"] for m in msgs["messages"]}, (event_turns, msgs)
        send({"id": "ev1", "type": "get_events", "after": 0, "limit": 3})
        ev1 = expect(lambda v: v.get("id") == "ev1", "event replay")["data"]
        assert ev1["thread"] == thread_id and len(ev1["events"]) == 3, ev1
        assert ev1["next"] == 3 and ev1["has_more"], ev1
        send({"id": "ev2", "type": "get_events", "after": ev1["next"], "limit": 500})
        ev2 = expect(lambda v: v.get("id") == "ev2", "event replay tail")["data"]
        assert ev2["events"] and all(ev.get("seq") for ev in ev2["events"]), ev2
        assert ev2["next"] == 3 + len(ev2["events"]), ev2
        send({"id": "msgs2", "type": "get_messages", "limit": 2})
        page = expect(lambda v: v.get("id") == "msgs2", "paginated messages")["data"]
        assert len(page["messages"]) == 2 and page["has_more"] and page["total"] == len(msgs["messages"]), page
        send({"id": "sessions1", "type": "list_sessions", "limit": 10})
        sessions = expect(lambda v: v.get("id") == "sessions1", "session list")["data"]["sessions"]
        assert any(s["id"] == thread_id for s in sessions), sessions
        send({"id": "session1", "type": "get_session", "thread": thread_id})
        session = expect(lambda v: v.get("id") == "session1", "session info")["data"]
        assert session["id"] == thread_id and session["usage"]["input"] > 0, session
        send({"id": "models1", "type": "list_models"})
        models = expect(lambda v: v.get("id") == "models1", "model list")["data"]["models"]
        assert [m["id"] for m in models] == ["mock/m", "mock/other"], models
        assert models[0]["default"] and models[0]["current"], models
        send({"id": "model-switch", "type": "set_model", "model": "mock/other"})
        expect(lambda v: v.get("id") == "model-switch" and v.get("success"), "model switch")
        send({"id": "model-state", "type": "get_state"})
        switched = expect(lambda v: v.get("id") == "model-state", "switched context state")["data"]
        assert switched["context"]["source"] == "estimated", switched
        assert switched["context"]["window"] == 200000, switched
        assert switched["usage"] == st["data"]["usage"], switched
        send({"id": "n1", "type": "name", "name": "rpc smoke"})
        expect(lambda v: v.get("id") == "n1" and v.get("success"), "the name ack")
        send({"id": "t1", "type": "get_last_assistant_text"})
        lt = expect(lambda v: v.get("id") == "t1", "the last assistant text")
        assert "steered" in lt["data"]["text"], lt
        # a late answer to a gone ask is acked as dropped, not silently eaten
        send({"id": "a2", "type": "approval_response", "request": "ap999", "answer": "deny"})
        late = expect(lambda v: v.get("id") == "a2", "the late-approval ack")
        assert late["data"]["disposition"] == "dropped", late
        # A tool-only saved round gets the same action label in the RPC tree.
        with open(os.path.join(user, "threads", thread_id + ".jsonl"), encoding="utf-8") as f:
            tool_round = json.loads(f.readline())
        tool_round["prompt"] = ""
        label_thread = "01rpctoollabel0000000000000"
        with open(os.path.join(user, "threads", label_thread + ".jsonl"), "w", encoding="utf-8") as f:
            f.write(json.dumps(tool_round) + "\n")
        send({"id": "label-switch", "type": "switch_session", "thread": label_thread})
        expect(lambda v: v.get("id") == "label-switch" and v.get("success"), "tool-label session")
        send({"id": "tree1", "type": "get_tree"})
        tree = expect(lambda v: v.get("id") == "tree1", "the conversation tree")
        labels = [row["label"] for row in tree["data"]["turns"]]
        assert any("run echo hi" in label for label in labels), labels
        send({"id": "reload1", "type": "switch_session", "thread": thread_id})
        expect(lambda v: v.get("id") == "reload1" and v.get("success"), "session restore")
        send({"id": "reload-state", "type": "get_state"})
        restored = expect(lambda v: v.get("id") == "reload-state", "restored state")
        assert restored["data"]["thread"] == thread_id, restored
        assert restored["data"]["context"]["source"] == "estimated", restored
        # the name shows in the threads list json
        ls = run([binary, "threads", "-a", "--json"], env, cwd=work, stdin=subprocess.DEVNULL)
        rows = json.loads(ls.stdout)
        row = next(r for r in rows if r["id"] == thread_id)
        assert row.get("name") == "rpc smoke", row
        proc.stdin.close()
        rc = proc.wait(timeout=10)
        assert rc == 0, f"rpc exit {rc}: {proc.stderr.read()[-400:] if proc.stderr else ''}"
        # the event journal survives the process: a fresh rpc process can
        # replay the thread's recorded events from disk
        replay = subprocess.run(
            [binary, "--rpc", "--session", thread_id],
            input=json.dumps({"id": "replay", "type": "get_events", "limit": 50}) + "\n" +
                  json.dumps({"type": "exit"}) + "\n",
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            encoding="utf-8", env=env, cwd=work, timeout=20)
        assert replay.returncode == 0, replay.stderr
        records = [json.loads(line) for line in replay.stdout.splitlines()]
        replayed = next(v for v in records if v.get("id") == "replay")
        assert replayed["data"]["thread"] == thread_id and replayed["data"]["events"], replayed
        srv.shutdown()
        srv.server_close()
    print("rpc e2e passed (prompt, remote approval+ack, steer, events, history, sessions, models)")



def check_rpc_midtask_steering(binary):
    """Steering during inference and a running tool stays in one task."""
    import queue
    import threading

    requests = []
    gates = [threading.Event() for _ in range(6)]
    seen = []
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append(body["messages"])
            n = len(requests)
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()

            def chunk(delta, finish=None):
                self.wfile.write(b"data: " + json.dumps({"choices": [
                    {"index": 0, "delta": delta, "finish_reason": finish}]}).encode() + b"\n\n")
                self.wfile.flush()

            if n == 2:
                command = ("Start-Sleep -Milliseconds 1100; Write-Output tool-done"
                           if os.name == "nt" else "sleep 1; echo tool-done")
                calls = [
                    {"index": 0, "id": "running-call", "type": "function",
                     "function": {"name": "bash", "arguments": json.dumps({"command": command})}},
                    {"index": 1, "id": "stale-call", "type": "function",
                     "function": {"name": "write", "arguments": json.dumps(
                         {"path": "stale.txt", "content": "stale"})}},
                ]
                chunk({"tool_calls": calls})
                chunk({}, "tool_calls")
            else:
                chunk({"content": f"round {n}"})
                if n in (1, 3, 5, 6):
                    assert gates[n-1].wait(20), n
                chunk({}, "stop")
            self.wfile.write(b"data: [DONE]\n\n")
            self.wfile.flush()

        def log_message(self, *args):
            pass

    server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        with tempfile.TemporaryDirectory(prefix="yak-steering-ci-") as tmp:
            user, work = os.path.join(tmp, "user"), os.path.join(tmp, "work")
            os.makedirs(user)
            os.makedirs(work)
            with open(os.path.join(user, "config.json"), "w") as f:
                json.dump({"providers": {"mock": {"kind": "openai-compat",
                    "base_url": f"http://127.0.0.1:{server.server_port}/v1",
                    "api_key": "sk-x", "models": ["m"]}},
                    "models": {"default": "mock/m"}}, f)
            proc = subprocess.Popen([binary, "--rpc", "--approval", "allow"],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                text=True, encoding="utf-8", cwd=work,
                env={**os.environ, "YAK_USER_PATH": user})
            output = queue.Queue()

            def read():
                for line in proc.stdout:
                    output.put(json.loads(line))
                output.put(None)

            threading.Thread(target=read, daemon=True).start()

            def expect(predicate):
                deadline = time.monotonic() + 25
                while time.monotonic() < deadline:
                    try:
                        event = output.get(timeout=0.5)
                    except queue.Empty:
                        continue
                    assert event is not None, seen[-8:]
                    seen.append(event)
                    if predicate(event):
                        return event
                raise AssertionError(seen[-12:])

            def send(kind, ident, message=None, **fields):
                envelope = {"type": kind, "id": ident, **fields}
                if message is not None:
                    envelope["message"] = message
                proc.stdin.write(json.dumps(envelope) + "\n")
                proc.stdin.flush()
                return expect(lambda e: e.get("id") == ident)

            def request_started(n):
                deadline = time.monotonic() + 20
                while len(requests) < n and time.monotonic() < deadline:
                    time.sleep(0.02)
                assert len(requests) == n, len(requests)

            try:
                expect(lambda e: e.get("type") == "session")
                assert send("prompt", "p", "initial task")["success"]
                request_started(1)
                a = send("steer", "s1", "supplement-one", message_id="one")
                task = a["data"]["task_id"]
                assert a["data"]["target"] == "current_task", a
                assert send("steer", "s2", "supplement-two", task_id=task,
                            attachments=["data:image/png;base64,iVBORw0KGgo="])["success"]
                assert send("steer", "retry", "supplement-one", message_id="one")["success"]
                assert send("prompt", "p2", "supplement-three")["data"]["target"] == "current_task"
                assert send("follow_up", "f", "separate task")["data"]["target"] == "next_task"
                gates[0].set()
                expect(lambda e: e.get("type") == "tool_start")
                assert send("steer", "s3", "new direction: do not create stale.txt",
                            task_id=task)["success"]
                request_started(3)
                assert send("steer", "s4", "final supplement", task_id=task)["success"]
                gates[2].set()
                result = expect(lambda e: e.get("type") == "result")
                assert result["task_id"] == task and result["text"] == "round 4", result
                assert not os.path.exists(os.path.join(work, "stale.txt"))
                content = json.dumps(requests[1])
                assert content.count("supplement-one") == 1, content
                assert "data:image/png;base64,iVBORw0KGgo=" in content, content
                assert content.index("supplement-one") < content.index("supplement-two") < content.index("supplement-three")
                assert "tool-done" in json.dumps(requests[2]) and "new direction" in json.dumps(requests[2])
                assert "final supplement" in json.dumps(requests[3])
                assert all(e["task_id"] == task for e in seen if e.get("task_id"))
                request_started(5)
                assert not send("steer", "old", "stale steering", task_id=task)["success"]
                assert send("steer", "old-retry", "supplement-one", message_id="one",
                            task_id=task)["data"]["task_id"] == task
                gates[4].set()
                later = expect(lambda e: e.get("type") == "result")
                assert later["task_id"] != task, later
                assert "separate task" in json.dumps(requests[4])
                assert not send("steer", "idle", "unexpected task")["success"]
                assert len(requests) == 5
                assert send("prompt", "cancel-task", "cancel this task")["success"]
                request_started(6)
                assert send("steer", "cancel-supplement", "retain this supplement")["success"]
                assert send("interrupt", "cancel")["success"]
                gates[5].set()
                stopped = expect(lambda e: e.get("type") == "result")
                assert stopped["interrupted"], stopped
                assert any(e.get("type") == "steer_unprocessed" and
                           e["message"] == "retain this supplement" for e in seen), seen[-12:]
                assert len(requests) == 6
            finally:
                for gate in gates:
                    gate.set()
                proc.stdin.close()
                try:
                    proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
    finally:
        server.shutdown()
        server.server_close()
    print("rpc mid-task steering e2e passed (batch, deduplication, live tool, final response, task identity)")


if __name__ == "__main__":
    sys.exit(main())
