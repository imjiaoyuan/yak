import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

EXT = Path(__file__).resolve().parents[1] / "examples" / "extensions" / "jq"


class JqExtensionTests(unittest.TestCase):
    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="yak-jq-")
        self.root = Path(self.scratch.name)

    def tearDown(self):
        self.scratch.cleanup()

    def drive(self, frames):
        proc = subprocess.Popen([sys.executable, str(EXT)],
                                stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, text=True)
        try:
            replies = []
            for frame in frames:
                proc.stdin.write(json.dumps(frame) + "\n")
                proc.stdin.flush()
                replies.append(json.loads(proc.stdout.readline()))
            proc.stdin.write('{"type": "shutdown"}\n')
            proc.stdin.flush()
            proc.stdin.close()
            proc.wait(timeout=20)
            return replies
        finally:
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                if stream is not None and not stream.closed:
                    stream.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()

    def write(self, name, text):
        p = self.root / name
        p.write_text(text, encoding="utf-8")
        return p

    def call(self, path, query, cwd=None, **extra):
        frames = [{"type": "initialize", "id": 1, "v": 1},
                  {"type": "call_tool", "id": 2, "v": 1, "name": "jq",
                   "args": {"path": path, "filter": query, **extra},
                   "params": {"cwd": str(cwd or self.root)}}]
        return self.drive(frames)[1]

    def test_mounts_one_read_tier_tool(self):
        tools = self.drive([{"type": "initialize", "id": 1, "v": 1}])[0]["result"]["tools"]
        self.assertEqual([t["name"] for t in tools], ["jq"])
        self.assertEqual(tools[0]["tier"], "read")

    def test_queries_whole_file_json_by_key_path(self):
        self.write("data.json", '{"items": [{"n": 1}, {"n": 2}]}')
        self.assertEqual(self.call("data.json", ".items[1].n")["result"], "2")

    def test_queries_jsonl_line_by_line_with_continuation_note(self):
        self.write("log.jsonl", "\n".join(json.dumps({"lvl": "info" if i == 0 else "err", "i": i})
                                          for i in range(150)))
        reply = self.call("log.jsonl", ".lvl")
        lines = reply["result"].split("\n\n[")
        self.assertEqual(len(lines[0].splitlines()), 100)
        # collection stops once the result cap is exceeded, so total reads 101
        self.assertIn("Showing 1-100 of 101 results. Use offset=101 to continue.", reply["result"])
        cont = self.call("log.jsonl", ".lvl", offset=101)
        self.assertNotIn("Use offset=", cont["result"])
        self.assertNotIn("info", cont["result"])

    def test_select_filters_by_jq_truthiness(self):
        self.write("rows.json", json.dumps([
            {"b": True, "n": 1}, {"b": False, "n": 0}, {"b": True, "n": 2}]))
        self.assertEqual(self.call("rows.json", ".[] | select(.b)")["result"],
                         '{"b":true,"n":1}\n{"b":true,"n":2}')

    def test_collect_and_builtins_report_shape(self):
        self.write("d.json", '[1, 2]')
        self.assertEqual(self.call("d.json", "[.[]]")["result"], "[1,2]")
        self.assertEqual(self.call("d.json", "length")["result"], "2")
        self.assertEqual(self.call("d.json", "type")["result"], '"array"')

    def test_try_suppresses_a_stage_error(self):
        self.write("d.json", '3')
        self.assertEqual(self.call("d.json", ".[]?")["result"], "(no results)")

    def test_a_bad_filter_is_a_named_error(self):
        self.write("d.json", "{}")
        err = self.call("d.json", ".a |")["error"]
        self.assertIn("invalid jq filter", err)
        self.assertIn("supported:", err)

    def test_a_non_json_file_refuses_instead_of_guessing(self):
        self.write("d.txt", "just prose\nmore prose\n")
        self.assertIn("not valid JSON", self.call("d.txt", ".")["error"])

    def test_a_missing_file_is_cannot_read(self):
        self.assertTrue(self.call("nope.json", ".")["error"].startswith("cannot read"))

    def test_an_oversized_file_is_refused_not_loaded(self):
        p = self.root / "big.json"
        p.write_bytes(b"[" + b"1," * (3 * 1024 * 1024) + b"1]")
        self.assertIn("exceeds", self.call("big.json", ".")["error"])

    def test_relative_paths_resolve_against_the_call_cwd(self):
        os.makedirs(self.root / "sub")
        self.write("sub/deep.json", '{"v": 9}')
        reply = self.call("deep.json", ".v", cwd=self.root / "sub")
        self.assertEqual(reply["result"], "9")

    def test_unknown_tools_are_protocol_errors(self):
        reply = self.drive([{"type": "initialize", "id": 1, "v": 1},
                            {"type": "call_tool", "id": 2, "v": 1,
                             "name": "nope", "args": {}}])[1]
        self.assertIn("unknown tool", reply["error"])


if __name__ == "__main__":
    unittest.main()
