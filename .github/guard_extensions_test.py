import contextlib
import io
import json
import os
import runpy
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1] / "extensions"


def drive(module, frames):
    """Run an extension's stdio loop over in-memory frames, returning the
    replies it wrote (one JSON object per line)."""
    stdin = io.StringIO("".join(json.dumps(frame) + "\n" for frame in frames))
    stdout = io.StringIO()
    with patch.object(sys, "stdin", stdin), patch.object(sys, "stdout", stdout):
        module["main"]()
    return [json.loads(line) for line in stdout.getvalue().splitlines()]


class RepeatGuardTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "repeat_guard.py"))
        self.remind_at = self.module["REMIND_AT"]

    def call(self, mid, args, tool="read"):
        return {"id": mid, "type": "event", "name": "tool_call",
                "params": {"tool": tool, "args": args}}

    def test_the_nth_identical_call_is_denied_with_the_reminder(self):
        module = self.module
        frames = [{"id": 1, "type": "initialize"}]
        frames += [self.call(2 + i, {"path": "a.txt"}) for i in range(self.remind_at)]
        replies = drive(module, frames)
        self.assertEqual(replies[0]["result"]["events"], ["input", "tool_call"])
        for previous in replies[1:-1]:
            self.assertIsNone(previous["result"])
        verdict = replies[-1]["result"]
        self.assertEqual(verdict["decision"], "deny")
        self.assertIn("identical read call repeated %d times" % self.remind_at,
                      verdict["reason"])
        self.assertIn('"path": "a.txt"', verdict["reason"])

    def test_key_order_does_not_hide_a_repeat(self):
        module = self.module
        args = [{"a": 1, "b": 2}, {"b": 2, "a": 1}]
        frames = [{"id": 1, "type": "initialize"}]
        frames += [self.call(2 + i, args[i % 2]) for i in range(self.remind_at)]
        replies = drive(module, frames)
        self.assertEqual(replies[-1]["result"]["decision"], "deny")

    def test_a_different_call_or_a_new_input_resets_the_streak(self):
        module = self.module
        frames = [{"id": 1, "type": "initialize"}]
        frames += [self.call(2 + i, {"path": "a.txt"}) for i in range(self.remind_at - 1)]
        frames.append(self.call(50, {"path": "b.txt"}))
        frames.append({"id": 51, "type": "event", "name": "input", "params": {}})
        frames += [self.call(52 + i, {"path": "a.txt"}) for i in range(self.remind_at - 1)]
        replies = drive(module, frames)
        self.assertTrue(all(reply["result"] is None for reply in replies[1:]),
                        replies[1:])


class StopGuardTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "stop_guard.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.user = os.path.join(self.scratch.name, "user")
        self.cwd = self.scratch.name

    def test_goal_and_continue_round_carry_the_goal_and_the_last_answer(self):
        module = self.module
        state = {}
        module["handle"]({"type": "initialize", "id": 1,
                          "params": {"user_dir": self.user}}, state)
        set_reply = module["handle"]({"type": "run_command", "id": 2, "name": "goal",
                                      "args": "ship the release notes",
                                      "context": {"cwd": self.cwd}}, state)
        self.assertIn("goal set", set_reply)
        module["handle"]({"type": "event", "id": 3, "name": "agent_end",
                          "params": {"cwd": self.cwd, "final_text": "notes drafted"}}, state)
        go = module["handle"]({"type": "run_command", "id": 4, "name": "go",
                               "args": "check the links", "context": {"cwd": self.cwd}}, state)
        self.assertIn("ship the release notes", go["task"])
        self.assertIn("notes drafted", go["task"])
        self.assertIn("check the links", go["task"])
        self.assertIn("DONE:", go["task"])
        saved = os.path.join(self.user, "extensions", "stop_guard", "goals.json")
        self.assertTrue(os.path.isfile(saved), "the goal persists in the plugin home")

    def test_a_subagent_agent_end_does_not_touch_the_goal(self):
        module = self.module
        state = {}
        module["handle"]({"type": "initialize", "id": 1,
                          "params": {"user_dir": self.user}}, state)
        module["handle"]({"type": "run_command", "id": 2, "name": "goal",
                          "args": "parent work", "context": {"cwd": self.cwd}}, state)
        state["by_cwd"][self.cwd]["last"] = "parent answer"
        with patch.dict(os.environ, {"YAK_SUBAGENT_DEPTH": "1"}):
            module["handle"]({"type": "event", "id": 3, "name": "agent_end",
                              "params": {"cwd": self.cwd, "final_text": "child answer"}},
                             state)
        self.assertEqual(state["by_cwd"][self.cwd]["last"], "parent answer")

    def test_a_corrupt_goal_file_is_moved_aside_not_overwritten(self):
        module = self.module
        home = os.path.join(self.user, "extensions", "stop_guard")
        os.makedirs(home)
        path = os.path.join(home, "goals.json")
        with open(path, "w", encoding="utf-8") as f:
            f.write("{not json")
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            loaded = module["load"](self.user)
        self.assertEqual(loaded, {})
        self.assertTrue(os.path.isfile(path + ".corrupt"))
        self.assertIn("corrupt", stderr.getvalue())


class ReviewGateTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "review_gate.py"))

    def test_a_clean_tree_reports_nothing_to_review(self):
        completed = subprocess.CompletedProcess(args=[], returncode=0,
                                                stdout="", stderr="")
        with patch("subprocess.run", return_value=completed):
            diff, error = self.module["git_diff"]("/tmp")
        self.assertIsNone(diff)
        self.assertIn("no uncommitted changes", error)

    def test_an_oversized_diff_is_cut_and_the_cut_is_stated(self):
        lines = "\n".join("+line %d" % i for i in range(self.module["MAX_DIFF_LINES"] + 50))
        completed = subprocess.CompletedProcess(args=[], returncode=0,
                                                stdout=lines, stderr="")
        with patch("subprocess.run", return_value=completed):
            diff, error = self.module["git_diff"]("/tmp")
        self.assertIsNone(error)
        self.assertTrue(diff.startswith("+line 0"))
        self.assertIn("(the diff was truncated", diff)
        self.assertEqual(len(diff.splitlines()) - 1, self.module["MAX_DIFF_LINES"])

    def test_the_child_runs_read_only_and_its_result_event_is_the_verdict(self):
        completed = subprocess.CompletedProcess(
            args=[], returncode=0,
            stdout='{"type":"result","text":"ship it"}\n', stderr="")
        with patch("subprocess.run", return_value=completed) as run:
            verdict = self.module["review_child"]("+diff", "auth paths", "mock/model")
        self.assertEqual(verdict, "ship it")
        argv = run.call_args[0][0]
        self.assertEqual(argv[argv.index("--tools") + 1], "read")
        self.assertIn("--no-session", argv)
        self.assertIn("mock/model", argv)
        self.assertIn("auth paths", argv[-1])

    def test_an_agent_start_records_the_model_for_the_child(self):
        state = {}
        module = self.module
        module["handle"]({"type": "initialize", "id": 1}, state)
        with patch.dict(os.environ, {"YAK_REVIEW_MODEL": ""}):
            module["handle"]({"type": "event", "name": "agent_start",
                              "params": {"model": "session/model"}}, state)
        self.assertEqual(state["model"], "session/model")
        with patch.dict(os.environ, {"YAK_REVIEW_MODEL": "cheap/reviewer"}):
            module["handle"]({"type": "event", "name": "agent_start",
                              "params": {"model": "session/model"}}, state)
        self.assertEqual(state["model"], "cheap/reviewer")


if __name__ == "__main__":
    unittest.main()
