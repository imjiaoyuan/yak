import contextlib
import io
import json
import os
import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1] / "extensions"


class AutolintTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "autolint.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.path = os.path.join(self.scratch.name, "sample.py")
        with open(self.path, "w", encoding="utf-8") as f:
            f.write("x = 1\n")

    def completed(self, returncode, stderr=""):
        return subprocess.CompletedProcess(args=[], returncode=returncode,
                                           stdout="", stderr=stderr)

    def test_a_failing_check_appends_its_diagnostics_to_the_result(self):
        module = self.module
        with patch("shutil.which", return_value="/usr/bin/ruff"), \
                patch("subprocess.run", return_value=self.completed(1, "would reformat")):
            reply = module["handle"]({
                "type": "event", "name": "tool_result",
                "params": {"tool": "write", "args": {"path": self.path},
                           "content": "wrote it"},
            })
        self.assertIn("wrote it", reply["content"])
        self.assertIn("[autolint] ruff would reformat", reply["content"])
        self.assertIn("would reformat", reply["content"])

    def test_a_clean_check_leaves_the_result_untouched(self):
        module = self.module
        with patch("shutil.which", return_value="/usr/bin/ruff"), \
                patch("subprocess.run", return_value=self.completed(0)):
            reply = module["handle"]({
                "type": "event", "name": "tool_result",
                "params": {"tool": "edit", "args": {"path": self.path},
                           "content": "wrote it"},
            })
        self.assertIsNone(reply)

    def test_an_errored_result_or_another_tool_is_ignored(self):
        module = self.module
        for params in (
            {"tool": "write", "is_error": True, "args": {"path": self.path}, "content": "boom"},
            {"tool": "read", "args": {"path": self.path}, "content": "contents"},
        ):
            self.assertIsNone(module["handle"]({
                "type": "event", "name": "tool_result", "params": params}))

    def test_no_installed_formatter_is_a_quiet_no_op(self):
        module = self.module
        with patch("shutil.which", return_value=None):
            self.assertIsNone(module["lint"](self.path))


class CompactSummaryTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "compact_summary.py"))

    def test_dropped_tool_results_become_a_preserved_digest_block(self):
        reply = self.module["handle"]({
            "type": "event", "name": "compact",
            "params": {"dropped_tool_results": [
                {"tool": "read", "content": "first line\nsecond line"},
                {"tool": "bash", "content": "exit 1"},
                {"tool": "read", "content": "another first"},
            ]},
        })
        blocks = reply["preserved"]
        self.assertEqual(len(blocks), 1)
        self.assertIn("bash×1, read×2", blocks[0]["content"])
        self.assertIn("- read: first line", blocks[0]["content"])
        self.assertNotIn("second line", blocks[0]["content"])
        self.assertIn("- bash: exit 1", blocks[0]["content"])

    def test_an_empty_compact_event_adds_nothing(self):
        self.assertEqual(self.module["handle"](
            {"type": "event", "name": "compact", "params": {}}), {})
        self.assertIsNone(self.module["handle"](
            {"type": "event", "name": "turn_end", "params": {}}))

    def test_the_digest_is_bounded_and_the_cut_is_stated(self):
        dropped = [{"tool": "read", "content": "line %d" % i} for i in range(60)]
        blocks = self.module["handle"]({
            "type": "event", "name": "compact",
            "params": {"dropped_tool_results": dropped}})["preserved"]
        self.assertIn("and 20 more dropped results", blocks[0]["content"])


class SessionContextTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "session_context.py"))
        self.globals = self.module["section"].__globals__
        self.original_git = self.globals["git"]
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)

    def tearDown(self):
        self.globals["git"] = self.original_git

    def make_project(self, rules):
        project = Path(self.scratch.name) / "project"
        (project / ".git").mkdir(parents=True)
        if rules:
            rules_dir = project / ".yak" / "rules"
            rules_dir.mkdir(parents=True)
            for name, text in rules.items():
                (rules_dir / name).write_text(text, encoding="utf-8")
        return str(project)

    def fake_git(self):
        def git(args, cwd):
            if args[0] == "rev-parse":
                return "main"
            if args[0] == "status":
                return " M a.py"
            if args[0] == "log":
                return "Add rule" + chr(0) + "1 hour ago"
            return None
        return git

    def test_git_state_and_rules_make_the_section(self):
        project = self.make_project({"commit.md": "Keep commits small.",
                                     "style.md": "Use two spaces."})
        self.globals["git"] = self.fake_git()
        text = self.module["section"](project)
        self.assertTrue(text.startswith("<session-context>"))
        self.assertIn("git: main, 1 files changed", text)
        self.assertIn('last commit "Add rule" (1 hour ago)', text)
        self.assertIn("commit.md: Keep commits small.", text)
        self.assertIn("style.md: Use two spaces.", text)

    def test_commit_subject_and_age_share_one_git_process(self):
        calls = []
        fake = self.fake_git()

        def git(args, cwd):
            calls.append(args)
            return fake(args, cwd)

        self.globals["git"] = git
        text = self.module["git_line"](self.make_project({}))
        self.assertIn('last commit "Add rule" (1 hour ago)', text)
        self.assertEqual(len(calls), 3)
        self.assertEqual(calls[-1], ["log", "-1", "--format=%s%x00%cr"])

    def test_commit_record_handles_empty_and_carriage_return_subjects(self):
        project = self.make_project({})
        fake = self.fake_git()
        for subject in ("", "foo\rbar"):
            def git(args, cwd):
                return subject + chr(0) + "1 hour ago" if args[0] == "log" else fake(args, cwd)
            self.globals["git"] = git
            text = self.module["git_line"](project)
            if subject:
                self.assertIn('last commit "foo" (1 hour ago)', text)
            else:
                self.assertNotIn("last commit", text)

    def test_rules_are_capped_in_count_and_length(self):
        rules = {"r%d.md" % i: ("x" * 2000) for i in range(6)}
        project = self.make_project(rules)
        self.globals["git"] = lambda args, cwd: None
        body = self.module["section"](project)
        self.assertEqual(body.count(".md: "), self.module["MAX_RULES"])
        self.assertNotIn("x" * (self.module["MAX_RULE_CHARS"] + 1), body)
        self.assertLessEqual(len(body), self.module["MAX_SECTION_CHARS"] + 100)

    def test_nothing_to_say_means_no_section_and_a_note_on_stderr(self):
        project = self.make_project({})
        self.globals["git"] = lambda args, cwd: None
        self.assertIsNone(self.module["section"](project))
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            reply = self.module["handle"]({"type": "initialize",
                                           "params": {"cwd": project}})
        self.assertEqual(reply, {"events": []})
        self.assertIn("nothing to inject", stderr.getvalue())


class ModelHereTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "model_here"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.project = Path(self.scratch.name) / "project"
        (self.project / ".yak").mkdir(parents=True)
        (self.project / ".git").mkdir()
        self.config = self.project / ".yak" / "config.json"

    def run_here(self, arg, cwd):
        with patch.object(os, "getcwd", return_value=str(cwd)):
            return self.module["model_here"](arg)

    def test_pin_show_and_off_keep_siblings(self):
        self.config.write_text(json.dumps({"providers": {"p": {"kind": "openai-compat"}}}),
                               encoding="utf-8")
        self.assertIn("pinned mock/model", self.run_here("mock/model", self.project))
        root = json.loads(self.config.read_text(encoding="utf-8"))
        self.assertEqual(root["models"]["default"], "mock/model")
        self.assertIn("providers", root, "siblings in the project config survive")
        self.assertIn("pinned: mock/model", self.run_here("", self.project))
        self.assertIn("pin removed", self.run_here("off", self.project))
        root = json.loads(self.config.read_text(encoding="utf-8"))
        self.assertNotIn("models", root)
        self.assertIn("no pin", self.run_here("off", self.project))

    def test_no_project_directory_is_answered_not_guessed(self):
        bare = Path(self.scratch.name) / "bare"
        bare.mkdir()
        (bare / ".git").mkdir()
        self.assertIn("no .yak directory", self.run_here("mock/model", bare))


if __name__ == "__main__":
    unittest.main()
