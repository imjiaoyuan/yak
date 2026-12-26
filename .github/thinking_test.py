"""Behavior tests for the thinking extension's /thinking command."""

import io
import json
import runpy
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

PLUGIN = Path(__file__).resolve().parents[1] / "extensions/thinking.py"


def drive(module, frames):
    stdin = io.StringIO("".join(json.dumps(frame) + "\n" for frame in frames))
    stdout = io.StringIO()
    with patch.object(sys, "stdin", stdin), patch.object(sys, "stdout", stdout):
        module["main"]()
    return [json.loads(line) for line in stdout.getvalue().splitlines()]


class ThinkingCommandTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(PLUGIN))

    def test_initialize_advertises_thinking_and_bare_command_opens_picker(self):
        replies = drive(self.module, [
            {"id": 1, "type": "initialize"},
            {"id": 2, "type": "run_command", "name": "thinking", "args": "",
             "context": {"thinking": "high"}},
            {"id": 3, "type": "shutdown"},
        ])
        self.assertEqual(replies[0]["result"]["commands"], ["thinking"])
        self.assertEqual(replies[1]["result"], {"action": "thinking"})

    def test_level_and_off_commands_return_host_actions(self):
        for arg, level in (("minimal", "minimal"), ("high", "high"),
                           ("xhigh", "xhigh"), ("off", "off"),
                           (" default ", "off")):
            result = self.module["command"](arg, {})
            self.assertEqual(result, {"action": "thinking", "level": level}, arg)

    def test_invalid_command_reports_usage_and_the_current_level(self):
        text = self.module["command"]("turbo", {"thinking": "low"})
        self.assertIsInstance(text, str)
        self.assertIn("usage: /thinking", text)
        self.assertIn("current: low", text)
        text = self.module["command"]("turbo", {})
        self.assertIn("current: model default", text)


if __name__ == "__main__":
    unittest.main()
