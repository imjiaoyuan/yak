#!/usr/bin/env python3
"""Isolated host smoke for the protocol-4 RPC surface additions.

Usage: python .github/rpc_surfaces_e2e.py target/debug/yak

Every process runs in a temporary working directory with its own
YAK_USER_PATH, a local OpenAI-compatible SSE mock and one resident fixture
plugin. No real provider or user state is touched.
"""

import argparse
import http.server
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time

FIXTURE_EXT = r'''#!/usr/bin/env python3
import json
import sys
from pathlib import Path

EXTRA = False  # fixture reload toggle
INTERACTION_SEQ = 0


def send(frame):
    sys.stdout.write(json.dumps(frame, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def read_frame():
    line = sys.stdin.readline()
    if not line:
        return None
    try:
        return json.loads(line)
    except ValueError:
        return None


def interaction(method, params):
    global INTERACTION_SEQ
    INTERACTION_SEQ += 1
    request_id = "ui-%d" % INTERACTION_SEQ
    send({
        "id": request_id,
        "type": "interaction_request",
        "v": 1,
        "method": method,
        "params": params,
    })
    while True:
        frame = read_frame()
        if frame is None:
            return False, "extension stdin closed"
        if frame.get("type") == "interrupt":
            continue
        if frame.get("id") != request_id:
            continue
        if "error" in frame:
            return False, str(frame.get("error"))
        return True, frame.get("result")


def initialize_result():
    commands = [
        {"name": "rpc_probe", "description": "Return supplied text", "usage": "rpc_probe TEXT", "args_schema": {"type": "string"}},
        "rpc_task",
        "skill:rpc-skill",
        "rpc_thinking",
        "rpc_ask_confirm",
        "rpc_ask_select",
        "rpc_ask_input",
        "rpc_ask_invalid",
        "rpc_slow",
    ]
    if EXTRA:
        commands.append("rpc_extra")
    skills = [
        {
            "name": "rpc-skill",
            "description": "fixture skill",
            "model_invocation": True,
            "path": "/fixture/SKILL.md",
            "scope": "project",
            "source": "fixture",
        },
        {
            "name": "hidden-skill",
            "description": "hidden fixture skill",
            "model_invocation": False,
        },
    ]
    if EXTRA:
        skills.append({
            "name": "rpc-extra-skill",
            "description": "reloaded fixture skill",
            "model_invocation": True,
        })
    return {
        "tools": [],
        "commands": commands,
        "events": ["tool_call"],
        "gate": True,
        "skills": skills,
    }


def gate(params):
    args = params.get("args") or {}
    command = str(args.get("command") or "")
    if "approval-token" in command:
        return {
            "decision": "ask",
            "reason": "fixture gate asks",
            "pattern": "approval-token",
        }
    return {"decision": "allow"}


def handle_command(req):
    name = req.get("name")
    args = str(req.get("args") or "")
    if name == "rpc_probe":
        return "probe:" + args
    if name == "rpc_slow":
        Path("rpc_slow.started").write_text("started", encoding="utf-8")
        while True:
            frame = read_frame()
            if frame is None or frame.get("type") == "interrupt":
                return {"__error__": "slow command interrupted"}
    if name in ("rpc_task", "skill:rpc-skill"):
        return {
            "task": "TASK_PROMPT " + args,
            "system": "TASK_LOCAL_SYSTEM_MARKER " + args,
        }
    if name == "rpc_thinking":
        return {"action": "thinking", "level": "low"}
    if name == "rpc_extra":
        return "extra-ok"
    if name == "rpc_ask_confirm":
        ok, value = interaction("confirm", {
            "title": "Fixture confirm",
            "message": "Continue " + args,
        })
    elif name == "rpc_ask_select":
        ok, value = interaction("select", {
            "title": "Fixture select",
            "message": "Pick one",
            "options": ["alpha", "beta"],
        })
    elif name == "rpc_ask_input":
        ok, value = interaction("input", {
            "title": "Fixture input",
            "message": "Type value",
            "default": "d",
        })
    elif name == "rpc_ask_invalid":
        ok, value = interaction("confirm", {})
    else:
        return {"__error__": "unknown fixture command %r" % name}
    if not ok:
        return {"__error__": value}
    return "%s:%s" % (
        "confirm" if name == "rpc_ask_confirm" else
        "select" if name == "rpc_ask_select" else
        "input" if name == "rpc_ask_input" else "confirm",
        json.dumps(value, ensure_ascii=False),
    )


def main():
    for stream in (sys.stdin, sys.stdout):
        stream.reconfigure(encoding="utf-8")
    while True:
        line = sys.stdin.readline()
        if not line:
            break
        line = line.strip()
        if not line:
            continue
        try:
            req = json.loads(line)
        except ValueError:
            continue
        kind = req.get("type")
        if kind == "shutdown":
            break
        if kind == "initialize":
            send({"id": req.get("id"), "result": initialize_result()})
        elif kind == "run_command":
            result = handle_command(req)
            if isinstance(result, dict) and "__error__" in result:
                send({"id": req.get("id"), "error": result["__error__"]})
            else:
                send({"id": req.get("id"), "result": result})
        elif kind == "event" and req.get("name") == "tool_call":
            send({"id": req.get("id"), "result": gate(req.get("params") or {})})
        elif req.get("id") is not None:
            send({"id": req.get("id"), "result": None})


if __name__ == "__main__":
    main()
'''

FIXTURE_RELOAD_MARKER = "EXTRA = False  # fixture reload toggle"
FIXTURE_RELOADED_MARKER = "EXTRA = True  # fixture reload toggle"


def write_fixture(user_dir, reloaded=False):
    plugin = Path(user_dir) / "extensions" / "rpc_fixture" / "main.py"
    plugin.parent.mkdir(parents=True, exist_ok=True)
    body = FIXTURE_EXT
    if reloaded:
        assert FIXTURE_RELOAD_MARKER in body
        body = body.replace(FIXTURE_RELOAD_MARKER, FIXTURE_RELOADED_MARKER, 1)
    plugin.write_text(body, encoding="utf-8")
    return plugin


class MockServer:
    """OpenAI-compatible SSE mock with deterministic prompts and one held
    turn for checking immediate active get_state."""

    def __init__(self):
        self.state = {
            "lock": threading.Lock(),
            "requests": [],
            "hold_seen": threading.Event(),
            "hold_release": threading.Event(),
        }
        mock = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                raw = self.rfile.read(length) if length else b"{}"
                body = json.loads(raw)
                with mock.state["lock"]:
                    mock.state["requests"].append(body)
                messages = body.get("messages", [])
                latest_user = max(
                    (i for i, m in enumerate(messages) if m.get("role") == "user"),
                    default=-1,
                )
                has_tool_result = any(m.get("role") == "tool" for m in messages[latest_user + 1:])
                user_text = content_text(messages[latest_user].get("content")) if latest_user >= 0 else ""
                if "HOLD_MODEL" in user_text:
                    mock.state["hold_seen"].set()
                    mock.state["hold_release"].wait(12)
                    self.send_text("held-done")
                elif "APPROVAL_FLOW" in user_text:
                    if has_tool_result:
                        self.send_text("approval-done")
                    else:
                        self.send_tool_call(
                            "call_approval",
                            "bash",
                            {"command": "echo approval-token"},
                        )
                elif "TASK_PROMPT " in user_text:
                    self.send_text("task-local-done")
                elif "plain after task" in user_text:
                    self.send_text("plain-done")
                else:
                    self.send_text("mock-ok")

            def sse(self, chunks):
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.end_headers()
                for chunk in chunks:
                    self.wfile.write(
                        b"data: " + json.dumps(chunk, ensure_ascii=False).encode("utf-8") + b"\n\n"
                    )
                self.wfile.write(b"data: [DONE]\n\n")
                self.wfile.flush()

            def send_text(self, text):
                self.sse([
                    {"choices": [{"index": 0, "delta": {"content": text}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ])

            def send_tool_call(self, call_id, name, arguments):
                self.sse([
                    {"choices": [{"index": 0, "delta": {"tool_calls": [{
                        "index": 0,
                        "id": call_id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": json.dumps(arguments),
                        },
                    }]}}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]},
                ])

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    @property
    def port(self):
        return self.server.server_port

    def count(self):
        with self.state["lock"]:
            return len(self.state["requests"])

    def request(self, index):
        with self.state["lock"]:
            return self.state["requests"][index]

    def wait_requests(self, count, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.count() >= count:
                return
            time.sleep(0.02)
        raise AssertionError(
            "mock model did not receive request %d within %ss (got %d)"
            % (count, timeout, self.count())
        )

    def close(self):
        self.state["hold_release"].set()
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=3)


def content_text(content):
    if isinstance(content, str):
        return content
    if isinstance(content, list):
        parts = []
        for item in content:
            if isinstance(item, str):
                parts.append(item)
            elif isinstance(item, dict) and isinstance(item.get("text"), str):
                parts.append(item["text"])
        return "\n".join(parts)
    return ""


def system_text(body):
    parts = []
    if isinstance(body.get("system"), str):
        parts.append(body["system"])
    for message in body.get("messages", []):
        if message.get("role") == "system":
            parts.append(content_text(message.get("content")))
    return "\n".join(parts)


class Rpc:
    def __init__(self, binary, cwd, user_dir):
        env = dict(os.environ, YAK_USER_PATH=str(user_dir))
        for key in (
            "YAK_MODEL",
            "YAK_SESSION_ID",
            "YAK_SUBAGENT_DEPTH",
            "YAK_TEAM_BOARD",
            "YAK_TEAM_NAME",
            "YAK_TEAM_ROLE",
        ):
            env.pop(key, None)
        self.proc = subprocess.Popen(
            [binary, "--rpc"],
            cwd=str(cwd),
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
        self.records = []
        self.stderr = []
        self.closed = False
        self.cond = threading.Condition()
        self.reader = threading.Thread(target=self._read_stdout, daemon=True)
        self.err_reader = threading.Thread(target=self._read_stderr, daemon=True)
        self.reader.start()
        self.err_reader.start()

    def _read_stdout(self):
        for line in self.proc.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                record = json.loads(line)
            except json.JSONDecodeError:
                record = {"type": "_raw", "line": line}
            with self.cond:
                self.records.append(record)
                self.cond.notify_all()
        with self.cond:
            self.closed = True
            self.cond.notify_all()

    def _read_stderr(self):
        for line in self.proc.stderr:
            line = line.rstrip("\n")
            if len(self.stderr) >= 60:
                self.stderr.pop(0)
            self.stderr.append(line)

    def mark(self):
        with self.cond:
            return len(self.records)

    def send(self, frame):
        self.proc.stdin.write(json.dumps(frame, ensure_ascii=False) + "\n")
        self.proc.stdin.flush()

    def wait(self, predicate, what, timeout=20, start=0):
        deadline = time.monotonic() + timeout
        cursor = start
        with self.cond:
            while True:
                while cursor < len(self.records):
                    record = self.records[cursor]
                    cursor += 1
                    if predicate(record):
                        return record
                if self.closed:
                    raise AssertionError(
                        "rpc exited while waiting for %s; recent=%s; stderr=%s"
                        % (what, json.dumps(self.records[-8:], ensure_ascii=False)[:1200],
                           "\n".join(self.stderr[-15:]))
                    )
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise AssertionError(
                        "timeout waiting for %s; recent=%s; stderr=%s"
                        % (what, json.dumps(self.records[-8:], ensure_ascii=False)[:1200],
                           "\n".join(self.stderr[-15:]))
                    )
                self.cond.wait(remaining)

    def wait_response(self, request_id, timeout=20, start=0):
        record = self.wait(
            lambda r: r.get("id") == request_id and r.get("type") == "response",
            "response %s" % request_id,
            timeout=timeout,
            start=start,
        )
        return record

    def request(self, frame, timeout=20, start=None):
        if start is None:
            start = self.mark()
        self.send(frame)
        return self.wait(
            lambda r: r.get("id") == frame.get("id") and r.get("type") == "response",
            "response %s" % frame.get("id"),
            timeout=timeout,
            start=start,
        )

    def close(self):
        try:
            if self.proc.stdin and not self.proc.stdin.closed:
                self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=5)
        self.reader.join(timeout=3)
        self.err_reader.join(timeout=2)
        for stream in (self.proc.stdout, self.proc.stderr):
            try:
                if stream:
                    stream.close()
            except OSError:
                pass


def success_data(response):
    assert response.get("success") is True, response
    assert "data" in response, response
    return response["data"]


def text_of(data):
    if isinstance(data, str):
        return data
    if isinstance(data, dict):
        for key in ("text", "result", "output", "content", "message"):
            value = data.get(key)
            if isinstance(value, str):
                return value
    raise AssertionError("no text reply in run_command data: %r" % (data,))


def look_up(rows, name):
    for row in rows:
        if isinstance(row, dict) and row.get("name") == name:
            return row
    raise AssertionError("missing %r in %r" % (name, rows))


def configure_initialize(rpc, methods):
    response = rpc.request({
        "id": "initialize",
        "type": "initialize",
        "interaction_methods": methods,
    })
    assert response.get("success") is True, response
    return response


def run_interaction_command(rpc, command, args, method):
    start = rpc.mark()
    rpc.send({
        "id": command,
        "type": "run_command",
        "name": "rpc_ask_" + method,
        "args": args,
    })
    event = rpc.wait(
        lambda r: r.get("type") == "interaction_request" and r.get("method") == method,
        "%s interaction event" % method,
        timeout=15,
        start=start,
    )
    request_id = event.get("request")
    assert isinstance(request_id, str) and request_id, event
    assert isinstance(event.get("params"), dict), event
    return start, request_id


def answer_interaction(rpc, request_id, value=None, cancelled=False):
    frame = {
        "id": "interaction-response-" + request_id,
        "type": "interaction_response",
        "request": request_id,
    }
    if value is not None:
        frame["value"] = value
    if cancelled:
        frame["cancelled"] = True
    ack_start = rpc.mark()
    rpc.send(frame)
    ack = rpc.wait_response(frame["id"], timeout=15, start=ack_start)
    assert ack.get("success") is True, ack
    return ack


def check(binary):
    mock = MockServer()
    try:
        with tempfile.TemporaryDirectory(prefix="yak-rpc-surfaces-") as temp:
            root = Path(temp)
            user = root / "user"
            work = root / "work"
            user.mkdir()
            work.mkdir()
            plugin = write_fixture(user)
            (user / "config.json").write_text(json.dumps({
                "providers": {
                    "mock": {
                        "kind": "openai-compat",
                        "base_url": "http://127.0.0.1:%d/v1" % mock.port,
                        "api_key": "not-a-secret",
                        "models": ["m"],
                    }
                },
                "models": {"default": "mock/m"},
            }), encoding="utf-8")

            rpc = Rpc(binary, work, user)
            try:
                session = rpc.wait(
                    lambda r: r.get("type") == "session",
                    "opening session event",
                    timeout=20,
                )
                assert session.get("protocol") == 4, session
                configure_initialize(rpc, ["confirm", "select", "input"])

                capabilities = success_data(rpc.request(
                    {"id": "caps", "type": "get_capabilities"}))
                for command in ("get_commands", "get_skills", "get_plugins", "get_schema", "run_command", "reload"):
                    assert command in capabilities.get("commands", []), capabilities
                for event_name in (
                    "resources_changed",
                    "interaction_request",
                    "interaction_closed",
                ):
                    assert event_name in capabilities.get("events", []), capabilities

                commands = success_data(rpc.request(
                    {"id": "commands", "type": "get_commands"}))
                rows = commands.get("commands")
                assert isinstance(rows, list), commands
                for name in (
                    "rpc_probe",
                    "rpc_task",
                    "rpc_thinking",
                    "rpc_ask_confirm",
                    "rpc_ask_select",
                    "rpc_ask_input",
                ):
                    row = look_up(rows, name)
                    assert row.get("owner") == "rpc_fixture", row
                probe = look_up(rows, "rpc_probe")
                assert probe["owner"] == "rpc_fixture"
                assert probe["description"] == "Return supplied text", probe
                assert probe["args_schema"] == {"type": "string"}, probe
                assert probe["requires_idle"] is True, probe
                inventory = success_data(rpc.request({"id": "plugins", "type": "get_plugins"}))
                assert look_up(inventory["plugins"], "rpc_fixture")["state"] == "ready", inventory
                schema = success_data(rpc.request({"id": "schema", "type": "get_schema"}))
                assert schema["x-yak-protocol"] == capabilities["protocol"], schema
                assert set(schema["$defs"]["request"]["properties"]["type"]["enum"]) - {"quit"} == set(capabilities["commands"])

                skills = success_data(rpc.request(
                    {"id": "skills", "type": "get_skills"}))
                skill_rows = skills.get("skills")
                assert isinstance(skill_rows, list), skills
                skill = look_up(skill_rows, "rpc-skill")
                assert skill.get("description") == "fixture skill", skill
                assert skill.get("model_invocation") is True, skill
                assert skill["owner"] == "rpc_fixture" and skill["path"] == "/fixture/SKILL.md", skill
                assert skill["scope"] == "project" and skill["source"] == "fixture", skill
                hidden = look_up(skill_rows, "hidden-skill")
                assert hidden.get("description") == "hidden fixture skill", hidden
                assert hidden.get("model_invocation") is False, hidden

                # Text command reply: args pass through and the text comes back.
                text_reply = rpc.request({
                    "id": "run-text",
                    "type": "run_command",
                    "name": "rpc_probe",
                    "args": "hello world",
                })
                text_data = success_data(text_reply)
                assert text_reply.get("command") == "run_command", text_reply
                assert text_of(text_data) == "probe:hello world", text_data

                # Task command reply: the task runs on the mock, carrying the
                # task-local system text only for that task.
                requests_before = mock.count()
                task_start = rpc.mark()
                task_reply = rpc.request({
                    "id": "run-task",
                    "type": "run_command",
                    "name": "rpc_task",
                    "args": "alpha",
                }, start=task_start)
                success_data(task_reply)
                mock.wait_requests(requests_before + 1)
                task_result = rpc.wait(
                    lambda r: r.get("type") == "result" and "task-local-done" in str(r.get("text", "")),
                    "task-local result event",
                    timeout=20,
                    start=task_start,
                )
                assert task_result.get("task_id"), task_result
                task_request = mock.request(requests_before)
                task_system = system_text(task_request)
                assert "TASK_LOCAL_SYSTEM_MARKER alpha" in task_system, task_system
                assert "TASK_PROMPT alpha" in json.dumps(task_request.get("messages", [])), task_request
                thread_id = task_result["thread"]
                stored_head = json.loads((user / "threads" / (thread_id + ".jsonl")).read_text(encoding="utf-8").splitlines()[0])
                assert "TASK_LOCAL_SYSTEM_MARKER" not in (stored_head.get("system") or ""), stored_head
                assert any(pair[0] == "task_system" and "TASK_LOCAL_SYSTEM_MARKER alpha" in pair[1]
                           for pair in stored_head.get("options", [])), stored_head

                plain_before = mock.count()
                plain_start = rpc.mark()
                plain_reply = rpc.request({
                    "id": "plain-prompt",
                    "type": "prompt",
                    "message": "plain after task",
                }, start=plain_start)
                assert plain_reply.get("success") is True, plain_reply
                rpc.wait(
                    lambda r: r.get("type") == "result" and "plain-done" in str(r.get("text", "")),
                    "plain result event",
                    timeout=20,
                    start=plain_start,
                )
                mock.wait_requests(plain_before + 1)
                plain_system = system_text(mock.request(plain_before))
                assert "TASK_LOCAL_SYSTEM_MARKER" not in plain_system, plain_system

                skill_start = rpc.mark()
                skill_reply = rpc.request({
                    "id": "run-skill", "type": "run_command",
                    "name": "skill:rpc-skill", "args": "explicit-skill",
                })
                assert success_data(skill_reply)["kind"] == "task", skill_reply
                rpc.wait(lambda r: r.get("type") == "result" and r.get("text") == "task-local-done",
                         "explicit skill result", start=skill_start)

                # Action command reply: update thinking state, no model call.
                requests_before = mock.count()
                action_reply = rpc.request({
                    "id": "run-thinking",
                    "type": "run_command",
                    "name": "rpc_thinking",
                    "args": "",
                })
                success_data(action_reply)
                state = success_data(rpc.request(
                    {"id": "state-thinking", "type": "get_state"}))
                assert state.get("thinking") == "low", state
                assert state.get("running") is False, state
                assert state.get("pending_approval") is None, state
                assert mock.count() == requests_before, "action command called the model"

                # Reload: rewrite the fixture, reload extensions, observe the
                # resources_changed event and the fresh discovery surfaces.
                assert "rpc_extra" not in {
                    row["name"] for row in success_data(rpc.request(
                        {"id": "commands-before-reload", "type": "get_commands"}))["commands"]
                }
                plugin.write_text(
                    FIXTURE_EXT.replace(
                        FIXTURE_RELOAD_MARKER, FIXTURE_RELOADED_MARKER, 1),
                    encoding="utf-8",
                )
                reload_start = rpc.mark()
                reload_reply = rpc.request(
                    {"id": "reload", "type": "reload"}, start=reload_start)
                assert reload_reply.get("success") is True, reload_reply
                changed = rpc.wait(
                    lambda r: r.get("type") == "resources_changed",
                    "resources_changed event",
                    timeout=20,
                    start=reload_start,
                )
                assert changed.get("seq"), changed
                commands_after = success_data(rpc.request(
                    {"id": "commands-after-reload", "type": "get_commands"}))
                extra = look_up(commands_after.get("commands", []), "rpc_extra")
                assert extra.get("owner") == "rpc_fixture", extra
                skills_after = success_data(rpc.request(
                    {"id": "skills-after-reload", "type": "get_skills"}))
                extra_skill = look_up(skills_after.get("skills", []), "rpc-extra-skill")
                assert extra_skill.get("model_invocation") is True, extra_skill
                extra_reply = rpc.request({
                    "id": "run-extra",
                    "type": "run_command",
                    "name": "rpc_extra",
                    "args": "",
                })
                assert text_of(success_data(extra_reply)) == "extra-ok"

                # Interaction roundtrip: confirm, select and input, each while
                # an idle run_command is blocked waiting for the answer.
                start, request_id = run_interaction_command(
                    rpc, "ask-confirm", "go", "confirm")
                event = next(
                    row for row in rpc.records[start:]
                    if row.get("type") == "interaction_request"
                    and row.get("request") == request_id
                )
                assert event.get("method") == "confirm", event
                assert event.get("owner") == "rpc_fixture", event
                assert event.get("params", {}).get("message") == "Continue go", event
                pending_ui = success_data(rpc.request({"id": "state-ui", "type": "get_state"}, timeout=3))
                assert pending_ui["busy"] is True and pending_ui["running"] is False, pending_ui
                assert pending_ui["pending_interactions"][0]["request"] == request_id, pending_ui
                reconfigure = rpc.request({"id": "reconfigure-pending", "type": "initialize", "interaction_methods": []})
                assert reconfigure["success"] is False and "pending" in reconfigure["error"], reconfigure
                answer_interaction(rpc, request_id, value=True)
                confirm_reply = rpc.wait_response("ask-confirm", timeout=15, start=start)
                assert text_of(success_data(confirm_reply)) == "confirm:true", confirm_reply
                closed = rpc.wait(lambda row: row.get("type") == "interaction_closed" and row.get("request") == request_id,
                                  "confirmed interaction closed", start=start)
                assert closed["status"] == "answered" and closed["owner"] == "rpc_fixture", closed
                assert "value" not in closed and "params" not in closed, closed

                start, request_id = run_interaction_command(
                    rpc, "ask-select", "", "select")
                event = next(
                    row for row in rpc.records[start:]
                    if row.get("type") == "interaction_request"
                    and row.get("request") == request_id
                )
                assert event.get("params", {}).get("options") == ["alpha", "beta"], event
                invalid_answer = rpc.request({"id": "bad-choice", "type": "interaction_response", "request": request_id, "value": "not-offered"})
                assert invalid_answer["success"] is False and invalid_answer["error_code"] == "invalid_argument", invalid_answer
                assert not any(row.get("type") == "interaction_closed" and row.get("request") == request_id for row in rpc.records[start:])
                answer_interaction(rpc, request_id, value="beta")
                select_reply = rpc.wait_response("ask-select", timeout=15, start=start)
                assert text_of(success_data(select_reply)) == 'select:"beta"', select_reply

                start, request_id = run_interaction_command(
                    rpc, "ask-input", "", "input")
                answer_interaction(rpc, request_id, value="typed value")
                input_reply = rpc.wait_response("ask-input", timeout=15, start=start)
                assert text_of(success_data(input_reply)) == 'input:"typed value"', input_reply

                start, request_id = run_interaction_command(
                    rpc, "ask-cancelled", "", "input")
                answer_interaction(rpc, request_id, cancelled=True)
                cancelled_reply = rpc.wait_response("ask-cancelled", timeout=15, start=start)
                assert cancelled_reply.get("success") is False, cancelled_reply
                assert "cancel" in str(cancelled_reply.get("error", "")).lower(), cancelled_reply
                closed = rpc.wait(lambda row: row.get("type") == "interaction_closed" and row.get("request") == request_id,
                                  "cancelled interaction closed", start=start)
                assert closed["status"] == "cancelled", closed

                # Malformed plugin interaction params fail loudly before emit.
                invalid_start = rpc.mark()
                invalid_reply = rpc.request({
                    "id": "ask-invalid",
                    "type": "run_command",
                    "name": "rpc_ask_invalid",
                    "args": "",
                }, start=invalid_start)
                assert invalid_reply.get("success") is False, invalid_reply
                assert "non-empty" in str(invalid_reply.get("error", "")), invalid_reply
                assert not any(
                    row.get("type") == "interaction_request"
                    for row in rpc.records[invalid_start:]
                ), "invalid interaction must not emit an RPC event"

                # Active get_state answers immediately while the mock model
                # holds the request, with running/task_id/pending_approval.
                mock.state["hold_seen"].clear()
                mock.state["hold_release"].clear()
                hold_start = rpc.mark()
                hold_prompt = rpc.request({
                    "id": "hold-prompt",
                    "type": "prompt",
                    "message": "HOLD_MODEL for state sampling",
                }, start=hold_start)
                assert hold_prompt.get("success") is True, hold_prompt
                assert mock.state["hold_seen"].wait(10), "mock never received held request"
                state_start = rpc.mark()
                t0 = time.monotonic()
                try:
                    held_state_reply = rpc.request({
                        "id": "state-held",
                        "type": "get_state",
                    }, timeout=5, start=state_start)
                    # All disk-backed queries complete while model generation remains held.
                    for query_type in ("get_messages", "get_events", "get_session", "get_tree", "get_last_assistant_text", "list_sessions", "list_models", "get_plugins"):
                        response = rpc.request({"id": "live-" + query_type, "type": query_type}, timeout=5)
                        success_data(response)
                        assert not mock.state["hold_release"].is_set()
                    for query_type, payload in (("reload", {}), ("run_command", {"name": "rpc_probe"})):
                        response = rpc.request({"id": "busy-" + query_type, "type": query_type, **payload}, timeout=5)
                        assert response["success"] is False and response["error_code"] == "busy" and response["retryable"] is True, response
                finally:
                    mock.state["hold_release"].set()
                elapsed = time.monotonic() - t0
                assert elapsed < 5, "active get_state waited on the held model: %.2fs" % elapsed
                held_state = success_data(held_state_reply)
                assert held_state.get("running") is True, held_state
                task_id = held_state.get("task_id")
                assert isinstance(task_id, str) and task_id, held_state
                assert held_state.get("pending_approval") is None, held_state
                assert held_state.get("process_id"), held_state
                held_result = rpc.wait(
                    lambda r: r.get("type") == "result" and "held-done" in str(r.get("text", "")),
                    "held result event",
                    timeout=20,
                    start=hold_start,
                )
                assert held_result.get("task_id") == task_id, held_result

                # Pending approval is sampled in get_state while the gate ask
                # is live, then released through approval_response.
                approval_start = rpc.mark()
                approval_prompt = rpc.request({
                    "id": "approval-prompt",
                    "type": "prompt",
                    "message": "APPROVAL_FLOW run the gated tool",
                }, start=approval_start)
                assert approval_prompt.get("success") is True, approval_prompt
                ask = rpc.wait(
                    lambda r: r.get("type") == "approval_request",
                    "approval_request event",
                    timeout=20,
                    start=approval_start,
                )
                assert ask.get("tool") == "bash", ask
                assert "approval-token" in str(ask.get("preview", "")), ask
                assert ask.get("id"), ask
                pending_state_start = rpc.mark()
                pending_state_reply = rpc.request({
                    "id": "state-pending",
                    "type": "get_state",
                }, timeout=5, start=pending_state_start)
                pending_state = success_data(pending_state_reply)
                assert pending_state.get("running") is True, pending_state
                assert pending_state.get("task_id") == ask.get("task_id"), (pending_state, ask)
                assert pending_state.get("thread") == ask.get("thread"), (pending_state, ask)
                live_history = success_data(rpc.request({"id": "pending-history", "type": "get_messages"}, timeout=5))
                assert live_history["thread"] == pending_state["thread"], (live_history, pending_state)
                assert any(message.get("role") == "user" for message in live_history["messages"]), live_history
                pending = pending_state.get("pending_approval")
                assert isinstance(pending, dict), pending_state
                assert pending.get("id") == ask.get("id"), (pending, ask)
                assert pending.get("tool") == "bash", pending
                approval_answer_start = rpc.mark()
                rpc.send({
                    "id": "approval-answer",
                    "type": "approval_response",
                    "request": ask["id"],
                    "answer": "allow",
                })
                answer_reply = rpc.wait_response(
                    "approval-answer", timeout=15, start=approval_answer_start)
                assert answer_reply.get("success") is True, answer_reply
                assert answer_reply.get("data", {}).get("disposition") == "delivered", answer_reply
                approval_result = rpc.wait(
                    lambda r: r.get("type") == "result" and "approval-done" in str(r.get("text", "")),
                    "approval result event",
                    timeout=20,
                    start=approval_start,
                )
                assert approval_result.get("task_id") == ask.get("task_id"), approval_result
                tool_seen = False
                deadline = time.monotonic() + 10
                while time.monotonic() < deadline:
                    for index in range(mock.count()):
                        body = mock.request(index)
                        if "approval-token" in json.dumps(body.get("messages", [])) and any(
                            m.get("role") == "tool" and "approval-token" in content_text(m.get("content"))
                            for m in body.get("messages", [])
                        ):
                            tool_seen = True
                            break
                    if tool_seen:
                        break
                    time.sleep(0.02)
                assert tool_seen, "approved tool result never reached the model"

                # A command without an interaction must still be observable and cancellable.
                slow_start = rpc.mark()
                rpc.send({"id": "slow-command", "type": "run_command", "name": "rpc_slow"})
                deadline = time.monotonic() + 5
                while not (work / "rpc_slow.started").exists():
                    assert time.monotonic() < deadline, "slow command never started"
                    time.sleep(0.01)
                slow_state = success_data(rpc.request({"id": "slow-state", "type": "get_state"}, timeout=3))
                assert slow_state["busy"] is True and slow_state["operation"] == "run_command", slow_state
                abort = rpc.request({"id": "slow-abort", "type": "abort"}, timeout=3)
                assert abort["command"] == "abort" and abort["success"] is True, abort
                slow_result = rpc.wait_response("slow-command", timeout=5, start=slow_start)
                assert slow_result["success"] is False, slow_result
            finally:
                rpc.close()

            # A fresh RPC process resumes the base prompt, not the first task's system addition.
            resumed = Rpc(binary, work, user)
            try:
                resumed.wait(lambda r: r.get("type") == "session", "resume session startup")
                success_data(resumed.request({"id": "resume-thread", "type": "switch_session", "thread": thread_id}))
                resume_before = mock.count()
                resume_start = resumed.mark()
                success_data(resumed.request({"id": "resume-prompt", "type": "prompt", "message": "plain after task"}))
                resumed.wait(lambda r: r.get("type") == "result", "resumed task result", start=resume_start)
                assert "TASK_LOCAL_SYSTEM_MARKER" not in system_text(mock.request(resume_before))
                for operation, payload in (("name", {"name": "renamed"}), ("fork", {}),
                                           ("switch_session", {"thread": thread_id}), ("new_session", {})):
                    start = resumed.mark()
                    success_data(resumed.request({"id": "notice-" + operation, "type": operation, **payload}))
                    changed = resumed.wait(lambda row: row.get("type") == "resources_changed" and row.get("reason") == operation,
                                           operation + " invalidation", start=start)
                    assert changed["revision"] > 0, changed
                empty = success_data(resumed.request({"id": "after-new", "type": "get_events"}))
                assert empty["thread"] is None and empty["events"] == [], empty
            finally:
                resumed.close()

            # Unsupported interactions: invalid initialize method, no announced
            # methods, and a method not in the announced subset all fail loudly
            # without emitting an RPC interaction event.
            unsupported = Rpc(binary, work, user)
            try:
                unsupported.wait(
                    lambda r: r.get("type") == "session", "second session event", timeout=20)
                bad_init = unsupported.request({
                    "id": "bad-init",
                    "type": "initialize",
                    "interaction_methods": ["confirm", "bogus"],
                })
                assert bad_init.get("success") is False, bad_init
                assert "unsupported" in str(bad_init.get("error", "")), bad_init
                assert "bogus" in str(bad_init.get("error", "")), bad_init

                no_methods_start = unsupported.mark()
                no_methods = unsupported.request({
                    "id": "ask-no-methods",
                    "type": "run_command",
                    "name": "rpc_ask_select",
                    "args": "",
                }, start=no_methods_start)
                assert no_methods.get("success") is False, no_methods
                assert "unsupported" in str(no_methods.get("error", "")), no_methods
                assert not any(
                    row.get("type") == "interaction_request"
                    for row in unsupported.records[no_methods_start:]
                ), "unsupported interaction must not emit an RPC event"

                configure_initialize(unsupported, ["input"])
                subset_start = unsupported.mark()
                subset = unsupported.request({
                    "id": "ask-subset",
                    "type": "run_command",
                    "name": "rpc_ask_confirm",
                    "args": "",
                }, start=subset_start)
                assert subset.get("success") is False, subset
                error = str(subset.get("error", ""))
                assert "unsupported" in error and "confirm" in error, subset
                assert not any(
                    row.get("type") == "interaction_request"
                    for row in unsupported.records[subset_start:]
                ), "unannounced method must not emit an RPC event"

                still_alive = unsupported.request({
                    "id": "probe-after-unsupported",
                    "type": "run_command",
                    "name": "rpc_probe",
                    "args": "still",
                })
                assert text_of(success_data(still_alive)) == "probe:still"

                # EOF is a disconnect, not detach: pending plugin UI fails closed.
                eof_start, eof_request = run_interaction_command(unsupported, "ask-eof", "", "input")
                unsupported.proc.stdin.close()
                eof_reply = unsupported.wait_response("ask-eof", timeout=5, start=eof_start)
                assert eof_reply["success"] is False, eof_reply
                unsupported.wait(lambda row: row.get("type") == "interaction_closed" and row.get("request") == eof_request,
                                 "EOF interaction closed", timeout=5, start=eof_start)
                assert unsupported.proc.wait(timeout=5) == 0
            finally:
                unsupported.close()
    finally:
        mock.close()
    print(
        "rpc surfaces e2e passed (commands/skills, text/task/action run_command, "
        "task-local system restore, reload/resources_changed, interactions "
        "roundtrip/cancel/unsupported, immediate and pending get_state)"
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=lambda value: str(Path(value).resolve()))
    check(parser.parse_args().binary)
