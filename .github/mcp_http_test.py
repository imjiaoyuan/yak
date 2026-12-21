"""Hermetic behavior suite for the MCP streamable-HTTP transport.

The bridge under test is `extensions/mcp_bridge.py`, copied into a
throwaway directory so its own `config.json` and `cache.json` never touch
installed state. The MCP server is a stdlib `ThreadingHTTPServer` on
127.0.0.1:0 inside this process: no external endpoint, no token, and every
request and reply is bounded by a deadline so a regression reports instead
of hanging CI.

The assertions describe the transport contract, not private helpers:
auth/env header expansion, protocol and session headers, DELETE teardown,
JSON and SSE framing, 404 session expiry (a failed `tools/call` is never
replayed; the next distinct call re-initializes), no retry on an auth
failure, a real wall-clock deadline for a trickling SSE body, and prompt
host interrupts that keep calls to another server independent.
"""

import json
import os
from pathlib import Path
import queue
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

BRIDGE = Path(__file__).resolve().parents[1] / "extensions" / "mcp_bridge.py"
SESSION_SEQ_LOCK = threading.Lock()


def wait_for(predicate, timeout=5.0, interval=0.02):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(interval)
    return predicate()


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass  # the suite owns the diagnostics; keep CI output quiet

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        try:
            body = json.loads(raw) if raw else {}
        except json.JSONDecodeError:
            body = {"__malformed__": raw.decode("utf-8", "replace")}
        fake = self.server.fake
        fake.record({
            "verb": "POST",
            "path": self.path,
            "port": self.client_address[1],
            "headers": {k.lower(): v for k, v in self.headers.items()},
            "body": body,
        })
        try:
            fake.handle_post(self, body)
        except (BrokenPipeError, ConnectionResetError):
            pass  # the bridge abandoned the call; its socket is gone

    def do_DELETE(self):
        self.server.fake.record({
            "verb": "DELETE",
            "path": self.path,
            "headers": {k.lower(): v for k, v in self.headers.items()},
        })
        self.send_response(204)
        self.send_header("Content-Length", "0")
        self.end_headers()


class FakeMcp:
    """One streamable-HTTP MCP server on an ephemeral loopback port.

    Every POST and DELETE is recorded with its headers and JSON body so a
    test can assert what actually crossed the wire. `handle_post` dispatches
    initialize/tools/list/tools/call and lets a test shape the reply:
    plain JSON, an SSE stream (optionally with a notification and
    multiline data), an HTTP error status, a trickle, or a delay.
    """

    def __init__(self):
        self.requests = []
        self.lock = threading.Lock()
        self.sessions = set()
        self.expired_sessions = set()
        self.session_seq = 0
        self.initialized = 0
        self.calls = []
        self.version = "2025-06-18"
        self.tools = [{
            "name": "echo",
            "description": "echo text",
            "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}},
        }]
        self.on_call = lambda call: {
            "content": [{"type": "text", "text": "echo: " + ((call.get("args") or {}).get("text") or "")}]
        }
        self.call_status = None       # force one HTTP status for tools/call
        self.call_delay = 0.0         # seconds before a tools/call reply
        self.expire_next_call = False  # 404 the next tools/call and expire its session
        self.sse = False              # reply tools/call as text/event-stream
        self.sse_notification = False  # prepend notifications/tools/list_changed
        self.multiline = False        # pretty-print the reply so data spans lines
        self.trickle = None           # seconds between SSE events that never finish
        self.drop_connection = False  # record tools/call, then close with no response
        self.truncate_json = False    # declare more Content-Length than is sent
        self.sse_eof_no_reply = False  # SSE headers + events, then EOF without our id
        self.blank_200 = False        # recorded tools/call answered with 200 + blank body
        self.fail_initialize_times = 0  # answer the next N initializes with 500
        self.hang_cancel = 0.0        # seconds to stall notifications/cancelled
        self.hang_initialized = 0.0   # seconds to stall notifications/initialized
        self.call_delays = []         # per-call delays, consumed in order
        self.responses = 0            # response headers actually written
        self.json_replies = 0         # 200 JSON bodies written
        self.hold_open = True         # ignore Connection: close, hold the socket open
        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
        self.httpd.daemon_threads = True
        self.httpd.fake = self
        self.port = self.httpd.server_address[1]
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    @property
    def url(self):
        return f"http://127.0.0.1:{self.port}/mcp"

    def record(self, item):
        with self.lock:
            self.requests.append(item)

    def snapshot(self):
        with self.lock:
            return list(self.requests)

    def requests_of(self, method):
        return [r for r in self.snapshot()
                if isinstance(r.get("body"), dict) and r["body"].get("method") == method]

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()

    # reply shaping

    def _status(self, h, code):
        self.responses += 1
        h.send_response(code)
        h.send_header("Content-Length", "0")
        h.end_headers()

    def _json(self, h, payload, session=None):
        data = json.dumps(payload, indent=2 if self.multiline else None).encode("utf-8")
        self.responses += 1
        self.json_replies += 1
        if self.hold_open:
            # ignore the request's Connection header and keep the socket
            # open after Content-Length, so the client never sees EOF and
            # must stop at the declared length
            h.close_connection = False
        h.send_response(200)
        h.send_header("Content-Type", "application/json")
        if session:
            h.send_header("Mcp-Session-Id", session)
        h.send_header("Content-Length", str(len(data)))
        h.end_headers()
        h.wfile.write(data)

    def _sse_start(self, h):
        self.responses += 1
        h.send_response(200)
        h.send_header("Content-Type", "text/event-stream")
        h.send_header("Cache-Control", "no-cache")
        h.send_header("Connection", "close")
        h.end_headers()

    def _event(self, h, payload):
        text = json.dumps(payload, indent=2 if self.multiline else None)
        for line in text.splitlines():
            h.wfile.write(("data: " + line + "\n").encode("utf-8"))
        h.wfile.write(b"\n")
        h.wfile.flush()

    def _blank_200(self, h):
        body = b" \n"  # a valid 200 with a whitespace-only body: no reply object
        self.responses += 1
        h.send_response(200)
        h.send_header("Content-Type", "application/json")
        h.send_header("Content-Length", str(len(body)))
        h.end_headers()
        h.wfile.write(body)
        h.wfile.flush()
        h.close_connection = True

    def _truncated_json(self, h, payload, session=None):
        data = json.dumps(payload).encode("utf-8")
        self.responses += 1
        h.send_response(200)
        h.send_header("Content-Type", "application/json")
        if session:
            h.send_header("Mcp-Session-Id", session)
        # declare the full body length but send only half, then close
        h.send_header("Content-Length", str(len(data)))
        h.end_headers()
        h.wfile.write(data[:max(1, len(data) // 2)])
        h.wfile.flush()
        h.close_connection = True

    def _sse_eof(self, h):
        self._sse_start(h)
        if self.sse_notification:
            self._event(h, {"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
        h.close_connection = True

    def _sse_reply(self, h, rid, result):
        self._sse_start(h)
        if self.sse_notification:
            self._event(h, {"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
        self._event(h, {"jsonrpc": "2.0", "id": rid, "result": result})
        h.close_connection = True

    def _trickle(self, h):
        self._sse_start(h)
        for n in range(40):
            try:
                self._event(h, {"jsonrpc": "2.0", "method": "notifications/progress",
                                "params": {"progressToken": "t", "progress": n}})
            except OSError:
                return
            time.sleep(self.trickle)
        h.close_connection = True

    def handle_post(self, h, body):
        method = body.get("method")
        rid = body.get("id")
        sid = h.headers.get("Mcp-Session-Id")
        if rid is None:
            # a JSON-RPC notification (notifications/initialized,
            # notifications/cancelled, ...): accepted, no body
            if method == "notifications/cancelled" and self.hang_cancel:
                time.sleep(self.hang_cancel)
            elif method == "notifications/initialized" and self.hang_initialized:
                time.sleep(self.hang_initialized)
            self._status(h, 202)
            return
        if method == "initialize":
            if self.fail_initialize_times > 0:
                self.fail_initialize_times -= 1
                self._status(h, 500)
                return
            self.initialized += 1
            with SESSION_SEQ_LOCK:
                self.session_seq += 1
                sid = f"s{self.session_seq}"
                self.sessions.add(sid)
            self._json(h, {"jsonrpc": "2.0", "id": rid, "result": {
                "protocolVersion": self.version,
                "capabilities": {},
                "serverInfo": {"name": "fake", "version": "1"},
            }}, session=sid)
            return
        if sid not in self.sessions or sid in self.expired_sessions:
            self._status(h, 404)
            return
        if method == "tools/list":
            self._json(h, {"jsonrpc": "2.0", "id": rid, "result": {"tools": self.tools}}, session=sid)
            return
        if method == "tools/call":
            params = body.get("params") or {}
            call = {"session": sid, "name": params.get("name"), "args": params.get("arguments")}
            with self.lock:
                self.calls.append(call)
            if self.drop_connection:
                # the call was recorded, then the transport vanished: no
                # status line, no headers, no body
                h.close_connection = True
                return
            if self.expire_next_call:
                self.expire_next_call = False
                with self.lock:
                    self.expired_sessions.add(sid)
                self._status(h, 404)
                return
            if self.call_status is not None:
                self._status(h, self.call_status)
                return
            with self.lock:
                delay = self.call_delays.pop(0) if self.call_delays else self.call_delay
            if delay:
                time.sleep(delay)
            if self.blank_200:
                self._blank_200(h)
                return
            if self.truncate_json:
                self._truncated_json(h, {"jsonrpc": "2.0", "id": rid,
                                         "result": self.on_call(call)}, session=sid)
                return
            if self.sse_eof_no_reply:
                self._sse_eof(h)
                return
            if self.trickle is not None:
                self._trickle(h)
                return
            result = self.on_call(call)
            if self.sse:
                self._sse_reply(h, rid, result)
            else:
                self._json(h, {"jsonrpc": "2.0", "id": rid, "result": result}, session=sid)
            return
        self._status(h, 404)


class Bridge:
    """The bridge extension as a child process, with bounded reads.

    stdout is drained on a thread into a queue so a hung call can never
    block the test thread: `request` raises `TimeoutError` at its deadline
    instead of hanging CI.
    """

    def __init__(self, root, env):
        self.proc = subprocess.Popen(
            [sys.executable, str(root / "mcp_bridge.py")],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            cwd=str(root), env=env, text=True, bufsize=1)
        self.frames = queue.Queue()
        self.seen = []
        self.stderr_lines = []
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self):
        for line in self.proc.stdout:
            line = line.strip()
            if line:
                self.frames.put(line)

    def _read_stderr(self):
        for line in self.proc.stderr:
            self.stderr_lines.append(line.rstrip("\n"))

    def send(self, frame):
        self.proc.stdin.write(json.dumps(frame) + "\n")
        self.proc.stdin.flush()

    def read(self, timeout):
        line = self.frames.get(timeout=timeout)
        frame = json.loads(line)
        self.seen.append(frame)
        return frame

    def request(self, frame, timeout=10.0):
        self.send(frame)
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"no reply for id {frame.get('id')!r}")
            try:
                reply = self.read(remaining)
            except queue.Empty:
                raise TimeoutError(f"no reply for id {frame.get('id')!r}") from None
            if reply.get("id") == frame.get("id"):
                return reply

    def stderr_text(self):
        return "\n".join(self.stderr_lines)

    def close(self, timeout=10.0):
        try:
            if self.proc.poll() is None:
                self.proc.stdin.write('{"type":"shutdown"}\n')
                self.proc.stdin.flush()
                self.proc.stdin.close()
        except (BrokenPipeError, OSError, ValueError):
            pass
        try:
            self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.kill()

    def kill(self):
        if self.proc.poll() is None:
            try:
                self.proc.kill()
            except OSError:
                pass
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass
        for stream in (self.proc.stdin, self.proc.stdout, self.proc.stderr):
            try:
                if stream is not None and not stream.closed:
                    stream.close()
            except (OSError, ValueError):
                pass


class McpHttpTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="yak-mcp-http-")
        self.root = Path(self.scratch.name)
        shutil.copyfile(BRIDGE, self.root / "mcp_bridge.py")
        self.addCleanup(self.scratch.cleanup)
        self.token = "local-test-token"
        self.env = dict(os.environ)
        self.env["YAK_USER_PATH"] = str(self.root / "user")
        self.env["MCP_TEST_TOKEN"] = self.token
        self.env.pop("MCP_TEST_UNSET", None)
        # keep loopback traffic off any proxy the host environment exports
        for key in ("http_proxy", "https_proxy", "all_proxy", "HTTP_PROXY",
                    "HTTPS_PROXY", "ALL_PROXY"):
            self.env.pop(key, None)
        self.env["no_proxy"] = self.env["NO_PROXY"] = "127.0.0.1,localhost"

    def make_server(self, **kw):
        server = FakeMcp()
        for key, value in kw.items():
            setattr(server, key, value)
        self.addCleanup(server.close)
        return server

    def http_entry(self, server, **kw):
        entry = {"type": "streamable-http", "url": server.url}
        entry.update(kw)
        return entry

    def mount(self, config):
        (self.root / "config.json").write_text(json.dumps(config), encoding="utf-8")
        bridge = Bridge(self.root, self.env)
        self.addCleanup(bridge.kill)
        self.addCleanup(bridge.close)
        try:
            init = bridge.request({"type": "initialize", "id": 1, "v": 1})
        except TimeoutError:
            self.fail("the bridge never answered initialize; stderr:\n"
                      + bridge.stderr_text()[-4000:])
        self.assertIn("result", init, init)
        return bridge, init

    def call(self, bridge, ids, name, args=None, timeout=10.0):
        return bridge.request({"type": "call_tool", "id": ids, "v": 1,
                               "name": name, "args": args or {}}, timeout=timeout)

    # header expansion ---------------------------------------------------

    def test_expands_env_tokens_and_static_headers_on_every_request(self):
        server = self.make_server()
        bridge, init = self.mount({"remote": self.http_entry(
            server,
            headers={"Authorization": "Bearer ${MCP_TEST_TOKEN}", "X-Relay": "fixed"})})
        self.assertEqual([t["name"] for t in init["result"]["tools"]], ["remote__echo"])

        reply = self.call(bridge, 2, "remote__echo", {"text": "hi"})
        self.assertEqual(reply["result"], "echo: hi")

        for request in server.snapshot():
            if request["verb"] != "POST":
                continue
            headers = request["headers"]
            self.assertEqual(headers.get("authorization"), f"Bearer {self.token}",
                             "the env token must expand, never ride empty")
            self.assertEqual(headers.get("x-relay"), "fixed")
            self.assertIn("application/json", headers.get("accept", ""))
            self.assertIn("text/event-stream", headers.get("accept", ""))
            self.assertTrue(headers.get("user-agent"), "requests must carry a user agent")

    def test_an_unset_env_header_fails_loudly_instead_of_sending_empty(self):
        server = self.make_server()
        bridge, init = self.mount({"remote": self.http_entry(
            server, headers={"Authorization": "Bearer ${MCP_TEST_UNSET}"})})
        self.assertEqual(init["result"]["tools"], [])
        self.assertEqual(server.snapshot(), [], "the server must not be contacted")
        self.assertTrue(wait_for(lambda: "MCP_TEST_UNSET" in bridge.stderr_text(), 5.0),
                        bridge.stderr_text())

    # protocol / session headers ----------------------------------------

    def test_carries_the_negotiated_protocol_version_and_session_id(self):
        server = self.make_server(version="2025-03-26")
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        self.call(bridge, 2, "remote__echo", {"text": "x"})

        init_headers = server.requests_of("initialize")[0]["headers"]
        # the session is born at initialize: no session id may ride there
        self.assertNotIn("mcp-session-id", init_headers)

        call_headers = server.requests_of("tools/call")[0]["headers"]
        self.assertEqual(call_headers.get("mcp-protocol-version"), "2025-03-26",
                         "the negotiated version must ride later requests")
        self.assertEqual(call_headers.get("mcp-session-id"), "s1",
                         "the issued session id must be echoed")

    # DELETE teardown ----------------------------------------------------

    def test_delete_ends_the_http_session_on_shutdown(self):
        server = self.make_server()
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        bridge.close(timeout=10.0)
        deletes = [r for r in server.snapshot() if r["verb"] == "DELETE"]
        self.assertEqual(len(deletes), 1, "one DELETE per ended session")
        self.assertEqual(deletes[0]["headers"].get("mcp-session-id"), "s1")

    def test_closing_two_live_servers_is_bounded(self):
        a = self.make_server()
        b = self.make_server()
        bridge, _ = self.mount({"a": self.http_entry(a), "b": self.http_entry(b)})
        self.call(bridge, 2, "a__echo", {"text": "x"})
        self.call(bridge, 3, "b__echo", {"text": "y"})
        started = time.monotonic()
        bridge.close(timeout=8.0)
        self.assertLess(time.monotonic() - started, 9.0,
                        "closing two live servers must stay bounded")
        self.assertEqual(len([r for r in a.snapshot() if r["verb"] == "DELETE"]), 1)
        self.assertEqual(len([r for r in b.snapshot() if r["verb"] == "DELETE"]), 1)

    # JSON and SSE framing ----------------------------------------------

    def test_parses_a_plain_json_reply(self):
        server = self.make_server()
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        reply = self.call(bridge, 2, "remote__echo", {"text": "json"})
        self.assertEqual(reply["result"], "echo: json")

    def test_a_large_http_tool_reply_is_bounded_with_a_spill_path(self):
        big = "H" * 200000
        server = self.make_server()
        server.on_call = lambda call: {
            "content": [{"type": "text", "text": big}]}
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        reply = self.call(bridge, 2, "remote__echo", {"text": "big"})
        result = reply["result"]
        self.assertLess(len(result), 50000)
        self.assertIn("[truncated remote/echo output:", result)
        path = result.split("full output saved at ", 1)[1].split("]", 1)[0]
        saved = Path(path)
        self.assertEqual(saved.parent, self.root / "user" / "tmp")
        self.assertEqual(saved.read_text(encoding="utf-8"), big)

    def test_a_held_open_content_length_reply_does_not_wait_for_eof(self):
        # the server ignores the request's Connection header and holds the
        # socket open after a Content-Length reply, so EOF never arrives. A
        # read helper that waits for EOF instead of stopping at the declared
        # length hangs here, which the short call deadline turns into a fail.
        server = self.make_server()
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        reply = self.call(bridge, 2, "remote__echo", {"text": "held"}, timeout=5.0)
        self.assertEqual(reply["result"], "echo: held")

    def test_parses_an_sse_reply_after_a_notification_with_multiline_data(self):
        server = self.make_server(sse=True, sse_notification=True, multiline=True)
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        reply = self.call(bridge, 2, "remote__echo", {"text": "sse"})
        self.assertEqual(reply["result"], "echo: sse",
                         "a notification must be skipped and multiline data joined")

    # 404 session expiration --------------------------------------------

    def test_a_404_does_not_replay_the_failed_call_and_the_next_call_reinitializes(self):
        server = self.make_server(expire_next_call=True)
        bridge, _ = self.mount({"remote": self.http_entry(server)})

        first = self.call(bridge, 2, "remote__echo", {"text": "first"}, timeout=10.0)
        self.assertNotIn("result", first, first)
        self.assertIn("may have executed", first.get("error", "").lower(),
                      "an uncertain tools/call failure must say the side effect may have run")
        self.assertEqual(len(server.requests_of("tools/call")), 1,
                         "the failed tools/call must not be replayed")
        self.assertEqual(len(server.requests_of("initialize")), 1,
                         "re-initialization belongs to the next call, not this failure")

        second = self.call(bridge, 3, "remote__echo", {"text": "second"}, timeout=10.0)
        self.assertEqual(second.get("result"), "echo: second")
        self.assertEqual(len(server.requests_of("initialize")), 2,
                         "the next distinct call must re-initialize the session")
        self.assertEqual(len(server.requests_of("tools/call")), 2)

    def test_a_failed_initialize_is_retried_by_the_next_distinct_call(self):
        # warm the listing, then fail the next handshake: the failed call
        # errors, and the next distinct call must run a fresh initialize
        # instead of trusting a half-open transport
        server = self.make_server()
        warm, _ = self.mount({"remote": self.http_entry(server)})
        warm.close()
        base = len(server.requests_of("initialize"))
        server.fail_initialize_times = 1
        bridge, init = self.mount({"remote": self.http_entry(server)})
        self.assertIn("remote__echo", [t["name"] for t in init["result"]["tools"]])
        self.assertEqual(len(server.requests_of("initialize")), base,
                         "a warm cache must mount without a handshake")

        first = self.call(bridge, 2, "remote__echo", {"text": "one"}, timeout=10.0)
        self.assertIn("error", first)
        self.assertEqual(len(server.requests_of("initialize")), base + 1)

        second = self.call(bridge, 3, "remote__echo", {"text": "two"}, timeout=10.0)
        self.assertEqual(second.get("result"), "echo: two",
                         "the next distinct call must initialize again")
        self.assertEqual(len(server.requests_of("initialize")), base + 2,
                         "a failed initialize must not leave a false-alive transport")

    def test_an_auth_failure_is_not_retried(self):
        server = self.make_server(call_status=401)
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        reply = self.call(bridge, 2, "remote__echo", {"text": "x"}, timeout=10.0)
        self.assertIn("error", reply)
        self.assertEqual(len(server.requests_of("tools/call")), 1,
                         "an auth failure is terminal; never retry it")
        self.assertEqual(len(server.requests_of("initialize")), 1,
                         "an auth failure is not a dead session to revive")

    def test_a_connection_drop_after_tools_call_is_not_replayed_and_says_uncertain(self):
        # the server records the call, then vanishes without a status line.
        # The tool may have run: never replay it, and say so instead of the
        # generic "returned an error" wording.
        server = self.make_server(drop_connection=True)
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        reply = self.call(bridge, 2, "remote__echo", {"text": "drop"}, timeout=8.0)
        self.assertIn("error", reply, reply)
        self.assertIn("may have executed", reply["error"].lower(),
                      "a connection drop leaves execution uncertain; the error must say so")
        self.assertEqual(len(server.requests_of("tools/call")), 1,
                         "the dropped tools/call must not be replayed")
        self.assertEqual(len(server.requests_of("initialize")), 1,
                         "this call must not revive the session")

    def test_a_truncated_json_reply_is_not_replayed_and_says_uncertain(self):
        # a Content-Length larger than the body, then EOF: the reply is
        # short, but the server may already have run the tool
        server = self.make_server(truncate_json=True)
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        reply = self.call(bridge, 2, "remote__echo", {"text": "cut"}, timeout=10.0)
        self.assertIn("error", reply, reply)
        self.assertIn("may have executed", reply["error"].lower(),
                      "a truncated tools/call leaves execution uncertain")
        self.assertEqual(len(server.requests_of("tools/call")), 1,
                         "a truncated tools/call must not be replayed")
        self.assertEqual(len(server.requests_of("initialize")), 1,
                         "a truncated reply is not a dead session to revive")

    def test_an_sse_stream_that_ends_without_a_reply_says_uncertain(self):
        # SSE headers and a notification, then EOF before our id: the tool
        # may have run, so never replay and never report a generic error
        server = self.make_server(sse_eof_no_reply=True, sse_notification=True)
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        reply = self.call(bridge, 2, "remote__echo", {"text": "eof"}, timeout=10.0)
        self.assertIn("error", reply, reply)
        self.assertIn("may have executed", reply["error"].lower(),
                      "an SSE stream without a reply leaves execution uncertain")
        self.assertEqual(len(server.requests_of("tools/call")), 1,
                         "an incomplete SSE tools/call must not be replayed")
        self.assertEqual(len(server.requests_of("initialize")), 1,
                         "an incomplete SSE reply is not a dead session to revive")

    def test_a_blank_200_reply_is_not_replayed_and_says_uncertain(self):
        # HTTP 200 with an empty/whitespace body after the tools/call was
        # recorded: the reply object is lost, so the tool may have run
        server = self.make_server(blank_200=True)
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        reply = self.call(bridge, 2, "remote__echo", {"text": "blank"}, timeout=10.0)
        self.assertIn("error", reply, reply)
        self.assertIn("may have executed", reply["error"].lower(),
                      "a lost 200 reply leaves execution uncertain")
        self.assertEqual(len(server.requests_of("tools/call")), 1,
                         "a blank 200 tools/call must not be replayed")
        self.assertEqual(len(server.requests_of("initialize")), 1,
                         "a blank 200 reply is not a dead session to revive")

    # wall-clock deadline -----------------------------------------------

    def test_a_trickling_sse_stream_hits_the_wall_clock_call_deadline(self):
        server = self.make_server(trickle=0.2)
        bridge, _ = self.mount({"remote": self.http_entry(server, call_timeout=1)})
        started = time.monotonic()
        try:
            reply = self.call(bridge, 2, "remote__echo", {"text": "x"}, timeout=5.0)
        except TimeoutError:
            self.fail("the bridge never returned from a trickling SSE call; "
                      "socket idle timeouts are not a wall-clock deadline")
        elapsed = time.monotonic() - started
        self.assertIn("error", reply)
        self.assertLess(elapsed, 4.0,
                        f"a call_timeout of 1s took {elapsed:.1f}s against a trickle")

    # interrupt + cross-server independence -----------------------------

    def test_interrupt_abandons_a_hung_call_and_another_server_still_answers(self):
        # the slow server records the POST and then sends no status line and
        # no headers at all (a plain delayed JSON reply, not an SSE body). An
        # interrupt must abort that wait and free a call to another server.
        slow = self.make_server(call_delay=60.0)
        fast = self.make_server()
        bridge, init = self.mount({
            "slow": self.http_entry(slow),
            "fast": self.http_entry(fast),
        })
        names = [t["name"] for t in init["result"]["tools"]]
        self.assertIn("slow__echo", names)
        self.assertIn("fast__echo", names)

        # start a call that will not finish on its own
        headers_before = slow.responses
        replies_before = slow.json_replies
        bridge.send({"type": "call_tool", "id": 2, "v": 1,
                     "name": "slow__echo", "args": {"text": "hang"}})
        self.assertTrue(wait_for(lambda: slow.requests_of("tools/call"), 5.0),
                        "the slow call never reached the server")
        slow_rid = slow.requests_of("tools/call")[0]["body"]["id"]
        self.assertEqual(slow.responses, headers_before,
                         "the hung call must not have sent any response headers yet")

        bridge.send({"type": "interrupt", "id": 5, "v": 1, "cancelled": 2})

        started = time.monotonic()
        try:
            reply = self.call(bridge, 3, "fast__echo", {"text": "fast"}, timeout=4.0)
        except TimeoutError:
            self.fail("a hung call to one server blocked the interrupt and the next call")
        self.assertEqual(reply.get("result"), "echo: fast")
        self.assertLess(time.monotonic() - started, 4.0)

        self.assertTrue(
            wait_for(lambda: any(
                r["body"].get("method") == "notifications/cancelled"
                and (r["body"].get("params") or {}).get("requestId") == slow_rid
                for r in slow.snapshot() if isinstance(r.get("body"), dict)), 3.0),
            "the aborted MCP request id must be cancelled on the server side")
        self.assertEqual(slow.json_replies, replies_before,
                         "the abandoned call must never be answered")
        self.assertFalse(any(frame.get("id") == 2 for frame in bridge.seen),
                         "the host already abandoned id 2; no reply may be sent for it")

        started = time.monotonic()
        bridge.close(timeout=5.0)
        self.assertLess(time.monotonic() - started, 6.0,
                        "cleanup after an abandoned call must stay bounded")

    def test_a_hung_cancellation_notification_does_not_block_the_same_server_followup(self):
        # the interrupt sends notifications/cancelled to the same server;
        # a server that stalls that notification must not stall the next
        # call on that server
        server = self.make_server(call_delays=[60.0], hang_cancel=10.0)
        bridge, _ = self.mount({"remote": self.http_entry(server)})
        bridge.send({"type": "call_tool", "id": 2, "v": 1,
                     "name": "remote__echo", "args": {"text": "hang"}})
        self.assertTrue(wait_for(lambda: server.requests_of("tools/call"), 5.0),
                        "the hung call never reached the server")
        bridge.send({"type": "interrupt", "id": 5, "v": 1, "cancelled": 2})

        started = time.monotonic()
        try:
            reply = self.call(bridge, 3, "remote__echo", {"text": "next"}, timeout=4.0)
        except TimeoutError:
            self.fail("a hung notifications/cancelled blocked the same-server follow-up")
        self.assertEqual(reply.get("result"), "echo: next")
        self.assertLess(time.monotonic() - started, 3.5)

    def test_interrupt_during_the_initialized_notification_cancels_promptly(self):
        # a warm mount starts on the first call; the handshake's
        # notifications/initialized stalls, and an interrupt must abort the
        # handshake instead of waiting out the notification deadline
        server = self.make_server()
        warm, _ = self.mount({"remote": self.http_entry(server)})
        warm.close()
        base = len(server.requests_of("notifications/initialized"))
        server.hang_initialized = 10.0
        bridge, init = self.mount({"remote": self.http_entry(server)})
        self.assertIn("remote__echo", [t["name"] for t in init["result"]["tools"]])

        bridge.send({"type": "call_tool", "id": 2, "v": 1,
                     "name": "remote__echo", "args": {"text": "handshake"}})
        self.assertTrue(
            wait_for(lambda: len(server.requests_of("notifications/initialized")) > base,
                     5.0),
            "the handshake never reached notifications/initialized")
        server.hang_initialized = 0.0
        bridge.send({"type": "interrupt", "id": 5, "v": 1, "cancelled": 2})

        started = time.monotonic()
        try:
            reply = self.call(bridge, 3, "remote__echo", {"text": "after"}, timeout=4.0)
        except TimeoutError:
            self.fail("an interrupt during notifications/initialized did not cancel promptly")
        self.assertEqual(reply.get("result"), "echo: after")
        self.assertLess(time.monotonic() - started, 3.5)



if __name__ == "__main__":
    unittest.main()
