"""compact_summary resident: model replacement, digest fallback, protocol."""
import faulthandler
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

# CI historically hangs a suite without a per-test timeout: fail loudly with
# thread tracebacks instead of blocking the for-test loop for an hour
faulthandler.dump_traceback_later(240, exit=True)

PLUGIN = Path(__file__).resolve().parents[1] / "extensions" / "compact_summary.py"

PREFIX = "user: fix the login bug\n\nassistant: reading auth.py\n\ntool result read: def login(user"


class Resident:
    def __init__(self, root):
        self.proc = subprocess.Popen(
            [sys.executable, str(PLUGIN)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, encoding="utf-8", cwd=root)

    def send(self, frame):
        self.proc.stdin.write(json.dumps(frame) + "\n")
        self.proc.stdin.flush()

    def recv(self, timeout=60):
        line = self.proc.stdout.readline()
        assert line, f"plugin closed stdout: {self.proc.stderr.read()}"
        return json.loads(line)

    def close(self):
        self.send({"type": "shutdown"})
        self.proc.stdin.close()
        assert self.proc.wait(timeout=30) == 0, self.proc.stderr.read()
        self.proc.stdout.close()
        self.proc.stderr.close()


def compact_frame(mid, prefix=PREFIX, dropped=True, instructions=None):
    params = {"reason": "trigger", "keep_recent_tokens": 500}
    if prefix is not None:
        params["dropped_prefix"] = prefix
    if dropped:
        params["dropped_tool_results"] = [
            {"call_id": "c1", "tool": "bash", "content": "cargo test\nall passed"},
            {"call_id": "c2", "tool": "read", "content": "x" * 200},
        ]
    if instructions:
        params["instructions"] = instructions
    return {"id": mid, "type": "event", "name": "compact", "params": params}


class CompactSummaryTests(unittest.TestCase):
    def setUp(self):
        self.resident = Resident(tempfile.mkdtemp())
        self.resident.send({"id": 1, "type": "initialize"})
        self.assertEqual(self.resident.recv()["result"], {"events": ["compact"]})

    def tearDown(self):
        self.resident.close()

    def test_model_round_replaces_the_summary_with_digest_preserved(self):
        self.resident.send(compact_frame("e1", instructions="keep the failing test name"))
        ask = self.resident.recv()
        self.assertEqual(ask["type"], "model_request")
        prompt = ask["params"]["prompt"]
        self.assertIn(PREFIX, prompt)
        self.assertIn("## Task", prompt)
        self.assertIn("keep the failing test name", prompt)
        self.assertNotIn("cargo test", prompt, "digest stays out of the summarizer prompt")
        self.resident.send({"id": ask["id"], "result": {"text": "folded summary\n"}})
        reply = self.resident.recv()
        self.assertEqual(reply["id"], "e1")
        result = reply["result"]
        self.assertEqual(result["decision"], "compact")
        self.assertEqual(result["summary"], "folded summary")
        digest = result["preserved"][0]["content"]
        self.assertIn("bash×1, read×1", digest)
        self.assertIn("cargo test", digest)

    def test_model_error_and_empty_text_fall_back_to_preserved_only(self):
        for outcome in ({"error": "no model attached"}, {"result": {"text": "  "}}):
            with self.subTest(outcome=outcome):
                self.resident.send(compact_frame("e2"))
                ask = self.resident.recv()
                self.resident.send({"id": ask["id"], **outcome})
                reply = self.resident.recv()
                self.assertEqual(reply["id"], "e2")
                self.assertNotIn("decision", reply["result"])
                digest = reply["result"]["preserved"][0]["content"]
                self.assertIn("bash×1", digest)

    def test_without_prefix_only_the_digest_replies_and_no_model_is_asked(self):
        self.resident.send(compact_frame("e3", prefix=None))
        reply = self.resident.recv()
        self.assertEqual(reply["id"], "e3")
        self.assertIn("preserved", reply["result"])
        self.resident.send({"id": 9, "type": "event", "name": "compact", "params": {}})
        self.assertEqual(self.resident.recv()["result"], {})

    def test_folds_are_processed_sequentially_with_one_round_each(self):
        self.resident.send(compact_frame("e4"))
        ask4 = self.resident.recv()
        self.resident.send(compact_frame("e5"))
        self.resident.send({"id": ask4["id"], "result": {"text": "folded"}})
        first = self.resident.recv()
        self.assertEqual(first["id"], "e4")
        self.assertEqual(first["result"]["decision"], "compact")
        ask5 = self.resident.recv()
        self.assertEqual(ask5["type"], "model_request")
        self.resident.send({"id": ask5["id"], "result": {"text": "second fold"}})
        second = self.resident.recv()
        self.assertEqual(second["id"], "e5")
        self.assertEqual(second["result"]["summary"], "second fold")

    def test_digest_cuts_to_the_first_line_with_marker(self):
        sys.path.insert(0, str(PLUGIN.parent))
        try:
            plugin = __import__("compact_summary")
            self.assertEqual(plugin.digest("first\nsecond"), "first")
            self.assertEqual(len(plugin.digest("x" * 500)), plugin.DIGEST_CHARS + 1)
            self.assertEqual(plugin.digest(""), "(empty)")
            self.assertEqual(plugin.summarizer_prompt("p", None).split("\n\n")[0], "p")
            self.assertNotIn("Additional focus", plugin.summarizer_prompt("p", None))
        finally:
            sys.path.pop(0)
            sys.modules.pop("compact_summary", None)


if __name__ == "__main__":
    unittest.main()
