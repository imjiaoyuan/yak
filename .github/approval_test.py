import contextlib
import io
import json
import os
import runpy
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1] / "extensions"


class ApprovalGateTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "approval" / "approval"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.user = Path(self.scratch.name) / "user"
        self.user.mkdir()
        self.project = Path(self.scratch.name) / "project"
        self.project.mkdir()
        (self.project / ".git").mkdir()
        self.write_user({})
        self.module["handle"]({"type": "initialize", "id": 1,
                               "params": {"user_dir": str(self.user)}})

    def write_user(self, agent):
        (self.user / "config.json").write_text(json.dumps({"agent": agent}), encoding="utf-8")

    def write_project(self, agent, where=None):
        root = Path(where) if where else self.project
        (root / ".yak").mkdir(parents=True, exist_ok=True)
        (root / ".yak" / "config.json").write_text(json.dumps({"agent": agent}),
                                                   encoding="utf-8")
        return root / ".yak" / "config.json"

    def gate(self, tool, tier, cwd=None, args=None):
        return self.module["handle"]({
            "type": "event", "name": "tool_call", "id": 2,
            "params": {"tool": tool, "tier": tier, "args": args or {}},
            "context": {"cwd": str(cwd or self.project)},
        })

    def command(self, args, cwd=None):
        return self.module["handle"]({
            "type": "run_command", "id": 3, "name": "approval", "args": args,
            "context": {"cwd": str(cwd or self.project)},
        })

    def test_a_session_override_switches_the_mode_until_reset(self):
        self.write_user({"approval": "exec"})
        self.assertEqual(self.gate("bash", "exec")["decision"], "ask")
        set_reply = self.command("off")
        self.assertIn("set to off for this session", set_reply)
        self.assertEqual(self.gate("bash", "exec")["decision"], "allow")
        summary = self.command("")
        self.assertIn("effective mode: off (session override)", summary)
        self.assertIn("/approval reset", summary)
        self.assertIn("override cleared", self.command("reset"))
        self.assertEqual(self.gate("bash", "exec")["decision"], "ask")
        self.assertIn("unknown /approval argument", self.command("loud"))

    def test_a_project_config_tightens_mode_and_tools(self):
        self.write_user({"approval": "off"})
        path = self.write_project({"approval": "exec", "tools": {"write": "prompt"}})
        self.assertEqual(self.gate("bash", "exec")["decision"], "ask")
        self.assertEqual(self.gate("read", "read")["decision"], "allow")
        write = self.gate("write", "write")
        self.assertEqual(write["decision"], "ask")
        self.assertIn(str(path), write["reason"], "the prompt names the project rule")
        summary = self.command("")
        self.assertIn("project config :", summary)
        self.assertIn("write (project)", summary)

    def test_a_project_allow_cannot_loosen_the_user_policy(self):
        self.write_user({"tools": {"bash": "deny", "edit": "prompt"}})
        self.write_project({"tools": {"bash": "allow", "edit": "allow", "fetch": "allow"}})
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            self.assertEqual(self.gate("bash", "exec")["decision"], "deny")
            self.assertEqual(self.gate("edit", "write")["decision"], "ask")
            self.assertEqual(self.gate("fetch", "exec")["decision"], "allow")
        logged = stderr.getvalue()
        self.assertIn("can only tighten", logged)
        for tool in ("bash", "edit", "fetch"):
            self.assertIn(f"tools.{tool} = 'allow'", logged)
        self.assertEqual(logged.count("can only tighten"), 3,
                         "each dropped project allow is named once, not per call")
        with contextlib.redirect_stderr(io.StringIO()):
            self.gate("bash", "exec")

    def test_the_project_walk_stops_at_the_git_root(self):
        self.write_user({"approval": "off"})
        # a config above the repository root is outside the project
        self.write_project({"approval": "write"}, where=Path(self.scratch.name))
        nested = self.project / "sub" / "dir"
        nested.mkdir(parents=True)
        self.assertEqual(self.gate("bash", "exec", cwd=nested)["decision"], "allow")
        # the repository's own .yak/config.json applies from a subdirectory
        self.write_project({"approval": "exec"})
        self.assertEqual(self.gate("bash", "exec", cwd=nested)["decision"], "ask")

    def test_the_session_override_beats_the_project_mode(self):
        self.write_user({"approval": "off"})
        self.write_project({"approval": "write"})
        self.assertEqual(self.gate("bash", "exec")["decision"], "ask")
        self.command("off")
        self.assertEqual(self.gate("bash", "exec")["decision"], "allow")

    def test_a_malformed_project_config_is_no_overlay(self):
        self.write_user({"approval": "off"})
        (self.project / ".yak").mkdir()
        (self.project / ".yak" / "config.json").write_text("{not json", encoding="utf-8")
        self.assertEqual(self.gate("bash", "exec")["decision"], "allow")


if __name__ == "__main__":
    unittest.main()
