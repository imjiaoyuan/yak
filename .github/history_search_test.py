"""history_search resident: history.jsonl search, pagination, protocol."""
import faulthandler
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

# CI hangs must fail loudly with thread tracebacks, not block the for-test loop
faulthandler.dump_traceback_later(240, exit=True)

PLUGIN = Path(__file__).resolve().parents[1] / "extensions" / "history_search.py"
SIDECAR = Path(__file__).resolve().parents[1] / "extensions" / "history_search.yak.json"

HISTORY = "\n".join([
    json.dumps({"ts": "2026-12-26 10:00:00", "text": "cargo build --release"}),
    json.dumps({"ts": "2026-12-27 09:00:00", "text": "cargo test\nwith extra line"}),
    "not json at all",
    "",
    json.dumps({"ts": "2026-12-28 08:30:00", "text": "git commit -m 'fix 历史检索'"}),
]) + "\n"


class Resident:
    def __init__(self, user_dir):
        self.proc = subprocess.Popen(
            [sys.executable, str(PLUGIN)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True, encoding="utf-8",
            cwd=tempfile.mkdtemp())
        self.send({"id": 0, "type": "initialize", "params": {"user_dir": user_dir}})
        self.handshake = self.recv()["result"]

    def send(self, frame):
        self.proc.stdin.write(json.dumps(frame) + "\n")
        self.proc.stdin.flush()

    def recv(self, timeout=60):
        line = self.proc.stdout.readline()
        assert line, f"plugin closed stdout: {self.proc.stderr.read()}"
        return json.loads(line)

    def query(self, mid, **args):
        self.send({"id": mid, "type": "call_tool", "name": "history_search", "args": args})
        return self.recv()

    def close(self):
        self.send({"type": "shutdown"})
        self.proc.stdin.close()
        assert self.proc.wait(timeout=30) == 0, self.proc.stderr.read()
        self.proc.stdout.close()
        self.proc.stderr.close()


class HistorySearchTests(unittest.TestCase):
    def setUp(self):
        self.user_dir = tempfile.mkdtemp()
        Path(self.user_dir, "history.jsonl").write_text(HISTORY, encoding="utf-8")
        self.resident = Resident(self.user_dir)

    def tearDown(self):
        self.resident.close()

    def test_handshake_matches_the_sidecar_catalog_and_stays_pure(self):
        declared = json.loads(SIDECAR.read_text(encoding="utf-8"))["lazy"]["tools"][0]
        tool = self.resident.handshake["tools"][0]
        self.assertEqual(self.resident.handshake.get("commands", []), [])
        self.assertEqual(self.resident.handshake.get("events", []), [])
        self.assertIsNone(self.resident.handshake.get("system"))
        self.assertFalse(self.resident.handshake.get("gate", False))
        self.assertEqual(tool["name"], declared["name"])
        self.assertEqual(tool["tier"], declared["tier"])
        self.assertEqual(tool["parameters"], declared["parameters"])
        self.assertNotIn("keywords", tool, "keywords are manifest-only search metadata")

    def test_terms_match_text_and_timestamps_newest_first(self):
        result = self.resident.query(1, query="cargo")["result"]
        self.assertIn("2 match(es)", result)
        self.assertIn("1 malformed line(s) skipped", result)
        self.assertLess(result.index("#2"), result.index("#3"), result)
        self.assertIn("cargo test ⏎ with extra line", result)
        result = self.resident.query(2, query="2026-12-28")["result"]
        self.assertIn("fix 历史检索", result)
        result = self.resident.query(3, query="历史")["result"]
        self.assertIn("1 match(es)", result)

    def test_all_terms_are_required_and_empty_query_browses(self):
        result = self.resident.query(4, query="cargo release")["result"]
        self.assertIn("1 match(es)", result)
        self.assertIn("--release", result)
        result = self.resident.query(5, query="cargo 历史检索")["result"]
        self.assertIn("0 match(es)", result)
        result = self.resident.query(6, limit=2)["result"]
        self.assertIn("[matches 1-2 of 3; next_offset: 2]", result)
        self.assertIn("#1", result)
        self.assertNotIn("#3", result)

    def test_pagination_offset_and_bounds_are_explicit(self):
        result = self.resident.query(7, offset=2)["result"]
        self.assertIn("#3", result)
        self.assertNotIn("next_offset", result)
        result = self.resident.query(8, offset=9)["result"]
        self.assertIn("offset 9 is past the 3 matches", result)

    def test_invalid_arguments_and_unknown_tools_fail_loudly(self):
        for args in ({"unknown": 1}, {"limit": 0}, {"limit": 51}, {"limit": True},
                     {"offset": -1}, {"offset": 0.5}, {"query": 5}):
            with self.subTest(args=args):
                reply = self.resident.query(9, **args)
                self.assertIn("error", reply, args)
        self.resident.send({"id": 10, "type": "call_tool", "name": "other", "args": {}})
        self.assertIn("unknown tool", self.resident.recv()["error"])

    def test_missing_history_file_is_an_explicit_empty_state(self):
        resident = Resident(tempfile.mkdtemp())
        try:
            result = resident.query(11)["result"]
            self.assertIn("no REPL history recorded yet", result)
        finally:
            resident.close()


if __name__ == "__main__":
    unittest.main()
