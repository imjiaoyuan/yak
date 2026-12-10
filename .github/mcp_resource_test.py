import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

BRIDGE = Path(__file__).resolve().parents[1] / "examples" / "extensions" / "mcp_bridge.py"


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
        self.root = Path(self.scratch.name)
        shutil.copyfile(BRIDGE, self.root / "mcp_bridge.py")

    def tearDown(self):
        self.scratch.cleanup()

    def bridge(self, server):
        path = self.root / "fake_mcp.py"
        path.write_text(server, encoding="utf-8")
        (self.root / "config.json").write_text(json.dumps({"fake": {"command": sys.executable, "args": [str(path)]}}), encoding="utf-8")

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

    def test_a_crashed_server_restarts_on_its_next_call(self):
        spawns = self.root / "spawns.log"
        path = self.root / "fake_mcp.py"
        path.write_text(
            "import json, sys\n"
            # windows: the previous child's handle can linger a moment after
            # its exit, so an append open may lose a PermissionError race —
            # retry briefly instead of dying before the handshake
            "import time\n"
            "for _ in range(20):\n"
            "    try:\n"
            f"        open({str(spawns)!r}, 'a').write('spawn\\n')\n"
            "        break\n"
            "    except PermissionError:\n"
            "        time.sleep(0.05)\n"
            "calls = 0\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    if 'id' not in msg:\n"
            "        continue\n"
            "    method = msg.get('method')\n"
            "    if method == 'initialize':\n"
            "        result = {'protocolVersion': '2025-06-18', 'capabilities': {},\n"
            "                  'serverInfo': {'name': 'fake', 'version': '1'}}\n"
            "    elif method == 'tools/list':\n"
            "        result = {'tools': [{'name': 'ping', 'inputSchema':\n"
            "                  {'type': 'object', 'properties': {}}}]}\n"
            "    elif method == 'tools/call':\n"
            "        calls += 1\n"
            "        result = {'content': [{'type': 'text', 'text': 'call %d' % calls}]}\n"
            "    else:\n"
            "        continue\n"
            "    sys.stdout.write(json.dumps({'jsonrpc': '2.0', 'id': msg['id'],"
            " 'result': result}) + '\\n')\n"
            "    sys.stdout.flush()\n"
            "    if method == 'tools/call':\n"
            "        sys.exit(0)\n"   # the child dies after every answered call
            "", encoding="utf-8")
        (self.root / "config.json").write_text(json.dumps(
            {"fake": {"command": sys.executable, "args": [str(path)]}}), encoding="utf-8")
        frames = [{"type": "initialize", "id": 1, "v": 1},
                  {"type": "call_tool", "id": 2, "v": 1, "name": "fake__ping", "args": {}},
                  {"type": "call_tool", "id": 3, "v": 1, "name": "fake__ping", "args": {}}]
        first, second, third = self.drive(frames)
        self.assertEqual(first["result"]["tools"][0]["name"], "fake__ping")
        self.assertEqual(second["result"], "call 1")
        # a fresh child: its own first call; carry the whole reply in the
        # failure so a respawn failure names its reason instead of a KeyError
        self.assertIn("result", third, json.dumps(third, indent=1) + "\nspawns log:\n"
                      + (spawns.read_text() if spawns.exists() else "(missing)")
                      + "\nbridge stderr:\n" + self.bridge_stderr[-2000:])
        print("SPAWNS LOG:", spawns.read_text().replace("\n", " | "), flush=True)
        self.assertEqual(spawns.read_text().count("spawn"), 2)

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

    def test_an_unknown_protocol_version_fails_the_handshake_loudly(self):
        self.bridge(self.tool_server(protocol="1999-01-01"))
        init, stderr = self.drive([{"type": "initialize", "id": 1, "v": 1}]), self.bridge_stderr
        self.assertEqual(init[0]["result"]["tools"], [])
        self.assertIn("server speaks protocol '1999-01-01'", stderr)


if __name__ == "__main__":
    unittest.main()
