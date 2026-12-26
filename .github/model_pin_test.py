"""Behavior tests for the model_pin extension: directory pins record both
the model and the effective thinking depth in the plugin-owned table."""

import io
import json
import os
import runpy
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

PLUGIN = Path(__file__).resolve().parents[1] / "extensions/model_pin.py"


def drive(module, frames, user, child=False):
    stdin = io.StringIO("".join(json.dumps(frame) + "\n" for frame in frames))
    stdout, stderr = io.StringIO(), io.StringIO()
    env = {
        "YAK_USER_PATH": str(user),
        "YAK_SUBAGENT_DEPTH": "1" if child else "0",
    }
    with patch.dict(os.environ, env, clear=True), \
            patch.object(sys, "stdin", stdin), \
            patch.object(sys, "stdout", stdout), \
            patch.object(sys, "stderr", stderr):
        module["main"]()
    replies = [json.loads(line) for line in stdout.getvalue().splitlines()]
    return replies, stderr.getvalue()


def pins_file(user):
    return Path(user) / "extensions" / "model_pin" / "pins.json"


def read_pins(user):
    return json.loads(pins_file(user).read_text(encoding="utf-8"))


class ModelPinTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(PLUGIN))
        self.tmp = tempfile.TemporaryDirectory(prefix="yak-model-pin-")
        self.addCleanup(self.tmp.cleanup)
        self.user = Path(self.tmp.name) / "user"
        self.cwd = str(Path(self.tmp.name) / "work")

    def test_agent_start_records_model_and_effective_thinking(self):
        replies, stderr = drive(self.module, [
            {"id": 1, "type": "initialize"},
            {"id": 2, "type": "event", "name": "agent_start",
             "params": {"cwd": self.cwd, "model": "mock/m"},
             "context": {"thinking": "high"}},
            {"id": 3, "type": "shutdown"},
        ], self.user)
        self.assertEqual(stderr, "")
        self.assertEqual(replies[0]["result"]["events"], ["agent_start"])
        self.assertEqual(read_pins(self.user), {
            self.cwd: {"model": "mock/m", "thinking": "high"},
        })

    def test_explicit_model_default_is_null_and_survives_an_older_host(self):
        drive(self.module, [
            {"id": 1, "type": "initialize"},
            {"id": 2, "type": "event", "name": "agent_start",
             "params": {"cwd": self.cwd, "model": "mock/m"},
             "context": {"thinking": None}},
            {"id": 3, "type": "event", "name": "agent_start",
             "params": {"cwd": self.cwd, "model": "mock/next"}},
            {"id": 4, "type": "shutdown"},
        ], self.user)
        self.assertEqual(read_pins(self.user), {
            self.cwd: {"model": "mock/next", "thinking": None},
        })

    def test_a_legacy_string_pin_migrates_without_touching_other_entries(self):
        path = pins_file(self.user)
        path.parent.mkdir(parents=True)
        other = str(Path(self.tmp.name) / "other")
        path.write_text(json.dumps({self.cwd: "mock/old", other: "mock/other"}), encoding="utf-8")
        drive(self.module, [
            {"id": 1, "type": "initialize"},
            {"id": 2, "type": "event", "name": "agent_start",
             "params": {"cwd": self.cwd, "model": "mock/new"},
             "context": {"thinking": "low"}},
            {"id": 3, "type": "shutdown"},
        ], self.user)
        self.assertEqual(read_pins(self.user), {
            self.cwd: {"model": "mock/new", "thinking": "low"},
            other: "mock/other",
        })

    def test_a_subagent_task_cannot_change_the_directory_pin(self):
        replies, stderr = drive(self.module, [
            {"id": 1, "type": "initialize"},
            {"id": 2, "type": "event", "name": "agent_start",
             "params": {"cwd": self.cwd, "model": "mock/child"},
             "context": {"thinking": "high"}},
            {"id": 3, "type": "shutdown"},
        ], self.user, child=True)
        self.assertEqual(stderr, "")
        self.assertEqual(replies[0]["result"]["events"], [])
        self.assertFalse(pins_file(self.user).exists())

    def test_a_broken_table_is_reported_on_stderr(self):
        path = pins_file(self.user)
        path.parent.mkdir(parents=True)
        path.write_text("{broken", encoding="utf-8")
        _, stderr = drive(self.module, [
            {"id": 1, "type": "initialize"},
            {"id": 2, "type": "event", "name": "agent_start",
             "params": {"cwd": self.cwd, "model": "mock/m"},
             "context": {"thinking": "high"}},
            {"id": 3, "type": "shutdown"},
        ], self.user)
        self.assertIn("model_pin: error:", stderr)
        self.assertIn("does not parse", stderr)


if __name__ == "__main__":
    unittest.main()
