"""Offline checks for webfetch's per-call model context."""
import io
import json
from pathlib import Path
import runpy
import unittest
from unittest.mock import patch


class WebContextTests(unittest.TestCase):
    def run_frames(self, frames):
        module = runpy.run_path(str(Path(__file__).resolve().parents[1] / "extensions/webfetch"))
        namespace = module["main"].__globals__
        models = []

        def fetch(_args):
            models.append(namespace["DEEPSEEK_MODEL"]["on"])
            return "local result", None

        output = io.StringIO()
        with patch.dict(namespace, {"webfetch": fetch, "deepseek_key": lambda _: None}), \
                patch("sys.stdin", io.StringIO("".join(json.dumps(frame) + "\n" for frame in frames))), \
                patch("sys.stdout", output):
            module["main"]()
        return [json.loads(line) for line in output.getvalue().splitlines()], models

    def test_initialization_does_not_subscribe_to_model_events(self):
        replies, models = self.run_frames([
            {"id": 1, "type": "initialize", "params": {}},
        ])
        self.assertEqual(replies[0]["result"]["events"], [])
        self.assertEqual(models, [])

    def test_first_call_uses_context_without_agent_start(self):
        _, models = self.run_frames([
            {"id": 1, "type": "initialize", "params": {}},
            {"id": 2, "type": "call_tool", "name": "webfetch", "args": {},
             "context": {"model": "deepseek/example"}},
        ])
        self.assertEqual(models, [True])

    def test_model_switch_does_not_keep_previous_deepseek_mode(self):
        _, models = self.run_frames([
            {"id": 1, "type": "initialize", "params": {}},
            {"id": 2, "type": "call_tool", "name": "webfetch", "args": {},
             "context": {"model": "deepseek/example"}},
            {"id": 3, "type": "call_tool", "name": "webfetch", "args": {},
             "context": {"model": "other/example"}},
        ])
        self.assertEqual(models, [True, False])


if __name__ == "__main__":
    unittest.main()
