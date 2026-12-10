import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

EXT = Path(__file__).resolve().parents[1] / "examples" / "extensions"
NODE = shutil.which("node")


def node_available():
    if not NODE:
        return False
    return subprocess.run([NODE, "--version"], capture_output=True).returncode == 0


class NodeExtensionCase(unittest.TestCase):
    """Drive one node extension over its stdio protocol, with a helper that
    answers interleaved `model_request` frames the way the host does."""

    def setUp(self):
        self.scratch = tempfile.TemporaryDirectory(prefix="yak-js-ext-")
        self.root = Path(self.scratch.name)
        self.proc = subprocess.Popen(
            [NODE, str(self.script)],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, text=True)

    def tearDown(self):
        try:
            self.proc.stdin.write('{"type": "shutdown"}\n')
            self.proc.stdin.flush()
            self.proc.stdin.close()
            self.proc.wait(timeout=20)
        except (subprocess.TimeoutExpired, OSError):
            self.proc.kill()
        finally:
            self.scratch.cleanup()

    def send(self, frame):
        self.proc.stdin.write(json.dumps(frame) + "\n")
        self.proc.stdin.flush()

    def read(self):
        line = self.proc.stdout.readline()
        assert line, "extension closed its stdout"
        return json.loads(line)

    def initialize(self, user_dir=None):
        params = {"cwd": str(self.root)}
        if user_dir is not None:
            params["user_dir"] = str(user_dir)
        self.send({"id": 1, "type": "initialize", "v": 1, "params": params})
        return self.read()

    def call(self, name, args, on_model=None):
        """One call_tool; `on_model(frame)` answers an interleaved
        model_request when the extension asks the host for a round."""
        self.send({"id": 2, "type": "call_tool", "v": 1, "name": name, "args": args})
        return self.read_until_reply(2, on_model)

    def read_until_reply(self, rid, on_model=None):
        while True:
            frame = self.read()
            if frame.get("id") == rid and "type" not in frame:
                return frame
            if on_model is not None and frame.get("type") == "model_request":
                on_model(frame)


@unittest.skipUnless(node_available(), "node not available")
class CompactModelTests(NodeExtensionCase):
    def setUp(self):
        self.script = EXT / "compact_model.js"
        super().setUp()

    def compact_event(self, params, context=None, user_dir=None, on_model=None):
        self.initialize(user_dir=user_dir)
        frame = {"id": 7, "type": "event", "v": 1, "name": "compact",
                 "params": params}
        if context is not None:
            frame["context"] = context
        self.send(frame)
        lanes = []
        while True:
            r = self.read()
            if r.get("type") == "lane":
                lanes.append(r)
                continue
            if r.get("type") == "model_request":
                assert on_model is not None, "extension asked for a model round"
                on_model(r)
                continue
            return r, lanes

    def test_mounts_no_tools_and_subscribes_to_compact_only(self):
        init = self.initialize()
        self.assertEqual(init["result"]["tools"], [])
        self.assertEqual(init["result"]["events"], ["compact"])

    def test_full_replacement_reads_the_thread_and_claims_the_compaction(self):
        user_dir = self.root / "user"
        threads = user_dir / "threads"
        threads.mkdir(parents=True)
        turns = [
            {"id": "t1", "prompt": "fix the failing test",
             "response": "Fixed by removing the stale import in core.rs.",
             "messages": [
                 {"role": "user", "text": "fix the failing test",
                  "attachments": [{"mime_type": "image/png", "path": "/tmp/shot.png"}]},
                 {"role": "assistant", "text": "Reading the failure first.",
                  "tool_calls": [{"id": "c1", "name": "bash",
                                  "arguments": {"command": "cargo test core"}}]},
                 {"role": "tool_result", "call_id": "c1", "name": "bash",
                  "content": "test core::import ... FAILED\nsecond line dropped"},
                 {"role": "tool_result", "call_id": "c2", "name": "edit",
                  "content": "refused: read-only tier",
                  "error": "refused"},
                 {"role": "assistant", "text": "Fixed by removing the stale import in core.rs.",
                  "tool_calls": []},
             ]},
            {"id": "sibling", "parent": "t1", "prompt": "abandoned branch",
             "response": "this turn left the active branch"},
            {"id": "t2", "parent": "t1", "prompt": "now commit it",
             "response": "Committed as 'fix core import'.",
             "messages": [
                 {"role": "summary", "text": "earlier work: setup"},
                 {"role": "user", "text": "now commit it"},
                 {"role": "assistant", "text": "Committed as 'fix core import'.",
                  "tool_calls": []},
             ]},
        ]
        with (threads / "01H.jsonl").open("w") as f:
            for t in turns:
                f.write(json.dumps(t) + "\n")
        seen_prompts = []

        def answer(frame):
            seen_prompts.append(frame["params"]["prompt"])
            self.send({"id": frame["id"],
                       "result": {"text": "## Goal\nFix the failing test and commit it.\n"
                                           "## State\ncore.rs import removed, committed."}})

        reply, lanes = self.compact_event(
            {"reason": "trigger", "trigger_tokens": 64000, "keep_recent_tokens": 20000},
            context={"thread": "01H", "cwd": str(self.root)},
            user_dir=user_dir, on_model=answer)
        self.assertEqual(reply["result"]["decision"], "compact")
        self.assertIn("## Goal", reply["result"]["summary"])
        # the summary was built from the active branch only: the abandoned
        # sibling turn is absent from the prompt the model saw
        prompt = seen_prompts[0]
        # full wire fidelity: user text, the tool call with its arguments,
        # each tool result's first line, an error marker, an attachment by
        # reference (never its bytes), and a previous summary folded in place
        self.assertIn("fix the failing test", prompt)
        self.assertIn("[tool call bash {\"command\":\"cargo test core\"}]", prompt)
        self.assertIn("[bash] test core::import ... FAILED", prompt)
        self.assertIn("[edit [error]] refused: read-only tier", prompt)
        self.assertIn("[attachment image/png /tmp/shot.png]", prompt)
        self.assertNotIn("second line dropped", prompt)
        self.assertIn("## earlier summary\nearlier work: setup", prompt)
        self.assertIn("Committed as", prompt)
        # the abandoned sibling is not part of the active branch
        self.assertNotIn("abandoned branch", prompt)
        # lane chrome reported the work while it ran
        self.assertTrue(any("compacting" in l["text"] for l in lanes), lanes)

    def test_a_model_error_fails_open_to_the_builtin_summarizer(self):
        user_dir = self.root / "user"
        threads = user_dir / "threads"
        threads.mkdir(parents=True)
        (threads / "01H.jsonl").write_text(
            json.dumps({"id": "t1", "prompt": "p", "response": "r"}) + "\n")
        reply, _ = self.compact_event(
            {"reason": "manual"},
            context={"thread": "01H"},
            user_dir=user_dir,
            on_model=lambda f: self.send({"id": f["id"], "error": "provider 500"}))
        self.assertIsNone(reply["result"], "fail-open: the builtin summarizer runs")

    def test_no_thread_and_no_dropped_results_stays_hands_off(self):
        reply, _ = self.compact_event({"reason": "manual"}, context={"thread": None})
        self.assertIsNone(reply["result"])

    def test_dropped_results_ride_the_prompt_without_a_thread(self):
        seen = []

        def answer(frame):
            seen.append(frame["params"]["prompt"])
            self.send({"id": frame["id"], "result": {"text": "digest summary"}})

        reply, _ = self.compact_event(
            {"reason": "overflow",
             "dropped_tool_results": [{"tool": "bash", "summary": "3 files written"}]},
            context={"thread": None},
            on_model=answer)
        self.assertEqual(reply["result"]["decision"], "compact")
        self.assertIn("bash: 3 files written", seen[0])


@unittest.skipUnless(node_available(), "node not available")
class WebsearchJsTests(NodeExtensionCase):
    def setUp(self):
        self.script = EXT / "websearch-js.js"
        super().setUp()

    def test_mounts_an_exec_tier_web_search_tool(self):
        tools = self.initialize()["result"]["tools"]
        self.assertEqual([t["name"] for t in tools], ["web_search"])
        # a web tool rides exec-tier: the read-only parallel batch is for
        # local reads, never network access
        self.assertEqual(tools[0]["tier"], "exec")

    def test_unknown_tool_is_a_named_error(self):
        reply = self.call("nope", {})
        self.assertIn("unknown tool", reply["error"])

    def test_an_empty_query_fails_before_any_engine_runs(self):
        reply = self.call("web_search", {"query": "   "})
        self.assertTrue(reply["result"].startswith("error: empty query"))


if __name__ == "__main__":
    unittest.main()
