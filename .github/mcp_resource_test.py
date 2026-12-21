import base64
import json
import os
from pathlib import Path
import queue
import runpy
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest

BRIDGE = Path(__file__).resolve().parents[1] / "extensions" / "mcp_bridge.py"


class BridgeSession:
    """A bridge process whose replies are matched by id, not read in send
    order. The host protocol allows concurrent calls and interrupts, so a
    test that sends more than one frame cannot assume the next stdout line
    answers the latest request."""

    def __init__(self, case, script, env=None):
        self.case = case
        self.proc = subprocess.Popen(
            [sys.executable, str(script)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, bufsize=1, env=env)
        self.frames = queue.Queue()
        self.stderr = []
        self.others = []
        self.reader = threading.Thread(target=self._read_stdout, daemon=True)
        self.err_reader = threading.Thread(target=self._read_stderr, daemon=True)
        self.reader.start()
        self.err_reader.start()

    def _read_stdout(self):
        for line in self.proc.stdout:
            try:
                self.frames.put(json.loads(line))
            except json.JSONDecodeError:
                self.frames.put({"__line__": line.rstrip()})
        self.frames.put(None)

    def _read_stderr(self):
        for line in self.proc.stderr:
            self.stderr.append(line.rstrip())

    def send(self, frame):
        self.proc.stdin.write(json.dumps(frame) + "\n")
        self.proc.stdin.flush()

    def recv(self, timeout=10):
        try:
            frame = self.frames.get(timeout=timeout)
        except queue.Empty:
            self.case.fail("no bridge reply within %ss\nbridge stderr:\n%s"
                           % (timeout, self.stderr_text()))
        self.case.assertIsNotNone(
            frame, "bridge closed stdout before the expected reply\nstderr:\n"
            + self.stderr_text())
        return frame

    def recv_id(self, wanted, timeout=10):
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                self.case.fail("no reply with id %r within %ss\nseen: %s\nstderr:\n%s"
                               % (wanted, timeout, self.others, self.stderr_text()))
            frame = self.recv(remaining)
            if frame.get("id") == wanted:
                return frame
            self.others.append(frame)

    def stderr_text(self):
        return "\n".join(self.stderr[-80:])

    def close(self, timeout=10):
        if self.proc.poll() is None:
            try:
                self.proc.stdin.write('{"type": "shutdown"}\n')
                self.proc.stdin.flush()
            except (OSError, ValueError):
                pass
        for stream in (self.proc.stdin,):
            try:
                stream.close()
            except (OSError, ValueError):
                pass
        try:
            self.proc.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait(timeout=5)
        self.reader.join(timeout=5)
        self.err_reader.join(timeout=5)
        for stream in (self.proc.stdout, self.proc.stderr):
            try:
                stream.close()
            except (OSError, ValueError):
                pass


def fake_server(caps, pages, reads):
    return (
        "import json, sys\n"
        "caps = json.loads(%r)\n"
        "pages = json.loads(%r)\n"
        "reads = json.loads(%r)\n"
        "for line in sys.stdin:\n"
        "    msg = json.loads(line)\n"
        "    method = msg.get('method')\n"
        "    if 'id' not in msg:\n"
        "        continue\n"
        "    if method == 'initialize':\n"
        "        result = {'protocolVersion': '2025-06-18', 'capabilities': caps,\n"
        "                  'serverInfo': {'name': 'fake', 'version': '1'}}\n"
        "    elif method in pages:\n"
        "        cursor = (msg.get('params') or {}).get('cursor')\n"
        "        result = pages[method]['first' if cursor is None else 'next']\n"
        "    elif method == 'tools/list':\n"
        "        result = {'tools': []}\n"
        "    elif method == 'resources/read':\n"
        "        key = (msg.get('params') or {}).get('uri')\n"
        "        if key not in reads:\n"
        "            sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],\n"
        "                'error': {'code': -32002, 'message': 'Resource not found'}}) + '\\n')\n"
        "            sys.stdout.flush()\n"
        "            continue\n"
        "        result = {'contents': reads[key]}\n"
        "    else:\n"
        "        continue\n"
        "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'], 'result': result}) + '\\n')\n"
        "    sys.stdout.flush()\n"
    ) % (json.dumps(caps), json.dumps(pages), json.dumps(reads))


class McpResourceTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="yak-mcp-res-")
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        shutil.copyfile(BRIDGE, self.root / "mcp_bridge.py")

    def bridge(self, server):
        path = self.root / "fake_mcp.py"
        path.write_text(server, encoding="utf-8")
        (self.root / "config.json").write_text(json.dumps({"fake": {"command": sys.executable, "args": [str(path)]}}), encoding="utf-8")

    def session(self, env=None):
        session = BridgeSession(self, self.root / "mcp_bridge.py", env=env)
        self.addCleanup(session.close)
        return session

    def write_config(self, servers):
        (self.root / "config.json").write_text(json.dumps(servers), encoding="utf-8")

    def write_server(self, name, source):
        path = self.root / name
        path.write_text(source, encoding="utf-8")
        return path

    def wait_until(self, predicate, timeout=10, what="condition"):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if predicate():
                return
            time.sleep(0.02)
        self.fail("timed out waiting for %s" % what)

    def log_frames(self, path):
        if not path.exists():
            return []
        frames = []
        for line in path.read_text(encoding="utf-8").splitlines():
            try:
                frames.append(json.loads(line))
            except json.JSONDecodeError:
                pass
        return frames

    def cache(self):
        return json.loads((self.root / "cache.json").read_text(encoding="utf-8"))

    def plugin_cache(self):
        return json.loads((self.root / "mcp_bridge" / "cache.json").read_text(encoding="utf-8"))

    def drive(self, frames):
        proc = subprocess.Popen([sys.executable, str(self.root / "mcp_bridge.py")],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True)
        self.bridge_stderr = ""
        replies = []
        try:
            for frame in frames:
                proc.stdin.write(json.dumps(frame) + "\n")
                proc.stdin.flush()
                replies.append(json.loads(proc.stdout.readline()))
            proc.stdin.write('{"type": "shutdown"}\n')
            proc.stdin.flush()
            proc.stdin.close()
            proc.wait(timeout=20)
        finally:
            for stream in (proc.stdin, proc.stdout):
                if stream is not None and not stream.closed:
                    stream.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            if proc.stderr is not None and not proc.stderr.closed:
                self.bridge_stderr = proc.stderr.read()
                proc.stderr.close()
        return replies

    def test_the_plugin_home_holds_config_and_cache(self):
        # the documented layout: a single-file install keeps its data in a
        # `mcp_bridge/` directory beside the script, not loose in the shared
        # extensions home
        owned = self.root / "mcp_bridge"
        owned.mkdir()
        path = self.write_server("fake_mcp.py", fake_server(
            {}, {"tools/list": {"first": {"tools": [
                {"name": "probe", "inputSchema": {"type": "object", "properties": {}}}]}}}, {}))
        (owned / "config.json").write_text(
            json.dumps({"fake": {"command": sys.executable, "args": [str(path)]}}),
            encoding="utf-8")
        replies = self.drive([{"type": "initialize", "id": 1, "v": 1}])
        self.assertEqual([t["name"] for t in replies[0]["result"]["tools"]], ["fake__probe"])
        self.assertIn("fake", self.plugin_cache())
        self.assertFalse((self.root / "cache.json").exists(),
                         "the plugin home layout must not also write a root cache")
        self.assertNotIn("legacy", "\n".join(self.bridge_stderr.splitlines()[:5]))

    def test_a_legacy_config_beside_the_script_is_still_read_and_named(self):
        # a pre-layout install keeps working, and the log names the old spot
        # so the file can be moved into the plugin home
        self.bridge(fake_server({}, {"tools/list": {"first": {"tools": [
            {"name": "probe", "inputSchema": {"type": "object", "properties": {}}}]}}}, {}))
        replies = self.drive([{"type": "initialize", "id": 1, "v": 1}])
        self.assertEqual([t["name"] for t in replies[0]["result"]["tools"]], ["fake__probe"])
        self.assertTrue((self.root / "cache.json").exists())
        self.assertIn("legacy location", self.bridge_stderr)

    def test_resources_mount_only_when_the_handshake_declares_them(self):
        self.bridge(fake_server({}, {"tools/list": {"first": {"tools": []}}}, {}))
        init = self.drive([{"type": "initialize", "id": 1, "v": 1}])[0]
        self.assertEqual([t["name"] for t in init["result"]["tools"]], [])

    def test_listing_follows_pagination_and_shows_templates(self):
        pages = {
            "resources/list": {"first": {"resources": [{"uri": "file:///a", "name": "A"}], "nextCursor": "c2"},
                               "next": {"resources": [{"uri": "file:///b", "name": "B"}]}},
            "resources/templates/list": {"first": {"resourceTemplates": [{"uriTemplate": "file:///{path}", "name": "any file"}]}},
        }
        self.bridge(fake_server({"resources": {}}, pages, {}))
        replies = self.drive([{"type": "initialize", "id": 1, "v": 1},
                              {"type": "call_tool", "id": 2, "v": 1, "name": "fake__resources", "args": {}}])
        self.assertEqual(sorted(t["name"] for t in replies[0]["result"]["tools"]),
                         ["fake__resource", "fake__resources"])
        text = replies[1]["result"]
        for expected in ("file:///a", "file:///b", "file:///{path} — template: any file"):
            self.assertIn(expected, text)

    def test_read_renders_text_and_summarizes_a_blob(self):
        reads = {"file:///a": [{"uri": "file:///a", "mimeType": "text/plain", "text": "hello 图"}],
                 "file:///bin": [{"uri": "file:///bin", "mimeType": "application/octet-stream", "blob": "AAAA"}]}
        self.bridge(fake_server({"resources": {}}, {"tools/list": {"first": {"tools": []}}}, reads))
        replies = self.drive([{"type": "initialize", "id": 1, "v": 1},
                              {"type": "call_tool", "id": 2, "v": 1, "name": "fake__resource", "args": {"uri": "file:///a"}},
                              {"type": "call_tool", "id": 3, "v": 1, "name": "fake__resource", "args": {"uri": "file:///bin"}},
                              {"type": "call_tool", "id": 4, "v": 1, "name": "fake__resource", "args": {"uri": "file:///nope"}},
                              {"type": "call_tool", "id": 5, "v": 1, "name": "fake__resource", "args": {}}])
        self.assertEqual(replies[1]["result"], "[uri file:///a] [type text/plain]\nhello 图")
        self.assertIn("[blob 4 base64 chars omitted]", replies[2]["result"])
        self.assertNotIn("AAAA", replies[2]["result"])
        self.assertIn("error", replies[3])
        self.assertIn("error", replies[4])

    def test_oversized_resource_is_cut_with_the_cut_marked(self):
        reads = {"file:///big": [{"uri": "file:///big", "text": "x" * 60000}]}
        self.bridge(fake_server({"resources": {}}, {"tools/list": {"first": {"tools": []}}}, reads))
        reply = self.drive([{"type": "initialize", "id": 1, "v": 1},
                            {"type": "call_tool", "id": 2, "v": 1, "name": "fake__resource", "args": {"uri": "file:///big"}}])[1]
        self.assertIn("[resource truncated to fit the context window]", reply["result"])
        self.assertLess(len(reply["result"]), 50000)

    def test_warm_cache_mounts_the_same_resource_tools_without_a_handshake(self):
        pages = {"resources/list": {"first": {"resources": []}}}
        self.bridge(fake_server({"resources": {}}, pages, {}))
        cold = self.drive([{"type": "initialize", "id": 1, "v": 1}])[0]
        self.assertTrue((self.root / "cache.json").exists())
        entry = json.loads((self.root / "cache.json").read_text(encoding="utf-8"))["fake"]
        self.assertIs(entry["resources"], True)
        (self.root / "fake_mcp.py").unlink()
        warm = self.drive([{"type": "initialize", "id": 1, "v": 1}])[0]
        self.assertEqual(sorted(t["name"] for t in warm["result"]["tools"]),
                         sorted(t["name"] for t in cold["result"]["tools"]))

    def test_a_cold_deferred_server_defers_even_the_handshake(self):
        # mounting a deferred server with no cache spawns nothing: the two
        # schemas ride alone, and the first search does the handshake and
        # fills the cache
        self.bridge(fake_server({}, {"tools/list": {"first": {"tools": [
            {"name": "probe", "inputSchema": {"type": "object", "properties": {}}}]}}}, {}))
        config = json.loads((self.root / "config.json").read_text(encoding="utf-8"))
        config["lazy"] = {"command": sys.executable, "args": [str(self.root / "fake_mcp.py")], "defer": True}
        (self.root / "config.json").write_text(json.dumps(config), encoding="utf-8")
        init = self.drive([{"type": "initialize", "id": 1, "v": 1}])[0]
        # the resource tools mount prospectively on a cold deferred server:
        # the capability is not known until the first handshake fills the
        # cache, and the tools decide at call time
        self.assertEqual([t["name"] for t in init["result"]["tools"]],
                         ["fake__probe", "lazy__resources", "lazy__resource",
                          "lazy__search", "lazy__call"])
        cache = json.loads((self.root / "cache.json").read_text(encoding="utf-8"))
        self.assertNotIn("lazy", cache)  # mounted without a handshake
        search = self.drive([
            {"type": "initialize", "id": 2, "v": 1},
            {"type": "call_tool", "id": 3, "v": 1, "name": "lazy__search", "args": {}}])[1]
        self.assertIn("probe", search["result"])
        cache = json.loads((self.root / "cache.json").read_text(encoding="utf-8"))
        self.assertEqual([tool["name"] for tool in cache["lazy"]["tools"]], ["probe"])

    def test_a_vanished_command_is_dropped_and_its_cache_purged(self):
        # config rot: the warm listing used to mount over a vanished binary,
        # burning its tokens every round until a call failed; the precheck
        # drops the server at mount time and purges its cache entry
        self.bridge(fake_server({}, {"tools/list": {"first": {"tools": [
            {"name": "probe", "inputSchema": {"type": "object", "properties": {}}}]}}}, {}))
        cold = self.drive([{"type": "initialize", "id": 1, "v": 1}])[0]
        self.assertEqual([t["name"] for t in cold["result"]["tools"]], ["fake__probe"])
        config = json.loads((self.root / "config.json").read_text(encoding="utf-8"))
        config["dead"] = {"command": "/nonexistent/mcp-binary-xyz", "args": []}
        (self.root / "config.json").write_text(json.dumps(config), encoding="utf-8")
        cache = json.loads((self.root / "cache.json").read_text(encoding="utf-8"))
        cache["dead"] = {"key": "stale", "tools": [{"name": "ghost", "inputSchema": {"type": "object"}}], "resources": False}
        (self.root / "cache.json").write_text(json.dumps(cache), encoding="utf-8")
        warm = self.drive([{"type": "initialize", "id": 1, "v": 1}])[0]
        names = [t["name"] for t in warm["result"]["tools"]]
        self.assertNotIn("dead__ghost", names)
        self.assertIn("fake__probe", names)
        cache = json.loads((self.root / "cache.json").read_text(encoding="utf-8"))
        self.assertNotIn("dead", cache)

    def tool_server(self, tools=None, call_reply=None, protocol="2025-06-18"):
        """A stdio fake answering initialize/tools/list/tools/call, the
        given listing and reply shaped by the test."""
        return (
            "import json, sys\n"
            f"tools = json.loads({json.dumps(json.dumps(tools or []))})\n"
            f"call_reply = json.loads({json.dumps(json.dumps(call_reply or {}))})\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': %r, 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'fake', 'version': '1'}}\n"
            "        result['protocolVersion'] = %r\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': tools}\n"
            "    elif method == 'tools/call':\n"
            "        result = call_reply\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],"
            " 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
        ) % (protocol, protocol)

    def deferred_recording_server(self, tools, calls_path):
        return (
            "import json, sys\n"
            f"tools = json.loads({json.dumps(json.dumps(tools or []))})\n"
            f"calls = {str(calls_path)!r}\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'lazy', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': tools}\n"
            "    elif method == 'tools/call':\n"
            "        params = msg.get('params') or {}\n"
            "        with open(calls, 'a', encoding='utf-8') as f:\n"
            "            f.write(json.dumps(params) + '\\n')\n"
            "        result = {'content': [{'type': 'text', 'text':\n"
            "                  'ran ' + str(params.get('name'))}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],\n"
            "                                 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
        )

    def test_a_schema_without_type_keeps_its_parameters(self):
        # a JSON Schema may omit "type": the old type check replaced it
        # with a no-argument schema and the model lost every parameter
        self.bridge(self.tool_server([
            {"name": "search", "description": "d",
             "inputSchema": {"properties": {"q": {"type": "string"}}, "required": ["q"]}}],
            {"content": [{"type": "text", "text": "ok"}]}))
        replies = self.drive([{"type": "initialize", "id": 1, "v": 1}])
        tool = replies[0]["result"]["tools"][0]
        self.assertEqual(tool["parameters"]["required"], ["q"])

    def test_a_crash_after_a_side_effect_is_not_replayed(self):
        # a tools/call is not idempotent: once the request has reached the
        # server, a dead child cannot tell whether the side effect happened.
        # The old retry ran the call again (and again), duplicating writes;
        # this call must fail explicitly and the NEXT distinct call recover.
        spawns = self.root / "spawns.log"
        effects = self.root / "effects.log"
        path = self.root / "fake_mcp.py"
        path.write_text(
            "import json, os, sys, time\n"
            # windows: the previous child's handle can linger a moment after
            # its exit, so an append open may lose a PermissionError race —
            # retry briefly instead of dying before the handshake
            "for _ in range(20):\n"
            "    try:\n"
            f"        open({str(spawns)!r}, 'a').write('spawn\\n')\n"
            "        break\n"
            "    except PermissionError:\n"
            "        time.sleep(0.05)\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'fake', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [\n"
            "            {'name': 'side', 'inputSchema': {'type': 'object', 'properties': {}}},\n"
            "            {'name': 'ping', 'inputSchema': {'type': 'object', 'properties': {}}}]}\n"
            "    elif method == 'tools/call' and msg['params']['name'] == 'side':\n"
            f"        open({str(effects)!r}, 'a').write('side\\n')\n"
            "        sys.stdout.flush()\n"
            "        os._exit(0)\n"     # crash after the effect, before any reply
            "    elif method == 'tools/call':\n"
            "        result = {'content': [{'type': 'text', 'text': 'pong'}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],"
            " 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n", encoding="utf-8")
        (self.root / "config.json").write_text(json.dumps(
            {"fake": {"command": sys.executable, "args": [str(path)]}}), encoding="utf-8")
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        self.assertEqual(session.recv_id(1)["result"]["tools"][0]["name"], "fake__side")
        session.send({"type": "call_tool", "id": 2, "v": 1,
                      "name": "fake__side", "args": {}})
        crashed = session.recv_id(2, timeout=15)
        self.assertIn("error", crashed, crashed)
        error = crashed["error"].lower()
        self.assertTrue(
            any(word in error for word in
                ("uncertain", "may have", "possibly", "might have",
                 "already ran", "not replayed", "not retried")),
            "the failure must say the side effect may have happened: %r" % error)
        self.wait_until(effects.exists, what="the side effect to be written")
        self.assertEqual(effects.read_text(encoding="utf-8").split(), ["side"])
        self.assertEqual(spawns.read_text(encoding="utf-8").count("spawn"), 1,
                         "a failed tools/call must not spawn a replay child")
        # the next distinct call is safe to run: a fresh child starts and
        # answers, while the crashed call's effect stays written exactly once
        session.send({"type": "call_tool", "id": 3, "v": 1,
                      "name": "fake__ping", "args": {}})
        recovered = session.recv_id(3, timeout=15)
        self.assertEqual(recovered.get("result"), "pong", recovered)
        self.assertEqual(effects.read_text(encoding="utf-8").split(), ["side"])
        self.assertEqual(spawns.read_text(encoding="utf-8").count("spawn"), 2)

    def test_tools_changed_notification_refreshes_the_cache(self):
        fresh = [{"name": "ping", "inputSchema": {"type": "object", "properties": {}}},
                 {"name": "new_tool", "inputSchema": {"type": "object", "properties": {}}}]
        path = self.root / "fake_mcp.py"
        path.write_text(
            "import json, sys\n"
            f"fresh = json.loads({json.dumps(json.dumps(fresh))})\n"
            "called = False\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'fake', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': fresh if called else fresh[:1]}\n"
            "    elif method == 'tools/call':\n"
            "        called = True\n"
            "        sys.stdout.write(json.dumps({'jsonrpc': '2.0',"
            " 'method': 'notifications/tools/list_changed'}) + '\\n')\n"
            "        result = {'content': [{'type': 'text', 'text': 'pong'}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],"
            " 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
            "", encoding="utf-8")
        (self.root / "config.json").write_text(json.dumps(
            {"fake": {"command": sys.executable, "args": [str(path)]}}), encoding="utf-8")
        self.drive([{"type": "initialize", "id": 1, "v": 1},
                    {"type": "call_tool", "id": 2, "v": 1, "name": "fake__ping", "args": {}}])
        cache = json.loads((self.root / "cache.json").read_text(encoding="utf-8"))
        self.assertEqual([t["name"] for t in cache["fake"]["tools"]],
                         ["ping", "new_tool"])

    def test_an_is_error_result_passes_its_content_through(self):
        # the spec keeps isError content as the tool output the model sees
        self.bridge(self.tool_server(
            [{"name": "ping", "inputSchema": {"type": "object", "properties": {}}}],
            {"content": [{"type": "text", "text": "boom: bad input"}], "isError": True}))
        reply = self.drive([{"type": "initialize", "id": 1, "v": 1},
                            {"type": "call_tool", "id": 2, "v": 1,
                             "name": "fake__ping", "args": {}}])[1]
        self.assertEqual(reply["result"], "boom: bad input")

    def test_structured_content_rides_after_the_content_blocks(self):
        self.bridge(self.tool_server(
            [{"name": "ping", "inputSchema": {"type": "object", "properties": {}}}],
            {"content": [{"type": "text", "text": "t"}],
             "structuredContent": {"k": 1}}))
        reply = self.drive([{"type": "initialize", "id": 1, "v": 1},
                            {"type": "call_tool", "id": 2, "v": 1,
                             "name": "fake__ping", "args": {}}])[1]
        self.assertIn("[structuredContent]", reply["result"])
        self.assertIn('"k": 1', reply["result"])

    def test_deferred_search_returns_whole_schemas_summary_and_exact_identity(self):
        calls = self.root / "calls.log"
        tools = [
            {"name": "alpha", "description": "mentions echo in prose",
             "inputSchema": {"type": "object", "properties": {
                 "payload": {"type": "string", "description": "x" * 2000}},
                 "required": ["payload"]}},
            {"name": "echo", "description": "exact echo tool",
             "inputSchema": {"type": "object", "properties": {
                 "text": {"type": "string"}}, "required": ["text"]}},
        ]
        path = self.write_server(
            "lazy_mcp.py", self.deferred_recording_server(tools, calls))
        self.write_config({"lazy": {
            "command": sys.executable, "args": [str(path)], "defer": True}})
        replies = self.drive([
            {"type": "initialize", "id": 1, "v": 1},
            {"type": "call_tool", "id": 2, "v": 1, "name": "lazy__search",
             "args": {"query": "echo"}},
            {"type": "call_tool", "id": 3, "v": 1, "name": "lazy__search",
             "args": {"query": "echo", "detail": "summary"}},
            {"type": "call_tool", "id": 4, "v": 1, "name": "lazy__search",
             "args": {"query": "lazy/alpha"}},
            {"type": "call_tool", "id": 5, "v": 1, "name": "lazy__search",
             "args": {"detail": "brief"}},
            {"type": "call_tool", "id": 6, "v": 1, "name": "lazy__search",
             "args": {"offset": -1}},
        ])
        full = replies[1]["result"]
        self.assertIn("lazy/echo  [exec]", full)
        self.assertIn("lazy/alpha  [exec]", full)
        self.assertLess(full.index("lazy/echo"), full.index("lazy/alpha"))
        self.assertIn("parameters:", full)
        self.assertIn('"description":"' + "x" * 2000 + '"', full)
        summary = replies[2]["result"]
        self.assertIn("lazy/echo", summary)
        self.assertNotIn("parameters:", summary)
        self.assertNotIn("x" * 100, summary)
        exact = replies[3]["result"]
        self.assertIn("lazy/alpha", exact)
        self.assertIn("parameters:", exact)
        self.assertNotIn("lazy/echo", exact)
        self.assertIn("detail", replies[4]["error"])
        self.assertIn("offset", replies[5]["error"])
        self.assertFalse(calls.exists(), "search must not call the server")

    def test_deferred_search_pages_bounded_schemas_and_rejects_oversized_ones(self):
        def tool(name, width):
            return {"name": name, "description": name, "inputSchema": {
                "type": "object", "properties": {
                    "big": {"type": "string", "description": "x" * width}}}}
        tools = [tool("one", 20000), tool("two", 20000),
                 tool("three", 20000), tool("huge", 40000)]
        path = self.write_server(
            "lazy_mcp.py",
            self.deferred_recording_server(tools, self.root / "calls.log"))
        self.write_config({"lazy": {
            "command": sys.executable, "args": [str(path)], "defer": True}})
        replies = self.drive([
            {"type": "initialize", "id": 1, "v": 1},
            {"type": "call_tool", "id": 2, "v": 1, "name": "lazy__search",
             "args": {}},
            {"type": "call_tool", "id": 3, "v": 1, "name": "lazy__search",
             "args": {"offset": 1}},
            {"type": "call_tool", "id": 4, "v": 1, "name": "lazy__search",
             "args": {"offset": 2}},
            {"type": "call_tool", "id": 5, "v": 1, "name": "lazy__search",
             "args": {"query": "huge"}},
            {"type": "call_tool", "id": 6, "v": 1, "name": "lazy__search",
             "args": {"offset": 9}},
            {"type": "call_tool", "id": 7, "v": 1, "name": "lazy__search",
             "args": {"limit": 10 ** 400}},
            {"type": "call_tool", "id": 8, "v": 1, "name": "lazy__search",
             "args": {"offset": 10 ** 400}},
        ])
        first = replies[1]["result"]
        self.assertIn("lazy/one", first)
        self.assertNotIn("lazy/two", first)
        self.assertIn("matches 1-1 of 4; next_offset: 1", first)
        self.assertIn("x" * 20000, first)
        second = replies[2]["result"]
        self.assertIn("lazy/two", second)
        self.assertNotIn("lazy/one", second)
        self.assertIn("next_offset: 2", second)
        third = replies[3]["result"]
        self.assertIn("lazy/three", third)
        self.assertIn("next_offset: 3", third)
        self.assertNotIn("lazy/huge", third)
        huge = replies[4]
        self.assertNotIn("result", huge)
        self.assertIn("lazy/huge", huge["error"])
        self.assertIn("32768", huge["error"])
        self.assertIn("past the 4", replies[5]["result"])
        self.assertIn("between 1 and 25", replies[6]["error"])
        self.assertIn("past the 4", replies[7]["result"])

    def test_deferred_call_validation_and_identity_routing(self):
        calls = self.root / "calls.log"
        tools = [
            {"name": "write", "description": "write", "inputSchema": {
                "type": "object", "properties": {
                    "path": {"type": "string"},
                    "count": {"type": "integer"},
                    "nested": {"type": "object", "properties": {
                        "flag": {"type": "boolean"}}, "required": ["flag"]},
                    "mode": {"type": "string", "enum": ["a", "b"]},
                    "ratio": {"type": "number"}},
                "required": ["path", "count"]}},
            {"name": "lazy/odd", "description": "slash", "inputSchema": {
                "type": "object", "properties": {"x": {"type": "string"}}}},
        ]
        path = self.write_server(
            "lazy_mcp.py", self.deferred_recording_server(tools, calls))
        self.write_config({"lazy": {
            "command": sys.executable, "args": [str(path)], "defer": True}})
        replies = self.drive([
            {"type": "initialize", "id": 1, "v": 1},
            {"type": "call_tool", "id": 2, "v": 1, "name": "lazy__call",
             "args": {"name": "write", "arguments": {"count": 1}}},
            {"type": "call_tool", "id": 3, "v": 1, "name": "lazy__call",
             "args": {"name": "write",
                      "arguments": {"path": "p", "count": "1"}}},
            {"type": "call_tool", "id": 4, "v": 1, "name": "lazy__call",
             "args": {"name": "write", "arguments": {
                 "path": "p", "count": 1, "nested": {}}}},
            {"type": "call_tool", "id": 5, "v": 1, "name": "lazy__call",
             "args": {"name": "lazy/write", "arguments": {
                 "path": "p", "count": 2.0, "mode": "z",
                 "ratio": 10 ** 400}}},
            {"type": "call_tool", "id": 6, "v": 1, "name": "lazy__call",
             "args": {"name": "lazy__write",
                      "arguments": {"path": "p", "count": 10 ** 400}}},
            {"type": "call_tool", "id": 7, "v": 1, "name": "lazy__call",
             "args": {"name": "lazy/lazy/odd", "arguments": {"x": "ok"}}},
            {"type": "call_tool", "id": 8, "v": 1, "name": "lazy__call",
             "args": {"name": "write", "arguments": []}},
        ])
        self.assertIn("missing required argument 'path'", replies[1]["error"])
        self.assertIn("must be of type integer", replies[2]["error"])
        self.assertIn("missing required argument 'nested.flag'", replies[3]["error"])
        self.assertEqual(replies[4]["result"], "ran write")
        self.assertEqual(replies[5]["result"], "ran write")
        self.assertEqual(replies[6]["result"], "ran lazy/odd")
        self.assertIn("arguments", replies[7]["error"])
        recorded = [json.loads(line) for line in
                    calls.read_text(encoding="utf-8").splitlines()]
        self.assertEqual([item["name"] for item in recorded],
                         ["write", "write", "lazy/odd"])
        self.assertEqual(recorded[0]["arguments"],
                         {"path": "p", "count": 2.0, "mode": "z",
                          "ratio": 10 ** 400},
                         "complex enum constraints stay server-authoritative")
        self.assertEqual(recorded[1]["arguments"]["count"], 10 ** 400)

    def test_large_tool_text_is_bounded_spilled_and_marked(self):
        big = "A" * 200000
        self.bridge(self.tool_server(
            [{"name": "big", "inputSchema": {"type": "object", "properties": {}}}],
            {"content": [{"type": "text", "text": big}]}))
        user_dir = self.root / "user"
        replies = self.drive([
            {"type": "initialize", "id": 1, "v": 1,
             "params": {"user_dir": str(user_dir)}},
            {"type": "call_tool", "id": 2, "v": 1,
             "name": "fake__big", "args": {}},
        ])
        result = replies[1]["result"]
        self.assertLess(len(result), 50000)
        self.assertTrue(result.startswith("A" * 100))
        self.assertIn("[truncated fake/big output: showing first ", result)
        self.assertIn(f"of {len(big)} UTF-8 bytes; full output saved at ", result)
        path = result.split("full output saved at ", 1)[1].split("]", 1)[0]
        saved = Path(path)
        self.assertEqual(saved.parent, user_dir / "tmp")
        self.assertEqual(saved.read_text(encoding="utf-8"), big)
        if os.name != "nt":
            self.assertEqual(os.stat(path).st_mode & 0o777, 0o600)

    def test_long_names_spill_to_a_bounded_filename_with_full_provenance(self):
        server = "s" * 120
        tool = "t" * 120
        big = "L" * 100000
        path = self.write_server("long_mcp.py", self.tool_server(
            [{"name": tool, "inputSchema": {"type": "object", "properties": {}}}],
            {"content": [{"type": "text", "text": big}]}))
        self.write_config({server: {
            "command": sys.executable, "args": [str(path)]}})
        user_dir = self.root / "user"
        replies = self.drive([
            {"type": "initialize", "id": 1, "v": 1,
             "params": {"user_dir": str(user_dir)}},
            {"type": "call_tool", "id": 2, "v": 1,
             "name": f"{server}__{tool}", "args": {}},
        ])
        result = replies[1]["result"]
        self.assertIn(f"[truncated {server}/{tool} output:", result)
        saved = Path(result.split("full output saved at ", 1)[1].split("]", 1)[0])
        self.assertEqual(saved.parent, user_dir / "tmp")
        self.assertLessEqual(len(saved.name), 140)
        self.assertEqual(saved.read_text(encoding="utf-8"), big)

    def test_large_structured_content_is_bounded_with_full_spill(self):
        blob = "B" * 200000
        self.bridge(self.tool_server(
            [{"name": "big", "inputSchema": {"type": "object", "properties": {}}}],
            {"content": [{"type": "text", "text": "small"}],
             "structuredContent": {"blob": blob}}))
        user_dir = self.root / "user"
        replies = self.drive([
            {"type": "initialize", "id": 1, "v": 1,
             "params": {"user_dir": str(user_dir)}},
            {"type": "call_tool", "id": 2, "v": 1,
             "name": "fake__big", "args": {}},
        ])
        result = replies[1]["result"]
        self.assertLess(len(result), 50000)
        self.assertIn("[structuredContent]", result)
        self.assertIn("[truncated fake/big output:", result)
        path = result.split("full output saved at ", 1)[1].split("]", 1)[0]
        spilled = Path(path).read_text(encoding="utf-8")
        self.assertIn("[structuredContent]", spilled)
        self.assertIn(blob, spilled)

    def test_unspillable_large_result_fails_loudly(self):
        self.bridge(self.tool_server(
            [{"name": "big", "inputSchema": {"type": "object", "properties": {}}}],
            {"content": [{"type": "text", "text": "C" * 100000}]}))
        blocked = self.root / "blocked"
        blocked.write_text("not a directory", encoding="utf-8")
        replies = self.drive([
            {"type": "initialize", "id": 1, "v": 1,
             "params": {"user_dir": str(blocked)}},
            {"type": "call_tool", "id": 2, "v": 1,
             "name": "fake__big", "args": {}},
        ])
        self.assertNotIn("result", replies[1])
        self.assertIn("could not be saved", replies[1]["error"])
        self.assertIn("48000-byte bridge output cap", replies[1]["error"])

    def test_initialize_declares_only_images_context_and_image_call_honors_it(self):
        png = base64.b64encode(b"\x89PNG\r\n\x1a\n").decode()
        self.bridge(self.tool_server(
            [{"name": "shot", "inputSchema": {"type": "object", "properties": {}}}],
            {"content": [{"type": "text", "text": "shot"},
                          {"type": "image", "mimeType": "image/png",
                           "data": png}]}))
        user_dir = self.root / "user"
        replies = self.drive([
            {"type": "initialize", "id": 1, "v": 1,
             "params": {"user_dir": str(user_dir)}},
            {"type": "call_tool", "id": 2, "v": 1, "name": "fake__shot",
             "args": {}, "context": {"images": False}},
            {"type": "call_tool", "id": 3, "v": 1, "name": "fake__shot",
             "args": {}, "context": {"images": True}},
        ])
        self.assertEqual(replies[0]["result"]["context_fields"], ["images"])
        blind = replies[1]["result"]
        self.assertIsInstance(blind, str)
        self.assertIn("the current model does not support images", blind)
        sighted = replies[2]["result"]
        self.assertIsInstance(sighted, dict)
        self.assertEqual(sighted["text"], "shot")
        self.assertEqual(len(sighted["attachments"]), 1)
        path = Path(sighted["attachments"][0])
        self.assertEqual(path.parent, user_dir / "tmp")
        self.assertEqual(len(list((user_dir / "tmp").iterdir())), 1)

    def test_a_cold_deferred_resource_server_keeps_and_serves_its_tools(self):
        pages = {"resources/list": {"first": {"resources": [
            {"uri": "file:///r", "name": "R"}]}},
            "resources/templates/list": {"first": {"resourceTemplates": []}}}
        reads = {"file:///r": [{"uri": "file:///r", "mimeType": "text/plain",
                               "text": "resource body"}]}
        path = self.write_server("fake_mcp.py",
                                 fake_server({"resources": {}}, pages, reads))
        self.write_config({"lazy": {"command": sys.executable,
                                    "args": [str(path)], "defer": True}})
        replies = self.drive([
            {"type": "initialize", "id": 1, "v": 1},
            {"type": "call_tool", "id": 2, "v": 1,
             "name": "lazy__resources", "args": {}},
            {"type": "call_tool", "id": 3, "v": 1,
             "name": "lazy__resource", "args": {"uri": "file:///r"}},
        ])
        self.assertEqual([t["name"] for t in replies[0]["result"]["tools"]],
                         ["lazy__resources", "lazy__resource",
                          "lazy__search", "lazy__call"],
                         "retain the prospective resource pair on a cold deferred server")
        self.assertIn("file:///r", replies[1]["result"])
        self.assertIn("resource body", replies[2]["result"])
        self.assertIs(self.cache()["lazy"]["resources"], True)

    def test_a_deferred_call_is_not_replayed_after_transport_failure(self):
        spawns = self.root / "spawns.log"
        effects = self.root / "effects.log"
        path = self.write_server("crash_mcp.py", (
            "import json, os, sys, time\n"
            "for _ in range(20):\n"
            "    try:\n"
            f"        open({str(spawns)!r}, 'a').write('spawn\\n')\n"
            "        break\n"
            "    except PermissionError:\n"
            "        time.sleep(0.05)\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'crash', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [\n"
            "            {'name': 'side', 'inputSchema': {'type': 'object', 'properties': {}}},\n"
            "            {'name': 'ping', 'inputSchema': {'type': 'object', 'properties': {}}}]}\n"
            "    elif method == 'tools/call' and msg['params']['name'] == 'side':\n"
            f"        open({str(effects)!r}, 'a').write('side\\n')\n"
            "        sys.stdout.flush()\n"
            "        os._exit(0)\n"
            "    elif method == 'tools/call':\n"
            "        result = {'content': [{'type': 'text', 'text': 'pong'}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],"
            " 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
        ))
        self.write_config({"lazy": {
            "command": sys.executable, "args": [str(path)], "defer": True}})
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        self.assertIn("lazy__call",
                      [t["name"] for t in session.recv_id(1)["result"]["tools"]])
        session.send({"type": "call_tool", "id": 2, "v": 1,
                      "name": "lazy__call",
                      "args": {"name": "side", "arguments": {}}})
        failed = session.recv_id(2, timeout=15)
        self.assertIn("error", failed, failed)
        self.assertIn("not retried", failed["error"].lower())
        self.assertIn("may have executed", failed["error"].lower())
        self.wait_until(effects.exists, what="the deferred side effect")
        self.assertEqual(effects.read_text(encoding="utf-8").split(), ["side"])
        self.assertEqual(spawns.read_text(encoding="utf-8").count("spawn"), 1)
        session.send({"type": "call_tool", "id": 3, "v": 1,
                      "name": "lazy__call",
                      "args": {"name": "ping", "arguments": {}}})
        self.assertEqual(session.recv_id(3, timeout=15).get("result"), "pong")
        self.assertEqual(effects.read_text(encoding="utf-8").split(), ["side"])
        self.assertEqual(spawns.read_text(encoding="utf-8").count("spawn"), 2)

    def test_host_interrupt_cancels_the_mapped_server_request_and_followup_works(self):
        # the host abandons a slow call with {"type":"interrupt",
        # "cancelled":<call id>}. The bridge must translate that host id to
        # the JSON-RPC id it sent the MCP server, tell the server, and stay
        # usable for the next call. Without that, a cancelled FIFO wait left
        # every later call queued behind work nobody wanted.
        log = self.root / "server.log"
        started = self.root / "started"
        release = self.root / "release"
        path = self.write_server("slow_mcp.py", (
            "import json, os, sys, time\n"
            f"log = open({str(log)!r}, 'a', buffering=1)\n"
            "def send(obj):\n"
            "    sys.stdout.write(json.dumps(obj) + '\\n')\n"
            "    sys.stdout.flush()\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    log.write(json.dumps(msg) + '\\n')\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'slow', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [\n"
            "            {'name': 'slow', 'inputSchema': {'type': 'object', 'properties': {}}},\n"
            "            {'name': 'fast', 'inputSchema': {'type': 'object', 'properties': {}}}]}\n"
            "    elif method == 'tools/call' and msg['params']['name'] == 'slow':\n"
            f"        open({str(started)!r}, 'w').write(str(msg['id']))\n"
            "        for _ in range(500):\n"
            f"            if os.path.exists({str(release)!r}):\n"
            "                break\n"
            "            time.sleep(0.01)\n"
            "        time.sleep(0.05)\n"
            "        result = {'content': [{'type': 'text', 'text': 'slow done'}]}\n"
            "    elif method == 'tools/call':\n"
            "        result = {'content': [{'type': 'text', 'text': 'fast done'}]}\n"
            "    else:\n"
            "        continue\n"
            "    send({'jsonrpc': '2.0', 'id': msg['id'], 'result': result})\n"
        ))
        self.write_config({
            "fake": {"command": sys.executable, "args": [str(path)]},
            "barrier": {"command": sys.executable, "args": [str(self.write_server(
                "barrier.py", self.timed_server("barrier", 0.0)))]},
        })
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        names = [t["name"] for t in session.recv_id(1)["result"]["tools"]]
        self.assertEqual(sorted(names),
                         ["barrier__barrier", "fake__fast", "fake__slow"])
        session.send({"type": "call_tool", "id": 2, "v": 1,
                      "name": "fake__slow", "args": {}})
        self.wait_until(started.exists, what="the slow call to reach the server")
        server_request = int(started.read_text(encoding="utf-8").strip())
        session.send({"type": "interrupt", "id": 3, "v": 1, "cancelled": 2})
        # an independent server's reply is the barrier proving the main
        # reader consumed the interrupt before we release the slow call:
        # no fixed sleep, so the check is deterministic on a loaded CI box
        session.send({"type": "call_tool", "id": 5, "v": 1,
                      "name": "barrier__barrier", "args": {}})
        self.assertEqual(session.recv_id(5, timeout=15).get("result"), "barrier done")
        release.write_text("", encoding="utf-8")
        session.send({"type": "call_tool", "id": 4, "v": 1,
                      "name": "fake__fast", "args": {}})
        self.assertEqual(session.recv_id(4, timeout=15).get("result"), "fast done")
        self.wait_until(
            lambda: any(m.get("method") == "notifications/cancelled"
                        for m in self.log_frames(log)),
            what="the server to see notifications/cancelled")
        cancelled = [m for m in self.log_frames(log)
                     if m.get("method") == "notifications/cancelled"]
        self.assertEqual({m.get("params", {}).get("requestId") for m in cancelled},
                         {server_request},
                         "the cancellation must name the JSON-RPC id the server saw")

    def timed_server(self, name, seconds):
        reply = name + " done"
        return (
            "import json, sys, time\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': %r, 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [{'name': %r, 'inputSchema':\n"
            "                  {'type': 'object', 'properties': {}}}]}\n"
            "    elif method == 'tools/call':\n"
            "        time.sleep(%r)\n"
            "        result = {'content': [{'type': 'text', 'text': %r}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],"
            " 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
        ) % (name, name, seconds, reply)

    def test_one_slow_server_does_not_block_another_server(self):
        slow = self.write_server("slow.py", self.timed_server("slow", 3.0))
        quick = self.write_server("quick.py", self.timed_server("quick", 0.0))
        self.write_config({
            "slow": {"command": sys.executable, "args": [str(slow)]},
            "quick": {"command": sys.executable, "args": [str(quick)]},
        })
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        names = [t["name"] for t in session.recv_id(1)["result"]["tools"]]
        self.assertEqual(sorted(names), ["quick__quick", "slow__slow"])
        session.send({"type": "call_tool", "id": 2, "v": 1,
                      "name": "slow__slow", "args": {}})
        session.send({"type": "call_tool", "id": 3, "v": 1,
                      "name": "quick__quick", "args": {}})
        # the quick server is independent: its reply must not wait for the
        # three-second slow call in front of it
        self.assertEqual(session.recv_id(3, timeout=2.0).get("result"), "quick done")
        self.assertEqual(session.recv_id(2, timeout=15).get("result"), "slow done")

    def test_a_queued_call_cancelled_before_it_starts_never_runs(self):
        # one MCP server is a single pipe: a call behind a slow one is
        # queued, not started. If the host abandons that queued call, the
        # bridge must drop it instead of running its side effect anyway.
        started = self.root / "started"
        release = self.root / "release"
        effects = self.root / "effects.log"
        path = self.write_server("queued_mcp.py", (
            "import json, os, sys, time\n"
            "def send(obj):\n"
            "    sys.stdout.write(json.dumps(obj) + '\\n')\n"
            "    sys.stdout.flush()\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    args = (msg.get('params') or {}).get('arguments') or {}\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'queued', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [\n"
            "            {'name': 'slow', 'inputSchema': {'type': 'object', 'properties': {}}},\n"
            "            {'name': 'effect', 'inputSchema': {'type': 'object', 'properties': {}}}]}\n"
            "    elif method == 'tools/call' and msg['params']['name'] == 'slow':\n"
            f"        open({str(started)!r}, 'w').write('started')\n"
            "        for _ in range(1000):\n"
            f"            if os.path.exists({str(release)!r}):\n"
            "                break\n"
            "            time.sleep(0.01)\n"
            "        result = {'content': [{'type': 'text', 'text': 'slow done'}]}\n"
            "    elif method == 'tools/call':\n"
            f"        with open({str(effects)!r}, 'a') as f:\n"
            "            f.write(str(args.get('marker', '?')) + '\\n')\n"
            "        result = {'content': [{'type': 'text',\n"
            "                  'text': 'ran ' + str(args.get('marker', '?'))}]}\n"
            "    else:\n"
            "        continue\n"
            "    send({'jsonrpc': '2.0', 'id': msg['id'], 'result': result})\n"
        ))
        barrier = self.write_server("barrier.py", self.timed_server("barrier", 0.0))
        self.write_config({
            "fake": {"command": sys.executable, "args": [str(path)]},
            "barrier": {"command": sys.executable, "args": [str(barrier)]},
        })
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        session.recv_id(1)
        session.send({"type": "call_tool", "id": 2, "v": 1,
                      "name": "fake__slow", "args": {}})
        self.wait_until(started.exists, what="the slow call to start")
        session.send({"type": "call_tool", "id": 3, "v": 1,
                      "name": "fake__effect", "args": {"marker": "queued"}})
        session.send({"type": "interrupt", "id": 4, "v": 1, "cancelled": 3})
        # barrier: an independent reply proves the interrupt frame was read
        # before the slow server is released, with no fixed sleep race
        session.send({"type": "call_tool", "id": 6, "v": 1,
                      "name": "barrier__barrier", "args": {}})
        self.assertEqual(session.recv_id(6, timeout=15).get("result"), "barrier done")
        session.send({"type": "call_tool", "id": 5, "v": 1,
                      "name": "fake__effect", "args": {"marker": "followup"}})
        release.write_text("", encoding="utf-8")
        self.assertEqual(session.recv_id(5, timeout=15).get("result"), "ran followup")
        self.assertEqual(effects.read_text(encoding="utf-8").split(), ["followup"],
                         "the cancelled queued call must not run its effect")

    def deferred_server(self, spawns):
        return (
            "import json, os, sys, time\n"
            "tools = json.loads(os.environ.get('MCP_TOOLS', '[]'))\n"
            "for _ in range(20):\n"
            "    try:\n"
            f"        open({str(spawns)!r}, 'a').write('spawn\\n')\n"
            "        break\n"
            "    except PermissionError:\n"
            "        time.sleep(0.05)\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'deferred', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [{'name': n, 'description': n,\n"
            "                  'inputSchema': {'type': 'object', 'properties': {}}}\n"
            "                  for n in tools]}\n"
            "    elif method == 'tools/call':\n"
            "        result = {'content': [{'type': 'text',\n"
            "                  'text': 'ran ' + msg['params']['name']}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],"
            " 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
        )

    def test_a_deferred_cache_refreshes_when_env_changes(self):
        module = runpy.run_path(str(self.root / "mcp_bridge.py"))
        spec_key = module["spec_key"]
        spawns = self.root / "spawns.log"
        path = self.write_server("deferred_mcp.py", self.deferred_server(spawns))
        entry = {"command": sys.executable, "args": [str(path)],
                 "env": {"MCP_TOOLS": json.dumps(["alpha"])}, "defer": True}
        self.write_config({"lazy": entry})
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        session.recv_id(1)
        session.send({"type": "call_tool", "id": 2, "v": 1,
                      "name": "lazy__search", "args": {}})
        self.assertIn("alpha", session.recv_id(2).get("result", ""))
        self.assertEqual(self.cache()["lazy"]["key"], spec_key(entry))
        self.assertEqual(spawns.read_text(encoding="utf-8").count("spawn"), 1)
        # only the environment changed. The cached alpha listing is stale;
        # a deferred search must not keep serving it without a refresh.
        entry["env"]["MCP_TOOLS"] = json.dumps(["beta"])
        self.write_config({"lazy": entry})
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        session.recv_id(1)
        session.send({"type": "call_tool", "id": 2, "v": 1,
                      "name": "lazy__search", "args": {}})
        result = session.recv_id(2).get("result", "")
        self.assertIn("beta", result)
        self.assertNotIn("alpha", result)
        cached = self.cache()["lazy"]
        self.assertEqual(cached["key"], spec_key(entry))
        self.assertEqual([t["name"] for t in cached["tools"]], ["beta"])
        self.assertEqual(spawns.read_text(encoding="utf-8").count("spawn"), 2)

    def test_a_deferred_cache_refreshes_when_only_the_filter_changes(self):
        module = runpy.run_path(str(self.root / "mcp_bridge.py"))
        spec_key = module["spec_key"]
        spawns = self.root / "spawns.log"
        path = self.write_server("deferred_mcp.py", self.deferred_server(spawns))
        entry = {"command": sys.executable, "args": [str(path)],
                 "env": {"MCP_TOOLS": json.dumps(["alpha", "beta"])},
                 "defer": True}
        self.write_config({"lazy": entry})
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        session.recv_id(1)
        session.send({"type": "call_tool", "id": 2, "v": 1,
                      "name": "lazy__search", "args": {}})
        first = session.recv_id(2).get("result", "")
        self.assertIn("alpha", first)
        self.assertIn("beta", first)
        old_key = self.cache()["lazy"]["key"]
        entry["tools"] = {"only": ["alpha"]}
        self.write_config({"lazy": entry})
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        session.recv_id(1)
        session.send({"type": "call_tool", "id": 2, "v": 1,
                      "name": "lazy__search", "args": {}})
        result = session.recv_id(2).get("result", "")
        self.assertIn("alpha", result)
        self.assertNotIn("beta", result, "the new filter must cut the cached tools")
        cached = self.cache()["lazy"]
        self.assertNotEqual(old_key, cached["key"])
        self.assertEqual(cached["key"], spec_key(entry),
                         "a filter-only change is still an entry change")

    def test_server_identity_covers_command_env_and_filter(self):
        module = runpy.run_path(str(self.root / "mcp_bridge.py"))
        key = module["spec_key"]
        base = {"command": "a"}
        self.assertNotEqual(key(base), key({"command": "b"}))
        self.assertNotEqual(key(base), key({"command": "a", "env": {"X": "1"}}))
        self.assertNotEqual(key(base), key({"command": "a", "tools": {"only": ["x"]}}))
        self.assertNotEqual(key(base), key({"command": "a", "tools": {"except": ["x"]}}))

    def test_a_resource_capability_only_update_persists(self):
        caps = self.root / "caps"
        path = self.write_server("caps_mcp.py", (
            "import json, os, sys\n"
            f"caps = {{'resources': {{}}}} if os.path.exists({str(caps)!r}) else {{}}\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': caps,\n"
            "                  'serverInfo': {'name': 'caps', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [{'name': 'ping', 'inputSchema':\n"
            "                  {'type': 'object', 'properties': {}}}]}\n"
            "    elif method == 'tools/call':\n"
            "        result = {'content': [{'type': 'text', 'text': 'pong'}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],"
            " 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
        ))
        self.write_config({"fake": {"command": sys.executable, "args": [str(path)]}})
        self.drive([{"type": "initialize", "id": 1, "v": 1}])
        self.assertIs(self.cache()["fake"]["resources"], False)
        caps.write_text("", encoding="utf-8")
        warm = self.drive([{"type": "initialize", "id": 1, "v": 1}])[0]
        self.assertNotIn("fake__resource", [t["name"] for t in warm["result"]["tools"]])
        # the warm call starts the child; its handshake now declares
        # resources while the tool list is unchanged. Only the capability
        # changed, so the tools-equal path must still persist it.
        replies = self.drive([{"type": "initialize", "id": 1, "v": 1},
                              {"type": "call_tool", "id": 2, "v": 1,
                               "name": "fake__ping", "args": {}}])
        self.assertEqual(replies[1].get("result"), "pong")
        cached = self.cache()["fake"]
        self.assertIs(cached["resources"], True)
        self.assertEqual([t["name"] for t in cached["tools"]], ["ping"])
        again = self.drive([{"type": "initialize", "id": 1, "v": 1}])[0]
        names = [t["name"] for t in again["result"]["tools"]]
        self.assertIn("fake__resources", names)
        self.assertIn("fake__resource", names)

    def cache_writer(self):
        return self.write_server("cache_writer.py", (
            "import json, os, runpy, sys, time\n"
            "bridge, key, value, ready, go, result = sys.argv[1:7]\n"
            "module = runpy.run_path(bridge)\n"
            "cache = module['load_cache']()\n"
            "open(ready, 'w').write('ready')\n"
            "while not os.path.exists(go):\n"
            "    time.sleep(0.01)\n"
            "cache[key] = json.loads(value)\n"
            "module['save_cache'](cache, changed={key})\n"
            "open(result, 'w').write(json.dumps(module['load_cache']()))\n"
        ))

    def launch_cache_writer(self, script, key, value, ready, go, result):
        proc = subprocess.Popen(
            [sys.executable, str(script), str(self.root / "mcp_bridge.py"),
             key, json.dumps(value), str(ready), str(go), str(result)],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            cwd=str(self.root))
        self.addCleanup(lambda: proc.poll() is None and proc.kill())
        return proc

    def finish_cache_writer(self, proc):
        try:
            _, stderr = proc.communicate(timeout=20)
        except subprocess.TimeoutExpired:
            proc.kill()
            _, stderr = proc.communicate()
            self.fail("cache writer did not finish: " + stderr)
        self.assertEqual(proc.returncode, 0, stderr)

    def test_concurrent_cache_writers_merge_distinct_keys(self):
        # both writers load the same snapshot, then one barrier release
        # lets them write different entries. A plain last-writer-wins
        # rename would drop one of them.
        initial = {
            "base": {"key": "base", "tools": [{"name": "base"}]},
            "one": {"key": "one", "tools": [{"name": "old-one"}]},
            "two": {"key": "two", "tools": [{"name": "old-two"}]},
        }
        owned = self.root / "mcp_bridge"
        owned.mkdir()
        (owned / "config.json").write_text("{}", encoding="utf-8")
        module = runpy.run_path(str(self.root / "mcp_bridge.py"))
        module["save_cache"](initial, changed=set(initial))
        script = self.cache_writer()
        go = self.root / "go"
        one = self.launch_cache_writer(
            script, "one", {"key": "one", "tools": [{"name": "new-one"}]},
            self.root / "ready-one", go, self.root / "result-one")
        two = self.launch_cache_writer(
            script, "two", {"key": "two", "tools": [{"name": "new-two"}]},
            self.root / "ready-two", go, self.root / "result-two")
        self.wait_until((self.root / "ready-one").exists, what="writer one to load")
        self.wait_until((self.root / "ready-two").exists, what="writer two to load")
        go.write_text("", encoding="utf-8")
        self.finish_cache_writer(one)
        self.finish_cache_writer(two)
        cached = self.plugin_cache()
        self.assertEqual(sorted(cached), ["base", "one", "two"])
        self.assertEqual([t["name"] for t in cached["one"]["tools"]], ["new-one"])
        self.assertEqual([t["name"] for t in cached["two"]["tools"]], ["new-two"])
        self.assertEqual([t["name"] for t in cached["base"]["tools"]], ["base"])

    def test_a_stale_cache_snapshot_cannot_roll_back_or_resurrect(self):
        # a writer may hold a cache loaded before another window updated a
        # listing or removed a config entry. Its later save may only touch
        # the key it changed: the peer's newer listing stays, and a removed
        # entry is not brought back by the stale snapshot.
        initial = {
            "base": {"key": "base", "tools": [{"name": "base"}]},
            "peer": {"key": "old", "tools": [{"name": "old-peer"}]},
            "gone": {"key": "gone", "tools": [{"name": "gone"}]},
            "own": {"key": "own", "tools": [{"name": "old-own"}]},
        }
        owned = self.root / "mcp_bridge"
        owned.mkdir()
        (owned / "config.json").write_text("{}", encoding="utf-8")
        module = runpy.run_path(str(self.root / "mcp_bridge.py"))
        module["save_cache"](initial, changed=set(initial))
        script = self.cache_writer()
        go = self.root / "go"
        writer = self.launch_cache_writer(
            script, "own", {"key": "own", "tools": [{"name": "new-own"}]},
            self.root / "ready-own", go, self.root / "result-own")
        self.wait_until((self.root / "ready-own").exists, what="the stale writer to load")
        # after that load: another window updates peer, then removes gone
        current = module["load_cache"]()
        current["peer"] = {"key": "new", "tools": [{"name": "new-peer"}]}
        current.pop("gone", None)
        module["save_cache"](current, changed={"peer", "gone"})
        go.write_text("", encoding="utf-8")
        self.finish_cache_writer(writer)
        cached = self.plugin_cache()
        self.assertEqual([t["name"] for t in cached["peer"]["tools"]], ["new-peer"],
                         "the stale writer must not roll a peer listing back")
        self.assertNotIn("gone", cached, "a stale snapshot must not resurrect a removed entry")
        self.assertEqual([t["name"] for t in cached["own"]["tools"]], ["new-own"])
        self.assertEqual([t["name"] for t in cached["base"]["tools"]], ["base"])

    def test_a_warm_deferred_search_reads_the_cache_without_starting_the_server(self):
        # a warm deferred cache is the whole point of defer: searching the
        # listing must not need the child, even after the server becomes
        # unavailable. Only a call needs the live process.
        spawns = self.root / "spawns.log"
        poison = self.root / "poison.log"
        path = self.write_server("deferred_mcp.py", self.deferred_server(spawns))
        entry = {"command": sys.executable, "args": [str(path)],
                 "env": {"MCP_TOOLS": json.dumps(["alpha", "beta"])},
                 "defer": True}
        self.write_config({"lazy": entry})
        cold = self.session()
        cold.send({"type": "initialize", "id": 1, "v": 1})
        cold.recv_id(1)
        cold.send({"type": "call_tool", "id": 2, "v": 1,
                   "name": "lazy__search", "args": {}})
        self.assertIn("alpha", cold.recv_id(2).get("result", ""))
        self.assertEqual(spawns.read_text(encoding="utf-8").count("spawn"), 1)
        cold.close()
        # the same path now only records a spawn and exits: a warm search
        # that starts the child would leave this marker and fail its output
        path.write_text(
            "open(%r, 'a').write('poison\\n')\n" % str(poison), encoding="utf-8")
        warm = self.session()
        warm.send({"type": "initialize", "id": 1, "v": 1})
        warm.recv_id(1)
        warm.send({"type": "call_tool", "id": 2, "v": 1,
                   "name": "lazy__search", "args": {}})
        result = warm.recv_id(2).get("result", "")
        self.assertIn("alpha", result)
        self.assertIn("beta", result)
        self.assertFalse(poison.exists(), "a warm deferred search must not spawn the server")
        self.assertEqual(spawns.read_text(encoding="utf-8").count("spawn"), 1)

    def test_a_cached_unknown_deferred_call_is_rejected_without_connecting(self):
        # a valid warm listing already knows this name is absent, so the
        # error is the cached unknown-tool error, not a spawn/handshake of
        # an unavailable server
        spawns = self.root / "spawns.log"
        poison = self.root / "poison.log"
        path = self.write_server("deferred_mcp.py", self.deferred_server(spawns))
        entry = {"command": sys.executable, "args": [str(path)],
                 "env": {"MCP_TOOLS": json.dumps(["alpha"])},
                 "defer": True}
        self.write_config({"lazy": entry})
        cold = self.session()
        cold.send({"type": "initialize", "id": 1, "v": 1})
        cold.recv_id(1)
        cold.send({"type": "call_tool", "id": 2, "v": 1,
                   "name": "lazy__search", "args": {}})
        self.assertIn("alpha", cold.recv_id(2).get("result", ""))
        cold.close()
        path.write_text(
            "open(%r, 'a').write('poison\\n')\n" % str(poison), encoding="utf-8")
        warm = self.session()
        warm.send({"type": "initialize", "id": 1, "v": 1})
        warm.recv_id(1)
        warm.send({"type": "call_tool", "id": 2, "v": 1,
                   "name": "lazy__call", "args": {"name": "ghost"}})
        reply = warm.recv_id(2)
        self.assertIn("error", reply)
        self.assertIn("unknown", reply["error"].lower())
        self.assertFalse(poison.exists(),
                         "a cached unknown call must not connect to the server")

    def test_nonfinite_startup_budget_in_env_is_rejected_loudly(self):
        self.write_config({})
        for token in ("nan", "NaN", "inf", "-inf"):
            with self.subTest(token=token):
                env = dict(os.environ, YAK_MCP_STARTUP_BUDGET=token)
                session = self.session(env=env)
                session.send({"type": "initialize", "id": 1, "v": 1})
                reply = session.recv_id(1, timeout=5)
                self.assertNotIn("result", reply)
                self.assertIn("YAK_MCP_STARTUP_BUDGET", reply["error"])
                self.assertIn("finite positive", reply["error"])

    def test_nonfinite_sidecar_budgets_are_rejected_loudly(self):
        self.write_config({})
        sidecar = self.root / "mcp_bridge.yak.json"
        for field in ("startup_budget", "initialize_timeout_secs"):
            for token in ("NaN", "Infinity", "-Infinity"):
                with self.subTest(field=field, token=token):
                    sidecar.write_text('{"%s": %s}\n' % (field, token),
                                       encoding="utf-8")
                    session = self.session()
                    session.send({"type": "initialize", "id": 1, "v": 1})
                    reply = session.recv_id(1, timeout=5)
                    self.assertNotIn("result", reply)
                    self.assertIn(field, reply["error"])
                    self.assertIn("finite positive", reply["error"])

    def test_server_deadlines_reject_nonfinite_values(self):
        module = runpy.run_path(str(self.root / "mcp_bridge.py"))
        for key in ("init_timeout", "call_timeout"):
            for value in (float("nan"), float("inf"), float("-inf")):
                with self.subTest(key=key, value=value):
                    with self.assertRaises(RuntimeError) as caught:
                        module["Server"]("bad", {"command": "true", key: value})
                    self.assertIn(key, str(caught.exception))
                    self.assertIn("finite positive", str(caught.exception))

    def test_cancelled_start_spawns_nothing_or_closes_an_opened_transport(self):
        module = runpy.run_path(str(self.root / "mcp_bridge.py"))
        module["log"] = lambda _message: None
        script = self.write_server("late_cancel_mcp.py", "import time\ntime.sleep(60)\n")
        transport_cls = module["StdioTransport"]
        original_open = transport_cls.open
        opened = []

        def tracking_open(inner):
            opened.append(True)
            original_open(inner)

        transport_cls.open = tracking_open
        try:
            cancel = module["CancelToken"]()
            cancel.cancel("before start")
            srv = module["Server"]("pre", {
                "command": sys.executable, "args": [str(script)]})
            with self.assertRaises(RuntimeError) as caught:
                srv.start(cancel)
            self.assertIn("cancelled", str(caught.exception).lower())
            self.assertEqual(opened, [], "a pre-cancelled start must not spawn a child")
            self.assertIsNone(srv.transport)
        finally:
            transport_cls.open = original_open

        opened_processes = []
        cancel2 = module["CancelToken"]()

        def opening_then_cancel(inner):
            original_open(inner)
            opened_processes.append(inner.proc)
            cancel2.cancel("just opened")

        transport_cls.open = opening_then_cancel
        try:
            srv2 = module["Server"]("late", {
                "command": sys.executable, "args": [str(script)]})
            with self.assertRaises(RuntimeError) as caught:
                srv2.start(cancel2)
            self.assertIn("cancelled", str(caught.exception).lower())
            self.assertIsNone(srv2.transport)
            self.assertEqual(len(opened_processes), 1)
        finally:
            transport_cls.open = original_open
        process = opened_processes[0]
        if os.name != "nt":
            self.wait_until(lambda: not self.pid_alive(process.pid), timeout=5,
                            what="the cancelled server child to be killed")
        process.wait(timeout=5)
        for stream in (process.stdin, process.stdout, process.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass

    def test_budget_plus_cleanup_must_fit_host_initialize_timeout(self):
        self.write_config({})
        sidecar = self.root / "mcp_bridge.yak.json"
        sidecar.write_text(json.dumps({
            "initialize_timeout_secs": 30,
            "startup_budget": 25,
        }), encoding="utf-8")
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        reply = session.recv_id(1, timeout=5)
        self.assertNotIn("result", reply)
        self.assertIn("does not fit", reply["error"])
        self.assertIn("cleanup/safety", reply["error"])
        self.assertIn("initialize_timeout_secs", reply["error"])

    def test_env_budget_must_fit_default_host_timeout_without_sidecar(self):
        self.write_config({})
        env = dict(os.environ, YAK_MCP_STARTUP_BUDGET="20")
        session = self.session(env=env)
        session.send({"type": "initialize", "id": 1, "v": 1})
        reply = session.recv_id(1, timeout=5)
        self.assertNotIn("result", reply)
        self.assertIn("does not fit", reply["error"])
        self.assertIn("10s", reply["error"])
        self.assertIn("YAK_MCP_STARTUP_BUDGET", reply["error"])

    def test_cold_servers_handshake_concurrently(self):
        # each server waits for the other to have received initialize: a
        # sequential mount would time out the first server, while concurrent
        # cold starts let both finish and keep their expected tool names.
        marks = self.root / "marks"
        marks.mkdir()
        script = self.write_server("barrier_mcp.py", (
            "import json, os, sys, time\n"
            "own, other = sys.argv[1], sys.argv[2]\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        open(own, 'w').write('ready')\n"
            "        deadline = time.time() + 5\n"
            "        while not os.path.exists(other) and time.time() < deadline:\n"
            "            time.sleep(0.02)\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'barrier', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [{'name': 'tool',\n"
            "                  'inputSchema': {'type': 'object', 'properties': {}}}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],\n"
            "                                 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
        ))
        self.write_config({
            "a": {"command": sys.executable,
                  "args": [str(script), str(marks / "a"), str(marks / "b")],
                  "init_timeout": 2},
            "b": {"command": sys.executable,
                  "args": [str(script), str(marks / "b"), str(marks / "a")],
                  "init_timeout": 2},
        })
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        names = sorted(t["name"] for t in session.recv_id(1)["result"]["tools"])
        self.assertEqual(names, ["a__tool", "b__tool"])

    def test_shared_startup_budget_fails_loudly_without_partial_mounts_or_cache(self):
        # one hanging server and one fast server: when the shared bridge
        # startup budget fires, initialize must return an explicit error
        # naming the budget (never a partial tool list), cache must not be
        # written, and both children must be cleaned up.
        hang_pid = self.root / "hang.pid"
        fast_pid = self.root / "fast.pid"
        hang = self.write_server("hang_mcp.py", (
            "import json, os, sys, time\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if msg.get('method') == 'initialize':\n"
            f"        open({str(hang_pid)!r}, 'w').write(str(os.getpid()))\n"
            "        time.sleep(60)\n"
        ))
        fast_src = self.timed_server("fast", 0.0).replace(
            "import json, sys, time\n",
            "import json, os, sys, time\n"
            f"open({str(fast_pid)!r}, 'w').write(str(os.getpid()))\n")
        fast = self.write_server("fast_mcp.py", fast_src)
        self.write_config({
            "hang": {"command": sys.executable, "args": [str(hang)], "init_timeout": 30},
            "fast": {"command": sys.executable, "args": [str(fast)]},
        })
        env = dict(os.environ, YAK_MCP_STARTUP_BUDGET="0.5")
        session = self.session(env=env)
        session.send({"type": "initialize", "id": 1, "v": 1})
        reply = session.recv_id(1, timeout=8)
        self.assertNotIn("result", reply)
        self.assertIn("cold-start budget", reply["error"])
        self.assertIn("hang", reply["error"])
        self.assertIn("no tools were mounted", reply["error"])
        self.assertIn("YAK_MCP_STARTUP_BUDGET", reply["error"])
        self.assertFalse((self.root / "cache.json").exists(),
                         "a failed shared startup must not persist partial cache entries")
        self.assertIn("cold-start budget", session.stderr_text())
        # the bridge exits after the explicit failure; its MCP children are
        # reaped/killed, not left running behind it.
        self.wait_until(lambda: session.proc.poll() is not None, timeout=5,
                        what="the bridge to exit after the startup error")
        if os.name != "nt":
            for name, pid_file in (("hanging", hang_pid), ("fast", fast_pid)):
                self.assertTrue(pid_file.exists(), name + " server never started")
                pid = int(pid_file.read_text(encoding="utf-8"))
                self.wait_until(lambda pid=pid: not self.pid_alive(pid), timeout=5,
                                what=name + " MCP child to be cleaned up")

    @staticmethod
    def pid_alive(pid):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return False
        except PermissionError:
            return True
        try:
            stat = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
            return stat.rsplit(")", 1)[1].strip()[:1] not in ("Z", "X")
        except OSError:
            return True

    def test_a_server_own_init_timeout_is_preserved_under_the_shared_budget(self):
        # the shared budget bounds the whole mount but does not replace a
        # server's own init_timeout: a slow server fails at its configured
        # timeout and is skipped while the fast server still mounts.
        slow = self.write_server("slow_init_mcp.py", (
            "import json, sys, time\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    if msg.get('method') == 'initialize':\n"
            "        time.sleep(5)\n"
            "        continue\n"
            "    elif msg.get('method') == 'tools/list':\n"
            "        result = {'tools': [{'name': 'slow', 'inputSchema':\n"
            "                  {'type': 'object', 'properties': {}}}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],\n"
            "                                 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
        ))
        fast = self.write_server("fast_init_mcp.py", self.timed_server("fast", 0.0))
        self.write_config({
            "slow": {"command": sys.executable, "args": [str(slow)], "init_timeout": 0.3},
            "fast": {"command": sys.executable, "args": [str(fast)]},
        })
        env = dict(os.environ, YAK_MCP_STARTUP_BUDGET="2")
        session = self.session(env=env)
        session.send({"type": "initialize", "id": 1, "v": 1})
        reply = session.recv_id(1, timeout=8)
        self.assertEqual([t["name"] for t in reply["result"]["tools"]], ["fast__fast"])
        self.assertIn("server 'slow' skipped", session.stderr_text())

    def test_shipped_sidecar_declares_host_and_startup_budgets(self):
        sidecar = json.loads(
            BRIDGE.with_name("mcp_bridge.yak.json").read_text(encoding="utf-8"))
        host_budget = sidecar["initialize_timeout_secs"]
        startup_budget = sidecar["startup_budget"]
        self.assertIsInstance(host_budget, int)
        self.assertGreater(host_budget, 0)
        self.assertGreater(startup_budget, 0)
        self.assertGreaterEqual(host_budget - startup_budget, 8,
                                "leave real room beyond cleanup and reply safety")
        shutil.copyfile(BRIDGE.with_name("mcp_bridge.yak.json"),
                        self.root / "mcp_bridge.yak.json")
        self.write_config({})
        session = self.session()
        session.send({"type": "initialize", "id": 1, "v": 1})
        reply = session.recv_id(1, timeout=5)
        self.assertNotIn("error", reply)
        self.assertEqual(reply["result"]["tools"], [])

    def test_an_unknown_protocol_version_fails_the_handshake_loudly(self):
        self.bridge(self.tool_server(protocol="1999-01-01"))
        init, stderr = self.drive([{"type": "initialize", "id": 1, "v": 1}]), self.bridge_stderr
        self.assertEqual(init[0]["result"]["tools"], [])
        self.assertIn("server speaks protocol '1999-01-01'", stderr)


if __name__ == "__main__":
    unittest.main()
