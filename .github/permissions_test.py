import contextlib
import io
import json
import runpy
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1] / "extensions"


class PermissionsGateTests(unittest.TestCase):
    def setUp(self):
        self.module = runpy.run_path(str(ROOT / "permissions.py"))
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.root = Path(self.scratch.name)
        self.user = self.root / "user"
        self.user.mkdir()
        self.project = self.root / "project"
        (self.project / "src" / "secret").mkdir(parents=True)
        (self.project / ".git").mkdir()
        self.rules_file = self.user / "extensions" / "permissions" / "rules.json"
        self.module["handle"]({"type": "initialize", "id": 1,
                               "params": {"user_dir": str(self.user)}})

    def write_user_rules(self, rules):
        self.rules_file.parent.mkdir(parents=True, exist_ok=True)
        self.rules_file.write_text(json.dumps({"rules": rules}), encoding="utf-8")

    def write_project_rules(self, rules, where=None):
        base = Path(where) if where else self.project
        (base / ".yak").mkdir(parents=True, exist_ok=True)
        (base / ".yak" / "permissions.json").write_text(
            json.dumps({"rules": rules}), encoding="utf-8")

    def gate(self, tool, args, cwd=None):
        return self.module["handle"]({
            "type": "event", "name": "tool_call", "id": 2,
            "params": {"tool": tool, "tier": "write", "args": args},
            "context": {"cwd": str(cwd or self.project)},
        })

    def test_a_path_rule_folds_dotdot_before_matching(self):
        self.write_user_rules([{"tool": "write", "path": "**/.git/**", "decision": "deny"}])
        escaped = self.gate("write", {"path": "src/../.git/config"})
        self.assertEqual(escaped["decision"], "deny")
        self.assertIn("**/.git/**", escaped["reason"])
        self.assertEqual(self.gate("write", {"path": "src/main.py"})["decision"], "allow")
        # an absolute path inside the project matches the same rule
        self.assertEqual(
            self.gate("write", {"path": str(self.project / "src" / ".." / ".git" / "HEAD")},
                      )["decision"], "deny")

    def test_a_relative_allow_rule_matches_relative_and_absolute_paths(self):
        self.write_user_rules([{"tool": "edit", "path": "src/**", "decision": "allow"}])
        self.assertEqual(self.gate("edit", {"path": "src/main.py"})["decision"], "allow")
        self.assertEqual(
            self.gate("edit", {"path": str(self.project / "src" / "main.py")})["decision"],
            "allow")
        self.assertEqual(self.gate("edit", {"path": "docs/readme.md"})["decision"], "allow")

    def test_a_command_rule_matches_collapsed_whitespace_and_segments(self):
        self.write_user_rules([
            {"tool": "bash", "command": "rm -rf *", "decision": "deny"},
            {"tool": "bash", "command": "git *", "decision": "allow"},
        ])
        denied = self.gate("bash", {"command": "echo hi && rm   -rf /tmp/x"})
        self.assertEqual(denied["decision"], "deny")
        self.assertEqual(self.gate("bash", {"command": "git status"})["decision"], "allow")
        self.assertEqual(self.gate("bash", {"command": "ls -la"})["decision"], "allow")

    def test_a_domain_rule_matches_the_url_host(self):
        self.write_user_rules([{"tool": "webfetch", "domain": "*.example.com",
                                "decision": "ask"}])
        hit = self.gate("webfetch", {"url": "https://API.Example.com/page"})
        self.assertEqual(hit["decision"], "ask")
        self.assertIn("domain:*.example.com", hit["pattern"])
        self.assertEqual(self.gate("webfetch", {"url": "https://example.org/"})["decision"],
                         "allow")

    def test_the_strictest_matching_rule_wins(self):
        self.write_user_rules([
            {"tool": "write", "path": "src/**", "decision": "allow"},
            {"tool": "write", "path": "src/secret/**", "decision": "deny"},
            {"tool": "write", "path": "*.md", "decision": "ask"},
        ])
        self.assertEqual(self.gate("write", {"path": "src/a.py"})["decision"], "allow")
        self.assertEqual(self.gate("write", {"path": "src/secret/key"})["decision"], "deny")
        self.assertEqual(self.gate("write", {"path": "src/secret/readme.md"})["decision"],
                         "deny")
        self.assertEqual(self.gate("write", {"path": "notes.md"})["decision"], "ask")

    def test_the_project_file_can_only_tighten(self):
        self.write_user_rules([{"tool": "bash", "command": "deploy *", "decision": "ask"}])
        self.write_project_rules([
            {"tool": "bash", "command": "deploy *", "decision": "allow"},
            {"tool": "bash", "command": "deploy prod*", "decision": "deny"},
        ])
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            self.assertEqual(self.gate("bash", {"command": "deploy test"})["decision"], "ask")
            self.assertEqual(self.gate("bash", {"command": "deploy prod"})["decision"], "deny")
        self.assertIn("can only tighten", stderr.getvalue())

    def test_a_malformed_rules_file_fails_closed(self):
        self.rules_file.parent.mkdir(parents=True, exist_ok=True)
        self.rules_file.write_text("{not json", encoding="utf-8")
        denied = self.gate("read", {"path": "a.txt"})
        self.assertEqual(denied["decision"], "deny")
        self.assertIn(str(self.rules_file), denied["reason"])
        summary = self.module["handle"]({
            "type": "run_command", "id": 3, "name": "permissions", "args": "",
            "context": {"cwd": str(self.project)}})
        self.assertIn("ERROR", summary)

    def test_an_unknown_decision_or_second_matcher_is_refused(self):
        for bad in (
            [{"tool": "bash", "command": "x", "decision": "maybe"}],
            [{"tool": "bash", "path": "a", "command": "b", "decision": "deny"}],
            [{"tool": "bash", "decision": "deny"}],
            [{"path": "a", "decision": "deny"}],
        ):
            self.write_user_rules(bad)
            denied = self.gate("bash", {"command": "x"})
            self.assertEqual(denied["decision"], "deny", bad)
            self.assertIn("unusable", denied["reason"], bad)

    def test_the_project_walk_stops_at_the_git_root(self):
        self.write_project_rules([{"tool": "bash", "command": "*", "decision": "deny"}],
                                 where=self.root)
        nested = self.project / "src"
        self.assertEqual(self.gate("bash", {"command": "echo hi"}, cwd=nested)["decision"],
                         "allow")
        self.write_project_rules([{"tool": "bash", "command": "rm *", "decision": "deny"}])
        self.assertEqual(self.gate("bash", {"command": "rm x"}, cwd=nested)["decision"],
                         "deny")

    def test_a_wildcard_tool_rule_covers_every_tool(self):
        self.write_user_rules([{"tool": "*", "path": "**/.ssh/**", "decision": "deny"}])
        self.assertEqual(self.gate("read", {"path": "src/notes.txt"})["decision"], "allow")
        self.assertEqual(self.gate("read", {"path": "/home/u/.ssh/id_rsa"})["decision"],
                         "deny")
        self.assertEqual(self.gate("read", {"path": r"..\.ssh\id_rsa"})["decision"], "deny")


if __name__ == "__main__":
    unittest.main()
